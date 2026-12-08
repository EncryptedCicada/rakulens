//! Accessory (phone) side of a protocol session. Pure logic: control messages in, replies
//! out. No I/O, so it is unit tested on the desktop and reused by host tests as a fake phone.

use log::{info, warn};
use rakulens_proto::control::{
    CommitAck, ControlMessage, ErrorCode, ErrorMessage, FormatProposal, Hello, Pong,
    ProbeResponse, ProtocolVersion, Role, control_message::Message,
};
use rakulens_proto::framing::{DEFAULT_MAX_PAYLOAD, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR};

use crate::capabilities::{Evaluation, PhoneCapabilities};

/// Largest control message we accept, advertised in our Hello.
const MAX_CONTROL_MESSAGE_SIZE: u32 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Waiting for the host's Hello. The host always speaks first.
    AwaitingHello,
    Established,
}

/// Accessory side session state machine.
pub struct AccessorySession {
    state: State,
    /// Human readable phone name sent in Hello, e.g. "OnePlus CPH2653".
    device_name: String,
    app_version: String,
    capabilities: PhoneCapabilities,
    /// Format locked by the last CommitRequest. Capture/encoding uses it (milestone A3).
    committed: Option<FormatProposal>,
    streaming: bool,
}

impl AccessorySession {
    pub fn new(
        device_name: impl Into<String>,
        app_version: impl Into<String>,
        capabilities: PhoneCapabilities,
    ) -> Self {
        Self {
            state: State::AwaitingHello,
            device_name: device_name.into(),
            app_version: app_version.into(),
            capabilities,
            committed: None,
            streaming: false,
        }
    }

    /// Whether the host's Hello was accepted.
    pub fn is_established(&self) -> bool {
        self.state == State::Established
    }

    /// Format committed by the host, if any.
    pub fn committed(&self) -> Option<&FormatProposal> {
        self.committed.as_ref()
    }

    /// Whether the host asked us to stream (StreamStart without a later StreamStop).
    pub fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Handles one control message from the host and returns the replies to send, in order.
    pub fn handle(&mut self, message: ControlMessage) -> Vec<ControlMessage> {
        let Some(message) = message.message else {
            // Empty oneof: a message type newer than us. Ignored by design.
            return Vec::new();
        };

        match (self.state, message) {
            (State::AwaitingHello, Message::Hello(host)) => self.on_host_hello(host),
            (State::AwaitingHello, other) => {
                warn!("Message before Hello: {other:?}");
                vec![error(ErrorCode::ProtocolViolation, "expected Hello first")]
            }
            (State::Established, Message::Ping(ping)) => vec![wrap(Message::Pong(Pong {
                nonce: ping.nonce,
            }))],
            (State::Established, Message::Pong(_)) => Vec::new(),
            // The host process restarted while the cable stayed plugged in (the phone stays
            // in accessory mode, so this app keeps running). Treat it as a new session.
            (State::Established, Message::Hello(host)) => {
                info!("Host sent a new Hello; restarting the session.");
                self.state = State::AwaitingHello;
                self.committed = None;
                self.streaming = false;
                self.on_host_hello(host)
            }
            (State::Established, Message::ProbeRequest(probe)) => {
                vec![self.on_probe(probe.proposal.unwrap_or_default())]
            }
            (State::Established, Message::CommitRequest(commit)) => {
                vec![self.on_commit(commit.proposal.unwrap_or_default())]
            }
            (State::Established, Message::StreamStart(_)) => {
                // TODO: [feature] Start capture -> encoder -> media fragments (milestone A3).
                warn!("StreamStart received; capture arrives with milestone A3.");
                self.streaming = true;
                Vec::new()
            }
            (State::Established, Message::StreamStop(_)) => {
                self.streaming = false;
                Vec::new()
            }
            // TODO: [feature] Encoder keyframe requests (A3) and camera controls (A4).
            // Ignored rather than answered with an error: outside a negotiation the host
            // treats an error as fatal for the session.
            (State::Established, Message::RequestKeyframe(_) | Message::ControlSet(_)) => {
                Vec::new()
            }
            (State::Established, other) => {
                warn!("Unexpected message from host: {other:?}");
                Vec::new()
            }
        }
    }

    fn on_host_hello(&mut self, host: Hello) -> Vec<ControlMessage> {
        let host_major = host.protocol_version.map(|v| v.major).unwrap_or_default();
        if host_major != PROTOCOL_VERSION_MAJOR {
            warn!("Host speaks protocol v{host_major}, we speak v{PROTOCOL_VERSION_MAJOR}.");
            return vec![error(
                ErrorCode::VersionMismatch,
                &format!("accessory speaks v{PROTOCOL_VERSION_MAJOR}.{PROTOCOL_VERSION_MINOR}"),
            )];
        }

        info!(
            "Host '{}' {} connected (link speed {}).",
            host.device_id, host.app_version, host.usb_link_speed
        );
        self.state = State::Established;

        vec![
            wrap(Message::Hello(Hello {
                protocol_version: Some(ProtocolVersion {
                    major: PROTOCOL_VERSION_MAJOR,
                    minor: PROTOCOL_VERSION_MINOR,
                }),
                role: Role::Accessory as i32,
                device_id: self.device_name.clone(),
                app_version: self.app_version.clone(),
                supported_features: Vec::new(),
                max_control_message_size: MAX_CONTROL_MESSAGE_SIZE,
                max_media_fragment_size: DEFAULT_MAX_PAYLOAD as u32,
                // Echo the host's id so both logs correlate on it.
                session_id: host.session_id,
                // Host-only field.
                usb_link_speed: 0,
            })),
            wrap(Message::CameraList(self.capabilities.camera_list())),
            wrap(Message::CapabilityList(self.capabilities.capability_list())),
        ]
    }

    fn on_probe(&self, proposal: FormatProposal) -> ControlMessage {
        let (achievable, accepted) = match self.capabilities.evaluate(&proposal) {
            Evaluation::Accept(p) => (Some(p), true),
            Evaluation::CounterOffer(p) => (Some(p), false),
            Evaluation::Impossible => (None, false),
        };
        info!("Probe {proposal:?} -> accepted: {accepted}, achievable: {achievable:?}");
        wrap(Message::ProbeResponse(ProbeResponse {
            achievable,
            accepted,
        }))
    }

    /// Commits only what would be accepted as-is (the host commits our counter-offer, so
    /// anything else means the host and phone disagree).
    fn on_commit(&mut self, proposal: FormatProposal) -> ControlMessage {
        match self.capabilities.evaluate(&proposal) {
            Evaluation::Accept(committed) => {
                info!("Committed {committed:?}");
                self.committed = Some(committed.clone());
                // TODO: [feature] Configure camera + encoder here so CommitAck means "ready"
                // (milestone A3).
                wrap(Message::CommitAck(CommitAck {
                    committed: Some(committed),
                }))
            }
            Evaluation::CounterOffer(_) | Evaluation::Impossible => {
                warn!("Refusing to commit unsupported format {proposal:?}");
                error(
                    ErrorCode::UnsupportedFormat,
                    "format not supported as-is; probe first",
                )
            }
        }
    }
}

fn wrap(message: Message) -> ControlMessage {
    ControlMessage {
        message: Some(message),
    }
}

fn error(code: ErrorCode, detail: &str) -> ControlMessage {
    wrap(Message::Error(ErrorMessage {
        code: code as i32,
        detail: detail.to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakulens_proto::control::{
        CameraFacing, CameraInfo, CapabilityEntry, CommitRequest, FrameRateRange, MediaFormat,
        Ping, ProbeRequest, Resolution, StreamStart,
    };

    /// One back camera "0" offering 1280x720 at 15-30 fps.
    pub(crate) fn test_capabilities() -> PhoneCapabilities {
        PhoneCapabilities {
            cameras: vec![CameraInfo {
                id: "0".into(),
                facing: CameraFacing::Back as i32,
                ..Default::default()
            }],
            entries: vec![CapabilityEntry {
                format: MediaFormat::H264 as i32,
                supported_resolutions: vec![Resolution {
                    width: 1280,
                    height: 720,
                }],
                frame_rate_range: Some(FrameRateRange {
                    min_fps: 15,
                    max_fps: 30,
                }),
                camera_id: "0".into(),
                ..Default::default()
            }],
        }
    }

    fn session() -> AccessorySession {
        AccessorySession::new("Test Phone", "0.1.0", test_capabilities())
    }

    fn host_hello(major: u32) -> ControlMessage {
        wrap(Message::Hello(Hello {
            protocol_version: Some(ProtocolVersion { major, minor: 0 }),
            role: Role::Host as i32,
            session_id: 42,
            ..Default::default()
        }))
    }

    fn ping(nonce: u64) -> ControlMessage {
        wrap(Message::Ping(Ping { nonce }))
    }

    fn h264(width: u32, height: u32, fps: u32) -> FormatProposal {
        FormatProposal {
            format: MediaFormat::H264 as i32,
            resolution: Some(Resolution { width, height }),
            frame_rate_fps: fps,
            ..Default::default()
        }
    }

    #[test]
    fn hello_is_answered_with_hello_cameras_and_capabilities() {
        let mut session = session();
        let replies = session.handle(host_hello(1));
        assert!(session.is_established());
        assert_eq!(replies.len(), 3);
        match &replies[0].message {
            Some(Message::Hello(hello)) => {
                assert_eq!(hello.role, Role::Accessory as i32);
                assert_eq!(hello.session_id, 42);
                assert_eq!(hello.device_id, "Test Phone");
            }
            other => panic!("expected Hello, got {other:?}"),
        }
        assert!(matches!(&replies[1].message, Some(Message::CameraList(c)) if c.cameras.len() == 1));
        assert!(matches!(&replies[2].message, Some(Message::CapabilityList(c)) if c.entries.len() == 1));
    }

    #[test]
    fn ping_before_hello_is_a_protocol_violation() {
        let mut session = session();
        let replies = session.handle(ping(1));
        assert!(!session.is_established());
        assert!(matches!(
            &replies[0].message,
            Some(Message::Error(e)) if e.code == ErrorCode::ProtocolViolation as i32
        ));
    }

    #[test]
    fn ping_after_hello_gets_matching_pong() {
        let mut session = session();
        session.handle(host_hello(1));
        let replies = session.handle(ping(7));
        assert!(matches!(&replies[..], [ControlMessage { message: Some(Message::Pong(Pong { nonce: 7 })) }]));
    }

    #[test]
    fn new_hello_restarts_an_established_session() {
        let mut session = session();
        session.handle(host_hello(1));
        let replies = session.handle(host_hello(1));
        assert!(session.is_established());
        assert!(matches!(replies[0].message, Some(Message::Hello(_))));
    }

    #[test]
    fn major_version_mismatch_is_rejected() {
        let mut session = session();
        let replies = session.handle(host_hello(2));
        assert!(!session.is_established());
        assert!(matches!(
            &replies[0].message,
            Some(Message::Error(e)) if e.code == ErrorCode::VersionMismatch as i32
        ));
    }

    #[test]
    fn probe_counter_offers_and_commit_of_counter_offer_is_acked() {
        let mut session = session();
        session.handle(host_hello(1));

        let replies = session.handle(wrap(Message::ProbeRequest(ProbeRequest {
            proposal: Some(h264(1920, 1080, 30)),
        })));
        let Some(Message::ProbeResponse(response)) = &replies[0].message else {
            panic!("expected ProbeResponse, got {replies:?}");
        };
        assert!(!response.accepted);
        let offer = response.achievable.clone().unwrap();
        assert_eq!(offer.resolution, Some(Resolution { width: 1280, height: 720 }));

        let replies = session.handle(wrap(Message::CommitRequest(CommitRequest {
            proposal: Some(offer.clone()),
        })));
        assert!(matches!(&replies[0].message, Some(Message::CommitAck(ack)) if ack.committed.as_ref() == Some(&offer)));
        assert_eq!(session.committed(), Some(&offer));

        assert!(session.handle(wrap(Message::StreamStart(StreamStart {}))).is_empty());
        assert!(session.is_streaming());
    }

    #[test]
    fn commit_of_unsupported_format_is_refused() {
        let mut session = session();
        session.handle(host_hello(1));
        let replies = session.handle(wrap(Message::CommitRequest(CommitRequest {
            proposal: Some(h264(3840, 2160, 60)),
        })));
        assert!(matches!(
            &replies[0].message,
            Some(Message::Error(e)) if e.code == ErrorCode::UnsupportedFormat as i32
        ));
        assert!(session.committed().is_none());
    }

    #[test]
    fn probe_on_phone_without_cameras_has_no_achievable_format() {
        let mut session = AccessorySession::new("Test Phone", "0.1.0", PhoneCapabilities::default());
        session.handle(host_hello(1));
        let replies = session.handle(wrap(Message::ProbeRequest(ProbeRequest {
            proposal: Some(h264(1280, 720, 30)),
        })));
        assert!(matches!(
            &replies[0].message,
            Some(Message::ProbeResponse(r)) if !r.accepted && r.achievable.is_none()
        ));
    }
}
