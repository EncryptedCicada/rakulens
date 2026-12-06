//! Rakulens wire protocol, shared by the Linux host and the Android app.
//!
//! * `control`: protobuf messages generated from `proto/v1/control.proto`.
//! * `framing`: how messages and video fragments are laid out on the AOA bulk pipe.
//! * `reassembly`: media fragments back into whole frames, with loss recovery.
//! * `error`: framing/codec errors.

pub mod control {
    include!(concat!(env!("OUT_DIR"), "/proto.v1.rs"));
}
pub mod error;
pub mod framing;
pub mod reassembly;
