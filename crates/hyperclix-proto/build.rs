fn main() {
    let protos = [
        "proto/lyra.proto",
        "proto/auth.proto",
        "proto/mirror.proto",
        "proto/features.proto",
    ];
    for proto in protos {
        println!("cargo:rerun-if-changed={proto}");
    }
    prost_build::Config::new()
        .compile_protos(&protos, &["proto"])
        .expect("compile frozen HyperClix protobuf schemas");
}
