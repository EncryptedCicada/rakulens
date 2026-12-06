//! Wire protocol, re-exported from the shared `rakulens-proto` crate so host code keeps
//! using `crate::wire::control` / `crate::wire::framing` / `crate::wire::reassembly`.

pub use rakulens_proto::{control, framing, reassembly};
