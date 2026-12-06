extern crate prost_build;

fn main() {
    prost_build::compile_protos(&["proto/v1/control.proto"], &["proto/"]).unwrap();
}
