//! Host session vs. the real Android-side transport, connected by a Unix socket pair
//! instead of USB. Exercises framing, Hello, capability reporting and Ping/Pong end to end.

use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use rakulens::database::DbKey;
use rakulens::error::{AoaError, AoaResult, SessionError};
use rakulens::session::{MessageSink, SessionConfig, SessionEvent, run_session};
use rakulens::wire::control::UsbSpeed;
use rakulens_android::session::AccessorySession;
use tokio::io::AsyncWriteExt;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc;

/// Socket write half standing in for `AoaWriter`.
struct SocketSink(OwnedWriteHalf);

impl MessageSink for SocketSink {
    async fn send(&mut self, bytes: &[u8]) -> AoaResult<()> {
        self.0.write_all(bytes).await.map_err(AoaError::BulkWriteFailed)?;
        self.0.flush().await.map_err(AoaError::BulkWriteFailed)
    }
}

fn fast_config() -> SessionConfig {
    SessionConfig {
        hello_timeout: Duration::from_millis(500),
        ping_interval: Duration::from_millis(20),
        ping_timeout: Duration::from_millis(200),
    }
}

/// Starts the phone side on a blocking thread and returns the host's socket end.
fn spawn_fake_phone() -> tokio::net::UnixStream {
    let (host_end, phone_end) = StdUnixStream::pair().unwrap();
    std::thread::spawn(move || {
        let writer = phone_end.try_clone().unwrap();
        let stop = AtomicBool::new(false);
        let session = AccessorySession::new("Loopback Phone", "test");
        // Ends when the host side drops its socket.
        let _ = rakulens_android::transport::serve(phone_end, writer, session, &stop);
    });
    host_end.set_nonblocking(true).unwrap();
    tokio::net::UnixStream::from_std(host_end).unwrap()
}

/// Next session event, failing the test if none arrives within 2 s.
async fn next(rx: &mut mpsc::Receiver<SessionEvent>) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("no session event within 2 s")
        .expect("session event channel closed")
}

#[tokio::test]
async fn session_establishes_and_keeps_pinging() {
    let (reader, writer) = spawn_fake_phone().into_split();
    let (events_tx, mut events_rx) = mpsc::channel(16);
    let key: DbKey = "7".parse().unwrap();

    let session = tokio::spawn(run_session(
        key,
        reader,
        SocketSink(writer),
        UsbSpeed::High,
        fast_config(),
        events_tx,
    ));

    match next(&mut events_rx).await {
        SessionEvent::Established { peer, .. } => assert_eq!(peer.device_id, "Loopback Phone"),
        other => panic!("expected Established, got {other:?}"),
    }
    assert!(matches!(next(&mut events_rx).await, SessionEvent::Cameras { .. }));
    assert!(matches!(next(&mut events_rx).await, SessionEvent::Capabilities { .. }));

    // Many ping intervals and well past the ping timeout: the phone keeps answering, so
    // the session must still be alive.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!session.is_finished(), "session ended although the phone answers pings");
    session.abort();
}

#[tokio::test]
async fn silent_phone_times_out_waiting_for_hello() {
    // A peer that never answers: like a phone without the Rakulens app opened.
    let (host_end, _phone_end) = StdUnixStream::pair().unwrap();
    host_end.set_nonblocking(true).unwrap();
    let (reader, writer) = tokio::net::UnixStream::from_std(host_end).unwrap().into_split();
    let (events_tx, _events_rx) = mpsc::channel(16);

    let reason = run_session(
        "1".parse().unwrap(),
        reader,
        SocketSink(writer),
        UsbSpeed::High,
        fast_config(),
        events_tx,
    )
    .await;

    assert!(matches!(reason, SessionError::HelloTimeout(_)), "got {reason:?}");
}
