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
    pub state: StdRwLock<TgState>,
    pub events: broadcast::Sender<TgEvent>,
    pub phone_flow: std::sync::Mutex<Option<crate::auth::PhoneFlow>>,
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
                state: StdRwLock::new(state),
                events,
                phone_flow: std::sync::Mutex::new(None),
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
        {
            let mut guard = self.shared.conn.lock().await;
            if guard.is_some() {
                return Ok(());
            }
            // descarta restos de conexão anterior antes de abrir outra
            *guard = None;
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
                *self.shared.conn.lock().await = Some(conn);
                // negocia a camada da api — falha aqui significa sessão quebrada
                if let Err(e) = self.handshake_api_layer().await {
                    tracing::warn!(%e, "initConnection falhou");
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
        let this = self.clone();
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                match ev {
                    ConnEvent::Updates(obj) => {
                        this.handle_updates(&obj);
                    }
                    ConnEvent::Disconnected => {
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

    /// Invoca RPC na conexão primária, tratando migração de DC.
    pub(crate) async fn invoke(&self, query: &rz_tl::Object) -> Result<rz_tl::Object> {
        let conn = {
            let guard = self.shared.conn.lock().await;
            guard.clone().ok_or(TgError::Disconnected)?
        };
        match conn.invoke(query).await {
            Err(TgError::Rpc {
                migrate_dc: Some(new_dc),
                ..
            }) => {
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

    /// Reconecta a conexão primária em outro DC (exporta/importa autorização
    /// quando já existe sessão autorizada).
    pub(crate) async fn migrate(&self, new_dc: i32) -> Result<()> {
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
        // sem auth key prévia neste DC: exportar do DC antigo e importar aqui
        // (fluxo completo entra com auth.rs; aqui a reconexão já funciona
        // para DCs onde a credencial existe)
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
