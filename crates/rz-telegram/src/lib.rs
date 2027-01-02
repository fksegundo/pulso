//! Cliente assíncrono do Telegram sobre `MTProto` 2.0.
//!
//! Arquitetura: `rz-tl` + `rz-mtproto` (sans-io) fazem codec e criptografia;
//! este crate carrega sockets, relógio e persistência. Cada conta tem seu
//! próprio `Store` SQLite e diretório de mídia explícito — duas contas
//! nunca dividem auth keys, sessões ou arquivos.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
pub(crate) mod auth;
pub mod connection;
pub mod dcs;
pub(crate) mod dialogs;
pub(crate) mod difference;
mod error;
pub(crate) mod groups;
pub(crate) mod media;
pub(crate) mod messages;
pub(crate) mod peers;
pub(crate) mod profile;
pub(crate) mod updates;

pub use auth::AuthOutcome;
pub use error::{Result, TgError};

use std::path::PathBuf;
use std::sync::{Arc, RwLock as StdRwLock};

use rz_store::Store;
use tokio::sync::broadcast;

use connection::{ConnEvent, Connection, DcCredential};

/// Estado de autenticação/conexão da conta, exposto às UIs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TgState {
    Disconnected,
    Connecting,
    /// Aguardando o usuário informar o telefone (modo interativo).
    AwaitingPhone,
    /// Código enviado — aguardando o dígito de 5/6 dígitos.
    AwaitingCode {
        phone: String,
        /// Tipo do código enviado (sms, app, call...) para a UI explicar.
        code_type: String,
    },
    /// 2FA ativa na conta — aguardando a senha de nuvem.
    AwaitingPassword {
        hint: String,
    },
    /// QR exibido — aguardando escaneamento e confirmação no telefone.
    AwaitingQrScan,
    Connected,
    LoggedOut,
}

/// Mensagem nova normalizada para consumo das UIs.
#[derive(Clone, Debug)]
pub struct TgMessageEvent {
    /// `peer_key` canônico (`tg:user:N`, `tg:chat:N`, `tg:channel:N`).
    pub chat: String,
    /// Id numérico da mensagem no Telegram.
    pub msg_id: i32,
    /// Remetente como `peer_key`, quando identificável.
    pub sender: String,
    pub ts: i64,
    pub from_me: bool,
    pub text: Option<String>,
    /// Tipo normalizado da mensagem (`text`, `image`, `video`, `audio`, `sticker`, `document`, `media`).
    pub kind: String,
    /// Mensagem tem mídia — download sob demanda.
    pub has_media: bool,
}

/// Eventos emitidos pelo cliente.
#[derive(Clone, Debug)]
pub enum TgEvent {
    StateChanged(TgState),
    /// Token de login por QR — renderizar `tg://login?token=...`.
    QrToken(String),
    Message(TgMessageEvent),
    /// Mensagem editada em um chat.
    MessageEdited {
        chat: String,
        msg_id: i32,
        body: String,
    },
    /// Mensagens apagadas em um chat.
    MessagesDeleted {
        chat: String,
        ids: Vec<i32>,
    },
    /// Chat marcado como lido/alterado — recarregar lista.
    ChatInvalidated,
    /// Foto de perfil baixada em disco.
    AvatarReady {
        chat: String,
        path: String,
    },
    /// Conta autorizada: login concluído com sucesso.
    Authorized {
        user_id: i64,
        username: Option<String>,
        display_name: Option<String>,
    },
    LoggedOut,
}

pub(crate) struct Shared {
    pub store: Arc<Store>,
    pub media_dir: PathBuf,
    pub api_id: i32,
    pub api_hash: String,
    pub conn: tokio::sync::Mutex<Option<Arc<Connection>>>,
    pub connect_mu: tokio::sync::Mutex<()>,
    pub state: StdRwLock<TgState>,
    pub events: broadcast::Sender<TgEvent>,
    pub phone_flow: std::sync::Mutex<Option<crate::auth::PhoneFlow>>,
    pub qr_notify: tokio::sync::Notify,
}

/// Cliente Telegram de uma conta.
pub struct TgClient {
    shared: Arc<Shared>,
}

impl Clone for TgClient {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl TgClient {
    /// Cria o cliente. `media_dir` é explícito por conta — nunca compartilhe
    /// entre contas, ou mídia e avatares vazam de uma para outra.
    pub fn new(
        store: Arc<Store>,
        media_dir: PathBuf,
        api_id: i32,
        api_hash: String,
    ) -> Result<Self> {
        let (events, _) = broadcast::channel(512);
        let has_auth = !store.tg_dc_auths()?.is_empty();
        let state = if has_auth {
            TgState::Disconnected
        } else {
            TgState::AwaitingPhone
        };
        Ok(Self {
            shared: Arc::new(Shared {
                store,
                media_dir,
                api_id,
                api_hash,
                conn: tokio::sync::Mutex::new(None),
                connect_mu: tokio::sync::Mutex::new(()),
                state: StdRwLock::new(state),
                events,
                phone_flow: std::sync::Mutex::new(None),
                qr_notify: tokio::sync::Notify::new(),
            }),
        })
    }

    pub fn events(&self) -> broadcast::Receiver<TgEvent> {
        self.shared.events.subscribe()
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Conexão primária ativa, se houver.
    pub(crate) async fn connection(&self) -> Option<Arc<Connection>> {
        self.shared.conn.lock().await.clone()
    }

    pub(crate) fn phone_flow_ref(&self) -> &std::sync::Mutex<Option<crate::auth::PhoneFlow>> {
        &self.shared.phone_flow
    }

    pub(crate) fn emit(&self, event: TgEvent) {
        let _ = self.shared.events.send(event);
    }

    #[must_use]
    pub fn state(&self) -> TgState {
        self.shared
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn store(&self) -> &Arc<Store> {
        &self.shared.store
    }

    pub(crate) fn set_state(&self, state: TgState) {
        *self
            .shared
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.clone();
        let _ = self.shared.events.send(TgEvent::StateChanged(state));
    }

    /// Conecta ao DC casa da conta (ou bootstrap) e passa a receber updates.
    pub async fn connect(&self) -> Result<()> {
        let _connect_guard = self.shared.connect_mu.lock().await;
        if self.shared.conn.lock().await.is_some() {
            return Ok(());
        }
        self.set_state(TgState::Connecting);
        // DC casa gravado na sessão; sem sessão, bootstrap pelo DC2
        let home_dc = self
            .shared
            .store
            .tg_session()?
            .map(|s| s.dc)
            .filter(|dc| *dc > 0)
            .unwrap_or(2);
        let cred = self.load_credential(home_dc)?;
        match Connection::connect(home_dc, cred.as_ref()).await {
            Ok((conn, cred)) => {
                self.save_credential(&cred)?;
                let conn = Arc::new(conn);
                self.spawn_update_pump(&conn);
                *self.shared.conn.lock().await = Some(Arc::clone(&conn));
                // negocia a camada da api — falha aqui significa sessão quebrada
                if let Err(e) = self.handshake_api_layer().await {
                    tracing::warn!(%e, "initConnection falhou");
                    let old = self.shared.conn.lock().await.take();
                    if let Some(c) = old {
                        c.shutdown();
                    }
                    self.set_state(TgState::Disconnected);
                    return Err(e);
                }
                // se a conta já tem sessão autorizada, connected; senão aguarda login
                let authorized = self
                    .shared
                    .store
                    .tg_session()?
                    .and_then(|s| s.user_id)
                    .is_some();
                self.set_state(if authorized {
                    TgState::Connected
                } else {
                    TgState::AwaitingPhone
                });
                if authorized {
                    let this = self.clone();
                    tokio::spawn(async move {
                        if let Err(e) = this.sync_dialogs().await {
                            tracing::warn!(%e, "sync inicial de diálogos falhou");
                        }
                    });
                }
                Ok(())
            }
            Err(e) => {
                self.set_state(TgState::Disconnected);
                Err(e)
            }
        }
    }

    fn load_credential(&self, dc: i32) -> Result<Option<DcCredential>> {
        let Some(stored) = self.shared.store.tg_dc_auth(dc)? else {
            return Ok(None);
        };
        let key: [u8; 256] = stored
            .auth_key
            .as_slice()
            .try_into()
            .map_err(|_| TgError::Internal("auth_key corrompida no store".into()))?;
        Ok(Some(DcCredential {
            dc,
            auth_key: key,
            server_salt: stored.server_salt,
            time_offset: i64::from(stored.time_offset),
        }))
    }

    fn save_credential(&self, cred: &DcCredential) -> Result<()> {
        self.shared.store.save_tg_dc_auth(&rz_store::TgDcAuth {
            dc: cred.dc,
            auth_key: cred.auth_key.to_vec(),
            server_salt: cred.server_salt,
            time_offset: i32::try_from(cred.time_offset).unwrap_or(0),
        })?;
        Ok(())
    }

    /// Despacha updates recebidos para o processador e reemite quedas.
    fn spawn_update_pump(&self, conn: &Arc<Connection>) {
        let mut rx = conn.events();
        let weak_conn = Arc::downgrade(conn);
        let this = self.clone();
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                match ev {
                    ConnEvent::Updates(obj) => {
                        this.handle_updates(&obj);
                    }
                    ConnEvent::Disconnected => {
                        {
                            let mut guard = this.shared.conn.lock().await;
                            let same = guard
                                .as_ref()
                                .zip(weak_conn.upgrade())
                                .is_some_and(|(cur, dead)| Arc::ptr_eq(cur, &dead));
                            if same {
                                if let Some(dead) = guard.take() {
                                    dead.shutdown();
                                }
                            }
                        }
                        this.on_connection_lost();
                        return;
                    }
                }
            }
        });
    }

    /// Conexão caiu: agenda reconexão com backoff — DCs do Telegram oscilam
    /// e a sessão/autorização sobrevivem no store, então reconectar é o
    /// comportamento esperado, não desistir.
    fn on_connection_lost(&self) {
        // evita reconexão dupla se já estamos reconectando/conectados
        let current = self.state();
        if current == TgState::LoggedOut {
            return;
        }
        self.set_state(TgState::Disconnected);
        let this = self.clone();
        tokio::spawn(async move {
            let mut backoff = std::time::Duration::from_secs(2);
            for _ in 0..10 {
                // se outra tarefa já reconectou, encerra
                if this.connection().await.is_some() {
                    return;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(std::time::Duration::from_secs(64));
                match this.reconnect_inner().await {
                    Ok(()) => return,
                    Err(e) => {
                        tracing::debug!(%e, "reconexão falhou — nova tentativa");
                    }
                }
            }
        });
    }

    /// Reconexão interna: igual a `connect()`, mas sem no-op prematuro.
    async fn reconnect_inner(&self) -> Result<()> {
        {
            let mut guard = self.shared.conn.lock().await;
            if guard.is_some() {
                return Ok(());
            }
            // marca placeholder para corridas — connect() completa o resto
            *guard = None;
        }
        self.connect().await
    }

    /// Processa um objeto de updates — implementação completa em updates.rs.
    fn handle_updates(&self, obj: &rz_tl::Object) {
        crate::updates::process(self, obj);
    }

    /// Invoca RPC na conexão primária, tratando migração de DC (exceto `FILE_MIGRATE`,
    /// que deve ser atendida em conexão efêmera sem alterar o DC primário).
    pub(crate) async fn invoke(&self, query: &rz_tl::Object) -> Result<rz_tl::Object> {
        let conn = {
            let guard = self.shared.conn.lock().await;
            guard.clone().ok_or(TgError::Disconnected)?
        };
        match conn.invoke(query).await {
            Err(TgError::Rpc {
                migrate_dc: Some(new_dc),
                ref message,
                ..
            }) if !message.starts_with("FILE_MIGRATE_") => {
                tracing::info!(dc = new_dc, "migração de DC pedida pelo servidor");
                self.migrate(new_dc).await?;
                let conn = {
                    let guard = self.shared.conn.lock().await;
                    guard.clone().ok_or(TgError::Disconnected)?
                };
                conn.invoke(query).await
            }
            other => other,
        }
    }

    /// Executa uma RPC em um DC específico (ex.: `upload.getFile` após `FILE_MIGRATE`),
    /// sem tocar na conexão primária nem em `sess.dc`.
    pub(crate) async fn invoke_on_dc(
        &self,
        dc: i32,
        query: &rz_tl::Object,
    ) -> Result<rz_tl::Object> {
        let primary = self.connection().await;
        if let Some(ref conn) = primary {
            if conn.dc == dc {
                return conn.invoke(query).await;
            }
        }
        let exported = self.export_authorization_if_needed(dc).await?;
        let cred = self.load_credential(dc)?;
        let (conn, cred) = Connection::connect(dc, cred.as_ref()).await?;
        self.save_credential(&cred)?;
        let init_q =
            rz_tl::api::init_query(self.shared.api_id, rz_tl::Object::new("help.getConfig"));
        let init_res = conn.invoke(&init_q).await;
        if let Err(e) = init_res {
            conn.shutdown();
            return Err(e);
        }
        if let Some((id, bytes)) = exported {
            let import_q = rz_tl::Object::new("auth.importAuthorization")
                .field("id", id)
                .field("bytes", bytes);
            if let Err(e) = conn.invoke(&import_q).await {
                conn.shutdown();
                return Err(e);
            }
        }
        let res = conn.invoke(query).await;
        conn.shutdown();
        res
    }

    async fn export_authorization_if_needed(
        &self,
        target_dc: i32,
    ) -> Result<Option<(i64, Vec<u8>)>> {
        let authorized = self
            .shared
            .store
            .tg_session()?
            .and_then(|s| s.user_id)
            .is_some();
        if !authorized {
            return Ok(None);
        }
        let Some(old_conn) = self.connection().await else {
            return Ok(None);
        };
        if old_conn.dc == target_dc {
            return Ok(None);
        }
        let exp_q = rz_tl::Object::new("auth.exportAuthorization").field("dc_id", target_dc);
        let exported = old_conn.invoke(&exp_q).await?;
        let id = exported.get_i64("id").unwrap_or(0);
        let bytes = exported.get_bytes("bytes").unwrap_or(&[]).to_vec();
        Ok(Some((id, bytes)))
    }

    /// Reconecta a conexão primária em outro DC (exporta/importa autorização
    /// quando já existe sessão autorizada e negocia `initConnection`).
    pub(crate) async fn migrate(&self, new_dc: i32) -> Result<()> {
        let exported = self.export_authorization_if_needed(new_dc).await?;
        let old = self.shared.conn.lock().await.take();
        if let Some(conn) = old {
            conn.shutdown();
        }
        let cred = self.load_credential(new_dc)?;
        let (conn, cred) = Connection::connect(new_dc, cred.as_ref()).await?;
        self.save_credential(&cred)?;
        let conn = Arc::new(conn);
        self.spawn_update_pump(&conn);
        *self.shared.conn.lock().await = Some(Arc::clone(&conn));
        let init_q =
            rz_tl::api::init_query(self.shared.api_id, rz_tl::Object::new("help.getNearestDc"));
        conn.invoke(&init_q).await?;
        if let Some((id, bytes)) = exported {
            let import_q = rz_tl::Object::new("auth.importAuthorization")
                .field("id", id)
                .field("bytes", bytes);
            conn.invoke(&import_q).await?;
        }
        let mut sess = self.shared.store.tg_session()?.unwrap_or_default();
        sess.dc = new_dc;
        self.shared.store.save_tg_session(&sess)?;
        Ok(())
    }

    /// Desconecta mantendo a sessão autorizada.
    pub async fn disconnect(&self) {
        let conn = self.shared.conn.lock().await.take();
        if let Some(conn) = conn {
            conn.shutdown();
        }
        self.set_state(TgState::Disconnected);
    }
}
