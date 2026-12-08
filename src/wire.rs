//! Wire protocol (v1): generated control messages, framing and frame reassembly.
//!
//! The schema and the byte format live in the `rakulens-proto` submodule (shared with the
//! Android app); `framing` is tested against its golden vectors.

pub mod control {
    include!(concat!(env!("OUT_DIR"), "/proto.v1.rs"));
}
pub mod framing;
pub mod reassembly;
