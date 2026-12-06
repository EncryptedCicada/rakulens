//! Accessory (phone) side of a protocol session. Pure logic: control messages in, replies
//! out. No I/O, so it is unit tested on the desktop and reused by host tests as a fake phone.

use log::{info, warn};
use rakulens_proto::control::{
    CameraList, CapabilityList, ControlMessage, ErrorCode, ErrorMessage, Hello, Pong,
    ProtocolVersion, Role, control_message::Message,
};
use rakulens_proto::framing::{DEFAULT_MAX_PAYLOAD, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR};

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
}

impl AccessorySession {
    pub fn new(device_name: impl Into<String>, app_version: impl Into<String>) -> Self {
        Self {
            state: State::AwaitingHello,
            device_name: device_name.into(),
            app_version: app_version.into(),
        }
    }

    /// Whether the host's Hello was accepted.
    pub fn is_established(&self) -> bool {
        self.state == State::Established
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
                self.on_host_hello(host)
            }
            // TODO: [feature] Probe/Commit, StreamStart/Stop, ControlSet and RequestKeyframe
            // arrive with milestones A3/A4.
            (State::Established, other) => {
                warn!("Not implemented yet: {other:?}");
                vec![error(
                    ErrorCode::NegotiationFailed,
                    "not implemented by this app version",
                )]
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
            // TODO: [feature] Real cameras and capabilities from Camera2 (milestone A2).
            // Empty lists for now so the host-side flow is exercised end to end.
            wrap(Message::CameraList(CameraList::default())),
            wrap(Message::CapabilityList(CapabilityList::default())),
        ]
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
    use rakulens_proto::control::Ping;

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

    #[test]
    fn hello_is_answered_with_hello_cameras_and_capabilities() {
        let mut session = AccessorySession::new("Test Phone", "0.1.0");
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
        assert!(matches!(replies[1].message, Some(Message::CameraList(_))));
        assert!(matches!(replies[2].message, Some(Message::CapabilityList(_))));
    }

    #[test]
    fn ping_before_hello_is_a_protocol_violation() {
        let mut session = AccessorySession::new("Test Phone", "0.1.0");
        let replies = session.handle(ping(1));
        assert!(!session.is_established());
        assert!(matches!(
            &replies[0].message,
            Some(Message::Error(e)) if e.code == ErrorCode::ProtocolViolation as i32
        ));
    }

    #[test]
    fn ping_after_hello_gets_matching_pong() {
        let mut session = AccessorySession::new("Test Phone", "0.1.0");
        session.handle(host_hello(1));
        let replies = session.handle(ping(7));
        assert!(matches!(&replies[..], [ControlMessage { message: Some(Message::Pong(Pong { nonce: 7 })) }]));
    }

    #[test]
    fn new_hello_restarts_an_established_session() {
        let mut session = AccessorySession::new("Test Phone", "0.1.0");
        session.handle(host_hello(1));
        let replies = session.handle(host_hello(1));
        assert!(session.is_established());
        assert!(matches!(replies[0].message, Some(Message::Hello(_))));
    }

    #[test]
    fn major_version_mismatch_is_rejected() {
        let mut session = AccessorySession::new("Test Phone", "0.1.0");
        let replies = session.handle(host_hello(2));
        assert!(!session.is_established());
        assert!(matches!(
            &replies[0].message,
            Some(Message::Error(e)) if e.code == ErrorCode::VersionMismatch as i32
        ));
    }
}
