//! Camera -> H.264 encoder -> host: the Android `MediaBackend`.
//!
//! ```text
//! ACameraDevice ──repeating TEMPLATE_RECORD request──▶ encoder input surface (ANativeWindow)
//!                                                       │  frames stay in GPU memory
//!                                         AMediaCodec (video/avc, surface input)
//!                                                       │  dequeue_output_buffer
//!                                         SharedWriter::send_frame ──▶ media fragments
//! ```
//!
//! \[**NOTE**\]: The NDK's camera and codec handles aren't `Send` (the `ndk` crate's
//! `MediaCodec` included), so they all live on one dedicated **stream thread**. The session
//! talks to it with `Command`s, the same actor pattern as the host's device manager.

use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::Duration;

use log::{debug, error, info, warn};
use ndk::media::media_codec::{
    DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;
use ndk::native_window::NativeWindow;
use ndk_sys::{
    ACameraCaptureSession, ACameraCaptureSession_stateCallbacks, ACameraDevice,
    ACameraDevice_StateCallbacks, ACameraDevice_request_template, ACameraOutputTarget,
    ACaptureRequest, ACaptureSessionOutput, ACaptureSessionOutputContainer,
    acamera_metadata_tag as Tag, camera_status_t,
};
use rakulens_proto::control::{ErrorCode, FormatProposal};

use crate::camera::{Manager, check};
use crate::media::{BackendError, EncodedFrame, MediaBackend, SharedWriter};

const H264_MIME: &str = "video/avc";
/// `MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface`: frames arrive through the input
/// surface instead of byte buffers.
const COLOR_FORMAT_SURFACE: i32 = 0x7F00_0789;
/// `MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR`: steady bitrate suits a live link.
const BITRATE_MODE_CBR: i32 = 2;
/// Seconds between keyframes. Short, so a host that joins or loses data recovers quickly
/// even without asking (RequestKeyframe makes it immediate anyway).
const KEYFRAME_INTERVAL_SECS: i32 = 1;
/// How long one dequeue waits for encoder output before checking for commands again.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(10);

/// `ACAMERA_CONTROL_MODE_AUTO`.
const CONTROL_MODE_AUTO: u8 = 1;
/// `ACAMERA_CONTROL_AF_MODE_CONTINUOUS_VIDEO`.
const AF_MODE_CONTINUOUS_VIDEO: u8 = 3;

/// Requests from the session to the stream thread.
enum Command {
    Prepare(FormatProposal, Sender<Result<(), BackendError>>),
    Start(SharedWriter, Sender<Result<(), BackendError>>),
    Stop,
    Keyframe,
    Shutdown,
}

/// `MediaBackend` that runs the camera and encoder on the stream thread.
pub struct CameraBackend {
    commands: Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl CameraBackend {
    pub fn new() -> std::io::Result<Self> {
        let (commands, inbox) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("rakulens-stream".into())
            .spawn(move || StreamThread::default().run(inbox))?;
        Ok(Self {
            commands,
            thread: Some(thread),
        })
    }

    /// Sends a command expecting an answer; a dead stream thread counts as an internal error.
    fn ask(
        &self,
        make: impl FnOnce(Sender<Result<(), BackendError>>) -> Command,
    ) -> Result<(), BackendError> {
        let (reply, answer) = mpsc::channel();
        let dead = || BackendError::new(ErrorCode::Internal, "stream thread not running");
        self.commands.send(make(reply)).map_err(|_| dead())?;
        answer.recv().map_err(|_| dead())?
    }
}

impl MediaBackend for CameraBackend {
    fn prepare(&mut self, format: &FormatProposal) -> Result<(), BackendError> {
        let format = format.clone();
        self.ask(|reply| Command::Prepare(format, reply))
    }

    fn start(&mut self, sink: SharedWriter) -> Result<(), BackendError> {
        self.ask(|reply| Command::Start(sink, reply))
    }

    fn stop(&mut self) {
        let _ = self.commands.send(Command::Stop);
    }

    fn request_keyframe(&mut self) {
        let _ = self.commands.send(Command::Keyframe);
    }
}

impl Drop for CameraBackend {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// State owned by the stream thread.
#[derive(Default)]
struct StreamThread {
    pipeline: Option<Pipeline>,
    sink: Option<SharedWriter>,
}

impl StreamThread {
    fn run(mut self, inbox: Receiver<Command>) {
        loop {
            // Idle: wait for a command. Streaming: poll commands between encoder drains.
            let command = if self.sink.is_some() {
                match inbox.try_recv() {
                    Ok(command) => Some(command),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => return,
                }
            } else {
                match inbox.recv_timeout(Duration::from_secs(3600)) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            };

            match command {
                Some(Command::Prepare(format, reply)) => {
                    self.stop();
                    let result = Pipeline::open(&format).map(|p| self.pipeline = Some(p));
                    let _ = reply.send(result);
                }
                Some(Command::Start(sink, reply)) => {
                    let result = match self.pipeline.as_mut() {
                        Some(pipeline) => pipeline.start().map(|()| {
                            sink.begin_stream();
                            self.sink = Some(sink);
                        }),
                        None => Err(BackendError::new(ErrorCode::ProtocolViolation, "not prepared")),
                    };
                    let _ = reply.send(result);
                }
                Some(Command::Stop) => self.stop(),
                Some(Command::Keyframe) => {
                    if let Some(pipeline) = self.pipeline.as_ref() {
                        pipeline.request_keyframe();
                    }
                }
                Some(Command::Shutdown) => {
                    self.stop();
                    return;
                }
                None => {}
            }

            if self.sink.is_some() {
                self.drain_once();
            }
        }
    }

    /// Takes at most one encoded buffer from the encoder and forwards it.
    fn drain_once(&mut self) {
        let (Some(pipeline), Some(sink)) = (self.pipeline.as_ref(), self.sink.as_ref()) else {
            return;
        };

        let forwarded = match pipeline.codec.dequeue_output_buffer(DRAIN_TIMEOUT) {
            Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                let info = *buffer.info();
                let flags = info.flags();
                let frame = EncodedFrame {
                    data: buffer.buffer(),
                    pts_ns: (info.presentation_time_us().max(0) as u64) * 1000,
                    keyframe: flags & ndk_sys::AMEDIACODEC_BUFFER_FLAG_KEY_FRAME as u32 != 0,
                    codec_config: flags & ndk_sys::AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG as u32 != 0,
                };
                let sent = if frame.data.is_empty() {
                    Ok(())
                } else {
                    sink.send_frame(&frame)
                };
                let _ = pipeline.codec.release_output_buffer(buffer, false);
                sent.map_err(|e| format!("host write failed: {e}"))
            }
            Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                debug!("Encoder output format: {:?}", pipeline.codec.output_format());
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => Err(format!("encoder error: {e:?}")),
        };

        if let Err(reason) = forwarded {
            warn!("Stopping stream: {reason}");
            self.stop();
        }
    }

    fn stop(&mut self) {
        self.sink = None;
        if self.pipeline.take().is_some() {
            info!("Capture stopped; camera and encoder released.");
        }
    }
}

/// Camera device callbacks. Only logged: a disconnect or error also surfaces as the encoder
/// running dry and, at worst, the host's ping/write timeouts.
unsafe extern "C" fn on_device_disconnected(_context: *mut c_void, _device: *mut ACameraDevice) {
    warn!("Camera device disconnected (taken by a higher priority client?).");
}

unsafe extern "C" fn on_device_error(_context: *mut c_void, _device: *mut ACameraDevice, error: c_int) {
    error!("Camera device error {error}.");
}

unsafe extern "C" fn on_session_closed(_context: *mut c_void, _session: *mut ACameraCaptureSession) {
    debug!("Capture session closed.");
}

unsafe extern "C" fn on_session_active(_context: *mut c_void, _session: *mut ACameraCaptureSession) {
    debug!("Capture session active.");
}

/// Maps camera errors met while opening/configuring onto protocol error codes.
fn camera_error(call: &'static str, status: camera_status_t) -> BackendError {
    let code = match status {
        camera_status_t::ACAMERA_ERROR_PERMISSION_DENIED => ErrorCode::PermissionDenied,
        camera_status_t::ACAMERA_ERROR_CAMERA_IN_USE
        | camera_status_t::ACAMERA_ERROR_MAX_CAMERA_IN_USE => ErrorCode::CameraInUse,
        _ => ErrorCode::Internal,
    };
    BackendError::new(code, format!("{call} failed with status {}", status.0))
}

fn camera_call(call: &'static str, status: camera_status_t) -> Result<(), BackendError> {
    check(call, status).map_err(|_| camera_error(call, status))
}

/// Everything needed while streaming one format. Dropping it tears the capture down in the
/// order the NDK requires (stop requests, close session, close device, then the encoder).
struct Pipeline {
    codec: MediaCodec,
    window: NativeWindow,
    device: *mut ACameraDevice,
    session: *mut ACameraCaptureSession,
    container: *mut ACaptureSessionOutputContainer,
    output: *mut ACaptureSessionOutput,
    target: *mut ACameraOutputTarget,
    request: *mut ACaptureRequest,
    repeating: bool,
    // The NDK may keep pointers to these callback tables; they must outlive device/session.
    _device_callbacks: Box<ACameraDevice_StateCallbacks>,
    _session_callbacks: Box<ACameraCaptureSession_stateCallbacks>,
}

impl Pipeline {
    /// Configures the encoder and opens the camera feeding it. Nothing streams until
    /// `start`.
    fn open(format: &FormatProposal) -> Result<Self, BackendError> {
        let resolution = format.resolution.unwrap_or_default();
        let (width, height) = (resolution.width as i32, resolution.height as i32);
        let fps = format.frame_rate_fps.max(1) as i32;

        let codec = configure_encoder(width, height, fps, format.target_bitrate_kbps as i32)?;
        let window = codec.create_input_surface().map_err(|e| {
            BackendError::new(ErrorCode::EncoderFailure, format!("create_input_surface: {e:?}"))
        })?;
        codec
            .start()
            .map_err(|e| BackendError::new(ErrorCode::EncoderFailure, format!("codec start: {e:?}")))?;

        let mut pipeline = Self {
            codec,
            window,
            device: ptr::null_mut(),
            session: ptr::null_mut(),
            container: ptr::null_mut(),
            output: ptr::null_mut(),
            target: ptr::null_mut(),
            request: ptr::null_mut(),
            repeating: false,
            _device_callbacks: Box::new(ACameraDevice_StateCallbacks {
                context: ptr::null_mut(),
                onDisconnected: Some(on_device_disconnected),
                onError: Some(on_device_error),
            }),
            _session_callbacks: Box::new(ACameraCaptureSession_stateCallbacks {
                context: ptr::null_mut(),
                onClosed: Some(on_session_closed),
                onReady: None,
                onActive: Some(on_session_active),
            }),
        };
        // On error `pipeline` drops here and releases whatever was opened so far.
        pipeline.open_camera(&format.camera_id, fps)?;
        info!("Prepared camera {} -> H.264 {width}x{height}@{fps}.", format.camera_id);
        Ok(pipeline)
    }

    fn open_camera(&mut self, camera_id: &str, fps: i32) -> Result<(), BackendError> {
        let manager = Manager::new();
        let id = CString::new(camera_id)
            .map_err(|_| BackendError::new(ErrorCode::UnknownCamera, "camera id contains NUL"))?;
        let characteristics = manager
            .characteristics(camera_id)
            .map_err(|e| BackendError::new(ErrorCode::UnknownCamera, e.to_string()))?;
        let window = self.window.ptr().as_ptr();

        // SAFETY (whole block): every out-pointer targets a field of `self`, which `Drop`
        // frees exactly once; `window` and the callback boxes outlive device and session.
        unsafe {
            camera_call(
                "ACameraManager_openCamera",
                ndk_sys::ACameraManager_openCamera(
                    manager.0,
                    id.as_ptr() as *const c_char,
                    &mut *self._device_callbacks,
                    &mut self.device,
                ),
            )?;

            camera_call(
                "ACaptureSessionOutputContainer_create",
                ndk_sys::ACaptureSessionOutputContainer_create(&mut self.container),
            )?;
            camera_call(
                "ACaptureSessionOutput_create",
                ndk_sys::ACaptureSessionOutput_create(window, &mut self.output),
            )?;
            camera_call(
                "ACaptureSessionOutputContainer_add",
                ndk_sys::ACaptureSessionOutputContainer_add(self.container, self.output),
            )?;
            camera_call(
                "ACameraDevice_createCaptureSession",
                ndk_sys::ACameraDevice_createCaptureSession(
                    self.device,
                    self.container,
                    &*self._session_callbacks,
                    &mut self.session,
                ),
            )?;

            camera_call(
                "ACameraDevice_createCaptureRequest",
                ndk_sys::ACameraDevice_createCaptureRequest(
                    self.device,
                    ACameraDevice_request_template::TEMPLATE_RECORD,
                    &mut self.request,
                ),
            )?;
            camera_call(
                "ACameraOutputTarget_create",
                ndk_sys::ACameraOutputTarget_create(window, &mut self.target),
            )?;
            camera_call(
                "ACaptureRequest_addTarget",
                ndk_sys::ACaptureRequest_addTarget(self.request, self.target),
            )?;

            let mode = [CONTROL_MODE_AUTO];
            camera_call(
                "ACaptureRequest_setEntry_u8(CONTROL_MODE)",
                ndk_sys::ACaptureRequest_setEntry_u8(
                    self.request,
                    Tag::ACAMERA_CONTROL_MODE.0,
                    1,
                    mode.as_ptr(),
                ),
            )?;
            if characteristics
                .u8s(Tag::ACAMERA_CONTROL_AF_AVAILABLE_MODES)
                .contains(&AF_MODE_CONTINUOUS_VIDEO)
            {
                let af = [AF_MODE_CONTINUOUS_VIDEO];
                camera_call(
                    "ACaptureRequest_setEntry_u8(AF_MODE)",
                    ndk_sys::ACaptureRequest_setEntry_u8(
                        self.request,
                        Tag::ACAMERA_CONTROL_AF_MODE.0,
                        1,
                        af.as_ptr(),
                    ),
                )?;
            }
            if let Some(range) = pick_fps_range(
                &characteristics.i32s(Tag::ACAMERA_CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES),
                fps,
            ) {
                camera_call(
                    "ACaptureRequest_setEntry_i32(AE_TARGET_FPS_RANGE)",
                    ndk_sys::ACaptureRequest_setEntry_i32(
                        self.request,
                        Tag::ACAMERA_CONTROL_AE_TARGET_FPS_RANGE.0,
                        2,
                        range.as_ptr(),
                    ),
                )?;
            }
        }
        Ok(())
    }

    /// Starts the repeating capture request: frames start flowing into the encoder.
    fn start(&mut self) -> Result<(), BackendError> {
        let mut request = self.request;
        // SAFETY: session and request were created by `open_camera` and are still alive.
        unsafe {
            camera_call(
                "ACameraCaptureSession_setRepeatingRequest",
                ndk_sys::ACameraCaptureSession_setRepeatingRequest(
                    self.session,
                    ptr::null_mut(),
                    1,
                    &mut request,
                    ptr::null_mut(),
                ),
            )?;
        }
        self.repeating = true;
        info!("Capture started.");
        Ok(())
    }

    fn request_keyframe(&self) {
        let mut params = MediaFormat::new();
        params.set_i32("request-sync", 0);
        if let Err(e) = self.codec.set_parameters(params) {
            warn!("Keyframe request failed: {e:?}");
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // SAFETY: each handle was created by this pipeline (or is null) and is released
        // exactly once, in the order the NDK documents.
        unsafe {
            if self.repeating && !self.session.is_null() {
                let _ = ndk_sys::ACameraCaptureSession_stopRepeating(self.session);
            }
            if !self.session.is_null() {
                ndk_sys::ACameraCaptureSession_close(self.session);
            }
            if !self.device.is_null() {
                let _ = ndk_sys::ACameraDevice_close(self.device);
            }
            if !self.request.is_null() {
                ndk_sys::ACaptureRequest_free(self.request);
            }
            if !self.target.is_null() {
                ndk_sys::ACameraOutputTarget_free(self.target);
            }
            if !self.output.is_null() {
                ndk_sys::ACaptureSessionOutput_free(self.output);
            }
            if !self.container.is_null() {
                ndk_sys::ACaptureSessionOutputContainer_free(self.container);
            }
        }
        // Camera is closed, so nothing writes into the input surface any more.
        let _ = self.codec.stop();
    }
}

/// Configures an H.264 encoder fed through its input surface.
fn configure_encoder(width: i32, height: i32, fps: i32, bitrate_kbps: i32) -> Result<MediaCodec, BackendError> {
    let codec = MediaCodec::from_encoder_type(H264_MIME)
        .ok_or_else(|| BackendError::new(ErrorCode::EncoderFailure, "no H.264 encoder"))?;

    let format = |cbr: bool| {
        let mut format = MediaFormat::new();
        format.set_str("mime", H264_MIME);
        format.set_i32("width", width);
        format.set_i32("height", height);
        format.set_i32("color-format", COLOR_FORMAT_SURFACE);
        format.set_i32("bitrate", bitrate_kbps.max(1) * 1000);
        format.set_i32("frame-rate", fps);
        format.set_i32("i-frame-interval", KEYFRAME_INTERVAL_SECS);
        // Live video: no B-frames (they add a frame of latency), realtime priority, and SPS/PPS
        // repeated on every keyframe so a host can join (or rejoin) at any IDR.
        format.set_i32("max-bframes", 0);
        format.set_i32("priority", 0);
        format.set_i32("low-latency", 1);
        format.set_i32("prepend-sps-pps-to-idr-frames", 1);
        if cbr {
            format.set_i32("bitrate-mode", BITRATE_MODE_CBR);
        }
        format
    };

    // Not every encoder supports CBR; fall back to its default rate control.
    match codec.configure(&format(true), None, MediaCodecDirection::Encoder) {
        Ok(()) => Ok(codec),
        Err(e) => {
            debug!("CBR configure failed ({e:?}), retrying with default rate control.");
            codec
                .configure(&format(false), None, MediaCodecDirection::Encoder)
                .map(|()| codec)
                .map_err(|e| BackendError::new(ErrorCode::EncoderFailure, format!("configure: {e:?}")))
        }
    }
}

/// AE target fps range for `fps` from the camera's (min, max) pairs: a fixed `[fps, fps]` range
/// if offered (steady frame timing), else the range ending at `fps` with the highest minimum.
fn pick_fps_range(ranges: &[i32], fps: i32) -> Option<[i32; 2]> {
    let pairs: Vec<[i32; 2]> = ranges.chunks_exact(2).map(|p| [p[0], p[1]]).collect();
    pairs
        .iter()
        .find(|p| p[0] == fps && p[1] == fps)
        .or_else(|| pairs.iter().filter(|p| p[1] == fps).max_by_key(|p| p[0]))
        .copied()
}
