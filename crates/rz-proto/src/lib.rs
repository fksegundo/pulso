//! Tipos protobuf do protocolo WhatsApp, gerados com prost a partir de
//! `proto/whatsapp.proto` (schema derivado do formato de transmissão do
//! WhatsApp Web; adaptado do projeto whatsapp-rust, licença MIT) e de
//! `proto/signal_records.proto` (formato interno de persistência do Rustzap).

#![allow(clippy::all)]
#![allow(clippy::pedantic)]
#![allow(clippy::nursery)]
#![allow(clippy::unwrap_used)]
#![allow(clippy::expect_used)]
#![allow(missing_docs)]

pub mod whatsapp {
    include!(concat!(env!("OUT_DIR"), "/whatsapp.rs"));
}

pub mod signal_records {
    include!(concat!(env!("OUT_DIR"), "/signal_records.rs"));
}

pub use whatsapp::*;
