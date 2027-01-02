//! Cliente `WhatsApp` Web multidevice.
//!
//! Arquitetura: uma task de escrita possui a cifra de saída (o contador AES-GCM
//! exige ordem total), uma task de leitura descriptografa e despacha nós, e o
//! despachante acorda IQs pendentes ou processa mensagens em tasks separadas.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
pub mod appstate;
pub mod avatar;
mod error;
mod handshake;
pub mod history;
mod media;
mod message;
mod pairing;
pub mod prekey;
mod socket;

pub use error::{ClientError, Result};
pub use rz_binary::Jid;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use futures_util::{SinkExt as _, StreamExt as _};
use rz_binary::{Node, NodeValue};
use rz_noise::NoiseCiphers;
use rz_store::{Device, Store};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::handshake::Handshake;
use crate::socket::{connect_ws, encode_frame, exchange_handshake, FrameReader};

/// Nome exibido nas telas "aparelhos conectados" — aparece como navegador
/// desktop genérico para reduzir atrito de pareamento.
pub const OS_NAME: &str = "Pulso";

/// Eventos emitidos pelo cliente para a interface.
#[derive(Clone, Debug)]
pub enum Event {
    /// Mensagem revogada ("apagar para todos")
    MessageRevoked { chat: String, msg_id: String },
    /// Sync de appstate concluída — nomes e metadados atualizados
    AppStateSynced,
    /// Reação aplicada/removida numa mensagem
    Reaction {
        chat: String,
        target_msg_id: String,
        sender: String,
        emoji: String,
    },
    /// Mensagem editada
    MessageEdited {
        chat: String,
        msg_id: String,
        new_body: String,
    },
    /// Novo código QR disponível — renderizar imediatamente, expira rápido.
    QrCode(String),
    /// Pareamento confirmado pelo telefone.
    PairSuccess { jid: String },
    /// Falha no pareamento.
    PairError(String),
    /// Autenticado com credenciais existentes.
    Connected,
    /// A conexão caiu; o cliente tentará reconectar se estiver habilitado.
    Disconnected { reason: String },
    /// Sessão revogada — é preciso parear de novo.
    LoggedOut,
    /// Mensagem recebida e descriptografada.
    Message(Box<message::IncomingMessage>),
    /// Mensagem que não conseguimos descriptografar.
    Undecryptable(Box<message::UndecryptableInfo>),
    /// Recibo de leitura/entrega recebido.
    Receipt {
        chat: String,
        id: String,
        receipt_type: String,
    },
    /// Informação de presença digitando/online.
    Presence {
        chat: String,
        sender: String,
        state: String,
    },
    /// Histórico sincronizado (resumo importado).
    HistorySyncProgress { chunk: u32, total: u32 },
    /// Erro fatal de stream.
    StreamError(String),
    /// Prévia da sincronização offline (quantas coisas vão chegar).
    OfflineSyncPreview {
        total: i32,
        messages: i32,
        receipts: i32,
        notifications: i32,
    },
    /// Sincronização offline concluída.
    OfflineSyncCompleted { count: i32 },
    /// Alguém pediu reenvio de uma mensagem nossa (retry receipt).
    RetryRequest {
        chat: String,
        sender: String,
        id: String,
        count: u32,
    },
    /// Download de mídia concluído — arquivo disponível em disco.
    MediaReady {
        chat: String,
        id: String,
        path: String,
    },
    /// Foto de perfil de um chat baixada — arquivo disponível em disco.
    AvatarReady { chat: String, path: String },
    /// A chave de identidade Signal de um dispositivo mudou (auto-trust).
    IdentityChanged { address: String },
}

struct WriteCmd(Vec<u8>);

pub(crate) struct Shared {
    store: Arc<Store>,
    auto_reconnect: AtomicBool,
    device: StdRwLock<Device>,
    write_tx: StdMutex<Option<mpsc::Sender<WriteCmd>>>,
    waiters: StdMutex<HashMap<String, oneshot::Sender<Node>>>,
    events: broadcast::Sender<Event>,
    unique_id: StdMutex<String>,
    counter: AtomicU64,
    session_locks: StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    media_conn: StdMutex<Option<media::MediaConn>>,
    reconnect_tx: mpsc::UnboundedSender<()>,
    reconnect_rx: StdMutex<Option<mpsc::UnboundedReceiver<()>>>,
    qr_rotator: StdMutex<Option<tokio::task::AbortHandle>>,
    logged_in: AtomicBool,
    expect_disconnect: AtomicBool,
    os_name: String,
    server_time_offset: std::sync::atomic::AtomicI64,
    last_ref_at: StdMutex<Option<std::time::Instant>>,
    retry_counts: StdMutex<HashMap<String, u32>>,
    auto_download_media: AtomicBool,
    require_full_sync: AtomicBool,
    media_dir: std::path::PathBuf,
}

pub struct Client {
    shared: Arc<Shared>,
    shutdown: StdMutex<Option<tokio::sync::watch::Sender<bool>>>,
}

impl Clone for Client {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            shutdown: StdMutex::new(
                self.shutdown
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
        }
    }
}

fn generate_unique_id() -> String {
    let mut bytes = [0u8; 2];
    #[allow(clippy::expect_used)]
    getrandom::fill(&mut bytes).expect("rng");
    let id = u16::from_be_bytes(bytes);
    format!("{id}.")
}

impl Client {
    pub fn new(store: Arc<Store>, media_dir: std::path::PathBuf) -> Result<Self> {
        let device = store.device()?.unwrap_or_else(Device::generate);
        if store.device()?.is_none() {
            store.save_device(&device)?;
        }
        let (events, _) = broadcast::channel(256);
        let (reconnect_tx, reconnect_rx) = mpsc::unbounded_channel::<()>();
        let client = Self {
            shared: Arc::new(Shared {
                store,
                device: StdRwLock::new(device),
                write_tx: StdMutex::new(None),
                waiters: StdMutex::new(HashMap::new()),
                events,
                unique_id: StdMutex::new(generate_unique_id()),
                counter: AtomicU64::new(0),
                session_locks: StdMutex::new(HashMap::new()),
                media_conn: StdMutex::new(None),
                logged_in: AtomicBool::new(false),
                expect_disconnect: AtomicBool::new(false),
                os_name: OS_NAME.into(),
                server_time_offset: std::sync::atomic::AtomicI64::new(0),
                auto_reconnect: AtomicBool::new(true),
                reconnect_tx,
                reconnect_rx: StdMutex::new(Some(reconnect_rx)),
                qr_rotator: StdMutex::new(None),
                last_ref_at: StdMutex::new(None),
                retry_counts: StdMutex::new(HashMap::new()),
                auto_download_media: AtomicBool::new(true),
                require_full_sync: AtomicBool::new(true),
                media_dir,
            }),
            shutdown: StdMutex::new(None),
        };
        // driver de reconexão: quando instanciado dentro de runtime nasce já;
        // fora (thread do Slint) fica guardado e nasce no primeiro connect()
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let rx = client
                .shared
                .reconnect_rx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(rx) = rx {
                let shared = Arc::clone(&client.shared);
                handle.spawn(reconnect_driver(shared, rx));
            }
        }
        Ok(client)
    }

    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.shared.events.subscribe()
    }

    pub fn set_auto_download_media(&self, enabled: bool) {
        self.shared
            .auto_download_media
            .store(enabled, Ordering::Relaxed);
    }

    pub fn auto_download_media(&self) -> bool {
        self.shared.auto_download_media.load(Ordering::Relaxed)
    }

    pub fn device(&self) -> Device {
        self.shared
            .device
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn is_paired(&self) -> bool {
        self.device().jid.is_some()
    }

    pub fn is_logged_in(&self) -> bool {
        self.shared.logged_in.load(Ordering::Relaxed)
    }

    /// Diretório de mídia explícito desta conta/instância.
    pub fn media_dir(&self) -> &std::path::Path {
        &self.shared.media_dir
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.shared.store
    }

    fn next_request_id(&self) -> String {
        let unique = self
            .shared
            .unique_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let n = self.shared.counter.fetch_add(1, Ordering::Relaxed);
        format!("{unique}{n}")
    }

    pub(crate) fn session_lock(&self, address: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .shared
            .session_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks
            .entry(address.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub(crate) fn emit(&self, event: Event) {
        let _ = self.shared.events.send(event);
    }

    pub(crate) fn update_device(&self, f: impl FnOnce(&mut Device)) -> Result<()> {
        {
            let mut device = self
                .shared
                .device
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            f(&mut device);
            self.shared.store.save_device(&device)?;
        }
        Ok(())
    }

    /// Conecta ao servidor e executa o handshake Noise.
    ///
    /// Se o dispositivo está pareado, faz login; senão entra em modo de
    /// pareamento e o servidor enviará refs de QR.
    /// Controla se o primeiro pareamento pede sincronização completa de histórico.
    pub fn set_require_full_sync(&self, enabled: bool) {
        self.shared
            .require_full_sync
            .store(enabled, Ordering::Relaxed);
    }

    pub async fn connect(&self) -> Result<()> {
        // garante o driver de reconexão caso Client::new tenha rodado fora de runtime
        let rx = self
            .shared
            .reconnect_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(rx) = rx {
            let shared = Arc::clone(&self.shared);
            tokio::spawn(reconnect_driver(shared, rx));
        }
        self.connect_inner().await
    }

    async fn connect_inner(&self) -> Result<()> {
        // desliga sessão anterior se houver
        self.disconnect_now();

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        *self
            .shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shutdown_tx.clone());

        let mut stream = connect_ws().await?;
        let device = self.device();
        let paired = device.jid.is_some();
        let payload = if paired {
            handshake::login_payload(&device)?
        } else {
            let full_sync = self.shared.require_full_sync.load(Ordering::Relaxed);
            handshake::registration_payload(&device, &self.shared.os_name, full_sync)
        };

        let hs = Handshake::new();
        let hello = hs.client_hello();
        // primeiro frame leva o cabeçalho WA junto
        let first = encode_frame(&hello, true);
        let mut reader = FrameReader::default();
        let response = exchange_handshake(&mut stream, first, &mut reader).await?;
        let output = hs.process_server_hello(&response, &device, &payload)?;
        // segundo frame já vai sem o cabeçalho
        stream
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                encode_frame(&output.client_finish_frame, false).into(),
            ))
            .await?;

        // divide o socket e inicia as tasks de leitura/escrita
        let (ws_write, ws_read) = stream.split();
        let NoiseCiphers { write, read } = output.ciphers;

        let (write_tx, write_rx) = mpsc::channel::<WriteCmd>(256);
        *self
            .shared
            .write_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(write_tx);

        let (node_tx, node_rx) = mpsc::channel::<Node>(256);

        tokio::spawn(write_task(
            ws_write,
            write,
            write_rx,
            shutdown_rx.clone(),
            shutdown_tx.clone(),
        ));
        tokio::spawn(read_task(
            ws_read,
            read,
            reader,
            node_tx,
            Arc::clone(&self.shared),
            shutdown_rx.clone(),
        ));
        tokio::spawn(dispatch_task(
            self.clone_shared(),
            node_rx,
            shutdown_rx.clone(),
        ));
        tokio::spawn(keepalive_task(self.clone_shared(), shutdown_rx));
        Ok(())
    }

    fn clone_shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    /// Desconecta sem emitir evento — uso interno antes de reconectar.
    fn disconnect_now(&self) {
        let tx = self
            .shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(tx) = tx {
            let _ = tx.send(true);
        }
        *self
            .shared
            .write_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Desconecta de propósito: `expect_disconnect` impede que o fim das
    /// tasks seja tratado como queda — sem isso o driver de reconexão
    /// religava a sessão segundos depois do disconnect.
    pub fn disconnect(&self) {
        self.shared.expect_disconnect.store(true, Ordering::Relaxed);
        self.disconnect_now();
        self.shared.logged_in.store(false, Ordering::Relaxed);
        self.emit(Event::Disconnected {
            reason: "desconectado pelo usuário".into(),
        });
    }

    /// Envia um nó cru cifrado no socket.
    pub(crate) async fn send_node(&self, node: &Node) -> Result<()> {
        let data = rz_binary::marshal(node)?;
        let tx = {
            let guard = self
                .shared
                .write_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone().ok_or(ClientError::NotConnected)?
        };
        tx.send(WriteCmd(data))
            .await
            .map_err(|_| ClientError::SocketClosed)?;
        Ok(())
    }

    /// Envia uma info query e espera a resposta com mesmo id.
    pub async fn send_iq(
        &self,
        xmlns: &str,
        iq_type: &str,
        to: &Jid,
        content: Vec<Node>,
    ) -> Result<Node> {
        let id = self.next_request_id();
        self.send_iq_with_id(&id, xmlns, iq_type, to, content).await
    }

    pub(crate) async fn send_iq_with_id(
        &self,
        id: &str,
        xmlns: &str,
        iq_type: &str,
        to: &Jid,
        content: Vec<Node>,
    ) -> Result<Node> {
        self.send_iq_full(id, xmlns, iq_type, to, None, content)
            .await
    }

    /// Versão completa com target opcional — exigido por namespaces como
    /// w:profile:picture, onde o alvo vai num atributo do próprio iq.
    pub(crate) async fn send_iq_full(
        &self,
        id: &str,
        xmlns: &str,
        iq_type: &str,
        to: &Jid,
        target: Option<&Jid>,
        content: Vec<Node>,
    ) -> Result<Node> {
        let (tx, rx) = oneshot::channel();
        self.shared
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_string(), tx);
        let mut node = Node::new("iq")
            .attr("id", id)
            .attr("xmlns", xmlns)
            .attr("type", iq_type)
            .attr("to", NodeValue::Jid(to.clone()));
        if let Some(t) = target {
            node = node.attr("target", NodeValue::Jid(t.clone()));
        }
        let node = node.children(content);
        tracing::debug!("iq enviada id={id} xmlns={xmlns}: {node:?}");
        if let Err(e) = self.send_node(&node).await {
            self.shared
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(id);
            return Err(e);
        }
        let response = tokio::time::timeout(std::time::Duration::from_secs(30), rx)
            .await
            .map_err(|_| ClientError::Timeout)?
            .map_err(|_| ClientError::SocketClosed)?;
        // erros de IQ chegam com type=error
        if response.attr_string("type").as_deref() == Some("error") {
            tracing::debug!("iq erro completa: {response:?}");
            let err = response.get_child("error");
            return Err(ClientError::IqError {
                code: err
                    .and_then(|e| e.attr_string("code"))
                    .unwrap_or_else(|| "?".into()),
                text: err.and_then(|e| e.attr_string("text")).unwrap_or_default(),
            });
        }
        Ok(response)
    }
}

/// Driver de reconexão: recebe sinais do read loop e reconecta com backoff.
/// Refs de QR chegam continuamente na mesma conexão; a renovação só acontece
/// como fallback quando os refs param de chegar (sessão de pareamento morta).
async fn reconnect_driver(shared: Arc<Shared>, mut rx: mpsc::UnboundedReceiver<()>) {
    let mut backoff = 3u64;
    let mut rotation = tokio::time::interval(std::time::Duration::from_secs(75));
    rotation.tick().await; // primeira marcação imediata é descartada
    loop {
        tokio::select! {
            msg = rx.recv() => {
                if msg.is_none() {
                    return;
                }
                if shared.write_tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some() {
                    continue; // já reconectado
                }
                tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                tracing::info!("tentando reconectar…");
                let client = Client::from_shared(Arc::clone(&shared));
                match client.connect_inner().await {
                    Ok(()) => backoff = 3,
                    Err(e) => {
                        tracing::warn!("reconexão falhou: {e}");
                        backoff = (backoff * 2).min(60);
                        let _ = shared.reconnect_tx.send(());
                    }
                }
            }
            _ = rotation.tick() => {
                // sem rotação proativa: o servidor empurra refs novos de QR
                // continuamente na mesma conexão; derrubar a sessão invalida
                // um scan em andamento. a rotação fica como fallback muito
                // mais longo caso os refs sequem (sessão de pareamento morta).
                let paired = shared
                    .device
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .jid
                    .is_some();
                if paired {
                    continue;
                }
                let stale_secs = shared
                    .last_ref_at
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(9999);
                if stale_secs > 150
                    && shared.write_tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
                {
                    tracing::info!("refs de QR secaram há {stale_secs}s — renovando conexão");
                    let client = Client::from_shared(Arc::clone(&shared));
                    match client.connect_inner().await {
                        Ok(()) => backoff = 3,
                        Err(e) => tracing::warn!("renovação de QR falhou: {e}"),
                    }
                }
            }
        }
    }
}

// ---------- tasks internas ----------

async fn write_task(
    mut ws: futures_util::stream::SplitSink<
        socket::WsStream,
        tokio_tungstenite::tungstenite::Message,
    >,
    mut cipher: rz_noise::FrameCipher,
    mut rx: mpsc::Receiver<WriteCmd>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) {
    use futures_util::SinkExt;
    loop {
        tokio::select! {
            cmd = rx.recv() => {
                let Some(WriteCmd(data)) = cmd else { break };
                let Ok(encrypted) = cipher.encrypt(&data) else { break };
                let frame = encode_frame(&encrypted, false);
                if let Err(e) = ws.send(tokio_tungstenite::tungstenite::Message::Binary(frame.into())).await {
                    tracing::warn!("write task: erro ao enviar: {e}");
                    break;
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { break; }
            }
        }
    }
    // write morreu: a conexão não serve mais — derruba o read para o caminho
    // de morte único sinalizar a reconexão
    tracing::warn!("write task encerrada — derrubando read");
    let _ = shutdown_tx.send(true);
}

async fn read_task(
    mut ws: futures_util::stream::SplitStream<socket::WsStream>,
    mut cipher: rz_noise::FrameCipher,
    mut reader: FrameReader,
    nodes: mpsc::Sender<Node>,
    shared: Arc<Shared>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    use futures_util::StreamExt;
    loop {
        tokio::select! {
            message = ws.next() => {
                let message = match message {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => {
                        tracing::warn!("read task: erro de websocket: {e}");
                        break;
                    }
                    None => {
                        tracing::warn!("read task: websocket encerrado pelo servidor");
                        break;
                    }
                };
                let data = match message {
                    tokio_tungstenite::tungstenite::Message::Binary(b) => b,
                    tokio_tungstenite::tungstenite::Message::Ping(_) => {
                        tracing::trace!("ws ping");
                        continue;
                    }
                    tokio_tungstenite::tungstenite::Message::Pong(_) => continue,
                    tokio_tungstenite::tungstenite::Message::Close(f) => {
                        tracing::warn!("read task: close frame: {f:?}");
                        break;
                    }
                    other => {
                        tracing::debug!("ws frame não-binário: {other:?}");
                        continue;
                    }
                };
                for frame in reader.feed(&data) {
                    let plain = match cipher.decrypt(&frame) {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::warn!("falha AEAD no frame de {} bytes: {e} — dessincronia fatal", frame.len());
                            break;
                        }
                    };
                    let node = (|| -> Result<Node> {
                        let unpacked = rz_binary::unpack(&plain)?;
                        Ok(rz_binary::unmarshal(&unpacked)?)
                    })();
                    match node {
                        Ok(node) => {
                            if nodes.send(node).await.is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            tracing::warn!("nó binário inválido: {e}");
                        }
                    }
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { return; }
            }
        }
    }
    // conexão morreu
    shared.logged_in.store(false, Ordering::Relaxed);
    *shared
        .write_tx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let expected = shared.expect_disconnect.swap(false, Ordering::Relaxed);
    if !expected {
        let _ = shared.events.send(Event::Disconnected {
            reason: "conexão encerrada".into(),
        });
        if shared.auto_reconnect.load(Ordering::Relaxed) {
            let _ = shared.reconnect_tx.send(());
        }
    }
    // acorda todos os waiters com falha
    shared
        .waiters
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

async fn dispatch_task(
    shared: Arc<Shared>,
    mut nodes: mpsc::Receiver<Node>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            node = nodes.recv() => {
                let Some(node) = node else { return };
                dispatch_node(&shared, node);
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { return; }
            }
        }
    }
}

fn wake_waiter(shared: &Shared, node: &Node) -> bool {
    let Some(id) = node.attr_string("id") else {
        return false;
    };
    if node.tag != "iq" && node.tag != "ack" {
        return false;
    }
    let tx = shared
        .waiters
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&id);
    tx.is_some_and(|tx| {
        let _ = tx.send(node.clone());
        true
    })
}

fn dispatch_node(shared: &Arc<Shared>, node: Node) {
    tracing::debug!("nó recebido: {} {:?}", node.tag, node.attrs);
    // respostas de IQ acordam waiters primeiro
    if wake_waiter(shared, &node) {
        return;
    }
    match node.tag.as_str() {
        "success" => {
            shared.logged_in.store(true, Ordering::Relaxed);
            let lid = node.attr_string("lid");
            let t = node.attr_string("t");
            if let Some(t) = t.and_then(|t| t.parse::<i64>().ok()) {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                shared.server_time_offset.store(t - now, Ordering::Relaxed);
            }
            if let Some(lid) = lid {
                let _ = crate::update_device_lid(shared, &lid);
            }
            let _ = shared.events.send(Event::Connected);
            let shared2 = Arc::clone(shared);
            tokio::spawn(async move {
                post_login_tasks(shared2).await;
            });
        }
        "stream:error" => {
            let text = node.child_nodes().first().map(|c| c.tag.clone());
            let conflict = node.get_child("conflict");
            let ctype = conflict.and_then(|c| c.attr_string("type"));
            let code = node.attr_string("code");
            if code.as_deref() == Some("401")
                || matches!(ctype.as_deref(), Some("replaced" | "device_removed"))
            {
                let _ = shared.events.send(Event::LoggedOut);
            } else {
                let _ = shared.events.send(Event::StreamError(
                    text.unwrap_or_else(|| format!("código {code:?}")),
                ));
            }
        }
        "xmlstreamend" => {
            let _ = shared.events.send(Event::Disconnected {
                reason: "xmlstreamend".into(),
            });
        }
        "failure" => {
            tracing::warn!("failure do servidor: {node:?}");
            let _ = shared.events.send(Event::StreamError(format!(
                "failure: {:?}",
                node.attr_string("reason")
                    .unwrap_or_else(|| node.tag.clone())
            )));
        }
        "iq" => {
            handle_iq(shared, node);
        }
        "message" | "status" => {
            let shared2 = Arc::clone(shared);
            tokio::spawn(async move {
                message::handle_message_node(shared2, node).await;
            });
        }
        "receipt" => {
            // a conversa na forma canônica sem device — o from dos recibos
            // pode vir com sufixo de dispositivo e nunca casaria a conversa
            let chat = node
                .attr_jid("from")
                .map(|j| {
                    let client = Client::from_shared(Arc::clone(shared));
                    crate::message::canonical_chat_jid(&client, &j)
                })
                .unwrap_or_default();
            let id = node.attr_string("id").unwrap_or_default();
            let receipt_type = node
                .attr_string("type")
                .unwrap_or_else(|| "delivery".into());
            if receipt_type == "retry" {
                // alguém não conseguiu descriptografar mensagem nossa.
                // ack imediato é obrigatório; o reenvio usa a sessão nova
                // que o retry estabelece via prekey embutida
                let count = node
                    .get_child("retry")
                    .and_then(|r| r.attr_string("count"))
                    .and_then(|c| c.parse().ok())
                    .unwrap_or(1);
                let sender = node
                    .attr_string("participant")
                    .unwrap_or_else(|| chat.clone());
                let shared2 = Arc::clone(shared);
                let node_clone = node.clone();
                tokio::spawn(async move {
                    let client = Client::from_shared(shared2);
                    crate::message::handle_incoming_retry(&client, &node_clone).await;
                });
                let _ = shared.events.send(Event::RetryRequest {
                    chat,
                    sender,
                    id,
                    count,
                });
            } else {
                // atualiza o status das mensagens no banco — os ticks da UI
                let status = match receipt_type.as_str() {
                    "read" => Some("read"),
                    "played" => Some("played"),
                    "delivery" | "" => Some("delivered"),
                    _ => None,
                };
                if let Some(status) = status {
                    let rcpt_ts = node
                        .attr_string("t")
                        .and_then(|t| t.parse::<i64>().ok())
                        .unwrap_or_else(|| {
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| d.as_secs() as i64)
                        });
                    let ts_str = rcpt_ts.to_string();
                    let _ = shared.store.message_set_status(&id, status);
                    let _ = shared
                        .store
                        .kv_set(&format!("rcpt:{status}:{id}"), ts_str.as_bytes());
                    // recibos com <list> cobrem várias mensagens de uma vez
                    if let Some(list) = node.get_child("list") {
                        for item in list.child_nodes() {
                            if let Some(item_id) = item.attr_string("id") {
                                let _ = shared.store.message_set_status(&item_id, status);
                                let _ = shared
                                    .store
                                    .kv_set(&format!("rcpt:{status}:{item_id}"), ts_str.as_bytes());
                            }
                        }
                    }
                }
                let _ = shared.events.send(Event::Receipt {
                    chat,
                    id,
                    receipt_type,
                });
                // recibos também precisam de ack simples
                let shared2 = Arc::clone(shared);
                let node_clone = node.clone();
                tokio::spawn(async move {
                    let client = Client::from_shared(shared2);
                    crate::message::send_node_ack(&client, &node_clone).await;
                });
            }
        }
        "presence" | "chatstate" => {
            // canônico sem device — como as conversas são indexadas
            let chat = node.attr_jid("from").map_or_else(
                || node.attr_string("from").unwrap_or_default(),
                |j| {
                    let client = Client::from_shared(Arc::clone(shared));
                    crate::message::canonical_chat_jid(&client, &j)
                },
            );
            let sender = node
                .attr_string("participant")
                .unwrap_or_else(|| chat.clone());
            // chatstate traz <composing>/<paused> como filhos (composing
            // pode ter media=audio — é gravação de voz); presence traz o
            // tipo no atributo: available/unavailable
            let state = if node.tag == "presence" {
                node.attr_string("type").unwrap_or_else(|| "unknown".into())
            } else {
                let first = node.child_nodes().first();
                match first {
                    Some(c)
                        if c.tag == "composing"
                            && c.attr_string("media").as_deref() == Some("audio") =>
                    {
                        "recording".into()
                    }
                    Some(c) => c.tag.clone(),
                    None => "unknown".into(),
                }
            };
            let _ = shared.events.send(Event::Presence {
                chat,
                sender,
                state,
            });
        }
        "ib" => {
            for child in node.child_nodes() {
                match child.tag.as_str() {
                    "offline_preview" => {
                        let geti = |k: &str| {
                            child
                                .attr_string(k)
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(0)
                        };
                        let _ = shared.events.send(Event::OfflineSyncPreview {
                            total: geti("count"),
                            messages: geti("message"),
                            receipts: geti("receipt"),
                            notifications: geti("notification"),
                        });
                    }
                    "offline" => {
                        let count = child
                            .attr_string("count")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0);
                        let _ = shared.events.send(Event::OfflineSyncCompleted { count });
                    }
                    _ => {}
                }
            }
        }
        "notification" => {
            let ntype = node.attr_string("type").unwrap_or_default();
            tracing::debug!("notification: {ntype}");
            // notificações também precisam de ack — sem ele o servidor
            // reentrega a cada reconexão
            {
                let shared_ack = Arc::clone(shared);
                let node_ack = node.clone();
                tokio::spawn(async move {
                    let client = Client::from_shared(shared_ack);
                    crate::message::send_node_ack(&client, &node_ack).await;
                });
            }
            // eventos de grupo: criação, entrada/saída de participantes,
            // mudança de assunto. invalida o cache e rebusca metadados —
            // é o que faz a conversa aparecer quando adicionam a gente.
            // privacy_token: o servidor emite um trusted-contact token
            // quando o contato interage com a gente — a prova anti-spam
            // que precisa ir em toda DM de saída. sem isso o servidor
            // aceita a mensagem no ack e descarta sem entregar
            if ntype == "privacy_token" {
                if let Some(tokens_node) = node.get_child("tokens") {
                    let sender = node.attr_string("from").unwrap_or_default();
                    let sender_user = sender.split('@').next().unwrap_or(&sender).to_string();
                    for token_node in tokens_node.child_nodes() {
                        if token_node.tag != "token" {
                            continue;
                        }
                        if token_node.attr_string("type").as_deref() != Some("trusted_contact") {
                            continue;
                        }
                        if let Some(bytes) = token_node.content_bytes() {
                            let ts: i64 = token_node
                                .attr_string("t")
                                .and_then(|t| t.parse().ok())
                                .unwrap_or(0);
                            tracing::info!(
                                "privacy token de {sender_user} capturado ({} bytes)",
                                bytes.len()
                            );
                            let _ = shared
                                .store
                                .kv_set(&format!("tctoken:{sender_user}"), bytes);
                            let _ = shared.store.kv_set(
                                &format!("tctoken_ts:{sender_user}"),
                                ts.to_string().as_bytes(),
                            );
                        }
                    }
                }
            }
            if ntype == "w:gp2" {
                if let Some(from) = node.attr_string("from") {
                    if let Ok(group_jid) = from.parse::<Jid>() {
                        let _ = shared.store.kv_delete(&format!("groupmeta:{group_jid}"));
                        let shared2 = Arc::clone(shared);
                        tokio::spawn(async move {
                            let client = Client::from_shared(shared2);
                            // reusa o fluxo de subject — cria/atualiza o chat
                            crate::message::refresh_group_meta(&client, &group_jid).await;
                        });
                    }
                }
            }
        }
        "ack" => {
            tracing::debug!("ack: {:?}", node.attr_string("class"));
        }
        "call" | "enc_rekey_retry" => {
            tracing::debug!("ignorando {} por ora", node.tag);
        }
        other => {
            if node.attr_string("offline").is_some() && node.attr_string("id").is_some() {
                tracing::warn!(
                    tag = other,
                    attrs = ?node.attrs,
                    "nó offline não tratado — enviando ack para não travar a fila"
                );
                let shared2 = Arc::clone(shared);
                let node_clone = node.clone();
                tokio::spawn(async move {
                    let client = Client::from_shared(shared2);
                    crate::message::send_node_ack(&client, &node_clone).await;
                });
            } else {
                tracing::debug!("nó não tratado: {other}");
            }
        }
    }
}

fn handle_iq(shared: &Arc<Shared>, node: Node) {
    let child = match node.child_nodes().first() {
        Some(c) => c.clone(),
        None => return,
    };
    match child.tag.as_str() {
        "pair-device" => {
            // WhatsApp envia até 6 refs no mesmo pair-device: o 1º vale 60s e
            // os seguintes valem 20s cada em sequência. Emitir todos de uma vez
            // fazia a UI pular direto para o último (inválido/expirado).
            let refs: Vec<Vec<u8>> = child
                .child_nodes()
                .iter()
                .filter(|n| n.tag == "ref")
                .filter_map(|n| n.content_bytes().map(<[u8]>::to_vec))
                .collect();
            if !refs.is_empty() {
                let prev = shared
                    .qr_rotator
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(prev) = prev {
                    prev.abort();
                }
                let shared_qr = Arc::clone(shared);
                let handle = tokio::spawn(async move {
                    for (idx, bytes) in refs.into_iter().enumerate() {
                        let paired = shared_qr
                            .device
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .jid
                            .is_some();
                        if paired {
                            return;
                        }
                        *shared_qr
                            .last_ref_at
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(std::time::Instant::now());
                        let qr = pairing::make_qr_data(&shared_qr, &bytes);
                        let _ = shared_qr.events.send(Event::QrCode(qr));
                        let wait_secs = if idx == 0 { 60 } else { 20 };
                        tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
                        if shared_qr
                            .write_tx
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_none()
                        {
                            return;
                        }
                    }
                });
                *shared
                    .qr_rotator
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(handle.abort_handle());
            }
            // confirma recebimento do pair-device
            let shared2 = Arc::clone(shared);
            let id = node.attr_string("id");
            let from = node.attr_string("from");
            tokio::spawn(async move {
                if let (Some(id), Some(from)) = (id, from) {
                    let client = Client::from_shared(shared2);
                    let ack = Node::new("iq")
                        .attr("to", NodeValue::Jid(jid_or_default(&from)))
                        .attr("id", id)
                        .attr("type", "result");
                    let _ = client.send_node(&ack).await;
                }
            });
        }
        "pair-success" => {
            let prev = shared
                .qr_rotator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(prev) = prev {
                prev.abort();
            }
            let shared2 = Arc::clone(shared);
            tokio::spawn(async move {
                let client = Client::from_shared(shared2);
                if let Err(e) = pairing::handle_pair_success(&client, &node, &child).await {
                    client.emit(Event::PairError(e.to_string()));
                }
                // o servidor encerra a conexão de pareamento logo em seguida;
                // a morte do read loop aciona a reconexão automática, que já
                // entra com as credenciais salvas (login payload)
            });
        }
        other => {
            tracing::debug!("iq não tratado: {other}");
        }
    }
}

fn jid_or_default(s: &str) -> Jid {
    s.parse()
        .unwrap_or_else(|_| Jid::new("", rz_binary::SERVER_USER))
}

fn update_device_lid(shared: &Arc<Shared>, lid: &str) -> Result<()> {
    let mut device = shared
        .device
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    device.lid = Some(lid.to_string());
    shared.store.save_device(&device)?;
    Ok(())
}

impl Client {
    fn from_shared(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            shutdown: StdMutex::new(None),
        }
    }
}

/// Rotinas pós-login: ativa entrega em tempo real, presença online e upload
/// de prekeys se necessário.
async fn post_login_tasks(shared: Arc<Shared>) {
    let client = Client::from_shared(shared);
    // ativa entrega em tempo real primeiro para não atrasar mensagens/recibos
    // caso o check de prekeys demore
    let server = Jid::new("", rz_binary::SERVER_USER);
    match client
        .send_iq("passive", "set", &server, vec![Node::new("active")])
        .await
    {
        Ok(_) => {
            tracing::info!(
                jid = ?client.device().jid,
                "sessão ativa no servidor (passive=false)"
            );
        }
        Err(e) => tracing::warn!(jid = ?client.device().jid, "falha ao ativar: {e}"),
    }
    // presença online — sem isso outros clientes não sabem que existimos
    // e recibos/presença deles não chegam. o pushname próprio é o que o
    // telefone nos mostrou nas cópias DSM
    if client.store().kv_get("pushname").ok().flatten().is_none() {
        let dev = client.device();
        let candidates = [dev.jid.as_deref(), dev.lid.as_deref()];
        'found: for raw in candidates.into_iter().flatten() {
            let user = raw
                .split('@')
                .next()
                .unwrap_or("")
                .split(':')
                .next()
                .unwrap_or("");
            if user.is_empty() {
                continue;
            }
            if let Ok(Some(name)) = client.store().pushname(user) {
                if !name.trim().is_empty() {
                    let _ = client.store().kv_set("pushname", name.trim().as_bytes());
                    break 'found;
                }
            }
        }
    }
    if let Err(e) = crate::message::send_presence(&client, true).await {
        tracing::warn!("falha ao enviar presença: {e}");
    }
    if let Err(e) = prekey::ensure_prekeys_uploaded(&client).await {
        tracing::warn!("falha no upload de prekeys: {e}");
    }
    // sincroniza canais do WhatsApp (@newsletter) seguidos pela conta
    let client_nl = client.clone();
    tokio::spawn(async move {
        sync_subscribed_newsletters(&client_nl).await;
    });
    // appstate sync: contatos, pins, mutes. o telefone pode demorar horas
    // para responder ao pedido de chaves (tela apagada, doze etc.) — o loop
    // persiste até conseguir, com backoff crescente. depois de sincronizado,
    // roda a cada hora para captar mudanças incrementais.
    let client2 = client.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(8)).await;
        let mut delay = 90u64;
        loop {
            let done = crate::appstate::initial_sync(&client2).await;
            if done {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            } else {
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                delay = (delay * 2).min(1800);
            }
        }
    });
}

/// Busca canais do `WhatsApp` (`@newsletter`) em que a conta está inscrita via
/// GraphQL `w:mex` (`xwa2_newsletter_subscribed`, `whatsmeow/newsletter.go`).
async fn sync_subscribed_newsletters(client: &Client) {
    let server = Jid::new("", rz_binary::SERVER_USER);
    let query = Node::new("query")
        .attr("query_id", "6388546374527196")
        .bytes(br#"{"variables":{}}"#.to_vec());
    let Ok(resp) = client.send_iq("w:mex", "get", &server, vec![query]).await else {
        return;
    };
    let Some(bytes) = resp
        .get_child("result")
        .and_then(Node::content_bytes)
        .or_else(|| resp.content_bytes())
    else {
        return;
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return;
    };
    let Some(list) = val
        .get("data")
        .and_then(|d| d.get("xwa2_newsletter_subscribed"))
        .and_then(serde_json::Value::as_array)
    else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.as_secs() as i64);
    let mut synced = 0usize;
    for item in list {
        let Some(id) = item.get("id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !id.ends_with("@newsletter") {
            continue;
        }
        let name = item
            .get("thread_metadata")
            .and_then(|m| m.get("name"))
            .and_then(|n| n.get("text"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let ts = item
            .get("thread_metadata")
            .and_then(|m| m.get("creation_time"))
            .and_then(serde_json::Value::as_str)
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(now);
        let role = item
            .get("viewer_metadata")
            .and_then(|m| m.get("role"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("SUBSCRIBER");
        let read_only = !matches!(role, "OWNER" | "ADMIN");
        let _ = client.store().set_chat_read_only(id, read_only);
        let _ = client.store().upsert_chat(id, name, ts);
        synced += 1;
        // Busca as mensagens recentes do canal em background para não abrir zerado
        let c_hist = client.clone();
        let id_owned = id.to_string();
        tokio::spawn(async move {
            let _ = c_hist.fetch_newsletter_messages(&id_owned, 20).await;
        });
    }
    if synced > 0 {
        tracing::info!(
            count = synced,
            "canais WhatsApp (@newsletter) sincronizados"
        );
    }
}

impl Client {
    /// Busca mensagens históricas de um canal do `WhatsApp` (`@newsletter`) via
    /// IQ `xmlns="newsletter"` (`GetNewsletterMessages` do `whatsmeow/newsletter.go`).
    pub async fn fetch_newsletter_messages(
        &self,
        newsletter_jid: &str,
        count: u32,
    ) -> Result<usize> {
        if !newsletter_jid.ends_with("@newsletter") {
            return Ok(0);
        }
        let server = Jid::new("", rz_binary::SERVER_USER);
        let req = Node::new("messages")
            .attr("type", "jid")
            .attr("jid", newsletter_jid)
            .attr("count", count.clamp(1, 100).to_string());
        let resp = self
            .send_iq("newsletter", "get", &server, vec![req])
            .await?;
        let Some(messages_node) = resp.get_child("messages") else {
            return Ok(0);
        };
        let mut loaded = 0usize;
        for msg_node in messages_node.child_nodes() {
            if msg_node.tag != "message" {
                continue;
            }
            let Some(pt) = msg_node
                .get_child("plaintext")
                .and_then(Node::content_bytes)
            else {
                continue;
            };
            let id = msg_node
                .attr_string("id")
                .or_else(|| msg_node.attr_string("server_id"))
                .unwrap_or_default();
            if id.is_empty() {
                continue;
            }
            let ts = msg_node
                .attr_string("t")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            if message::ingest_newsletter_message(self, newsletter_jid, &id, ts, pt, false)
                .unwrap_or(false)
            {
                loaded += 1;
            }
        }
        if loaded > 0 {
            tracing::info!(
                channel = newsletter_jid,
                count = loaded,
                "mensagens de canal WhatsApp carregadas"
            );
            self.emit(Event::AppStateSynced);
        }
        Ok(loaded)
    }
}

/// Keepalive: ping IQ a cada ~25s esperando resposta; se dois pings seguidos
/// falharem ou derem timeout (TCP half-open), derruba o canal para reconectar.
async fn keepalive_task(shared: Arc<Shared>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    let server = Jid::new("", rz_binary::SERVER_USER);
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(25));
    interval.tick().await;
    let mut consecutive_failures = 0u32;
    loop {
        tokio::select! {
            _ = interval.tick() => {
                if !shared.logged_in.load(Ordering::Relaxed)
                    && shared.write_tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_none()
                {
                    consecutive_failures = 0;
                    continue;
                }
                let client = Client::from_shared(Arc::clone(&shared));
                let ok = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    client.send_iq("w:p", "get", &server, vec![Node::new("ping")]),
                )
                .await
                .is_ok_and(|r| r.is_ok());
                if ok {
                    consecutive_failures = 0;
                } else {
                    consecutive_failures += 1;
                    tracing::warn!(
                        failures = consecutive_failures,
                        jid = ?client.device().jid,
                        "keepalive ping sem resposta"
                    );
                    if consecutive_failures >= 2 {
                        // fecha write_tx para o driver encerrar o socket morto e reconectar
                        *shared
                            .write_tx
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        return;
                    }
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { return; }
            }
        }
    }
}

/// Calcula um código numérico de segurança (Safety Number) de 60 dígitos.
///
/// Determinístico e simétrico (12 blocos de 5) a partir das identidades
/// pública local e remota, para verificação fora-de-banda contra MITM.
pub fn safety_number(local_identity: &[u8; 32], remote_identity: &[u8; 32]) -> String {
    use sha2::{Digest, Sha512};
    use std::fmt::Write as _;
    let fp = |key: &[u8; 32]| -> String {
        let mut hash = key.to_vec();
        for _ in 0..5200 {
            let mut h = Sha512::new();
            h.update(&hash);
            h.update(key);
            hash = h.finalize().to_vec();
        }
        let mut out = String::with_capacity(30);
        for chunk in hash.as_chunks::<5>().0.iter().take(6) {
            let val = ((u64::from(chunk[0]) << 32)
                | (u64::from(chunk[1]) << 24)
                | (u64::from(chunk[2]) << 16)
                | (u64::from(chunk[3]) << 8)
                | u64::from(chunk[4]))
                % 100_000;
            let _ = write!(out, "{val:05}");
        }
        out
    };
    let (a, b) = if local_identity <= remote_identity {
        (fp(local_identity), fp(remote_identity))
    } else {
        (fp(remote_identity), fp(local_identity))
    };
    let combined = format!("{a}{b}");
    combined
        .as_bytes()
        .chunks(5)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join(" ")
}

// reexportações úteis
pub use media::{download_media, upload_media, MediaType, UploadResult};

pub use message::{
    check_numbers, create_group, debug_download_media, download_sticker_audio_if_present,
    extract_mentioned_jids, group_invite_code, group_leave, group_members, group_revoke_invite,
    group_set_description, group_update_participants, issue_privacy_token,
    issue_privacy_token_forced, post_image_status, post_text_status, send_audio, send_contact,
    send_document, send_edit, send_gif, send_image, send_message, send_reaction, send_read_receipt,
    send_revoke, send_sticker, send_text, send_text_reply, send_typing, send_typing_state,
    send_video, set_group_subject, subscribe_presence, CheckedNumber, IncomingMessage,
};

#[cfg(test)]
mod security_tests {
    use super::*;

    #[test]
    fn safety_number_e_simetrico_e_60_digitos() {
        let a = [0x11u8; 32];
        let b = [0x22u8; 32];
        let n1 = safety_number(&a, &b);
        let n2 = safety_number(&b, &a);
        assert_eq!(n1, n2);
        let digits: String = n1.chars().filter(char::is_ascii_digit).collect();
        assert_eq!(digits.len(), 60);
    }

    #[test]
    fn build_media_url_bloqueia_ssrf() {
        assert!(media::build_media_url("mmg.whatsapp.net", "/v/t62.7118-24/abc").is_ok());
        assert!(media::build_media_url("mmg.whatsapp.net", "@evil.com/x").is_err());
        assert!(media::build_media_url("mmg.whatsapp.net", ".evil.com/x").is_err());
        assert!(media::build_media_url("mmg.whatsapp.net", "//evil.com/x").is_err());
        assert!(media::build_media_url("mmg.whatsapp.net", "/path\r\nHeader: x").is_err());
    }
}
