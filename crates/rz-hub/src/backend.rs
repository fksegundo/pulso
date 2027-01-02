//! `AccountBackend`: interface única sobre `rz_client::Client` (`WhatsApp`)
//! e `rz_telegram::TgClient` (Telegram).
//!
//! Dispatch por enum em vez de trait objects: são exatamente duas
//! plataformas e o compilador força cobertura exaustiva de cada operação.
//! Identidades são strings opacas — JID no `WhatsApp`, `peer_key` no Telegram
//! — e ids de mensagem serializam como texto em ambas.

use rz_client::{Client as WaClient, Jid};
use rz_telegram::TgClient;

use crate::error::{HubError, Result};
use crate::Platform;

/// Tipo de mídia para envio unificado.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    /// Nota de voz (PTT no `WhatsApp`, voice no Telegram).
    Voice,
    Document,
    Sticker,
    Gif,
}

/// Backend de uma plataforma específica — nunca exposto diretamente aos
/// consumidores, sempre através do `AccountHub`.
#[derive(Clone)]
pub enum AccountBackend {
    WhatsApp(WaClient),
    Telegram(TgClient),
}

/// Marcador simples do tipo de backend, para logs e métricas.
#[derive(Clone, Copy, Debug)]
pub enum BackendKind {
    WhatsApp,
    Telegram,
}

fn opt_caption(caption: &str) -> Option<&str> {
    if caption.is_empty() {
        None
    } else {
        Some(caption)
    }
}

fn parse_jid(chat: &str) -> Result<Jid> {
    chat.parse()
        .map_err(|_| HubError::InvalidInput(format!("jid inválido: {chat}")))
}

impl AccountBackend {
    #[must_use]
    pub fn platform(&self) -> Platform {
        match self {
            Self::WhatsApp(_) => Platform::WhatsApp,
            Self::Telegram(_) => Platform::Telegram,
        }
    }

    #[must_use]
    pub fn kind(&self) -> BackendKind {
        match self {
            Self::WhatsApp(_) => BackendKind::WhatsApp,
            Self::Telegram(_) => BackendKind::Telegram,
        }
    }

    /// Store da conta — compartilhado pelas duas plataformas.
    #[must_use]
    pub fn store(&self) -> &std::sync::Arc<rz_store::Store> {
        match self {
            Self::WhatsApp(c) => c.store(),
            Self::Telegram(c) => c.store(),
        }
    }

    pub async fn connect(&self) -> Result<()> {
        match self {
            Self::WhatsApp(c) => c.connect().await?,
            Self::Telegram(c) => c.connect().await?,
        }
        Ok(())
    }

    pub async fn disconnect(&self) {
        match self {
            Self::WhatsApp(c) => c.disconnect(),
            Self::Telegram(c) => c.disconnect().await,
        }
    }

    /// Logout: Telegram revoga a sessão no servidor (`auth.logOut`).
    /// `WhatsApp` ainda não implementa o IQ de unpair no rz-client — aqui o
    /// logout local desconecta e limpa as credenciais, o que força novo
    /// pareamento na próxima conexão.
    pub async fn logout(&self) -> Result<()> {
        match self {
            Self::WhatsApp(c) => {
                c.disconnect();
                c.store().wipe_account()?;
            }
            Self::Telegram(c) => c.logout().await?,
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Mensagens
    // ------------------------------------------------------------------

    /// Envia texto; devolve o id da mensagem como string.
    pub async fn send_text(&self, chat: &str, text: &str) -> Result<String> {
        match self {
            Self::WhatsApp(c) => {
                let id = rz_client::send_text(c, &parse_jid(chat)?, text).await?;
                Ok(id)
            }
            Self::Telegram(c) => Ok(c.send_text(chat, text).await?.to_string()),
        }
    }

    /// Texto como resposta a outra mensagem.
    pub async fn send_reply(&self, chat: &str, text: &str, reply_to: &str) -> Result<String> {
        match self {
            Self::WhatsApp(c) => {
                let sender = c
                    .store()
                    .message_by_id(reply_to)
                    .ok()
                    .flatten()
                    .map(|m| m.sender)
                    .unwrap_or_default();
                let id = rz_client::send_text_reply(c, &parse_jid(chat)?, text, reply_to, &sender)
                    .await?;
                Ok(id)
            }
            Self::Telegram(c) => {
                let msg_id: i32 = reply_to
                    .parse()
                    .map_err(|_| HubError::InvalidInput(format!("msg_id inválido: {reply_to}")))?;
                Ok(c.send_text_reply(chat, text, Some(msg_id))
                    .await?
                    .to_string())
            }
        }
    }

    pub async fn edit_message(&self, chat: &str, msg_id: &str, text: &str) -> Result<()> {
        match self {
            Self::WhatsApp(c) => {
                rz_client::send_edit(c, &parse_jid(chat)?, msg_id, text).await?;
            }
            Self::Telegram(c) => {
                let id: i32 = msg_id
                    .parse()
                    .map_err(|_| HubError::InvalidInput(format!("msg_id inválido: {msg_id}")))?;
                c.edit_message(chat, id, text).await?;
            }
        }
        Ok(())
    }

    /// Apaga para todos (`revoke`) quando a plataforma suporta.
    pub async fn delete_messages(&self, chat: &str, ids: &[String], revoke: bool) -> Result<()> {
        match self {
            Self::WhatsApp(c) => {
                for id in ids {
                    if revoke {
                        rz_client::send_revoke(c, &parse_jid(chat)?, id, true).await?;
                    }
                    let _ = c.store().message_delete_local(id);
                }
            }
            Self::Telegram(c) => {
                let parsed: std::result::Result<Vec<i32>, _> =
                    ids.iter().map(|i| i.parse()).collect();
                let parsed =
                    parsed.map_err(|_| HubError::InvalidInput("msg_id inválido".into()))?;
                c.delete_messages(chat, &parsed, revoke).await?;
            }
        }
        Ok(())
    }

    pub async fn send_reaction(&self, chat: &str, msg_id: &str, emoji: &str) -> Result<()> {
        match self {
            Self::WhatsApp(c) => {
                let jid = parse_jid(chat)?;
                // o remetente original da mensagem alvo — vem do store;
                // em DM o padrão razoável é o próprio chat
                let sender: Jid = c
                    .store()
                    .message_by_id(msg_id)
                    .ok()
                    .flatten()
                    .and_then(|m| m.sender.parse().ok())
                    .unwrap_or_else(|| jid.clone());
                let from_me = c
                    .store()
                    .message_by_id(msg_id)
                    .ok()
                    .flatten()
                    .is_some_and(|m| m.from_me);
                rz_client::send_reaction(c, &jid, msg_id, &sender, emoji, from_me).await?;
            }
            Self::Telegram(c) => {
                let id: i32 = msg_id
                    .parse()
                    .map_err(|_| HubError::InvalidInput(format!("msg_id inválido: {msg_id}")))?;
                c.send_reaction(chat, id, emoji).await?;
            }
        }
        Ok(())
    }

    /// Marca conversa como lida.
    pub async fn mark_read(&self, chat: &str, msg_ids: &[String]) -> Result<()> {
        match self {
            Self::WhatsApp(c) => {
                if !msg_ids.is_empty() {
                    rz_client::send_read_receipt(c, &parse_jid(chat)?, msg_ids, None).await?;
                }
                let _ = c.store().chat_set_unread(chat, 0);
            }
            Self::Telegram(c) => {
                let max_id = msg_ids
                    .iter()
                    .filter_map(|i| i.parse::<i32>().ok())
                    .max()
                    .unwrap_or(0);
                c.read_history(chat, max_id).await?;
            }
        }
        Ok(())
    }

    /// Digitando/gravando.
    pub async fn set_typing(&self, chat: &str, recording: bool) -> Result<()> {
        match self {
            Self::WhatsApp(c) => {
                let state = if recording { "audio" } else { "text" };
                rz_client::send_typing_state(c, &parse_jid(chat)?, state).await?;
            }
            Self::Telegram(c) => {
                c.set_typing(chat, recording).await?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Mídia
    // ------------------------------------------------------------------

    /// Envia mídia a partir de bytes. `mime` e `filename` orientam o tipo
    /// de documento; dimensões/duração são exigidas pelo Telegram para
    /// render inline de vídeo.
    pub async fn send_media(
        &self,
        chat: &str,
        kind: MediaKind,
        data: &[u8],
        caption: &str,
        mime: &str,
        filename: &str,
    ) -> Result<String> {
        match self {
            Self::WhatsApp(c) => {
                let jid = parse_jid(chat)?;
                let id = match kind {
                    MediaKind::Image => {
                        rz_client::send_image(c, &jid, data, mime, opt_caption(caption)).await?
                    }
                    MediaKind::Video => {
                        rz_client::send_video(c, &jid, data, mime, opt_caption(caption)).await?
                    }
                    MediaKind::Audio => rz_client::send_audio(c, &jid, data, mime, false).await?,
                    MediaKind::Voice => rz_client::send_audio(c, &jid, data, mime, true).await?,
                    MediaKind::Document => {
                        rz_client::send_document(
                            c,
                            &jid,
                            data,
                            mime,
                            filename,
                            opt_caption(caption),
                        )
                        .await?
                    }
                    MediaKind::Sticker => rz_client::send_sticker(c, &jid, data).await?,
                    MediaKind::Gif => {
                        rz_client::send_gif(c, &jid, data, opt_caption(caption)).await?
                    }
                };
                Ok(id)
            }
            Self::Telegram(c) => {
                let caption_opt = caption;
                let id = match kind {
                    MediaKind::Image => c.send_photo(chat, data, caption_opt).await?,
                    MediaKind::Video => {
                        // sem probe de dimensões aqui: 0x0/0s ainda envia,
                        // mas sem render inline — o chamador idealmente mede
                        c.send_video(chat, data, 0, 0, 0.0, caption_opt).await?
                    }
                    MediaKind::Audio => c.send_audio(chat, data, 0, false, caption_opt).await?,
                    MediaKind::Voice => c.send_audio(chat, data, 0, true, caption_opt).await?,
                    MediaKind::Document => {
                        c.send_document(chat, data, filename, mime, caption_opt)
                            .await?
                    }
                    MediaKind::Sticker => c.send_sticker(chat, data, "").await?,
                    MediaKind::Gif => c.send_gif(chat, data, caption_opt).await?,
                };
                Ok(id.to_string())
            }
        }
    }

    /// Fixa ou desafixa uma conversa (local + sync remoto quando suportado).
    pub async fn set_chat_pinned(&self, chat: &str, pinned: bool) -> Result<()> {
        self.store().chat_set_pinned(chat, pinned)?;
        if let Self::Telegram(tg) = self {
            let _ = tg.set_chat_pinned(chat, pinned).await;
        }
        Ok(())
    }

    /// Silencia ou reativa notificações de uma conversa (`mute_until` Unix ts;
    /// `0` reativa, `i64::MAX` silencia indefinidamente).
    pub async fn set_chat_mute(&self, chat: &str, mute_until: i64) -> Result<()> {
        self.store().chat_set_mute(chat, mute_until)?;
        if let Self::Telegram(tg) = self {
            let _ = tg.set_chat_mute(chat, mute_until).await;
        }
        Ok(())
    }

    /// Baixa a mídia de uma mensagem para o `media_dir` da conta e persiste o caminho.
    pub async fn download_media(&self, chat: &str, msg_id: &str) -> Result<String> {
        match self {
            Self::WhatsApp(c) => {
                let raw = if chat.is_empty() {
                    None
                } else {
                    c.store()
                        .message_by_chat_and_id(chat, msg_id)?
                        .and_then(|m| m.raw)
                }
                .or_else(|| c.store().message_raw(msg_id).ok().flatten())
                .ok_or_else(|| HubError::Internal("mensagem sem dados de mídia".into()))?;
                let path = rz_client::debug_download_media(c, &raw, msg_id)
                    .await
                    .map_err(HubError::WhatsApp)?;
                if chat.is_empty() {
                    let _ = c.store().message_set_media_path(msg_id, &path);
                } else {
                    let _ = c
                        .store()
                        .message_set_media_path_in_chat(chat, msg_id, &path);
                }
                Ok(path)
            }
            Self::Telegram(c) => {
                let id: i32 = msg_id
                    .parse()
                    .map_err(|_| HubError::InvalidInput(format!("msg_id inválido: {msg_id}")))?;
                c.download_media(chat, id).await.map_err(HubError::Telegram)
            }
        }
    }

    // ------------------------------------------------------------------
    // Busca/backfill e contatos
    // ------------------------------------------------------------------

    /// Backfill sob demanda da nuvem — `WhatsApp` busca canais `@newsletter`
    /// diretamente (DMs/grupos usam fluxo assíncrono com âncora); Telegram
    /// pagina `messages.getHistory` a partir da mensagem local mais antiga.
    pub async fn backfill(&self, chat: &str, count: u32) -> Result<u32> {
        match self {
            Self::WhatsApp(c) => {
                if chat.ends_with("@newsletter") {
                    let n = c.fetch_newsletter_messages(chat, count).await?;
                    return Ok(n as u32);
                }
                // o pedido de history sync é disparado pelo rz-client em
                // fluxo próprio (on-demand com âncora); respostas chegam
                // assíncronas — não há contagem síncrona confiável
                Err(HubError::Unsupported(
                    "backfill whatsapp é assíncrono por natureza",
                ))
            }
            Self::Telegram(c) => {
                let offset_id = c
                    .store()
                    .messages_for_chat(chat, 500, None)
                    .ok()
                    .and_then(|ms| {
                        ms.iter()
                            .filter_map(|m| m.msg_id.parse::<i32>().ok())
                            .filter(|&id| id > 0)
                            .min()
                    })
                    .unwrap_or(0);
                let n = c.backfill(chat, count as i32, offset_id).await?;
                Ok(n)
            }
        }
    }

    /// Resolve destinatário digitado para o identificador canônico de chat.
    /// Aceita número telefônico nas duas plataformas e @username no Telegram.
    pub async fn resolve_chat(&self, input: &str) -> Result<String> {
        match self {
            Self::WhatsApp(c) => {
                if input.contains('@') {
                    return Ok(input.to_string());
                }
                let digits: String = input.chars().filter(char::is_ascii_digit).collect();
                if digits.len() < 8 {
                    return Err(HubError::InvalidInput("número curto demais".into()));
                }
                let results = rz_client::check_numbers(c, std::slice::from_ref(&digits)).await?;
                let found = results
                    .first()
                    .and_then(|r| r.jid.clone())
                    .ok_or_else(|| HubError::InvalidInput("número sem WhatsApp".into()))?;
                Ok(found)
            }
            Self::Telegram(c) => Ok(c.resolve_peer(input).await?),
        }
    }

    /// Verifica se números de telefone têm conta na plataforma.
    pub async fn check_numbers(&self, phones: &[String]) -> Result<Vec<String>> {
        match self {
            Self::WhatsApp(c) => {
                let digits: Vec<String> = phones
                    .iter()
                    .map(|p| p.chars().filter(char::is_ascii_digit).collect())
                    .collect();
                let results = rz_client::check_numbers(c, &digits).await?;
                Ok(results.iter().filter_map(|r| r.jid.clone()).collect())
            }
            Self::Telegram(c) => Ok(c.check_numbers(phones).await?),
        }
    }

    /// Avatar do chat em disco, se disponível.
    pub async fn download_avatar(&self, chat: &str) -> Result<Option<String>> {
        match self {
            Self::WhatsApp(c) => {
                let jid = parse_jid(chat)?;
                rz_client::avatar::profile_picture(c, &jid)
                    .await
                    .map_err(HubError::WhatsApp)
            }
            Self::Telegram(c) => c.download_avatar(chat).await.map_err(HubError::Telegram),
        }
    }

    // ------------------------------------------------------------------
    // Grupos
    // ------------------------------------------------------------------

    pub async fn create_group(&self, title: &str, members: &[String]) -> Result<String> {
        match self {
            Self::WhatsApp(c) => {
                let jids: std::result::Result<Vec<Jid>, _> =
                    members.iter().map(|m| m.parse()).collect();
                let jids =
                    jids.map_err(|_| HubError::InvalidInput("jid de membro inválido".into()))?;
                let id = rz_client::create_group(c, title, &jids).await?;
                Ok(id)
            }
            Self::Telegram(c) => {
                // supergrupo: único tipo razoável em 2024+
                Ok(c.create_group(title, members, true).await?)
            }
        }
    }

    pub async fn group_set_title(&self, chat: &str, title: &str) -> Result<()> {
        match self {
            Self::WhatsApp(c) => {
                rz_client::set_group_subject(c, &parse_jid(chat)?, title).await?;
            }
            Self::Telegram(c) => c.group_set_title(chat, title).await?,
        }
        Ok(())
    }

    pub async fn group_leave(&self, chat: &str) -> Result<()> {
        match self {
            Self::WhatsApp(c) => rz_client::group_leave(c, &parse_jid(chat)?).await?,
            Self::Telegram(c) => c.group_leave(chat).await?,
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Autenticação Telegram (no-op/erro para WhatsApp)
    // ------------------------------------------------------------------

    /// Inicia login QR do Telegram — devolve a URL `tg://login?token=...`.
    pub async fn tg_auth_qr(&self) -> Result<String> {
        match self {
            Self::Telegram(c) => Ok(c.auth_start_qr().await?),
            Self::WhatsApp(_) => Err(HubError::Unsupported("qr telegram em conta whatsapp")),
        }
    }

    pub async fn tg_auth_phone(&self, phone: &str) -> Result<()> {
        match self {
            Self::Telegram(c) => c.auth_send_phone(phone).await?,
            Self::WhatsApp(_) => {
                return Err(HubError::Unsupported("auth telegram em conta whatsapp"))
            }
        }
        Ok(())
    }

    pub async fn tg_auth_code(&self, code: &str) -> Result<rz_telegram::AuthOutcome> {
        match self {
            Self::Telegram(c) => Ok(c.auth_submit_code(code).await?),
            Self::WhatsApp(_) => Err(HubError::Unsupported("auth telegram em conta whatsapp")),
        }
    }

    pub async fn tg_auth_password(&self, password: &str) -> Result<rz_telegram::AuthOutcome> {
        match self {
            Self::Telegram(c) => Ok(c.auth_submit_password(password).await?),
            Self::WhatsApp(_) => Err(HubError::Unsupported("auth telegram em conta whatsapp")),
        }
    }

    pub async fn tg_auth_bot(&self, token: &str) -> Result<rz_telegram::AuthOutcome> {
        match self {
            Self::Telegram(c) => Ok(c.auth_bot_token(token).await?),
            Self::WhatsApp(_) => Err(HubError::Unsupported("auth telegram em conta whatsapp")),
        }
    }

    // ------------------------------------------------------------------
    // Eventos brutos por plataforma — o hub traduz para AccountEvent
    // ------------------------------------------------------------------

    /// Receiver de eventos do `WhatsApp` (apenas plataforma whatsapp).
    #[must_use]
    pub fn wa_events(&self) -> Option<tokio::sync::broadcast::Receiver<rz_client::Event>> {
        match self {
            Self::WhatsApp(c) => Some(c.events()),
            Self::Telegram(_) => None,
        }
    }

    /// Receiver de eventos do Telegram.
    #[must_use]
    pub fn tg_events(&self) -> Option<tokio::sync::broadcast::Receiver<rz_telegram::TgEvent>> {
        match self {
            Self::Telegram(c) => Some(c.events()),
            Self::WhatsApp(_) => None,
        }
    }

    /// Cliente `WhatsApp` subjacente — uso restrito a código de migração.
    #[must_use]
    pub fn as_whatsapp(&self) -> Option<&WaClient> {
        match self {
            Self::WhatsApp(c) => Some(c),
            Self::Telegram(_) => None,
        }
    }

    /// Cliente Telegram subjacente.
    #[must_use]
    pub fn as_telegram(&self) -> Option<&TgClient> {
        match self {
            Self::Telegram(c) => Some(c),
            Self::WhatsApp(_) => None,
        }
    }
}
