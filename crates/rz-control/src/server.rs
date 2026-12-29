//! Servidor de controle: executa `Command`s contra um `Client` e transmite
//! eventos. Reutilizado pelo desktop e pelo daemon do `pulso-cli`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rz_client::{Client, Event, Jid};
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

use crate::events::{event_chat, event_name, event_to_json};
use crate::protocol::{Command, MediaKind, Request, Response};

/// Callback opcional para o host reagir (ex.: desktop recarrega a UI).
/// Recebe `"reload-chat"` / `"reload-chats"`.
pub type NoticeFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Configuração do servidor.
pub struct ControlServer {
    pub socket_path: PathBuf,
    /// disparado quando um cliente envia `shutdown` (se permitido)
    pub shutdown: Arc<Notify>,
    allow_shutdown: bool,
    notice: Option<NoticeFn>,
}

impl ControlServer {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            shutdown: Arc::new(Notify::new()),
            allow_shutdown: false,
            notice: None,
        }
    }

    #[must_use]
    pub fn allow_shutdown(mut self, allow: bool) -> Self {
        self.allow_shutdown = allow;
        self
    }

    #[must_use]
    pub fn on_notice(mut self, f: NoticeFn) -> Self {
        self.notice = Some(f);
        self
    }

    /// Faz o bind e inicia o loop de aceitação numa task tokio.
    /// O diretório pai fica em 0700, o socket em 0600 e cada cliente é validado
    /// por `SO_PEERCRED` (`peer_uid == getuid()`).
    #[allow(unsafe_code)]
    pub fn spawn(self, client: Client) -> std::io::Result<tokio::task::JoinHandle<()>> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let my_uid = unsafe { libc::getuid() };
        if let Some(parent) = self.socket_path.parent() {
            std::fs::create_dir_all(parent)?;
            let meta = std::fs::metadata(parent)?;
            if meta.uid() == my_uid {
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            } else if (meta.mode() & 0o1000) == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("diretório pai {parent:?} não pertence ao usuário atual"),
                ));
            }
        }
        if std::os::unix::net::UnixStream::connect(&self.socket_path).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!(
                    "já existe um servidor de controle ativo em {:?}",
                    self.socket_path
                ),
            ));
        }
        // socket órfão de execução anterior; a trava do banco já garante
        // que não há outro dono vivo da sessão
        let _ = std::fs::remove_file(&self.socket_path);
        let listener = UnixListener::bind(&self.socket_path)?;
        std::fs::set_permissions(&self.socket_path, std::fs::Permissions::from_mode(0o600))?;
        let ctx = Arc::new(Ctx {
            client,
            shutdown: self.shutdown,
            allow_shutdown: self.allow_shutdown,
            notice: self.notice,
        });
        let path = self.socket_path;
        Ok(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        match stream.peer_cred() {
                            Ok(cred) if cred.uid() == my_uid => {}
                            Ok(cred) => {
                                tracing::warn!(
                                    "controle: conexão rejeitada de uid={} (esperado {my_uid})",
                                    cred.uid()
                                );
                                continue;
                            }
                            Err(e) => {
                                tracing::warn!("controle: falha ao ler peer_cred: {e}");
                                continue;
                            }
                        }
                        let ctx = Arc::clone(&ctx);
                        tokio::spawn(async move {
                            if let Err(e) = handle_conn(stream, ctx).await {
                                tracing::debug!("controle: conexão encerrada: {e}");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!("controle: erro no accept em {path:?}: {e}");
                        break;
                    }
                }
            }
        }))
    }
}

struct Ctx {
    client: Client,
    shutdown: Arc<Notify>,
    allow_shutdown: bool,
    notice: Option<NoticeFn>,
}

impl Ctx {
    fn notify(&self, what: &str) {
        if let Some(f) = &self.notice {
            f(what);
        }
    }
}

async fn write_json(
    stream: &mut tokio::net::unix::OwnedWriteHalf,
    v: &impl serde::Serialize,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(v).map_err(std::io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await
}

const MAX_LINE_BYTES: usize = 1024 * 1024;

async fn handle_conn(stream: UnixStream, ctx: Arc<Ctx>) -> std::io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = tokio::io::AsyncBufReadExt::read_until(
            &mut tokio::io::AsyncReadExt::take(&mut reader, (MAX_LINE_BYTES as u64) + 1),
            b'\n',
            &mut buf,
        )
        .await?;
        if n == 0 {
            break;
        }
        if buf.len() > MAX_LINE_BYTES {
            write_json(
                &mut write,
                &Response::failure(None, "linha excede limite de 1 MiB"),
            )
            .await?;
            return Ok(());
        }
        let line = match std::str::from_utf8(&buf) {
            Ok(s) => s,
            Err(_) => {
                write_json(&mut write, &Response::failure(None, "UTF-8 inválido")).await?;
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                write_json(
                    &mut write,
                    &Response::failure(None, format!("requisição inválida: {e}")),
                )
                .await?;
                continue;
            }
        };
        if let Command::Subscribe { chat, events } = req.command {
            write_json(
                &mut write,
                &Response::success(req.id, json!({"subscribed": true})),
            )
            .await?;
            return stream_events(&mut write, &ctx.client, chat, events).await;
        }
        let resp = match execute(&ctx, req.command).await {
            Ok(data) => Response::success(req.id, data),
            Err(e) => Response::failure(req.id, e),
        };
        write_json(&mut write, &resp).await?;
    }
    Ok(())
}

async fn stream_events(
    write: &mut tokio::net::unix::OwnedWriteHalf,
    client: &Client,
    chat: Option<String>,
    names: Vec<String>,
) -> std::io::Result<()> {
    let mut rx = client.events();
    loop {
        match rx.recv().await {
            Ok(ev) => {
                if !names.is_empty() && !names.iter().any(|n| n == event_name(&ev)) {
                    continue;
                }
                if let Some(want) = &chat {
                    if event_chat(&ev).is_some_and(|c| c != want) {
                        continue;
                    }
                }
                write_json(write, &event_to_json(&ev)).await?;
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                write_json(write, &json!({"event": "lagged", "missed": n})).await?;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}

fn parse_jid(s: &str) -> Result<Jid, String> {
    s.trim().parse().map_err(|_| format!("jid inválido: {s}"))
}

fn guess_kind(mime: &str) -> MediaKind {
    if mime.starts_with("image/") {
        MediaKind::Image
    } else if mime.starts_with("video/") {
        MediaKind::Video
    } else if mime.starts_with("audio/") {
        MediaKind::Audio
    } else {
        MediaKind::Document
    }
}

async fn execute(ctx: &Ctx, cmd: Command) -> Result<Value, String> {
    let client = &ctx.client;
    let store = client.store();
    match cmd {
        Command::Status => {
            let dev = client.device();
            Ok(json!({
                "paired": client.is_paired(),
                "connected": client.is_logged_in(),
                "jid": dev.jid,
                "lid": dev.lid,
                "push_name": dev.push_name,
            }))
        }
        Command::SendText { to, text, reply_to } => {
            let jid = parse_jid(&to)?;
            let id = if let Some(quoted) = reply_to {
                let qsender = store
                    .message_by_id(&quoted)
                    .ok()
                    .flatten()
                    .map_or_else(|| to.clone(), |m| m.sender);
                rz_client::send_text_reply(client, &jid, &text, &quoted, &qsender).await
            } else {
                rz_client::send_text(client, &jid, &text).await
            }
            .map_err(|e| e.to_string())?;
            ctx.notify("reload-chat");
            Ok(json!({ "id": id }))
        }
        Command::SendMedia {
            to,
            path,
            kind,
            caption,
        } => {
            let jid = parse_jid(&to)?;
            let data = tokio::fs::read(&path)
                .await
                .map_err(|e| format!("ler {path}: {e}"))?;
            let mime = mime_guess::from_path(&path)
                .first_or_octet_stream()
                .to_string();
            let kind = kind.unwrap_or_else(|| guess_kind(&mime));
            let cap = caption.as_deref();
            let res = match kind {
                MediaKind::Image => rz_client::send_image(client, &jid, &data, &mime, cap).await,
                MediaKind::Video => rz_client::send_video(client, &jid, &data, &mime, cap).await,
                MediaKind::Audio => rz_client::send_audio(client, &jid, &data, &mime, false).await,
                MediaKind::Ptt => rz_client::send_audio(client, &jid, &data, &mime, true).await,
                MediaKind::Sticker => rz_client::send_sticker(client, &jid, &data).await,
                MediaKind::Document => {
                    let name = Path::new(&path)
                        .file_name()
                        .map_or_else(|| "arquivo".into(), |n| n.to_string_lossy().into_owned());
                    rz_client::send_document(client, &jid, &data, &mime, &name, cap).await
                }
            };
            let id = res.map_err(|e| e.to_string())?;
            let _ = store.message_set_media_path(&id, &path);
            ctx.notify("reload-chat");
            Ok(json!({ "id": id }))
        }
        Command::React { to, msg_id, emoji } => {
            let jid = parse_jid(&to)?;
            let id = rz_client::send_reaction(client, &jid, &msg_id, &jid, &emoji, true)
                .await
                .map_err(|e| e.to_string())?;
            ctx.notify("reload-chat");
            Ok(json!({ "id": id }))
        }
        Command::Edit { to, msg_id, text } => {
            let jid = parse_jid(&to)?;
            let id = rz_client::send_edit(client, &jid, &msg_id, &text)
                .await
                .map_err(|e| e.to_string())?;
            ctx.notify("reload-chat");
            Ok(json!({ "id": id }))
        }
        Command::Revoke { to, msg_id } => {
            let jid = parse_jid(&to)?;
            let id = rz_client::send_revoke(client, &jid, &msg_id, true)
                .await
                .map_err(|e| e.to_string())?;
            ctx.notify("reload-chat");
            Ok(json!({ "id": id }))
        }
        Command::ListChats {
            limit,
            unread,
            filter,
        } => {
            let needle = filter.map(|f| f.to_lowercase());
            let chats: Vec<_> = store
                .list_chats()
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|c| !unread || c.unread > 0)
                .filter(|c| {
                    needle.as_ref().is_none_or(|n| {
                        c.jid.to_lowercase().contains(n)
                            || c.name
                                .as_deref()
                                .is_some_and(|x| x.to_lowercase().contains(n))
                    })
                })
                .take(limit.unwrap_or(50) as usize)
                .collect();
            serde_json::to_value(chats).map_err(|e| e.to_string())
        }
        Command::ListMessages { chat, limit } => {
            let msgs = store
                .messages_for_chat(&chat, limit.unwrap_or(50), None)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(msgs).map_err(|e| e.to_string())
        }
        Command::Search { query, limit } => {
            let msgs = store
                .search_messages(&query, limit.unwrap_or(20))
                .map_err(|e| e.to_string())?;
            serde_json::to_value(msgs).map_err(|e| e.to_string())
        }
        Command::CreateGroup { subject, members } => {
            let jids = members
                .iter()
                .map(|m| parse_jid(m))
                .collect::<Result<Vec<_>, _>>()?;
            let gid = rz_client::create_group(client, &subject, &jids)
                .await
                .map_err(|e| e.to_string())?;
            ctx.notify("reload-chats");
            Ok(json!({ "group": gid }))
        }
        Command::GroupMembers { group } => {
            let jid = parse_jid(&group)?;
            let members = rz_client::group_members(client, &jid)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!(members
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()))
        }
        Command::Backfill { chat } => {
            let msgs = store
                .messages_for_chat(&chat, 40, None)
                .map_err(|e| e.to_string())?;
            let oldest = msgs
                .last()
                .ok_or("chat sem mensagem âncora para backfill")?;
            rz_client::history::request_history_on_demand(
                client,
                &chat,
                &oldest.msg_id,
                oldest.from_me,
                oldest.ts,
                50,
            )
            .await
            .map_err(|e| e.to_string())?;
            Ok(json!({ "requested": true }))
        }
        Command::Subscribe { .. } => {
            Err("subscribe só é válido como primeiro comando da conexão".into())
        }
        Command::DebugDownload { msg_id } => {
            let raw = store
                .message_raw(&msg_id)
                .map_err(|e| e.to_string())?
                .ok_or("mensagem sem raw no banco")?;
            let path = rz_client::debug_download_media(client, &raw, &msg_id)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "path": path }))
        }
        Command::DebugProbe { jids } => {
            let parsed = jids
                .iter()
                .map(|j| parse_jid(j))
                .collect::<Result<Vec<_>, _>>()?;
            let bundles = rz_client::prekey::fetch_prekeys(client, &parsed)
                .await
                .map_err(|e| e.to_string())?;
            let out: Vec<Value> = bundles
                .into_iter()
                .map(|(j, b)| {
                    let hex: String = b.identity.iter().map(|x| format!("{x:02x}")).collect();
                    json!({ "jid": j.to_string(), "identity": hex })
                })
                .collect();
            Ok(Value::Array(out))
        }
        Command::DebugTctoken { jid } => {
            let user = jid.split('@').next().unwrap_or(&jid).to_string();
            let lid = if jid.ends_with("@lid") {
                user
            } else {
                store.lid_for_pn(&user).ok().flatten().unwrap_or(user)
            };
            rz_client::issue_privacy_token_forced(client, &lid).await;
            Ok(json!({ "requested": true }))
        }
        Command::Shutdown => {
            if ctx.allow_shutdown {
                ctx.shutdown.notify_one();
                Ok(json!({ "shutting_down": true }))
            } else {
                Err("shutdown não permitido neste servidor (desktop)".into())
            }
        }
    }
}

/// Evita aviso de import não usado quando `Event` só aparece em assinaturas.
#[allow(dead_code)]
fn _assert_event(_: &Event) {}
