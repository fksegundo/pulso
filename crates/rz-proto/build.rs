fn main() {
    let mut config = prost_build::Config::new();
    config
        .type_attribute(".", "#[allow(clippy::all)]")
        .compile_protos(
            &["proto/whatsapp.proto", "proto/signal_records.proto"],
            &["proto/"],
        )
        .unwrap_or_else(|e| panic!("compilação dos protos falhou: {e}"));
}
