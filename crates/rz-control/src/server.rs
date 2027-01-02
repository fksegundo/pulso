//! Servidor de controle: executa `Command`s contra um `AccountHub`.
//!
//! Transmite eventos unificados. Compartilhado pelo desktop e pelo daemon
//! do `pulso-cli` — cada requisição escolhe a conta por id/apelido ou cai
//! na conta padrão.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rz_hub::{AccountHub, Platform};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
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

    /// Faz o bind e inicia o loop de aceitação numa task tokio, operando
    /// sobre o `AccountHub` (multi-conta, multi-plataforma).
    /// No Unix: diretório pai em 0700, socket em 0600 e validação por `SO_PEERCRED`.
    /// No Windows: Named Pipe exclusivo (`\\.\pipe\...`).
    #[cfg(unix)]
    #[allow(unsafe_code)]
    pub fn spawn(self, hub: Arc<AccountHub>) -> std::io::Result<tokio::task::JoinHandle<()>> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use tokio::net::UnixListener;
        let my_uid = unsafe { libc::getuid() };
        if let Some(parent) = self.socket_path.parent() {
            std::fs::create_dir_all(parent)?;
            let meta = std::fs::metadata(parent)?;
            if meta.uid() == my_uid {
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            } else if (meta.mode() & 0o1000) == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "diretório pai {} não pertence ao usuário atual",
                        parent.display()
                    ),
                ));
            }
        }
        if std::os::unix::net::UnixStream::connect(&self.socket_path).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!(
                    "já existe um servidor de controle ativo em {}",
                    self.socket_path.display()
                ),
            ));
        }
        // socket órfão de execução anterior; o flock dos bancos já garante
        // que não há outro dono vivo das contas
        let _ = std::fs::remove_file(&self.socket_path);
        let listener = UnixListener::bind(&self.socket_path)?;
        std::fs::set_permissions(&self.socket_path, std::fs::Permissions::from_mode(0o600))?;
        let ctx = Arc::new(Ctx {
            hub,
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
                            let (r, w) = stream.into_split();
                            if let Err(e) = handle_conn(r, w, ctx).await {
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

    #[cfg(windows)]
    pub fn spawn(self, hub: Arc<AccountHub>) -> std::io::Result<tokio::task::JoinHandle<()>> {
        use tokio::net::windows::named_pipe::ServerOptions;
        let pipe_name = windows_pipe_name(&self.socket_path);
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)?;
        let ctx = Arc::new(Ctx {
            hub,
            shutdown: self.shutdown,
            allow_shutdown: self.allow_shutdown,
            notice: self.notice,
        });
        Ok(tokio::spawn(async move {
            loop {
                if let Err(e) = server.connect().await {
                    tracing::warn!("controle: erro no connect do named pipe {pipe_name}: {e}");
                    break;
                }
                let connected = server;
                server = match ServerOptions::new().create(&pipe_name) {
                    Ok(next) => next,
                    Err(e) => {
                        tracing::warn!("controle: erro ao criar próxima instância do pipe: {e}");
                        break;
                    }
                };
                let ctx = Arc::clone(&ctx);
                tokio::spawn(async move {
                    let (r, w) = tokio::io::split(connected);
                    if let Err(e) = handle_conn(r, w, ctx).await {
                        tracing::debug!("controle: conexão encerrada: {e}");
                    }
                });
            }
        }))
    }
}

#[cfg(windows)]
pub(crate) fn windows_pipe_name(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw.starts_with(r"\\.\pipe\") {
        raw.into_owned()
    } else {
        let sanitized: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!(r"\\.\pipe\pulso-{sanitized}")
    }
}

struct Ctx {
    hub: Arc<AccountHub>,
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

async fn write_json<W: AsyncWrite + Unpin>(
    stream: &mut W,
    v: &impl serde::Serialize,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(v).map_err(std::io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await
}

const MAX_LINE_BYTES: usize = 1024 * 1024;

async fn handle_conn<R, W>(read: R, mut write: W, ctx: Arc<Ctx>) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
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
        let Ok(line) = std::str::from_utf8(&buf) else {
            write_json(&mut write, &Response::failure(None, "UTF-8 inválido")).await?;
            continue;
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
            return stream_events(&mut write, &ctx.hub, req.account, chat, events).await;
        }
        let resp = match execute(&ctx, req.account.as_deref(), req.command).await {
            Ok(data) => Response::success(req.id, data),
            Err(e) => Response::failure(req.id, e),
        };
        write_json(&mut write, &resp).await?;
    }
    Ok(())
}

async fn stream_events<W: AsyncWrite + Unpin>(
    write: &mut W,
    hub: &AccountHub,
    account: Option<String>,
    chat: Option<String>,
    names: Vec<String>,
) -> std::io::Result<()> {
    let mut rx = hub.events();
    let want_all = account.as_deref() == Some("all");
    loop {
        match rx.recv().await {
            Ok(ev) => {
                // filtro por conta: "all" ou None passam tudo; id/apelido filtra
                if !want_all && account.is_some() {
                    let want = account.as_deref().unwrap_or_default();
                    // resolve apelido→id pelo envelope (o hub sempre emite id)
                    let matches = crate::events::event_account(&ev) == want
                        || hub.accounts().iter().any(|a| {
                            a.label.eq_ignore_ascii_case(want)
                                && crate::events::event_account(&ev) == a.id
                        });
                    if !matches {
                        continue;
                    }
                }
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

fn hub_media_kind(k: MediaKind) -> rz_hub::MediaKind {
    use rz_hub::MediaKind as H;
    match k {
        MediaKind::Image => H::Image,
        MediaKind::Video => H::Video,
        MediaKind::Audio => H::Audio,
        MediaKind::Ptt => H::Voice,
        MediaKind::Document => H::Document,
        MediaKind::Sticker => H::Sticker,
    }
}

fn parse_platform(s: &str) -> Result<Platform, String> {
    s.parse::<Platform>().map_err(|e| e.to_string())
}

async fn execute(ctx: &Ctx, account: Option<&str>, cmd: Command) -> Result<Value, String> {
    let hub = &ctx.hub;
    let err = |e: rz_hub::HubError| e.to_string();
    match cmd {
        Command::Status => {
            let accounts: Vec<Value> = hub
                .accounts_with_state()
                .iter()
                .map(|(e, st)| {
                    json!({
                        "id": e.id,
                        "label": e.label,
                        "platform": e.platform.as_str(),
                        "state": st.name(),
                        "default": hub.default_account().is_some_and(|d| d.id == e.id),
                    })
                })
                .collect();
            Ok(json!({ "accounts": accounts }))
        }
        Command::ListAccounts => {
            let accounts: Vec<Value> = hub
                .accounts_with_state()
                .iter()
                .map(|(e, st)| {
                    json!({
                        "id": e.id,
                        "label": e.label,
                        "platform": e.platform.as_str(),
                        "state": st.name(),
                        "db_path": e.db_path,
                        "media_dir": e.media_dir,
                        "default": hub.default_account().is_some_and(|d| d.id == e.id),
                        "created_at": e.created_at,
                    })
                })
                .collect();
            Ok(json!(accounts))
        }
        Command::AddAccount {
            platform,
            label,
            tg_api_id,
            tg_api_hash,
        } => {
            let p = parse_platform(&platform)?;
            // env vars como fallback — conveniência operacional documentada
            let api_id = tg_api_id.or_else(|| {
                std::env::var("PULSO_TG_API_ID")
                    .ok()
                    .and_then(|v| v.parse().ok())
            });
            let api_hash = tg_api_hash.or_else(|| std::env::var("PULSO_TG_API_HASH").ok());
            let entry = hub.add_account(p, &label, api_id, api_hash).map_err(err)?;
            Ok(json!({"id": entry.id, "label": entry.label, "platform": p.as_str()}))
        }
        Command::RemoveAccount { target } => {
            let entry = hub.remove_account(&target).await.map_err(err)?;
            Ok(json!({"removed": entry.id}))
        }
        Command::SetDefaultAccount { target } => {
            hub.set_default_account(&target).map_err(err)?;
            Ok(json!({"default": target}))
        }
        Command::RenameAccount { target, label } => {
            hub.rename_account(&target, &label).map_err(err)?;
            Ok(json!({"renamed": target, "label": label}))
        }
        Command::ConnectAccount => {
            hub.connect_account(account).await.map_err(err)?;
            Ok(json!({"connecting": true}))
        }
        Command::DisconnectAccount => {
            hub.disconnect_account(account).await.map_err(err)?;
            Ok(json!({"disconnected": true}))
        }
        Command::LogoutAccount => {
            hub.logout_account(account).await.map_err(err)?;
            Ok(json!({"logged_out": true}))
        }
        Command::TgAuthQr => {
            let backend = hub.backend(account).map_err(err)?;
            let url = backend.tg_auth_qr().await.map_err(err)?;
            Ok(json!({"qr": url, "hint": "escaneie em Telegram → Dispositivos"}))
        }
        Command::TgAuthPhone { phone } => {
            let backend = hub.backend(account).map_err(err)?;
            backend.tg_auth_phone(&phone).await.map_err(err)?;
            Ok(json!({"sent": true, "state": "tg_awaiting_code"}))
        }
        Command::TgAuthCode { code } => {
            let backend = hub.backend(account).map_err(err)?;
            let outcome = backend.tg_auth_code(&code).await.map_err(err)?;
            Ok(auth_outcome_json(outcome))
        }
        Command::TgAuthPassword { password } => {
            let backend = hub.backend(account).map_err(err)?;
            let outcome = backend.tg_auth_password(&password).await.map_err(err)?;
            Ok(auth_outcome_json(outcome))
        }
        Command::TgAuthBot { bot_token } => {
            let backend = hub.backend(account).map_err(err)?;
            let outcome = backend.tg_auth_bot(&bot_token).await.map_err(err)?;
            Ok(auth_outcome_json(outcome))
        }
        Command::SendText { to, text, reply_to } => {
            let backend = hub.backend(account).map_err(err)?;
            let id = if let Some(quoted) = reply_to {
                backend.send_reply(&to, &text, &quoted).await.map_err(err)?
            } else {
                backend.send_text(&to, &text).await.map_err(err)?
            };
            ctx.notify("reload-chat");
            Ok(json!({ "id": id }))
        }
        Command::SendMedia {
            to,
            path,
            kind,
            caption,
        } => {
            let backend = hub.backend(account).map_err(err)?;
            let data = tokio::fs::read(&path)
                .await
                .map_err(|e| format!("ler {path}: {e}"))?;
            let mime = mime_guess::from_path(&path)
                .first_or_octet_stream()
                .to_string();
            let kind = kind.unwrap_or_else(|| guess_kind(&mime));
            let filename = Path::new(&path)
                .file_name()
                .map_or_else(|| "arquivo".into(), |n| n.to_string_lossy().into_owned());
            let id = backend
                .send_media(
                    &to,
                    hub_media_kind(kind),
                    &data,
                    caption.as_deref().unwrap_or(""),
                    &mime,
                    &filename,
                )
                .await
                .map_err(err)?;
            let _ = backend.store().message_set_media_path(&id, &path);
            ctx.notify("reload-chat");
            Ok(json!({ "id": id }))
        }
        Command::React { to, msg_id, emoji } => {
            let backend = hub.backend(account).map_err(err)?;
            backend
                .send_reaction(&to, &msg_id, &emoji)
                .await
                .map_err(err)?;
            ctx.notify("reload-chat");
            Ok(json!({ "ok": true }))
        }
        Command::Edit { to, msg_id, text } => {
            let backend = hub.backend(account).map_err(err)?;
            backend
                .edit_message(&to, &msg_id, &text)
                .await
                .map_err(err)?;
            ctx.notify("reload-chat");
            Ok(json!({ "ok": true }))
        }
        Command::Revoke { to, msg_id } => {
            let backend = hub.backend(account).map_err(err)?;
            backend
                .delete_messages(&to, &[msg_id], true)
                .await
                .map_err(err)?;
            ctx.notify("reload-chat");
            Ok(json!({ "ok": true }))
        }
        Command::ListChats {
            limit,
            unread,
            filter,
        } => {
            let all = account == Some("all");
            let needle = filter.map(|f| f.to_lowercase());
            let chats: Vec<_> = hub
                .list_chats(account, all)
                .into_iter()
                .filter(|c| !unread || c.unread > 0)
                .filter(|c| {
                    needle.as_ref().is_none_or(|n| {
                        c.id.to_lowercase().contains(n)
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
            let acct = resolve_account_id(hub, account)?;
            let msgs = hub
                .messages(&acct, &chat, None, limit.unwrap_or(50))
                .map_err(err)?;
            serde_json::to_value(msgs).map_err(|e| e.to_string())
        }
        Command::Search { query, limit } => {
            let all = account == Some("all");
            let msgs = hub.search(account, all, &query, limit.unwrap_or(20));
            serde_json::to_value(msgs).map_err(|e| e.to_string())
        }
        Command::CreateGroup { subject, members } => {
            let backend = hub.backend(account).map_err(err)?;
            let gid = backend
                .create_group(&subject, &members)
                .await
                .map_err(err)?;
            ctx.notify("reload-chats");
            Ok(json!({ "group": gid }))
        }
        Command::GroupMembers { group } => {
            let backend = hub.backend(account).map_err(err)?;
            match backend.as_whatsapp() {
                Some(c) => {
                    let jid = parse_jid(&group)?;
                    let members = rz_client::group_members(c, &jid)
                        .await
                        .map_err(|e| e.to_string())?;
                    Ok(json!(members
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()))
                }
                None => Err("group_members ainda não exposto no backend telegram".into()),
            }
        }
        Command::Backfill { chat } => {
            let backend = hub.backend(account).map_err(err)?;
            if let Some(c) = backend.as_whatsapp() {
                let msgs = backend
                    .store()
                    .messages_for_chat(&chat, 40, None)
                    .map_err(|e| e.to_string())?;
                let oldest = msgs
                    .last()
                    .ok_or("chat sem mensagem âncora para backfill")?;
                rz_client::history::request_history_on_demand(
                    c,
                    &chat,
                    &oldest.msg_id,
                    oldest.from_me,
                    oldest.ts,
                    50,
                )
                .await
                .map_err(|e| e.to_string())?;
                Ok(json!({ "requested": true }))
            } else {
                let n = backend.backfill(&chat, 50).await.map_err(err)?;
                Ok(json!({ "imported": n }))
            }
        }
        Command::Forward {
            msg_ids,
            from_account,
            to_chat,
            to_account,
        } => {
            let from = resolve_account_id(hub, from_account.as_deref().or(account))?;
            let to_acct = resolve_account_id(hub, to_account.as_deref().or(Some(&from)))?;
            let outcomes = hub
                .forward(&from, &msg_ids, &to_acct, &to_chat)
                .await
                .map_err(err)?;
            let sent: Vec<Value> = outcomes
                .iter()
                .map(|o| {
                    json!({
                        "source_msg_id": o.source_msg_id,
                        "dest_msg_id": o.dest_msg_id,
                        "error": o.error,
                    })
                })
                .collect();
            ctx.notify("reload-chat");
            Ok(json!({ "results": sent }))
        }
        Command::Subscribe { .. } => {
            Err("subscribe só é válido como primeiro comando da conexão".into())
        }
        Command::DebugDownload { msg_id } => {
            let backend = hub.backend(account).map_err(err)?;
            let chat = backend
                .store()
                .message_by_id(&msg_id)
                .ok()
                .flatten()
                .map(|m| m.chat_jid)
                .unwrap_or_default();
            let path = backend.download_media(&chat, &msg_id).await.map_err(err)?;
            Ok(json!({ "path": path }))
        }
        Command::DebugProbe { jids } => {
            let backend = hub.backend(account).map_err(err)?;
            let Some(c) = backend.as_whatsapp() else {
                return Err("probe é diagnóstico exclusivo do whatsapp".into());
            };
            let parsed = jids
                .iter()
                .map(|j| parse_jid(j))
                .collect::<Result<Vec<_>, _>>()?;
            let bundles = rz_client::prekey::fetch_prekeys(c, &parsed)
                .await
                .map_err(|e| e.to_string())?;
            let out: Vec<Value> = bundles
                .into_iter()
                .map(|(j, b)| {
                    let hex: String = {
                        use std::fmt::Write as _;
                        b.identity.iter().fold(String::new(), |mut acc, x| {
                            let _ = write!(acc, "{x:02x}");
                            acc
                        })
                    };
                    json!({ "jid": j.to_string(), "identity": hex })
                })
                .collect();
            Ok(Value::Array(out))
        }
        Command::DebugTctoken { jid } => {
            let backend = hub.backend(account).map_err(err)?;
            let Some(c) = backend.as_whatsapp() else {
                return Err("tctoken é diagnóstico exclusivo do whatsapp".into());
            };
            let user = jid.split('@').next().unwrap_or(&jid).to_string();
            let lid = if jid.ends_with("@lid") {
                user
            } else {
                backend
                    .store()
                    .lid_for_pn(&user)
                    .ok()
                    .flatten()
                    .unwrap_or(user)
            };
            rz_client::issue_privacy_token_forced(c, &lid).await;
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

fn auth_outcome_json(outcome: rz_telegram::AuthOutcome) -> Value {
    use rz_telegram::AuthOutcome as A;
    match outcome {
        A::Done => json!({ "status": "authorized" }),
        A::NeedPassword { hint } => json!({
            "status": "tg_awaiting_password",
            "password_hint": hint,
        }),
        A::NeedCode => json!({
            "status": "tg_awaiting_code",
            "hint": "código incorreto ou expirado — tente novamente",
        }),
    }
}

/// Resolve id/apelido/None para o id canônico da conta.
fn resolve_account_id(hub: &AccountHub, account: Option<&str>) -> Result<String, String> {
    match account {
        None => hub
            .default_account()
            .map(|e| e.id)
            .ok_or_else(|| "nenhuma conta registrada".into()),
        Some("all") => Err("este comando exige uma conta específica, não 'all'".into()),
        Some(needle) => hub
            .accounts()
            .into_iter()
            .find(|e| e.id == needle || e.label.eq_ignore_ascii_case(needle))
            .map(|e| e.id)
            .ok_or_else(|| format!("conta não encontrada: {needle}")),
    }
}

fn parse_jid(s: &str) -> Result<rz_client::Jid, String> {
    s.trim().parse().map_err(|_| format!("jid inválido: {s}"))
}
