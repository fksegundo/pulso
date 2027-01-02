//! Encaminhamento cross-account / cross-plataforma.
//!
//! Não existe "forward nativo" entre plataformas: a mídia mora na nuvem da
//! conta de origem e precisa ser baixada e reenviada pela conta de destino.
//! Texto é trivial; mídia usa o `media_dir` da conta de origem como staging.

use crate::backend::MediaKind;
use crate::error::{HubError, Result};
use crate::hub::AccountHub;

/// Resultado por mensagem encaminhada.
#[derive(Debug)]
pub struct ForwardOutcome {
    pub source_msg_id: String,
    /// Id da mensagem criada no destino.
    pub dest_msg_id: Option<String>,
    pub error: Option<String>,
}

impl AccountHub {
    /// Encaminha mensagens de `(from_account, ids)` para `(to_account, to_chat)`.
    ///
    /// Funciona dentro da mesma conta, entre contas da mesma plataforma e
    /// entre `WhatsApp` ↔ Telegram. Falhas individuais não abortam o lote —
    /// cada mensagem reporta seu próprio resultado.
    pub async fn forward(
        &self,
        from_account: &str,
        msg_ids: &[String],
        to_account: &str,
        to_chat: &str,
    ) -> Result<Vec<ForwardOutcome>> {
        let source = self.live_or_err(from_account)?;
        let dest = self.live_or_err(to_account)?;
        let mut outcomes = Vec::with_capacity(msg_ids.len().min(64));
        for id in msg_ids {
            let result = self.forward_one(&source, &dest, id, to_chat).await;
            outcomes.push(match result {
                Ok(dest_id) => ForwardOutcome {
                    source_msg_id: id.clone(),
                    dest_msg_id: Some(dest_id),
                    error: None,
                },
                Err(e) => ForwardOutcome {
                    source_msg_id: id.clone(),
                    dest_msg_id: None,
                    error: Some(e.to_string()),
                },
            });
        }
        Ok(outcomes)
    }

    async fn forward_one(
        &self,
        source: &crate::backend::AccountBackend,
        dest: &crate::backend::AccountBackend,
        msg_id: &str,
        to_chat: &str,
    ) -> Result<String> {
        forward_between(source, dest, msg_id, to_chat).await
    }

    fn live_or_err(&self, id_or_label: &str) -> Result<crate::backend::AccountBackend> {
        self.backend(Some(id_or_label))
    }
}

/// Encaminha uma única mensagem entre dois backends quaisquer.
///
/// Extraída como função livre porque o `pulso-api` opera instâncias fora de
/// um `AccountHub` — a lógica só precisa dos dois backends e do store.
pub async fn forward_between(
    source: &crate::backend::AccountBackend,
    dest: &crate::backend::AccountBackend,
    msg_id: &str,
    to_chat: &str,
) -> Result<String> {
    forward_between_in_chat(source, dest, None, msg_id, to_chat).await
}

/// Variante de [`forward_between`] que restringe a busca da mensagem de origem
/// a `from_chat` — essencial no Telegram onde `msg_id` numérico se repete entre chats.
pub async fn forward_between_in_chat(
    source: &crate::backend::AccountBackend,
    dest: &crate::backend::AccountBackend,
    from_chat: Option<&str>,
    msg_id: &str,
    to_chat: &str,
) -> Result<String> {
    if dest.store().chat_is_read_only(to_chat) {
        return Err(HubError::InvalidInput(
            "canal de destino é somente leitura".into(),
        ));
    }
    let msg = match from_chat.filter(|c| !c.is_empty()) {
        Some(chat) => source.store().message_by_chat_and_id(chat, msg_id)?,
        None => source.store().message_by_id(msg_id)?,
    }
    .ok_or_else(|| HubError::InvalidInput(format!("mensagem não encontrada: {msg_id}")))?;
    let kind = msg.kind.as_str();
    if matches!(kind, "revoked" | "hidden") {
        return Err(HubError::InvalidInput(format!(
            "mensagem do tipo '{kind}' não pode ser encaminhada"
        )));
    }
    // texto puro reenvia como texto nas duas plataformas
    if kind == "text" {
        let body = msg
            .body
            .ok_or_else(|| HubError::InvalidInput("mensagem de texto sem corpo".into()))?;
        return dest.send_text(to_chat, &body).await;
    }
    // mídia: garantir arquivo local e reenviar
    let path = match msg.media_path.clone() {
        Some(p) if std::path::Path::new(&p).exists() => p,
        _ => {
            // baixa sob demanda na conta de origem
            source.download_media(&msg.chat_jid, msg_id).await?
        }
    };
    let data = tokio::fs::read(&path).await?;
    let caption = msg.body.clone().unwrap_or_default();
    let (kind, mime, filename) = media_descriptor(&msg, &path);
    dest.send_media(to_chat, kind, &data, &caption, mime, filename)
        .await
}

/// Deduz tipo de mídia, mime e nome de arquivo a partir do que o store
/// registrou — o destinatário precisa disso para renderizar inline.
fn media_descriptor<'a>(
    msg: &rz_store::StoredMessage,
    path: &'a str,
) -> (MediaKind, &'static str, &'a str) {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin")
        .to_ascii_lowercase();
    let filename = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("arquivo");
    match msg.kind.as_str() {
        "image" => (MediaKind::Image, mime_for(&ext, "image/jpeg"), filename),
        "video" => (MediaKind::Video, mime_for(&ext, "video/mp4"), filename),
        "audio" => (MediaKind::Audio, mime_for(&ext, "audio/ogg"), filename),
        "voice" | "ptt" => (MediaKind::Voice, mime_for(&ext, "audio/ogg"), filename),
        "sticker" => (MediaKind::Sticker, mime_for(&ext, "image/webp"), filename),
        "gif" => (MediaKind::Gif, "video/mp4", filename),
        "media" => match ext.as_str() {
            "jpg" | "jpeg" | "png" => (MediaKind::Image, mime_for(&ext, "image/jpeg"), filename),
            "mp4" | "mov" | "mkv" => (MediaKind::Video, mime_for(&ext, "video/mp4"), filename),
            "ogg" | "opus" => (MediaKind::Voice, "audio/ogg", filename),
            "mp3" | "m4a" | "wav" => (MediaKind::Audio, mime_for(&ext, "audio/mpeg"), filename),
            "webp" => (MediaKind::Sticker, "image/webp", filename),
            _ => (
                MediaKind::Document,
                mime_for(&ext, "application/octet-stream"),
                filename,
            ),
        },
        _ => (
            MediaKind::Document,
            mime_for(&ext, "application/octet-stream"),
            filename,
        ),
    }
}

fn mime_for<'a>(ext: &str, fallback: &'a str) -> &'a str {
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "ogg" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "pdf" => "application/pdf",
        _ => fallback,
    }
}
