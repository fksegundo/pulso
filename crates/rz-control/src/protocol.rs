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
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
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
    /// Lista as contas registradas com plataforma e estado.
    ListAccounts,
    /// Registra nova conta. Telegram exige `tg_api_id`/`tg_api_hash`.
    AddAccount {
        platform: String,
        label: String,
        #[serde(default)]
        tg_api_id: Option<i32>,
        #[serde(default)]
        tg_api_hash: Option<String>,
    },
    RemoveAccount {
        target: String,
    },
    SetDefaultAccount {
        target: String,
    },
    RenameAccount {
        target: String,
        label: String,
    },
    ConnectAccount,
    DisconnectAccount,
    LogoutAccount,
    /// Login Telegram por QR — devolve a URL `tg://login?token=...`.
    TgAuthQr,
    /// Envia código de login para o telefone (Telegram).
    TgAuthPhone {
        phone: String,
    },
    /// Valida o código recebido (SMS/app).
    TgAuthCode {
        code: String,
    },
    /// Valida a senha 2FA (nuvem) via SRP.
    TgAuthPassword {
        password: String,
    },
    /// Autentica como bot do Telegram.
    TgAuthBot {
        bot_token: String,
    },
    /// Encaminha mensagens entre chats — inclusive cross-account e
    /// cross-plataforma (`WhatsApp` ↔ Telegram).
    Forward {
        msg_ids: Vec<String>,
        /// conta de origem das mensagens (padrão: a da requisição)
        #[serde(default)]
        from_account: Option<String>,
        to_chat: String,
        /// conta de destino (padrão: mesma da origem)
        #[serde(default)]
        to_account: Option<String>,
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

/// Requisição: `id` opcional é devolvido na resposta. `account` escolhe a
/// conta alvo por id ou apelido — `"all"` em listagens/busca/subscribe
/// agrega todas; `None` usa a conta padrão.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Request {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(flatten)]
    pub command: Command,
}

/// Resposta a uma requisição.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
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
        assert!(req.account.is_none());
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
