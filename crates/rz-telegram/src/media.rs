//! Upload e download de mídia.
//!
//! Upload: fatias de 512 KiB em `upload.saveFilePart` (ou `saveBigFilePart`
//! acima de 10 MiB), depois `messages.sendMedia` com os atributos do tipo.
//!
//! Download: a localização do arquivo (`inputDocumentFileLocation`/
//! `inputPhotoFileLocation`) exige o `file_reference` fresco carregado na
//! mensagem — capturamos os metadados no ingest e guardamos em kv, porque
//! `file_reference` expira e precisa ser buscado de novo se velho demais.

use rz_tl::{api, Object, Value};

use crate::error::{Result, TgError};
use crate::TgClient;

/// Fatia de upload recomendada: múltiplo de 1024, até 512 KiB.
const PART_SIZE: usize = 512 * 1024;
/// Acima de 10 MiB o upload usa inputFileBig.
const BIG_FILE_THRESHOLD: usize = 10 * 1024 * 1024;
/// Fatia de download — 1 MiB é o máximo por getFile.
const DOWNLOAD_PART: i32 = 1024 * 1024;

/// Metadados de mídia persistidos em kv para download posterior.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MediaMeta {
    /// `document` ou `photo`.
    pub kind: String,
    pub id: i64,
    pub access_hash: i64,
    /// `file_reference` em base64 — expira; recapturar se o download falhar.
    #[serde(rename = "ref")]
    pub file_reference: String,
    pub dc_id: i32,
    pub size: i64,
    pub mime: String,
    pub filename: String,
}

fn base64_encode(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(A[(n >> 18) as usize & 0x3f] as char);
        out.push(A[(n >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            A[(n >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            A[n as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some(u32::from(c - b'A')),
            b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = text.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// Extrai metadados de download de um objeto messageMedia e grava em kv.
/// Chamado no ingest de mensagens com mídia.
pub(crate) fn capture_media_meta(client: &TgClient, chat: &str, msg_id: i32, media: &Object) {
    let meta = match media.name.as_str() {
        "messageMediaDocument" => media.get_object("document").and_then(|d| {
            if d.name != "document" {
                return None;
            }
            Some(MediaMeta {
                kind: "document".into(),
                id: d.get_i64("id")?,
                access_hash: d.get_i64("access_hash")?,
                file_reference: base64_encode(d.get_bytes("file_reference")?),
                dc_id: d.get_i32("dc_id")?,
                size: d.get_i64("size")?,
                mime: d.get_str("mime_type").unwrap_or("").into(),
                filename: extract_filename(d),
            })
        }),
        "messageMediaPhoto" => media.get_object("photo").and_then(|p| {
            if p.name != "photo" {
                return None;
            }
            Some(MediaMeta {
                kind: "photo".into(),
                id: p.get_i64("id")?,
                access_hash: p.get_i64("access_hash")?,
                file_reference: base64_encode(p.get_bytes("file_reference")?),
                dc_id: p.get_i32("dc_id")?,
                // tamanho real vem do maior size da lista — resolvido no download
                size: 0,
                mime: "image/jpeg".into(),
                filename: String::new(),
            })
        }),
        _ => None,
    };
    if let Some(meta) = meta {
        if let Ok(json) = serde_json::to_string(&meta) {
            let key = format!("tg:media:{}:{chat}:{msg_id}", client.account_tag());
            let _ = client.store().kv_set(&key, json.as_bytes());
        }
    }
}

fn extract_filename(document: &Object) -> String {
    document
        .get_vector("attributes")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_object)
        .find(|a| a.name == "documentAttributeFilename")
        .and_then(|a| a.get_str("file_name"))
        .unwrap_or("")
        .to_string()
}

impl TgClient {
    /// Tag da conta nas chaves kv — isola metadados por usuário dentro do
    /// mesmo banco (a conta Telegram é única por store, mas a disciplina
    /// evita confusão com chaves de outras plataformas).
    pub(crate) fn account_tag(&self) -> String {
        self.store()
            .tg_session()
            .ok()
            .flatten()
            .and_then(|s| s.user_id)
            .map_or_else(|| "anon".into(), |id| id.to_string())
    }

    // ------------------------------------------------------------------
    // Upload
    // ------------------------------------------------------------------

    /// Faz upload completo e devolve o objeto inputFile/inputFileBig.
    async fn upload_file(&self, data: &[u8], name: &str) -> Result<Object> {
        if data.is_empty() {
            return Err(TgError::Internal("arquivo vazio para upload".into()));
        }
        let parts_usize = data.len().div_ceil(PART_SIZE);
        if parts_usize > 4000 {
            return Err(TgError::Internal(
                "arquivo excede o limite de 4000 partes do Telegram".into(),
            ));
        }
        let file_id = {
            let mut b = [0u8; 8];
            getrandom::fill(&mut b).map_err(|_| TgError::Internal("rng".into()))?;
            i64::from_le_bytes(b)
        };
        let parts = parts_usize as i32;
        let big = data.len() > BIG_FILE_THRESHOLD;
        for (index, chunk) in data.chunks(PART_SIZE).enumerate() {
            let part = index as i32;
            let query = if big {
                Object::new("upload.saveBigFilePart")
                    .field("file_id", file_id)
                    .field("file_part", part)
                    .field("file_total_parts", parts)
                    .field("bytes", chunk.to_vec())
            } else {
                Object::new("upload.saveFilePart")
                    .field("file_id", file_id)
                    .field("file_part", part)
                    .field("bytes", chunk.to_vec())
            };
            let result = self.invoke(&query).await?;
            if result.name != "boolTrue" && result.get_i32("") != Some(1) {
                // boolTrue chega como objeto simples; qualquer outra coisa é erro
                if result.name == "boolFalse" {
                    return Err(TgError::Internal(format!(
                        "saveFilePart rejeitado na parte {part}"
                    )));
                }
            }
        }
        Ok(if big {
            Object::new("inputFileBig")
                .field("id", file_id)
                .field("parts", parts)
                .field("name", name)
        } else {
            Object::new("inputFile")
                .field("id", file_id)
                .field("parts", parts)
                .field("name", name)
                .field("md5_checksum", "")
        })
    }

    /// Envia foto JPEG/PNG com legenda opcional.
    pub async fn send_photo(&self, chat: &str, data: &[u8], caption: &str) -> Result<i32> {
        let file = self.upload_file(data, "photo.jpg").await?;
        let media = Object::new("inputMediaUploadedPhoto").field("file", file);
        self.send_media(chat, "image", media, caption).await
    }

    /// Envia documento/arquivo genérico com nome e mime.
    pub async fn send_document(
        &self,
        chat: &str,
        data: &[u8],
        filename: &str,
        mime: &str,
        caption: &str,
    ) -> Result<i32> {
        let file = self.upload_file(data, filename).await?;
        let attrs = vec![Value::Object(
            Object::new("documentAttributeFilename").field("file_name", filename),
        )];
        let media = Object::new("inputMediaUploadedDocument")
            .field("file", file)
            .field("mime_type", mime)
            .field("attributes", attrs);
        self.send_media(chat, "document", media, caption).await
    }

    /// Envia vídeo MP4 com metadados — sem eles o cliente do destinatário
    /// não renderiza inline (mesma lição do `WhatsApp`).
    pub async fn send_video(
        &self,
        chat: &str,
        data: &[u8],
        width: i32,
        height: i32,
        duration: f64,
        caption: &str,
    ) -> Result<i32> {
        let file = self.upload_file(data, "video.mp4").await?;
        let attrs = vec![
            Value::Object(Object::new("documentAttributeFilename").field("file_name", "video.mp4")),
            Value::Object(
                Object::new("documentAttributeVideo")
                    .field("duration", duration)
                    .field("w", width)
                    .field("h", height)
                    .flag("supports_streaming", true),
            ),
        ];
        let media = Object::new("inputMediaUploadedDocument")
            .field("file", file)
            .field("mime_type", "video/mp4")
            .field("attributes", attrs);
        self.send_media(chat, "video", media, caption).await
    }

    /// Envia áudio/voz. `voice` usa o flag do atributo para nota de voz.
    pub async fn send_audio(
        &self,
        chat: &str,
        data: &[u8],
        duration: i32,
        voice: bool,
        caption: &str,
    ) -> Result<i32> {
        let file = self
            .upload_file(data, if voice { "voice.ogg" } else { "audio.mp3" })
            .await?;
        let attrs = vec![Value::Object({
            let attr = Object::new("documentAttributeAudio").field("duration", duration);
            if voice {
                attr.flag("voice", true)
            } else {
                attr
            }
        })];
        let media = Object::new("inputMediaUploadedDocument")
            .field("file", file)
            .field("mime_type", if voice { "audio/ogg" } else { "audio/mpeg" })
            .field("attributes", attrs);
        let kind = if voice { "voice" } else { "audio" };
        self.send_media(chat, kind, media, caption).await
    }

    /// Envia sticker webp.
    pub async fn send_sticker(&self, chat: &str, webp: &[u8], emoji: &str) -> Result<i32> {
        let file = self.upload_file(webp, "sticker.webp").await?;
        let attrs = vec![
            Value::Object(
                Object::new("documentAttributeFilename").field("file_name", "sticker.webp"),
            ),
            Value::Object(
                Object::new("documentAttributeSticker")
                    .field("alt", emoji)
                    .field("stickerset", Object::new("inputStickerSetEmpty")),
            ),
        ];
        let media = Object::new("inputMediaUploadedDocument")
            .field("file", file)
            .field("mime_type", "image/webp")
            .field("attributes", attrs);
        self.send_media(chat, "sticker", media, "").await
    }

    /// Envia GIF: MP4 com atributo animated, espelhando o truque do `WhatsApp`.
    pub async fn send_gif(&self, chat: &str, mp4: &[u8], caption: &str) -> Result<i32> {
        let file = self.upload_file(mp4, "animation.mp4").await?;
        let attrs = vec![
            Value::Object(
                Object::new("documentAttributeFilename").field("file_name", "animation.mp4"),
            ),
            Value::Object(Object::new("documentAttributeAnimated")),
        ];
        let media = Object::new("inputMediaUploadedDocument")
            .field("file", file)
            .field("mime_type", "video/mp4")
            .field("attributes", attrs);
        self.send_media(chat, "gif", media, caption).await
    }

    async fn send_media(
        &self,
        chat: &str,
        kind: &str,
        media: Object,
        caption: &str,
    ) -> Result<i32> {
        let peer = self.input_peer(chat)?;
        let random = {
            let mut b = [0u8; 8];
            getrandom::fill(&mut b).map_err(|_| TgError::Internal("rng".into()))?;
            i64::from_le_bytes(b)
        };
        let query = api::messages_send_media(peer, media, caption, random);
        let result = self.invoke(&query).await?;
        let msg_id = crate::messages::extract_sent_id_pub(&result).unwrap_or(0);
        let mut ingested = false;
        if let Some(updates) = result.get_vector("updates") {
            for u in updates {
                if let Value::Object(obj) = u {
                    if obj.name == "updateNewMessage" || obj.name == "updateNewChannelMessage" {
                        if let Some(Value::Object(msg)) = obj.get("message") {
                            crate::updates::ingest_message_pub(self, msg, chat);
                            ingested = true;
                        }
                    }
                }
            }
        }
        if !ingested && msg_id > 0 {
            let me = self
                .store()
                .tg_session()
                .ok()
                .flatten()
                .and_then(|s| s.user_id)
                .map(|id| rz_store::tg_peer_key("user", id))
                .unwrap_or_default();
            let stored = rz_store::StoredMessage {
                chat_jid: chat.to_string(),
                msg_id: msg_id.to_string(),
                sender: me,
                ts: now_unix(),
                from_me: true,
                kind: kind.to_string(),
                body: (!caption.is_empty()).then(|| caption.to_string()),
                raw: None,
                media_path: None,
                status: "sent".into(),
                quoted_id: None,
                quoted_body: None,
                reactions: None,
            };
            let _ = self.store().insert_message(&stored);
        }
        let _ = self.store().upsert_chat(chat, None, now_unix());
        Ok(msg_id)
    }

    // ------------------------------------------------------------------
    // Download
    // ------------------------------------------------------------------

    /// Baixa a mídia de uma mensagem para o `media_dir` da conta via streaming.
    /// Devolve o caminho do arquivo gravado.
    pub async fn download_media(&self, chat: &str, msg_id: i32) -> Result<String> {
        use tokio::io::AsyncWriteExt;

        let scoped_key = format!("tg:media:{}:{chat}:{msg_id}", self.account_tag());
        let legacy_key = format!("tg:media:{}:{msg_id}", self.account_tag());
        let meta_bytes = self
            .store()
            .kv_get(&scoped_key)?
            .or(self.store().kv_get(&legacy_key)?)
            .ok_or_else(|| TgError::Internal("mensagem sem mídia registrada".into()))?;
        let meta: MediaMeta = serde_json::from_slice(&meta_bytes)
            .map_err(|e| TgError::Internal(format!("media meta corrompida: {e}")))?;
        let file_reference = base64_decode(&meta.file_reference)
            .ok_or_else(|| TgError::Internal("file_reference inválido".into()))?;
        let location = if meta.kind == "document" {
            Object::new("inputDocumentFileLocation")
                .field("id", meta.id)
                .field("access_hash", meta.access_hash)
                .field("file_reference", file_reference)
                .field("thumb_size", "")
        } else {
            Object::new("inputPhotoFileLocation")
                .field("id", meta.id)
                .field("access_hash", meta.access_hash)
                .field("file_reference", file_reference)
                .field("thumb_size", "y")
        };

        let ext = extension_for(&meta);
        let dir = self.shared().media_dir.clone();
        tokio::fs::create_dir_all(&dir).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).await;
        }
        let safe_chat: String = chat
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .take(40)
            .collect();
        let path = dir.join(format!("tg_{safe_chat}_{msg_id}.{ext}"));
        let tmp_path = dir.join(format!("tg_{safe_chat}_{msg_id}.{ext}.part"));
        let mut file = tokio::fs::File::create(&tmp_path).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                tokio::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600)).await;
        }

        let mut target_dc = if meta.dc_id > 0 {
            meta.dc_id
        } else {
            self.connection().await.map_or(2, |c| c.dc)
        };
        let mut total_written: u64 = 0;
        let mut offset: i64 = 0;
        let download_res: Result<()> = async {
            loop {
                let query = Object::new("upload.getFile")
                    .field("location", location.clone())
                    .field("offset", offset)
                    .field("limit", DOWNLOAD_PART)
                    .flag("precise", true)
                    .flag("cdn_supported", false);
                let result = match self.invoke_on_dc(target_dc, &query).await {
                    Ok(r) => r,
                    Err(TgError::Rpc {
                        migrate_dc: Some(new_dc),
                        ..
                    }) if new_dc != target_dc => {
                        target_dc = new_dc;
                        self.invoke_on_dc(target_dc, &query).await?
                    }
                    Err(e) => return Err(e),
                };
                if result.name != "upload.file" {
                    if result.name == "upload.fileCdnRedirect" {
                        return Err(TgError::Internal(
                            "arquivo em CDN — redirect ainda não suportado".into(),
                        ));
                    }
                    return Err(TgError::Internal(format!(
                        "getFile inesperado: {}",
                        result.name
                    )));
                }
                let bytes = result.get_bytes("bytes").unwrap_or(&[]);
                let got = bytes.len();
                file.write_all(bytes).await?;
                total_written += got as u64;
                if got < DOWNLOAD_PART as usize {
                    break;
                }
                offset += got as i64;
                // teto de segurança: 2 GiB
                if total_written > 2 * 1024 * 1024 * 1024 {
                    return Err(TgError::Internal("arquivo grande demais".into()));
                }
            }
            file.flush().await?;
            Ok(())
        }
        .await;

        drop(file);
        if let Err(e) = download_res {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(e);
        }
        tokio::fs::rename(&tmp_path, &path).await?;
        let path_str = path.to_string_lossy().into_owned();
        let _ = self
            .store()
            .message_set_media_path_in_chat(chat, &msg_id.to_string(), &path_str);
        Ok(path_str)
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn extension_for(meta: &MediaMeta) -> String {
    if let Some((_, ext)) = meta.filename.rsplit_once('.') {
        if !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return ext.to_lowercase();
        }
    }
    let raw: String = match meta.mime.split('/').nth(1).unwrap_or("bin") {
        "jpeg" => "jpg".into(),
        "mp4" => "mp4".into(),
        "ogg" => "ogg".into(),
        "webm" => "webm".into(),
        other => other
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(8)
            .collect(),
    };
    if raw.is_empty() {
        "bin".into()
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        let data = b"file reference bytes \x00\xff\x10";
        let enc = base64_encode(data);
        assert_eq!(base64_decode(&enc).as_deref(), Some(&data[..]));
        assert_eq!(
            base64_decode("aGVsbG8").as_deref(),
            Some(b"hello".as_slice())
        );
    }

    #[test]
    fn extensao_por_mime() {
        let meta = MediaMeta {
            kind: "document".into(),
            id: 0,
            access_hash: 0,
            file_reference: String::new(),
            dc_id: 0,
            size: 0,
            mime: "video/mp4".into(),
            filename: String::new(),
        };
        assert_eq!(extension_for(&meta), "mp4");
        let named = MediaMeta {
            filename: "foto.JPG".into(),
            ..meta
        };
        assert_eq!(extension_for(&named), "jpg");
    }
}
