fn main() {
    let mut config = prost_build::Config::new();
    config
        .type_attribute(".", "#[allow(clippy::all)]")
        .compile_protos(
            &["proto/whatsapp.proto", "proto/signal_records.proto"],
            &["proto/"],
        )
        .expect("compilação dos protos falhou");
}
