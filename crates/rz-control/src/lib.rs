//! Protocolo de controle do Pulso: NDJSON sobre Unix socket.
//!
//! Ver `PROTOCOL.md` para a especificação.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
pub mod client;
pub mod events;
pub mod paths;
pub mod protocol;
pub mod server;

pub use client::{ControlClient, ControlError};
pub use paths::{default_db_path, default_socket_path};
pub use protocol::{Command, MediaKind, Request, Response};
pub use server::ControlServer;
