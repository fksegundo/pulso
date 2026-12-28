//! Tipos do protocolo de controle: uma linha JSON por mensagem (NDJSON).

use serde::{Deserialize, Serialize};

/// Tipo de mídia aceito por `send_media`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    Ptt,
    Document,
    Sticker,
}

/// Comando enviado pelo cliente.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Status,
    SendText {
        to: String,
        text: String,
        #[serde(default)]
        reply_to: Option<String>,
    },
    SendMedia {
        to: String,
        path: String,
        #[serde(default)]
        kind: Option<MediaKind>,
        #[serde(default)]
        caption: Option<String>,
    },
    React {
        to: String,
        msg_id: String,
        emoji: String,
    },
    Edit {
        to: String,
        msg_id: String,
        text: String,
    },
    Revoke {
        to: String,
        msg_id: String,
    },
    ListChats {
        #[serde(default)]
        limit: Option<u32>,
        #[serde(default)]
        unread: bool,
        #[serde(default)]
        filter: Option<String>,
    },
    ListMessages {
        chat: String,
        #[serde(default)]
        limit: Option<u32>,
    },
    Search {
        query: String,
        #[serde(default)]
        limit: Option<u32>,
    },
    CreateGroup {
        subject: String,
        members: Vec<String>,
    },
    GroupMembers {
        group: String,
    },
    Backfill {
        chat: String,
    },
    /// Transforma a conexão num fluxo de eventos (NDJSON), opcionalmente
    /// filtrado por chat e/ou por tipos de evento.
    Subscribe {
        #[serde(default)]
        chat: Option<String>,
        #[serde(default)]
        events: Vec<String>,
    },
    /// Encerra o processo servidor (só honrado pelo daemon do CLI).
    Shutdown,
    /// Diagnóstico: baixa a mídia de uma mensagem pelo pipeline real.
    DebugDownload {
        msg_id: String,
    },
    /// Diagnóstico: busca prekeys e devolve a identidade (hex) de cada device.
    DebugProbe {
        jids: Vec<String>,
    },
    /// Diagnóstico: força emissão de privacy token (tctoken) para um contato.
    DebugTctoken {
        jid: String,
    },
}

/// Requisição: `id` opcional é devolvido na resposta.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Request {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(flatten)]
    pub command: Command,
}

/// Resposta a uma requisição.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Response {
    #[serde(default)]
    pub id: Option<u64>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn success(id: Option<u64>, data: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn failure(id: Option<u64>, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            data: None,
            error: Some(error.into()),
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip() {
        let line = r#"{"id":7,"cmd":"send_text","to":"5511999999999","text":"oi"}"#;
        let req: Request = serde_json::from_str(line).expect("parse");
        assert_eq!(req.id, Some(7));
        assert_eq!(
            req.command,
            Command::SendText {
                to: "5511999999999".into(),
                text: "oi".into(),
                reply_to: None
            }
        );
        let back = serde_json::to_string(&req).expect("ser");
        let again: Request = serde_json::from_str(&back).expect("parse2");
        assert_eq!(again, req);
    }

    #[test]
    fn response_omits_empty_fields() {
        let s = serde_json::to_string(&Response::failure(Some(1), "x")).expect("ser");
        assert_eq!(s, r#"{"id":1,"ok":false,"error":"x"}"#);
    }
}
