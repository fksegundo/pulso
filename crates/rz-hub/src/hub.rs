//! `AccountHub`: muitas contas, uma interface.
//!
//! Cada conta viva tem seu backend, sua task de tradução de eventos e seu
//! estado corrente. O hub expõe operações unificadas que resolvem a conta
//! por id/apelido e delegam ao backend — o consumidor nunca toca em
//! `rz_client` ou `rz_telegram` diretamente.

use std::collections::HashMap;
use std::sync::{Arc, RwLock as StdRwLock};

use tokio::sync::broadcast;

use crate::backend::{AccountBackend, MediaKind};
use crate::error::{HubError, Result};
use crate::event::{AccountEvent, UnifiedChat, UnifiedMessage};
use crate::registry::{AccountEntry, AccountRegistry};
use crate::{AccountState, Platform};

/// Conta viva: backend + estado observado + apelido.
struct LiveAccount {
    id: String,
    platform: Platform,
    backend: AccountBackend,
    state: StdRwLock<AccountState>,
    /// Cancela a task de tradução de eventos quando a conta sai do ar.
    cancel: StdRwLock<Option<tokio::task::JoinHandle<()>>>,
}

/// Hub central de contas — clonável (Arc interno), seguro para threads.
#[derive(Clone)]
pub struct AccountHub {
    inner: Arc<HubInner>,
}

struct HubInner {
    registry: StdRwLock<AccountRegistry>,
    live: StdRwLock<HashMap<String, Arc<LiveAccount>>>,
    init_mu: std::sync::Mutex<()>,
    events: broadcast::Sender<AccountEvent>,
}

impl AccountHub {
    /// Abre o hub sobre um diretório base. Migração in-place: se o registro
    /// estiver vazio e existir um banco legado em `legacy_db`, ele vira a
    /// primeira conta apontando para o arquivo original — sem copiar `.db`
    /// separado do `-wal`.
    pub fn open(base_dir: &std::path::Path, legacy_db: Option<&std::path::Path>) -> Result<Self> {
        let mut registry = AccountRegistry::load(base_dir)?;
        let legacy = legacy_db.filter(|db| registry.entries().is_empty() && db.exists());
        if let Some(db) = legacy {
            registry.register_existing(
                Platform::WhatsApp,
                "principal",
                db.to_path_buf(),
                None,
                None,
            )?;
            tracing::info!(?db, "banco legado migrado in-place como conta 'principal'");
        }
        let (events, _) = broadcast::channel(512);
        Ok(Self {
            inner: Arc::new(HubInner {
                registry: StdRwLock::new(registry),
                live: StdRwLock::new(HashMap::new()),
                init_mu: std::sync::Mutex::new(()),
                events,
            }),
        })
    }

    /// Stream de eventos unificados, todos envelopados com conta/plataforma.
    #[must_use]
    pub fn events(&self) -> broadcast::Receiver<AccountEvent> {
        self.inner.events.subscribe()
    }

    // ------------------------------------------------------------------
    // Registro
    // ------------------------------------------------------------------

    #[must_use]
    pub fn accounts(&self) -> Vec<AccountEntry> {
        self.inner
            .registry
            .read()
            .map(|r| r.entries().to_vec())
            .unwrap_or_default()
    }

    /// Entradas com estado corrente — o que a UI precisa para a barra de abas.
    #[must_use]
    pub fn accounts_with_state(&self) -> Vec<(AccountEntry, AccountState)> {
        self.accounts()
            .into_iter()
            .map(|e| {
                let state = self.state_of(&e.id).unwrap_or(AccountState::Disconnected);
                (e, state)
            })
            .collect()
    }

    pub fn add_account(
        &self,
        platform: Platform,
        label: &str,
        tg_api_id: Option<i32>,
        tg_api_hash: Option<String>,
    ) -> Result<AccountEntry> {
        self.inner
            .registry
            .write()
            .map_err(|e| HubError::Internal(format!("lock: {e}")))?
            .add(platform, label, tg_api_id, tg_api_hash)
    }

    /// Remove a conta do registro e do ar. Não apaga arquivos — limpeza de
    /// disco é decisão explícita do chamador.
    pub async fn remove_account(&self, id_or_label: &str) -> Result<AccountEntry> {
        let canonical_id = {
            let reg = self
                .inner
                .registry
                .read()
                .map_err(|e| HubError::Internal(format!("lock: {e}")))?;
            reg.resolve(Some(id_or_label))
                .map(|e| e.id.clone())
                .ok_or_else(|| HubError::AccountNotFound(id_or_label.into()))?
        };
        let live = self
            .inner
            .live
            .read()
            .ok()
            .and_then(|m| m.get(&canonical_id).cloned());
        if let Some(live) = live {
            live.backend.disconnect().await;
            if let Some(task) = live.cancel.write().ok().and_then(|mut t| t.take()) {
                task.abort();
            }
        }
        let entry = {
            let mut reg = self
                .inner
                .registry
                .write()
                .map_err(|e| HubError::Internal(format!("lock: {e}")))?;
            reg.remove(&canonical_id)?
        };
        if let Ok(mut live) = self.inner.live.write() {
            live.remove(&entry.id);
        }
        Ok(entry)
    }

    pub fn set_account_color(&self, id_or_label: &str, color: &str) -> Result<()> {
        self.inner
            .registry
            .write()
            .map_err(|e| HubError::Internal(format!("lock: {e}")))?
            .set_color(id_or_label, color)
    }

    pub fn rename_account(&self, id_or_label: &str, new_label: &str) -> Result<()> {
        self.inner
            .registry
            .write()
            .map_err(|e| HubError::Internal(format!("lock: {e}")))?
            .rename(id_or_label, new_label)
    }

    pub fn set_default_account(&self, id_or_label: &str) -> Result<()> {
        self.inner
            .registry
            .write()
            .map_err(|e| HubError::Internal(format!("lock: {e}")))?
            .set_default(id_or_label)
    }

    #[must_use]
    pub fn default_account(&self) -> Option<AccountEntry> {
        self.inner
            .registry
            .read()
            .ok()
            .and_then(|r| r.resolve(None).cloned())
    }

    // ------------------------------------------------------------------
    // Ciclo de vida das conexões
    // ------------------------------------------------------------------

    /// Instancia (ou reutiliza) o backend da conta e conecta.
    pub async fn connect_account(&self, id_or_label: Option<&str>) -> Result<()> {
        let live = self.ensure_live(id_or_label)?;
        // a ponte de eventos exige contexto tokio e aqui sempre há um —
        // cobre o caso da instanciação ter acontecido na thread da UI
        self.ensure_bridge(&live);
        live.backend.connect().await
    }

    /// Conecta todas as contas registradas — usado no arranque do daemon/app.
    pub async fn connect_all(&self) {
        for entry in self.accounts() {
            if let Err(e) = self.connect_account(Some(&entry.id)).await {
                tracing::warn!(account = %entry.id, error = %e, "falha ao conectar conta");
            }
        }
    }

    pub async fn disconnect_account(&self, id_or_label: Option<&str>) -> Result<()> {
        let live = self.live_of_or_err(id_or_label)?;
        live.backend.disconnect().await;
        Self::set_state(&live, AccountState::Disconnected);
        Ok(())
    }

    pub async fn logout_account(&self, id_or_label: Option<&str>) -> Result<()> {
        let live = self.live_of_or_err(id_or_label)?;
        live.backend.logout().await?;
        Self::set_state(&live, AccountState::LoggedOut);
        Ok(())
    }

    /// Estado corrente de uma conta (Disconnected quando nunca conectou).
    #[must_use]
    pub fn state_of(&self, id_or_label: &str) -> Option<AccountState> {
        self.live_of(id_or_label).map(|live| {
            live.state
                .read()
                .map_or(AccountState::Disconnected, |s| s.clone())
        })
    }

    /// Backend vivo de uma conta — instanciando sob demanda.
    pub fn backend(&self, id_or_label: Option<&str>) -> Result<AccountBackend> {
        Ok(self.ensure_live(id_or_label)?.backend.clone())
    }

    // ------------------------------------------------------------------
    // Listagens unificadas
    // ------------------------------------------------------------------

    /// Conversas de uma conta (`Some`), ou agregadas de todas (`None`
    /// significando "all" na visão unificada).
    #[must_use]
    pub fn list_chats(&self, id_or_label: Option<&str>, all: bool) -> Vec<UnifiedChat> {
        let mut out = Vec::new();
        for entry in self.target_accounts(id_or_label, all) {
            if let Some(live) = self.live_of(&entry.id) {
                let chats = live.backend.store().list_chats().unwrap_or_default();
                for c in chats {
                    out.push(UnifiedChat {
                        account: entry.id.clone(),
                        platform: entry.platform,
                        id: c.jid.clone(),
                        name: c.name.clone(),
                        last_ts: c.last_ts,
                        unread: c.unread,
                        pinned: c.pinned,
                        archived: c.archived,
                        account_label: entry.label.clone(),
                    });
                }
            }
        }
        out.sort_by_key(|c| (!c.pinned, std::cmp::Reverse(c.last_ts)));
        out
    }

    /// Fixa ou desafixa uma conversa na conta informada (local + sync remoto
    /// quando suportado pela plataforma).
    pub async fn set_chat_pinned(
        &self,
        account: Option<&str>,
        chat: &str,
        pinned: bool,
    ) -> Result<()> {
        self.backend(account)?.set_chat_pinned(chat, pinned).await
    }

    /// Silencia ou reativa notificações de uma conversa (`mute_until` Unix ts;
    /// `0` reativa, `i64::MAX` silencia indefinidamente).
    pub async fn set_chat_mute(
        &self,
        account: Option<&str>,
        chat: &str,
        mute_until: i64,
    ) -> Result<()> {
        self.backend(account)?.set_chat_mute(chat, mute_until).await
    }

    /// Mensagens de uma conversa identificada por (conta, chat).
    pub fn messages(
        &self,
        account: &str,
        chat: &str,
        before_ts: Option<i64>,
        limit: u32,
    ) -> Result<Vec<UnifiedMessage>> {
        let live = self.live_of_or_err(Some(account))?;
        let rows = live
            .backend
            .store()
            .messages_for_chat(chat, limit, before_ts)?;
        Ok(rows
            .iter()
            .map(|m| UnifiedMessage::from_stored(account, live.backend.platform(), m))
            .collect())
    }

    /// Busca FTS5 numa conta ou agregada em todas.
    pub fn search(
        &self,
        id_or_label: Option<&str>,
        all: bool,
        query: &str,
        limit: u32,
    ) -> Vec<UnifiedMessage> {
        let mut out = Vec::new();
        for entry in self.target_accounts(id_or_label, all) {
            if let Some(live) = self.live_of(&entry.id) {
                let rows = live
                    .backend
                    .store()
                    .search_messages(query, limit)
                    .unwrap_or_default();
                for m in &rows {
                    out.push(UnifiedMessage::from_stored(&entry.id, entry.platform, m));
                }
            }
        }
        out.sort_by_key(|m| std::cmp::Reverse(m.ts));
        out.truncate(limit as usize);
        out
    }

    // ------------------------------------------------------------------
    // Internals
    // ------------------------------------------------------------------

    fn target_accounts(&self, id_or_label: Option<&str>, all: bool) -> Vec<AccountEntry> {
        let entries = self.accounts();
        if all {
            return entries;
        }
        match id_or_label {
            Some(needle) => entries
                .into_iter()
                .filter(|e| e.id == needle || e.label.eq_ignore_ascii_case(needle))
                .collect(),
            None => entries
                .iter()
                .filter(|e| {
                    Some(e.id.as_str())
                        == self
                            .inner
                            .registry
                            .read()
                            .ok()
                            .and_then(|r| r.default_id().map(str::to_string))
                            .as_deref()
                })
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .chain(
                    entries
                        .iter()
                        .take(1)
                        .filter(|e| {
                            self.inner
                                .registry
                                .read()
                                .ok()
                                .and_then(|r| r.default_id().map(str::to_string))
                                .is_none()
                                && entries.first().is_some_and(|f| f.id == e.id)
                        })
                        .cloned(),
                )
                .collect(),
        }
    }

    fn live_of(&self, id_or_label: &str) -> Option<Arc<LiveAccount>> {
        let canonical_id = self
            .inner
            .registry
            .read()
            .ok()
            .and_then(|r| r.resolve(Some(id_or_label)).map(|e| e.id.clone()));
        let live = self.inner.live.read().ok()?;
        if let Some(id) = canonical_id {
            if let Some(found) = live.get(&id) {
                return Some(found.clone());
            }
        }
        live.get(id_or_label).cloned()
    }

    fn live_of_or_err(&self, id_or_label: Option<&str>) -> Result<Arc<LiveAccount>> {
        // resolve pelo registro primeiro (id ou apelido)
        let entry = {
            let reg = self
                .inner
                .registry
                .read()
                .map_err(|e| HubError::Internal(format!("lock: {e}")))?;
            reg.resolve(id_or_label).cloned().ok_or_else(|| {
                HubError::AccountNotFound(id_or_label.unwrap_or("<padrão>").into())
            })?
        };
        self.live_of(&entry.id).ok_or(HubError::Disconnected)
    }

    /// Instancia o backend se a conta ainda não estiver no ar.
    fn ensure_live(&self, id_or_label: Option<&str>) -> Result<Arc<LiveAccount>> {
        let entry = {
            let reg = self
                .inner
                .registry
                .read()
                .map_err(|e| HubError::Internal(format!("lock: {e}")))?;
            reg.resolve(id_or_label).cloned().ok_or_else(|| {
                HubError::AccountNotFound(id_or_label.unwrap_or("<padrão>").into())
            })?
        };
        if let Some(live) = self.live_of(&entry.id) {
            return Ok(live);
        }
        let _init_guard = self
            .inner
            .init_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(live) = self.live_of(&entry.id) {
            return Ok(live);
        }
        // abre o store dedicado da conta — flock exclusivo impede duas
        // instâncias na mesma conta, como mandam as regras de operação
        let store = Arc::new(rz_store::Store::open_locked(&entry.db_path)?);
        std::fs::create_dir_all(&entry.media_dir)?;
        let backend = match entry.platform {
            Platform::WhatsApp => {
                AccountBackend::WhatsApp(rz_client::Client::new(store, entry.media_dir.clone())?)
            }
            Platform::Telegram => {
                let env_id = std::env::var("PULSO_TG_API_ID")
                    .ok()
                    .and_then(|v| v.parse::<i32>().ok());
                let env_hash = std::env::var("PULSO_TG_API_HASH").ok();
                let api_id = entry.tg_api_id.or(env_id).ok_or_else(|| {
                    HubError::InvalidInput(
                        "conta telegram sem api_id — informe na criação ou exporte PULSO_TG_API_ID"
                            .into(),
                    )
                })?;
                let api_hash = entry.tg_api_hash.clone().or(env_hash).ok_or_else(|| {
                    HubError::InvalidInput(
                        "conta telegram sem api_hash — informe na criação ou exporte PULSO_TG_API_HASH"
                            .into(),
                    )
                })?;
                AccountBackend::Telegram(rz_telegram::TgClient::new(
                    store,
                    entry.media_dir.clone(),
                    api_id,
                    api_hash,
                )?)
            }
        };
        let live = Arc::new(LiveAccount {
            id: entry.id.clone(),
            platform: entry.platform,
            backend,
            state: StdRwLock::new(AccountState::Disconnected),
            cancel: StdRwLock::new(None),
        });
        // a ponte de eventos usa tokio::spawn e por isso exige contexto de
        // runtime: dentro de um (daemon, pulso-api) nasce na hora; fora
        // (arranque na thread do Slint) fica pendente e connect_account a
        // cria no primeiro connect — antes disso não há eventos a traduzir
        if tokio::runtime::Handle::try_current().is_ok() {
            self.ensure_bridge(&live);
        }
        if let Ok(mut live_map) = self.inner.live.write() {
            live_map.insert(entry.id, live.clone());
        }
        Ok(live)
    }

    /// Sobe a ponte de eventos da conta se ainda não existe ou morreu.
    /// Requer contexto de runtime tokio no chamador.
    fn ensure_bridge(&self, live: &Arc<LiveAccount>) {
        let Ok(mut c) = live.cancel.write() else {
            return;
        };
        if c.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        *c = Some(spawn_event_bridge(
            self.clone(),
            &live.id,
            live.platform,
            live.clone(),
        ));
    }

    fn set_state(live: &Arc<LiveAccount>, state: AccountState) {
        if let Ok(mut s) = live.state.write() {
            *s = state;
        }
    }

    /// Emite evento no stream unificado. `lagged` é natural em broadcast —
    /// consumidores lentos perdem, não travam o pipeline.
    pub(crate) fn emit(&self, event: AccountEvent) {
        let _ = self.inner.events.send(event);
    }

    /// Acesso ao store da conta para operações específicas de persistência.
    pub fn store_of(&self, id_or_label: &str) -> Result<Arc<rz_store::Store>> {
        Ok(self.ensure_live(Some(id_or_label))?.backend.store().clone())
    }

    /// Envio unificado — resolve conta e delega.
    pub async fn send_text(&self, account: Option<&str>, chat: &str, text: &str) -> Result<String> {
        self.ensure_live(account)?
            .backend
            .send_text(chat, text)
            .await
    }

    /// Mídia unificada.
    #[allow(clippy::too_many_arguments)] // delegação 1:1 do backend — agrupar aqui não reduz complexidade real
    pub async fn send_media(
        &self,
        account: Option<&str>,
        chat: &str,
        kind: MediaKind,
        data: &[u8],
        caption: &str,
        mime: &str,
        filename: &str,
    ) -> Result<String> {
        self.ensure_live(account)?
            .backend
            .send_media(chat, kind, data, caption, mime, filename)
            .await
    }
}

/// Ponte de eventos: lê o stream da plataforma e republica envelopado.
/// Atualiza o estado corrente da conta como efeito colateral.
fn spawn_event_bridge(
    hub: AccountHub,
    entry_id: &str,
    platform: Platform,
    live: Arc<LiveAccount>,
) -> tokio::task::JoinHandle<()> {
    let account = entry_id.to_string();
    match platform {
        Platform::WhatsApp => {
            let Some(mut rx) = live.backend.wa_events() else {
                unreachable!("plataforma whatsapp sempre expõe wa_events");
            };
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            let state = match &event {
                                rz_client::Event::QrCode(payload) => Some(AccountState::Qr {
                                    payload: payload.clone(),
                                }),
                                rz_client::Event::Connected
                                | rz_client::Event::PairSuccess { .. } => {
                                    Some(AccountState::Connected)
                                }
                                rz_client::Event::Disconnected { .. } => {
                                    Some(AccountState::Disconnected)
                                }
                                rz_client::Event::LoggedOut => Some(AccountState::LoggedOut),
                                _ => None,
                            };
                            if let Some(st) = state {
                                AccountHub::set_state(&live, st.clone());
                                hub.emit(AccountEvent::StateChanged {
                                    account: account.clone(),
                                    platform,
                                    state: st,
                                });
                            }
                            if let Some(ev) = translate_wa_event(&account, platform, event) {
                                hub.emit(ev);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(account = %account, lagged = n, "eventos perdidos (lag)");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        }
        Platform::Telegram => {
            let Some(mut rx) = live.backend.tg_events() else {
                unreachable!("plataforma telegram sempre expõe tg_events");
            };
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            use rz_telegram::TgState as S;
                            let state = match &event {
                                rz_telegram::TgEvent::StateChanged(s) => Some(match s {
                                    S::Disconnected => AccountState::Disconnected,
                                    S::Connecting => AccountState::Connecting,
                                    S::AwaitingPhone => AccountState::TgAwaitingPhone,
                                    S::AwaitingCode { phone, code_type } => {
                                        AccountState::TgAwaitingCode {
                                            phone: phone.clone(),
                                            code_type: code_type.clone(),
                                        }
                                    }
                                    S::AwaitingPassword { hint } => {
                                        AccountState::TgAwaitingPassword { hint: hint.clone() }
                                    }
                                    S::AwaitingQrScan => AccountState::TgAwaitingQrScan,
                                    S::Connected => AccountState::Connected,
                                    S::LoggedOut => AccountState::LoggedOut,
                                }),
                                rz_telegram::TgEvent::Authorized { .. } => {
                                    Some(AccountState::Connected)
                                }
                                rz_telegram::TgEvent::LoggedOut => Some(AccountState::LoggedOut),
                                _ => None,
                            };
                            if let Some(st) = state {
                                AccountHub::set_state(&live, st.clone());
                                hub.emit(AccountEvent::StateChanged {
                                    account: account.clone(),
                                    platform,
                                    state: st,
                                });
                            }
                            if let Some(ev) = translate_tg_event(&account, platform, event) {
                                hub.emit(ev);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(account = %account, lagged = n, "eventos perdidos (lag)");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        }
    }
}

/// Traduz um evento bruto do `WhatsApp` para o envelope unificado.
/// Público para que consumidores fora do hub (ex.: pulso-api) serializem
/// eventos no mesmo formato sem duplicar a lógica.
#[must_use]
pub fn translate_wa_event(
    account: &str,
    platform: Platform,
    event: rz_client::Event,
) -> Option<AccountEvent> {
    use rz_client::Event as E;
    Some(match event {
        E::QrCode(payload) => AccountEvent::Qr {
            account: account.into(),
            platform,
            payload,
        },
        E::Message(msg) => {
            let stored = msg_to_stored_shape(account, &msg);
            AccountEvent::Message {
                account: account.into(),
                platform,
                message: Box::new(stored),
            }
        }
        E::MessageEdited {
            chat,
            msg_id,
            new_body,
        } => AccountEvent::MessageEdited {
            account: account.into(),
            platform,
            chat,
            msg_id,
            body: new_body,
        },
        E::MessageRevoked { chat, msg_id } => AccountEvent::MessagesDeleted {
            account: account.into(),
            platform,
            chat,
            ids: vec![msg_id],
        },
        E::Reaction {
            chat,
            target_msg_id,
            emoji,
            ..
        } => AccountEvent::Reaction {
            account: account.into(),
            platform,
            chat,
            msg_id: target_msg_id,
            emoji,
        },
        E::Receipt {
            chat,
            id,
            receipt_type,
        } => AccountEvent::Receipt {
            account: account.into(),
            platform,
            chat,
            msg_id: id,
            receipt_type,
        },
        E::Presence {
            chat,
            sender,
            state,
        } => AccountEvent::Presence {
            account: account.into(),
            platform,
            chat,
            sender,
            state,
        },
        E::PairError(reason) => AccountEvent::PairError {
            account: account.into(),
            platform,
            reason,
        },
        E::MediaReady { chat, id, path } => AccountEvent::MediaReady {
            account: account.into(),
            platform,
            chat,
            msg_id: id,
            path,
        },
        E::AvatarReady { chat, path } => AccountEvent::AvatarReady {
            account: account.into(),
            platform,
            chat,
            path,
        },
        E::LoggedOut => AccountEvent::LoggedOut {
            account: account.into(),
            platform,
        },
        E::AppStateSynced => AccountEvent::ChatInvalidated {
            account: account.into(),
            platform,
        },
        _ => return None,
    })
}

fn msg_to_stored_shape(account: &str, msg: &rz_client::IncomingMessage) -> UnifiedMessage {
    UnifiedMessage {
        account: account.to_string(),
        platform: Platform::WhatsApp,
        chat: msg.chat.clone(),
        msg_id: msg.id.clone(),
        sender: msg.sender.clone(),
        ts: i64::try_from(msg.timestamp).unwrap_or(0),
        from_me: msg.from_me,
        kind: msg.content_type.clone(),
        body: msg.text.clone(),
        media_path: None,
        status: String::new(),
        quoted_id: None,
        quoted_body: None,
        reactions: None,
    }
}

/// Traduz um evento bruto do Telegram para o envelope unificado.
#[must_use]
pub fn translate_tg_event(
    account: &str,
    platform: Platform,
    event: rz_telegram::TgEvent,
) -> Option<AccountEvent> {
    use rz_telegram::TgEvent as E;
    Some(match event {
        E::QrToken(token) => AccountEvent::Qr {
            account: account.into(),
            platform,
            payload: format!("tg://login?token={token}"),
        },
        E::Message(msg) => {
            let unified = UnifiedMessage {
                account: account.into(),
                platform,
                chat: msg.chat.clone(),
                msg_id: msg.msg_id.to_string(),
                sender: msg.sender.clone(),
                ts: msg.ts,
                from_me: msg.from_me,
                kind: if !msg.kind.is_empty() {
                    msg.kind
                } else if msg.has_media {
                    "media".into()
                } else {
                    "text".into()
                },
                body: msg.text,
                media_path: None,
                status: String::new(),
                quoted_id: None,
                quoted_body: None,
                reactions: None,
            };
            AccountEvent::Message {
                account: account.into(),
                platform,
                message: Box::new(unified),
            }
        }
        E::MessageEdited { chat, msg_id, body } => AccountEvent::MessageEdited {
            account: account.into(),
            platform,
            chat,
            msg_id: msg_id.to_string(),
            body,
        },
        E::MessagesDeleted { chat, ids } => AccountEvent::MessagesDeleted {
            account: account.into(),
            platform,
            chat,
            ids: ids.iter().map(ToString::to_string).collect(),
        },
        E::ChatInvalidated => AccountEvent::ChatInvalidated {
            account: account.into(),
            platform,
        },
        E::AvatarReady { chat, path } => AccountEvent::AvatarReady {
            account: account.into(),
            platform,
            chat,
            path,
        },
        E::LoggedOut => AccountEvent::LoggedOut {
            account: account.into(),
            platform,
        },
        _ => return None,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::registry::AccountRegistry;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rz-hub-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn hub_registra_e_isola_contas() {
        let dir = temp_dir("iso");
        let hub = AccountHub::open(&dir, None).unwrap();
        hub.add_account(crate::Platform::WhatsApp, "pessoal", None, None)
            .unwrap();
        hub.add_account(
            crate::Platform::Telegram,
            "trabalho",
            Some(123),
            Some("hash".into()),
        )
        .unwrap();
        assert_eq!(hub.accounts().len(), 2);
        // backends sob demanda têm stores e media_dirs distintos
        let a = hub.backend(Some("pessoal")).unwrap();
        let b = hub.backend(Some("trabalho")).unwrap();
        let _ = (a, b); // stores distintos garantidos pelo flock exclusivo por arquivo
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn migracao_in_place_aponta_para_banco_original() {
        let dir = temp_dir("mig");
        let legacy = dir.join("rustzap.db");
        std::fs::write(&legacy, b"").unwrap();
        let hub = AccountHub::open(&dir, Some(&legacy)).unwrap();
        let entries = hub.accounts();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].db_path, legacy, "migração não copia");
        assert_eq!(entries[0].label, "principal");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn conta_inexistente_da_erro_claro() {
        let dir = temp_dir("err");
        let hub = AccountHub::open(&dir, None).unwrap();
        hub.add_account(crate::Platform::WhatsApp, "x", None, None)
            .unwrap();
        match hub.backend(Some("fantasma")) {
            Err(crate::HubError::AccountNotFound(_)) => {}
            other => panic!("esperava AccountNotFound, veio {:?}", other.is_ok()),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn listagem_unificada_agrega_contas() {
        let dir = temp_dir("all");
        let hub = AccountHub::open(&dir, None).unwrap();
        let e1 = hub
            .add_account(crate::Platform::WhatsApp, "a1", None, None)
            .unwrap();
        let e2 = hub
            .add_account(crate::Platform::WhatsApp, "a2", None, None)
            .unwrap();
        // semeia uma conversa em cada store
        for (entry, chat) in [(&e1, "111@s.whatsapp.net"), (&e2, "222@s.whatsapp.net")] {
            let backend = hub.backend(Some(&entry.id)).unwrap();
            backend
                .store()
                .upsert_chat(chat, Some("contato"), 100)
                .unwrap();
        }
        let all = hub.list_chats(None, true);
        assert_eq!(all.len(), 2, "visão 'Todas' agrega as duas contas");
        assert!(all.iter().all(|c| !c.account_label.is_empty()));
        let only1 = hub.list_chats(Some(&e1.id), false);
        assert_eq!(only1.len(), 1);
        assert_eq!(only1[0].account, e1.id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn busca_cruzada_encontra_em_qualquer_conta() {
        let dir = temp_dir("fts");
        let hub = AccountHub::open(&dir, None).unwrap();
        let e1 = hub
            .add_account(crate::Platform::WhatsApp, "busca1", None, None)
            .unwrap();
        let backend = hub.backend(Some(&e1.id)).unwrap();
        backend
            .store()
            .upsert_chat("333@s.whatsapp.net", Some("alvo"), 50)
            .unwrap();
        backend
            .store()
            .insert_message(&rz_store::StoredMessage {
                chat_jid: "333@s.whatsapp.net".into(),
                msg_id: "m1".into(),
                sender: "333".into(),
                ts: 50,
                from_me: false,
                kind: "text".into(),
                body: Some("palavra única aardvark".into()),
                raw: None,
                media_path: None,
                status: "received".into(),
                quoted_id: None,
                quoted_body: None,
                reactions: None,
            })
            .unwrap();
        let hits = hub.search(None, true, "aardvark", 10);
        assert_eq!(hits.len(), 1, "busca global acha a mensagem");
        assert_eq!(hits[0].account, e1.id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registro_resolve_padrao() {
        let dir = temp_dir("reg");
        let mut reg = AccountRegistry::load(&dir).unwrap();
        reg.add(crate::Platform::WhatsApp, "uma", None, None)
            .unwrap();
        reg.add(crate::Platform::WhatsApp, "duas", None, None)
            .unwrap();
        assert_eq!(reg.resolve(None).unwrap().label, "uma");
        reg.set_default("duas").unwrap();
        assert_eq!(reg.resolve(None).unwrap().label, "duas");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
