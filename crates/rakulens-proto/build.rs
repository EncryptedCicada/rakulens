extern crate prost_build;

fn main() {
    // `proto/` stays at the repository root as the single source of truth for the schema.
    println!("cargo:rerun-if-changed=../../proto/v1/control.proto");
    prost_build::compile_protos(&["../../proto/v1/control.proto"], &["../../proto/"]).unwrap();
}
