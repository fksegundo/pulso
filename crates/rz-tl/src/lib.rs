//! Codec Type Language (TL) do Telegram, orientado pelo schema oficial.
//!
//! O crate é sans-io: só transforma valores em bytes e bytes em valores. O
//! schema embutido (`schema/api.tl` e `schema/mtproto.tl`) é interpretado em
//! tempo de execução, o que evita gerar milhares de tipos e mantém o código
//! pequeno sem abrir mão de serialização fiel de flags, condicionais e
//! vetores.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod decoder;
mod encoder;
mod error;
mod schema;
mod value;

pub mod api;
pub mod mtproto;

pub use decoder::{decode_object, decode_object_prefix, decode_value, Decoder};
pub use encoder::{encode_object, encode_value, Encoder};
pub use error::{Result, TlError};
pub use schema::{ConstructorDef, Param, Schema, TypeExpr};
pub use value::{Object, Value};

/// Layer do schema embutido (alinhado com `schema/api.tl`).
pub const API_LAYER: i32 = 239;

/// Construtor TL de `vector`.
pub const VECTOR_ID: u32 = 0x1cb5_c415;
/// Construtor TL de `gzip_packed`.
pub const GZIP_PACKED_ID: u32 = 0x3072_cfa1;
/// Construtor TL de `boolTrue`.
pub const BOOL_TRUE_ID: u32 = 0x9972_75b5;
/// Construtor TL de `boolFalse`.
pub const BOOL_FALSE_ID: u32 = 0xbc79_9737;
/// Construtor TL de `true` (tipo singleton, sem payload além do construtor).
pub const TRUE_ID: u32 = 0x3fed_d339;

/// Referência estática em cache para o schema combinado de `MTProto` + API Telegram.
#[must_use]
pub fn schema_ref() -> &'static Schema {
    static SCHEMA: std::sync::OnceLock<Schema> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(|| {
        Schema::parse_combined(
            include_str!("../schema/mtproto.tl"),
            include_str!("../schema/api.tl"),
        )
        .unwrap_or_else(|e| panic!("schema TL embutido inválido: {e}"))
    })
}

/// Schema combinado de `MTProto` + API Telegram.
#[must_use]
pub fn schema() -> Schema {
    schema_ref().clone()
}

/// Empacota bytes em `gzip_packed` respeitando um teto de compressão.
pub fn gzip_pack(packed_data: &[u8]) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    // Falha de escrita em Vec não ocorre na prática; se ocorrer, devolve os
    // bytes sem compressão para não inventar um erro em uma API infalível.
    if enc.write_all(packed_data).is_err() {
        return packed_data.to_vec();
    }
    enc.finish().unwrap_or_else(|_| packed_data.to_vec())
}
