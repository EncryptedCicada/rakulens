//! Rust core of the Rakulens Android app.
//!
//! The Kotlin shell (`android/`) handles what only Java APIs can: the accessory intent, the
//! foreground service, and `UsbManager.openAccessory()`. It then hands the accessory's file
//! descriptor to this library (`jni_entry`), which runs everything else:
//!
//! * `transport`: blocking read/write loop on the accessory file descriptor.
//! * `session`: the accessory side of the Wire Protocol v1 conversation (sans-IO).
//!
//! Status: milestone A1 (Hello + Ping/Pong). Cameras, capabilities and streaming come in
//! A2/A3 (see the vault note `Planning/Android App Plan`).

pub mod session;
pub mod transport;

#[cfg(target_os = "android")]
mod jni_entry;
