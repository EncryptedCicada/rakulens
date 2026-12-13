//! Video pipeline: H.264 frames from the phone into a PipeWire camera node (GStreamer).
//!
//! ```text
//! appsrc          live, H.264 byte-stream, one buffer per access unit, PTS from the phone
//!  → h264parse    normalises the stream for decoders (SPS/PPS placement, alignment)
//!  → decoder      best available: vah264dec (VA-API) ... avdec_h264 (software)
//!  → videoconvert raw format consumers can take
//!  → queue        small and leaky: drops old decoded frames instead of adding latency
//!  → identity     drop-allocation: upstream never borrows pipewiresink's buffer pool
//!  → pipewiresink mode=provide, media.class=Video/Source, media.role=Camera
//! ```
//!
//! Apps (browsers via the camera portal, OBS, ...) then see a regular camera.
//!
// TODO: [feature] Zero-copy: keep decoded frames in GPU memory (DMA-BUF) all the way to
// PipeWire instead of converting through system memory (see vault `Design/Video Pipeline`).
// TODO: [feature] Keep the node alive across short disconnects (D-14) by separating the
// sink half from the decoder half.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::database::DbKey;
use crate::error::{PipelineError, PipelineResult};
use crate::orientation::Rotation;
use crate::wire::control::FormatProposal;
use crate::wire::reassembly::AccessUnit;

/// H.264 decoders in order of preference; `true` marks hardware decoders.
///
/// \[**NOTE**\]: Hardware decoders only exist when GStreamer found a working driver. On
/// NixOS the VA plugin may register none inside a dev shell even though `vainfo` works;
/// the software decoder is then used.
pub const H264_DECODERS: &[(&str, bool)] = &[
    ("vah264dec", true),
    ("v4l2slh264dec", true),
    ("v4l2h264dec", true),
    ("avdec_h264", false),
];

/// Raw format offered to PipeWire consumers by default.
///
/// \[**NOTE**\]: Must be a packed (single-plane) format. pipewiresink sends planar formats
/// (I420, NV12) as one data block per plane, but libwebrtc's PipeWire capturer (Firefox,
/// Chromium/Brave) reads only the first block and drops the frame as too short, giving a
/// black preview. YUY2 costs ~33% more bandwidth than I420 but arrives as one block.
// TODO: [feature] Our own PipeWire producer could send single-block I420 and offer several
// formats/sizes (see vault `Planning/Circle Back`).
pub const DEFAULT_RAW_FORMAT: &str = "YUY2";

/// What a session's pipeline is built for: the committed format and how to rotate it.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamSpec {
    pub format: FormatProposal,
    pub rotation: Rotation,
    /// Flip the (rotated, upright) picture left-right.
    pub mirror: bool,
}

/// Decoded frames queued between decoder and PipeWire before old ones get dropped.
const SINK_QUEUE_BUFFERS: u32 = 2;

/// Where decoded video goes.
pub enum PipelineSink {
    /// A PipeWire camera node.
    PipeWire {
        /// Stable identifier (`node.name`), e.g. `rakulens.b98c8a85`.
        node_name: String,
        /// What apps show in their camera list (`node.description`).
        description: String,
        /// \[**OPTIONAL**\] Raw format to offer (GStreamer name, e.g. "YUY2", "NV12").
        /// `None` lets videoconvert and the consumer negotiate (I420 in practice). Callers
        /// normally pass `DEFAULT_RAW_FORMAT`.
        raw_format: Option<String>,
    },
    /// Discards frames, counting them. For tests: no PipeWire daemon needed.
    Counting(Arc<AtomicU64>),
}

/// A running decode pipeline for one phone.
pub struct CameraPipeline {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    /// Last element; its negotiated input caps are what PipeWire consumers get offered.
    sink: gst::Element,
    caps_logged: bool,
    decoder: &'static str,
    /// (first phone PTS, pipeline running time when it arrived). Maps phone timestamps onto
    /// the pipeline clock so frames are neither "late" nor held back.
    timing: Option<(u64, gst::ClockTime)>,
}

/// Creates an element, mapping "factory missing" to a readable error.
fn make(factory: &'static str) -> PipelineResult<gst::Element> {
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|_| PipelineError::MissingElement(factory))
}

/// First available decoder from `H264_DECODERS`.
fn pick_decoder() -> PipelineResult<(&'static str, gst::Element)> {
    for (factory, hardware) in H264_DECODERS {
        if let Ok(element) = gst::ElementFactory::make(factory).build() {
            info!(
                "Using {} H.264 decoder {factory}.",
                if *hardware { "hardware" } else { "software" }
            );
            return Ok((factory, element));
        }
    }
    Err(PipelineError::NoDecoder {
        tried: H264_DECODERS
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", "),
    })
}

impl CameraPipeline {
    /// Builds the pipeline and starts it. Frames can be pushed right away.
    ///
    /// `frame_rate` is the committed fps, if known. It's declared on the H.264 input so the
    /// decoded video (and the PipeWire node) carries it.
    ///
    /// \[**NOTE**\]: Phone encoders often write no frame rate into the H.264 stream. Without
    /// this the decoded caps say `framerate=0/1` (variable), and libwebrtc consumers (Firefox,
    /// Chromium), which request an exact rate, fail with "no more input formats".
    ///
    /// `rotation` turns the decoded frames (clockwise); a quarter turn makes the node portrait.
    /// `mirror` then flips the upright picture left-right.
    pub fn new(
        sink: PipelineSink,
        frame_rate: Option<u32>,
        rotation: Rotation,
        mirror: bool,
    ) -> PipelineResult<Self> {
        gst::init().map_err(PipelineError::Init)?;

        let mut input_caps = gst::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .field("alignment", "au");
        if let Some(fps) = frame_rate.filter(|&fps| fps > 0) {
            input_caps = input_caps.field("framerate", gst::Fraction::new(fps as i32, 1));
        }
        let appsrc = gst_app::AppSrc::builder()
            .caps(&input_caps.build())
            .is_live(true)
            .format(gst::Format::Time)
            .build();
        // NOTE: appsrc must never drop (no `leaky-type`): an encoded frame is a reference for
        // the frames after it, so silently losing one corrupts decoding until the next
        // keyframe, behind the reassembler's back. Frames are only dropped where that is safe:
        // in the session (which then resyncs on a keyframe) and after the decoder (the leaky
        // queue below, where frames are independent pictures).

        let parser = make("h264parse")?;
        let (decoder_name, decoder) = pick_decoder()?;
        // Rotates/mirrors in software right after decoding; passthrough when neither is set.
        let flip = make("videoflip")?;
        flip.set_property_from_str("video-direction", rotation.videoflip_direction(mirror));
        let convert = make("videoconvert")?;
        // Pins the offered raw format when asked; otherwise a no-op passthrough.
        let format_filter = make("capsfilter")?;
        let queue = make("queue")?;
        queue.set_property("max-size-buffers", SINK_QUEUE_BUFFERS);
        queue.set_property("max-size-bytes", 0u32);
        queue.set_property("max-size-time", 0u64);
        queue.set_property_from_str("leaky", "downstream");
        // NOTE: Keeps upstream elements (videoconvert, decoders) from allocating their output
        // in pipewiresink's buffer pool. In provide mode that pool is empty until a consumer
        // connects: allocations fail ("failed to dequeue buffer: Broken pipe") and the
        // stream silently dies, which is why only passthrough I420 used to work. With the
        // allocation query dropped, pipewiresink copies each frame into a PipeWire buffer
        // while a consumer is streaming and drops it otherwise.
        let no_pool = make("identity")?;
        no_pool.set_property("drop-allocation", true);

        let sink = match sink {
            PipelineSink::PipeWire {
                node_name,
                description,
                raw_format,
            } => {
                if let Some(format) = raw_format {
                    info!("Offering raw format {format} to PipeWire consumers.");
                    format_filter.set_property(
                        "caps",
                        gst::Caps::builder("video/x-raw")
                            .field("format", format.as_str())
                            .build(),
                    );
                }
                let element = make("pipewiresink")?;
                // "provide": act as a source other apps connect to (a camera), rather than
                // playing into an existing node.
                element.set_property_from_str("mode", "provide");
                element.set_property("client-name", "rakulens");
                element.set_property(
                    "stream-properties",
                    gst::Structure::builder("props")
                        .field("media.class", "Video/Source")
                        .field("media.role", "Camera")
                        // Icon apps may show next to the camera (installed from
                        // data/icons/hicolor/scalable/apps/).
                        .field("media.icon-name", "io.encryptedcicada.rakulens")
                        .field("node.name", node_name.as_str())
                        .field("node.description", description.as_str())
                        .build(),
                );
                // Live camera: show frames as soon as they're decoded instead of waiting for
                // their timestamp. Lowest latency; timestamps still travel with the frames.
                element.set_property("sync", false);
                element
            }
            PipelineSink::Counting(counter) => {
                let element = make("fakesink")?;
                element.set_property("sync", false);
                element.set_property("signal-handoffs", true);
                element.connect("handoff", false, move |_| {
                    counter.fetch_add(1, Ordering::Relaxed);
                    None
                });
                element
            }
        };

        let pipeline = gst::Pipeline::new();
        let elements = [
            appsrc.upcast_ref::<gst::Element>(),
            &parser,
            &decoder,
            &flip,
            &convert,
            &format_filter,
            &queue,
            &no_pool,
            &sink,
        ];
        pipeline.add_many(elements).map_err(PipelineError::Link)?;
        gst::Element::link_many(elements).map_err(PipelineError::Link)?;
        pipeline.set_state(gst::State::Playing)?;

        Ok(Self {
            pipeline,
            appsrc,
            sink,
            caps_logged: false,
            decoder: decoder_name,
            timing: None,
        })
    }

    /// Name of the decoder element in use (e.g. for logs and the status board).
    pub fn decoder_name(&self) -> &'static str {
        self.decoder
    }

    /// Feeds one access unit. Fails if an element reported an error since the last push.
    pub fn push(&mut self, frame: &AccessUnit) -> PipelineResult<()> {
        self.check_bus()?;

        // `Bytes` hands its storage to GStreamer as-is: no copy.
        let mut buffer = gst::Buffer::from_slice(frame.data.clone());
        {
            let buffer = buffer.get_mut().expect("freshly created buffer is writable");
            buffer.set_pts(self.map_pts(frame.pts_ns));
            if frame.codec_config {
                buffer.set_flags(gst::BufferFlags::HEADER);
            } else if !frame.keyframe {
                // Tells elements this frame can't be decoded on its own.
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }

        self.appsrc
            .push_buffer(buffer)
            .map(|_| ())
            .map_err(PipelineError::Push)?;

        // Once negotiated, log what PipeWire consumers are offered (format, size, frame rate).
        if !self.caps_logged
            && let Some(caps) = self.output_caps()
        {
            info!("PipeWire node offers {caps}");
            self.caps_logged = true;
        }
        Ok(())
    }

    /// Caps arriving at the sink (what PipeWire consumers are offered), once negotiated.
    pub fn output_caps(&self) -> Option<gst::Caps> {
        self.sink.static_pad("sink").and_then(|pad| pad.current_caps())
    }

    /// Signals end of stream and waits (up to `timeout`) until everything queued has been
    /// decoded and delivered. Used by tests; live streams are simply dropped.
    pub fn finish(self, timeout: Duration) -> PipelineResult<()> {
        let _ = self.appsrc.end_of_stream();
        let bus = self.pipeline.bus().expect("pipelines always have a bus");
        let deadline = gst::ClockTime::from_nseconds(timeout.as_nanos() as u64);
        match bus.timed_pop_filtered(deadline, &[gst::MessageType::Eos, gst::MessageType::Error]) {
            Some(message) => match message.view() {
                gst::MessageView::Error(err) => Err(element_error(&err)),
                _ => Ok(()),
            },
            None => Err(PipelineError::FinishTimeout(timeout)),
        }
    }

    /// Maps a phone timestamp onto this pipeline's running time.
    fn map_pts(&mut self, pts_ns: u64) -> gst::ClockTime {
        let (first_pts, first_running) = *self.timing.get_or_insert_with(|| {
            let running = self
                .pipeline
                .current_running_time()
                .unwrap_or(gst::ClockTime::ZERO);
            (pts_ns, running)
        });
        // Phone clock may step backwards on renegotiation; never produce negative times.
        first_running + gst::ClockTime::from_nseconds(pts_ns.saturating_sub(first_pts))
    }

    /// Surfaces errors (and logs warnings) that elements posted on the bus.
    fn check_bus(&self) -> PipelineResult<()> {
        let bus = self.pipeline.bus().expect("pipelines always have a bus");
        while let Some(message) =
            bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Warning])
        {
            match message.view() {
                gst::MessageView::Error(err) => return Err(element_error(&err)),
                gst::MessageView::Warning(warning) => warn!(
                    "Pipeline warning from {}: {}",
                    warning
                        .src()
                        .map(|s| s.path_string().to_string())
                        .unwrap_or_default(),
                    warning.error()
                ),
                _ => {}
            }
        }
        Ok(())
    }
}

impl Drop for CameraPipeline {
    fn drop(&mut self) {
        // Removes the PipeWire node.
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn element_error(err: &gst::message::Error) -> PipelineError {
    PipelineError::Element {
        element: err
            .src()
            .map(|s| s.path_string().to_string())
            .unwrap_or_else(|| "pipeline".into()),
        message: err.error().to_string(),
    }
}

/// Runs a pipeline for one session on a dedicated thread: frames in, camera node out.
///
/// `spec` carries the committed stream format, rotation and mirroring (`None` while nothing
/// is committed). The pipeline (and so the PipeWire node) is built on the first frame of a
/// committed stream, rebuilt when the spec changes (new format, or the user changed the
/// rotation or mirroring) or after an error, and torn down when the session closes the channel.
///
/// Frames arriving while nothing is committed are dropped: they are stale video from a
/// previous session still draining out of the phone.
///
/// \[**NOTE**\]: A plain thread rather than a tokio task: pushing into GStreamer is
/// synchronous work that doesn't belong on the async runtime's worker threads.
pub fn spawn_consumer(
    db_key: DbKey,
    node_name: String,
    description: String,
    mut frames: mpsc::Receiver<AccessUnit>,
    spec: watch::Receiver<Option<StreamSpec>>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(format!("rakulens-pipeline-{db_key}"))
        .spawn(move || {
            let mut pipeline: Option<CameraPipeline> = None;
            // Spec the current pipeline was built for.
            let mut built_for: Option<StreamSpec> = None;
            let mut dropped_uncommitted: u64 = 0;

            while let Some(frame) = frames.blocking_recv() {
                let committed = spec.borrow().clone();
                let Some(committed) = committed else {
                    dropped_uncommitted += 1;
                    if dropped_uncommitted == 1 {
                        debug!("[{db_key}] Dropping video that arrived outside a committed stream.");
                    }
                    // The node (if any) stays up; it's rebuilt only for a different format.
                    continue;
                };

                if built_for.as_ref() != Some(&committed) {
                    pipeline = None;
                }
                if pipeline.is_none() {
                    let sink = PipelineSink::PipeWire {
                        node_name: node_name.clone(),
                        description: description.clone(),
                        raw_format: Some(DEFAULT_RAW_FORMAT.to_string()),
                    };
                    let (rotation, mirror) = (committed.rotation, committed.mirror);
                    let fps = Some(committed.format.frame_rate_fps);
                    match CameraPipeline::new(sink, fps, rotation, mirror) {
                        Ok(p) => {
                            info!(
                                "[{db_key}] Camera node '{description}' up ({}, rotated {rotation}{}).",
                                p.decoder_name(),
                                if mirror { ", mirrored" } else { "" },
                            );
                            pipeline = Some(p);
                            built_for = Some(committed);
                        }
                        Err(e) => {
                            warn!("[{db_key}] Couldn't build the video pipeline: {e}");
                            continue;
                        }
                    }
                }

                if let Some(p) = pipeline.as_mut()
                    && let Err(e) = p.push(&frame)
                {
                    warn!("[{db_key}] Video pipeline failed, rebuilding on next frame: {e}");
                    pipeline = None;
                }
            }
            debug!("[{db_key}] Frame channel closed, camera node removed.");
        })
}
