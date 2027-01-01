//! Primitivas e sessão `MTProto` 2.0, sans-io.
//!
//! Nenhum socket, timer ou relógio de sistema é usado aqui: quem chama fornece
//! tempo e move os bytes. A aleatoriedade criptográfica vem do RNG do sistema
//! (como nos demais crates sans-io do workspace), com pontos injetáveis nos
//! testes determinísticos.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
pub mod dh;
mod error;
pub mod handshake;
pub mod ige;
pub mod rsa_keys;
pub mod session;
pub mod srp;
pub mod transport;

mod bigint;

pub use error::{MtError, Result};
