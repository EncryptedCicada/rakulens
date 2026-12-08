extern crate prost_build;

/// Schema from the `rakulens-proto` submodule (`git submodule update --init` if missing).
const PROTO: &str = "rakulens-proto/proto/v1/control.proto";

fn main() {
    println!("cargo:rerun-if-changed={PROTO}");
    prost_build::compile_protos(&[PROTO], &["rakulens-proto/proto/"]).unwrap();
}
