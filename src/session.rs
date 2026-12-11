//! Host side of a protocol session with one phone (Wire Protocol v1).
//!
//! A session starts once a selected device is in accessory mode and its bulk endpoints are
//! open. It runs as its own task:
//!
//! 1. Send our `Hello`, then wait (generously, see `SessionConfig::hello_timeout`) for the
//!    phone's `Hello`. Major versions must match.
//! 2. Collect `CameraList` / `CapabilityList` and forward them to the manager.
//! 3. Keep the link alive with `Ping`/`Pong` and answer the phone's pings.
//! 4. On request (`SessionCommand`), negotiate a format: `ProbeRequest` ⇄ `ProbeResponse`,
//!    `CommitRequest` → `CommitAck`, then `StreamStart`. Stop with `StreamStop`.
//! 5. Reassemble media fragments into frames and hand them to the frame consumer (the
//!    GStreamer pipeline). Damage, or a consumer that can't keep up, triggers a
//!    `RequestKeyframe` so decoding recovers quickly.
//!
//! Everything the session learns goes back to the manager as `SessionEvent`s; the session
//! never touches manager state.

use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{debug, info, trace, warn};

use crate::orientation::Rotation;
use crate::aoa::driver::AoaWriter;
use crate::database::DbKey;
use crate::error::{AoaError, AoaResult, NegotiationError, SessionError, SessionResult};
use crate::wire::control::{
    CameraList, CapabilityList, CommitRequest, ControlMessage, ErrorMessage, FormatProposal, Hello,
    Ping, Pong, ProbeRequest, ProtocolVersion, RequestKeyframe, Role, StreamStart, StreamStop,
    UsbSpeed, control_message::Message,
};
use crate::wire::framing::{
    Channel, DEFAULT_MAX_PAYLOAD, EnvelopeDecoder, MediaHeader, PROTOCOL_VERSION_MAJOR,
    PROTOCOL_VERSION_MINOR, decode_control, encode_control,
};
use crate::wire::reassembly::{AccessUnit, FrameAssembler};

/// Largest control message we accept, advertised in our Hello.
const MAX_CONTROL_MESSAGE_SIZE: u32 = 64 * 1024;
/// Read buffer for one chunk from the transport.
const READ_CHUNK_SIZE: usize = 64 * 1024;

/// Timing knobs of a session. Tests shrink these to run fast.
#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    /// How long to wait for the phone's Hello. Long, because the first time a phone sees
    /// our accessory, Android asks the user whether to open the Rakulens app.
    pub hello_timeout: Duration,
    /// How often we ping once the session is established. Also the granularity at which
    /// the timeouts below are checked.
    pub ping_interval: Duration,
    /// Session is considered dead when no Pong arrived for this long.
    pub ping_timeout: Duration,
    /// How long the phone may take to answer a ProbeRequest or CommitRequest. Commit can
    /// involve opening the camera and encoder, so this is a few seconds.
    pub negotiation_timeout: Duration,
    /// How long any write after our Hello may take. A write only stalls when the phone
    /// stopped reading, and while it stalls the whole session loop (pings, timeouts,
    /// commands) is stuck, so this must be short.
    ///
    /// \[**NOTE**\]: The Hello write itself uses `hello_timeout`: it legitimately waits
    /// until the Android app opens the accessory.
    pub write_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(30),
            ping_interval: Duration::from_secs(1),
            ping_timeout: Duration::from_secs(3),
            negotiation_timeout: Duration::from_secs(5),
            write_timeout: Duration::from_secs(3),
        }
    }
}

/// Reply channel of a negotiation request: the committed format, or why it failed.
pub type NegotiationReply = oneshot::Sender<Result<FormatProposal, NegotiationError>>;

/// What the manager can ask of a running session.
#[derive(Debug)]
pub enum SessionCommand {
    /// Negotiate `proposal` and start streaming. A counter-offer from the phone is accepted
    /// as-is; the reply carries the format actually committed.
    ProbeAndCommit {
        proposal: FormatProposal,
        reply: NegotiationReply,
    },
    /// Stop streaming (the session stays up).
    StopStream,
    /// Stop streaming if needed (the phone gets StreamStop, so its camera turns off at once)
    /// and end the session with `SessionError::Shutdown`.
    Shutdown,
}

/// What a session reports back to the device manager.
#[derive(Debug)]
pub enum SessionEvent {
    /// Hello exchanged and versions compatible.
    Established { db_key: DbKey, peer: Hello },
    Cameras { db_key: DbKey, cameras: CameraList },
    Capabilities { db_key: DbKey, capabilities: CapabilityList },
    /// Phone acknowledged the commit; frames will follow. `rotation` is the phone's
    /// suggestion for an upright picture (the user may override it).
    StreamStarted {
        db_key: DbKey,
        format: FormatProposal,
        rotation: Rotation,
    },
    /// We asked the phone to stop streaming.
    StreamStopped { db_key: DbKey },
    /// Session ended. Always the last event of a session.
    Closed { db_key: DbKey, reason: SessionError },
}

/// Channels connecting a session to the rest of the host.
pub struct SessionChannels {
    pub events: mpsc::Sender<SessionEvent>,
    /// Complete video frames. `None` reassembles and discards them. Keep it small (a few
    /// frames): a full channel means the consumer is behind, and the session then drops
    /// frames rather than letting latency grow.
    pub frames: Option<mpsc::Sender<AccessUnit>>,
    pub commands: mpsc::Receiver<SessionCommand>,
}

/// Byte sink a session writes framed messages to.
///
/// \[**NOTE**\]: Its own trait instead of `AsyncWrite` because the USB writer must end every
/// message with a short/zero-length packet (`AoaWriter::send`), which `AsyncWrite::flush`
/// can't express.
pub trait MessageSink: Send {
    /// Sends `bytes` and pushes them to the peer immediately.
    fn send(&mut self, bytes: &[u8]) -> impl Future<Output = AoaResult<()>> + Send;
}

impl MessageSink for AoaWriter {
    fn send(&mut self, bytes: &[u8]) -> impl Future<Output = AoaResult<()>> + Send {
        AoaWriter::send(self, bytes)
    }
}

/// Maps nusb's link speed onto the protocol enum.
pub fn usb_speed_to_proto(speed: Option<nusb::Speed>) -> UsbSpeed {
    match speed {
        Some(nusb::Speed::Low) => UsbSpeed::Low,
        Some(nusb::Speed::Full) => UsbSpeed::Full,
        Some(nusb::Speed::High) => UsbSpeed::High,
        Some(nusb::Speed::Super) => UsbSpeed::Super,
        Some(nusb::Speed::SuperPlus) => UsbSpeed::SuperPlus,
        _ => UsbSpeed::Unspecified,
    }
}

fn wrap(message: Message) -> ControlMessage {
    ControlMessage {
        message: Some(message),
    }
}

/// Our Hello. `session_id` only has to differ between sessions so stale traffic can be told
/// apart in logs; it is not a secret, so a clock-derived value is enough.
fn host_hello(link_speed: UsbSpeed) -> ControlMessage {
    let session_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();

    wrap(Message::Hello(Hello {
        protocol_version: Some(ProtocolVersion {
            major: PROTOCOL_VERSION_MAJOR,
            minor: PROTOCOL_VERSION_MINOR,
        }),
        role: Role::Host as i32,
        device_id: "rakulens-host".to_string(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        supported_features: Vec::new(),
        max_control_message_size: MAX_CONTROL_MESSAGE_SIZE,
        max_media_fragment_size: DEFAULT_MAX_PAYLOAD as u32,
        session_id,
        usb_link_speed: link_speed as i32,
    }))
}

/// Runs a session to completion over any reader/sink pair.
///
/// Returns why the session ended; the caller turns that into `SessionEvent::Closed`.
pub async fn run_session<R, W>(
    db_key: DbKey,
    mut reader: R,
    mut writer: W,
    link_speed: UsbSpeed,
    config: SessionConfig,
    channels: SessionChannels,
) -> SessionError
where
    R: AsyncRead + Unpin + Send,
    W: MessageSink,
{
    let SessionChannels {
        events,
        frames,
        mut commands,
    } = channels;
    let mut session = HostSession::new(db_key, config, events, frames);

    let reason = match drive(&mut session, &mut reader, &mut writer, &mut commands, link_speed).await
    {
        // `drive` only returns through errors; Ok is unreachable by construction.
        Ok(never) => match never {},
        Err(reason) => reason,
    };
    // Anyone still waiting on a negotiation learns the session is gone (dropping the reply
    // sender does that).
    session.negotiation = Negotiation::Idle;
    reason
}

/// Uninhabited type: `drive` loops until something fails.
enum Never {}

/// The I/O loop: reads, timers and commands in; protocol messages out.
async fn drive<R, W>(
    session: &mut HostSession,
    reader: &mut R,
    writer: &mut W,
    commands: &mut mpsc::Receiver<SessionCommand>,
    link_speed: UsbSpeed,
) -> SessionResult<Never>
where
    R: AsyncRead + Unpin + Send,
    W: MessageSink,
{
    let mut decoder = EnvelopeDecoder::default();
    let mut chunk = vec![0u8; READ_CHUNK_SIZE];
    let mut out = BytesMut::new();
    let mut ticker = tokio::time::interval(session.config.ping_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let config = session.config;
    send(writer, &mut out, vec![host_hello(link_speed)], config.hello_timeout).await?;
    debug!("[{}] Hello sent, waiting for the phone's Hello.", session.db_key);

    loop {
        let outgoing = tokio::select! {
            // NOTE: Reading is cancel safe: nusb/tokio readers don't lose data when this
            // branch loses the race against the other branches.
            read = reader.read(&mut chunk) => {
                let n = read.map_err(AoaError::BulkReadFailed)?;
                if n == 0 {
                    return Err(SessionError::EndOfStream);
                }
                decoder.push(&chunk[..n]);

                let mut outgoing = Vec::new();
                while let Some(envelope) = decoder.next_envelope()? {
                    match envelope.channel {
                        Channel::Control => {
                            let message = decode_control(&envelope.payload)?;
                            outgoing.extend(session.on_control(message).await?);
                        }
                        Channel::Media => outgoing.extend(session.on_media(envelope.payload)?),
                        // Reserved channels are skipped by design (forward compatibility).
                        Channel::Reserved(id) => {
                            debug!("[{}] Skipping envelope on reserved channel 0x{id:02X}.", session.db_key)
                        }
                    }
                }
                outgoing
            }

            Some(command) = commands.recv() => session.on_command(command).await,

            _ = ticker.tick() => session.on_tick()?,
        };

        send(writer, &mut out, outgoing, config.write_timeout).await?;
        if session.shutting_down {
            return Err(SessionError::Shutdown);
        }
    }
}

// TODO: [refactor] Move writing into its own task fed by a queue, so a stalled write can't
// block reading at all (today the write timeout bounds the stall instead).

/// Frames and sends `messages` as one write, failing if it doesn't complete in `timeout`.
async fn send<W: MessageSink>(
    writer: &mut W,
    out: &mut BytesMut,
    messages: Vec<ControlMessage>,
    timeout: Duration,
) -> SessionResult<()> {
    if messages.is_empty() {
        return Ok(());
    }
    for message in &messages {
        encode_control(message, out)?;
    }
    // NOTE: nusb's async writes have no timeout of their own; without this a phone that
    // stops reading freezes the session silently.
    tokio::time::timeout(timeout, writer.send(&out.split()))
        .await
        .map_err(|_| SessionError::WriteTimeout(timeout))??;
    Ok(())
}

/// Where a negotiation stands.
enum Negotiation {
    Idle,
    /// ProbeRequest sent, waiting for ProbeResponse.
    Probing {
        reply: NegotiationReply,
        deadline: Instant,
    },
    /// CommitRequest sent, waiting for CommitAck.
    Committing {
        reply: NegotiationReply,
        deadline: Instant,
    },
    Streaming(FormatProposal),
}

/// Protocol state of one session. Every handler returns the messages to send, so the
/// logic stays independent of the transport.
struct HostSession {
    db_key: DbKey,
    config: SessionConfig,
    events: mpsc::Sender<SessionEvent>,
    frames: Option<mpsc::Sender<AccessUnit>>,
    established: bool,
    hello_deadline: Instant,
    last_pong: Instant,
    ping_nonce: u64,
    negotiation: Negotiation,
    assembler: FrameAssembler,
    /// Set by `SessionCommand::Shutdown`: end once the pending messages are sent.
    shutting_down: bool,
}

impl HostSession {
    fn new(
        db_key: DbKey,
        config: SessionConfig,
        events: mpsc::Sender<SessionEvent>,
        frames: Option<mpsc::Sender<AccessUnit>>,
    ) -> Self {
        Self {
            db_key,
            config,
            events,
            frames,
            established: false,
            hello_deadline: Instant::now() + config.hello_timeout,
            last_pong: Instant::now(),
            ping_nonce: 0,
            negotiation: Negotiation::Idle,
            assembler: FrameAssembler::default(),
            shutting_down: false,
        }
    }

    async fn emit(&self, event: SessionEvent) {
        let _ = self.events.send(event).await;
    }

    /// Timers: Hello timeout before the session is up, ping and negotiation timeouts after.
    fn on_tick(&mut self) -> SessionResult<Vec<ControlMessage>> {
        if !self.established {
            if Instant::now() >= self.hello_deadline {
                return Err(SessionError::HelloTimeout(self.config.hello_timeout));
            }
            return Ok(Vec::new());
        }

        if self.last_pong.elapsed() > self.config.ping_timeout {
            return Err(SessionError::PingTimeout(self.config.ping_timeout));
        }

        let expired = match &self.negotiation {
            Negotiation::Probing { deadline, .. } | Negotiation::Committing { deadline, .. } => {
                Instant::now() >= *deadline
            }
            _ => false,
        };
        if expired {
            warn!("[{}] Phone didn't answer the negotiation in time.", self.db_key);
            self.fail_negotiation(NegotiationError::Timeout(self.config.negotiation_timeout));
        }

        self.ping_nonce = self.ping_nonce.wrapping_add(1);
        Ok(vec![wrap(Message::Ping(Ping {
            nonce: self.ping_nonce,
        }))])
    }

    /// Requests from the manager.
    async fn on_command(&mut self, command: SessionCommand) -> Vec<ControlMessage> {
        match command {
            SessionCommand::ProbeAndCommit { proposal, reply } => {
                if !self.established {
                    let _ = reply.send(Err(NegotiationError::NotEstablished));
                    return Vec::new();
                }
                if matches!(
                    self.negotiation,
                    Negotiation::Probing { .. } | Negotiation::Committing { .. }
                ) {
                    let _ = reply.send(Err(NegotiationError::Busy));
                    return Vec::new();
                }
                // Renegotiating while streaming is allowed: the phone answers with a
                // DISCONTINUITY on the new stream.
                info!("[{}] Probing {}.", self.db_key, describe_format(&proposal));
                self.negotiation = Negotiation::Probing {
                    reply,
                    deadline: Instant::now() + self.config.negotiation_timeout,
                };
                vec![wrap(Message::ProbeRequest(ProbeRequest {
                    proposal: Some(proposal),
                }))]
            }
            SessionCommand::Shutdown => {
                debug!("[{}] Closing the session.", self.db_key);
                self.shutting_down = true;
                // Same as StopStream when streaming; nothing to send otherwise.
                Box::pin(self.on_command(SessionCommand::StopStream)).await
            }
            SessionCommand::StopStream => {
                let Negotiation::Streaming(format) = &self.negotiation else {
                    return Vec::new();
                };
                info!("[{}] Stopping stream {}.", self.db_key, describe_format(format));
                self.negotiation = Negotiation::Idle;
                self.emit(SessionEvent::StreamStopped {
                    db_key: self.db_key,
                })
                .await;
                vec![wrap(Message::StreamStop(StreamStop {}))]
            }
        }
    }

    /// One control message from the phone.
    async fn on_control(&mut self, message: ControlMessage) -> SessionResult<Vec<ControlMessage>> {
        let db_key = self.db_key;
        let Some(message) = message.message else {
            // Empty oneof: a message type newer than us. Ignored by design.
            debug!("[{db_key}] Ignoring control message of unknown type.");
            return Ok(Vec::new());
        };

        match message {
            Message::Hello(peer) => {
                let peer_major = peer.protocol_version.map(|v| v.major).unwrap_or_default();
                if peer_major != PROTOCOL_VERSION_MAJOR {
                    return Err(SessionError::VersionMismatch {
                        peer_major,
                        host_major: PROTOCOL_VERSION_MAJOR,
                    });
                }
                info!(
                    "[{db_key}] Session established with '{}' (app {}).",
                    peer.device_id, peer.app_version
                );
                self.established = true;
                self.last_pong = Instant::now();
                self.emit(SessionEvent::Established { db_key, peer }).await;
            }
            Message::CameraList(cameras) => {
                info!("[{db_key}] Phone reports {} camera(s).", cameras.cameras.len());
                self.emit(SessionEvent::Cameras { db_key, cameras }).await;
            }
            Message::CapabilityList(capabilities) => {
                info!(
                    "[{db_key}] Phone reports {} capability entr(y/ies).",
                    capabilities.entries.len()
                );
                self.emit(SessionEvent::Capabilities {
                    db_key,
                    capabilities,
                })
                .await;
            }
            Message::Pong(pong) => {
                // Trace, not debug: one per second drowns everything else (and the CLI prompt).
                trace!("[{db_key}] Pong {}.", pong.nonce);
                self.last_pong = Instant::now();
            }
            Message::Ping(ping) => {
                return Ok(vec![wrap(Message::Pong(Pong { nonce: ping.nonce }))]);
            }
            Message::ProbeResponse(response) => return Ok(self.on_probe_response(response)),
            Message::CommitAck(ack) => {
                return Ok(self.on_commit_ack(ack.committed, ack.rotation_degrees).await);
            }
            Message::Error(error) => return self.on_error(error),
            other => warn!("[{db_key}] Unexpected control message from phone: {other:?}"),
        }
        Ok(Vec::new())
    }

    fn on_probe_response(
        &mut self,
        response: crate::wire::control::ProbeResponse,
    ) -> Vec<ControlMessage> {
        let Negotiation::Probing { .. } = self.negotiation else {
            warn!("[{}] ProbeResponse without a pending probe; ignored.", self.db_key);
            return Vec::new();
        };
        let Some(achievable) = response.achievable else {
            self.fail_negotiation(NegotiationError::NoAchievableFormat);
            return Vec::new();
        };
        if !response.accepted {
            // Counter-offer: v1 policy is to take it as-is rather than haggle.
            info!(
                "[{}] Phone counter-offers {}; committing that.",
                self.db_key,
                describe_format(&achievable)
            );
        }

        let Negotiation::Probing { reply, .. } =
            std::mem::replace(&mut self.negotiation, Negotiation::Idle)
        else {
            unreachable!("checked above");
        };
        self.negotiation = Negotiation::Committing {
            reply,
            deadline: Instant::now() + self.config.negotiation_timeout,
        };
        vec![wrap(Message::CommitRequest(CommitRequest {
            proposal: Some(achievable),
        }))]
    }

    async fn on_commit_ack(
        &mut self,
        committed: Option<FormatProposal>,
        rotation_degrees: u32,
    ) -> Vec<ControlMessage> {
        let Negotiation::Committing { .. } = self.negotiation else {
            warn!("[{}] CommitAck without a pending commit; ignored.", self.db_key);
            return Vec::new();
        };
        let Some(committed) = committed else {
            self.fail_negotiation(NegotiationError::NoAchievableFormat);
            return Vec::new();
        };

        let Negotiation::Committing { reply, .. } =
            std::mem::replace(&mut self.negotiation, Negotiation::Streaming(committed.clone()))
        else {
            unreachable!("checked above");
        };
        info!("[{}] Committed {}; starting stream.", self.db_key, describe_format(&committed));

        // New stream: start reassembly fresh (waiting for its first keyframe) instead of
        // treating the switch as damage.
        self.assembler = FrameAssembler::default();
        let _ = reply.send(Ok(committed.clone()));
        // Older phones send 0 (no rotation), which is what they always meant.
        let rotation = Rotation::from_degrees(rotation_degrees).unwrap_or_else(|| {
            warn!("[{}] Phone suggested an odd rotation ({rotation_degrees}°); ignoring it.", self.db_key);
            Rotation::None
        });
        self.emit(SessionEvent::StreamStarted {
            db_key: self.db_key,
            format: committed,
            rotation,
        })
        .await;
        vec![wrap(Message::StreamStart(StreamStart {}))]
    }

    /// An ErrorMessage from the phone fails a pending negotiation (session survives);
    /// outside a negotiation it ends the session.
    fn on_error(&mut self, error: ErrorMessage) -> SessionResult<Vec<ControlMessage>> {
        if matches!(
            self.negotiation,
            Negotiation::Probing { .. } | Negotiation::Committing { .. }
        ) {
            warn!(
                "[{}] Phone rejected the negotiation ({}): {}",
                self.db_key, error.code, error.detail
            );
            self.fail_negotiation(NegotiationError::Rejected {
                code: error.code,
                detail: error.detail,
            });
            return Ok(Vec::new());
        }
        Err(SessionError::PeerError {
            code: error.code,
            detail: error.detail,
        })
    }

    fn fail_negotiation(&mut self, error: NegotiationError) {
        match std::mem::replace(&mut self.negotiation, Negotiation::Idle) {
            Negotiation::Probing { reply, .. } | Negotiation::Committing { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            other => self.negotiation = other,
        }
    }

    /// One media envelope: reassemble, deliver, maybe ask for a keyframe.
    fn on_media(&mut self, mut payload: Bytes) -> SessionResult<Vec<ControlMessage>> {
        let header = MediaHeader::parse(&mut payload)?;
        if let Some(frame) = self.assembler.push(header, payload) {
            self.deliver_frame(frame);
        }
        if self.assembler.take_keyframe_request() {
            debug!(
                "[{}] Stream damaged or consumer behind, requesting a keyframe.",
                self.db_key
            );
            return Ok(vec![wrap(Message::RequestKeyframe(RequestKeyframe {}))]);
        }
        Ok(Vec::new())
    }

    /// Hands a frame to the consumer without ever waiting for it.
    ///
    /// \[**NOTE**\]: Waiting here would stall USB reads (and pings) behind a slow decoder, and
    /// latency would pile up. Dropping is the better failure for a live camera; the assembler
    /// is told so it resyncs on the next keyframe.
    fn deliver_frame(&mut self, frame: AccessUnit) {
        let Some(frames) = &self.frames else {
            return;
        };
        match frames.try_send(frame) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                debug!("[{}] Frame consumer is behind, dropping a frame.", self.db_key);
                self.assembler.require_keyframe();
            }
            // Consumer gone (e.g. pipeline torn down); frames are simply discarded.
            Err(TrySendError::Closed(_)) => {}
        }
    }
}

/// Short human readable form of a proposal for logs, e.g. "H264 1280x720@30 (camera 0)".
pub fn describe_format(proposal: &FormatProposal) -> String {
    let format = proposal.format().as_str_name().trim_start_matches("MEDIA_FORMAT_");
    let (width, height) = proposal
        .resolution
        .map(|r| (r.width, r.height))
        .unwrap_or_default();
    let camera = if proposal.camera_id.is_empty() {
        "default camera".to_string()
    } else {
        format!("camera {}", proposal.camera_id)
    };
    format!(
        "{format} {width}x{height}@{} ({camera})",
        proposal.frame_rate_fps
    )
}
