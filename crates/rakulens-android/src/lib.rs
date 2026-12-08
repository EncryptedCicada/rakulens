//! Rust core of the Rakulens Android app.
//!
//! The Kotlin shell (`android/`) handles what only Java APIs can: the accessory intent, the
//! foreground service, and `UsbManager.openAccessory()`. It then hands the accessory's file
//! descriptor to this library (`jni_entry`), which runs everything else:
//!
//! * `transport`: blocking read/write loop on the accessory file descriptor.
//! * `session`: the accessory side of the Wire Protocol v1 conversation (sans-IO).
//! * `capabilities`: what the phone can stream and how host proposals are judged.
//! * `media`: the shared write path, frame fragmentation and the `MediaBackend` trait.
//! * `stream` (Android only): the camera -> H.264 encoder backend.
//! * `camera` (Android only): camera enumeration via the Camera2 NDK; `metadata` holds its
//!   platform-independent parsing.
//!
//! Status: milestone A3 (camera capture -> H.264 -> media fragments). See the vault note
//! `Planning/Android App Plan`.

pub mod capabilities;
pub mod media;
pub mod metadata;
pub mod session;
pub mod transport;

#[cfg(target_os = "android")]
pub mod camera;
#[cfg(target_os = "android")]
mod jni_entry;
#[cfg(target_os = "android")]
pub mod stream;
