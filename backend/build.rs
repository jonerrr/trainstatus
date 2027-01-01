fn main() {
    println!("cargo:rerun-if-changed=src/protos");
    prost_build::Config::new()
        .compile_protos(&["src/protos/gtfs-realtime.proto"], &["src/protos"])
        .unwrap();
}
