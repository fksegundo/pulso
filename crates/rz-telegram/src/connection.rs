//! Conexão `MTProto` com um DC: handshake de auth key, sessão cifrada,
//! despacho de RPCs por `msg_id`, acks e keepalive.
//!
//! Os codecs sans-io do `rz-mtproto` transformam bytes; este módulo é quem
//! move bytes no socket e carrega o relógio.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use rz_mtproto::handshake::{AuthKeyResult, DhGenOutcome, Handshake};
use rz_mtproto::session::{decode_container, decode_plain_message, encode_plain_message, Session};
use rz_mtproto::transport::{
    encode_frame, init_transport, FrameDecoder, Obfuscated2, TransportKind, TransportPacket,
};
use rz_tl::mtproto::{
    BAD_MSG_NOTIFICATION_ID, BAD_SERVER_SALT_ID, MSGS_ACK_ID, MSG_CONTAINER_ID,
    NEW_SESSION_CREATED_ID, PONG_ID, RPC_RESULT_ID,
};
use rz_tl::{decode_object, encode_object, Object};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::dcs::dc_addr;
use crate::error::{Result, TgError};

const PING_INTERVAL: Duration = Duration::from_secs(60);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Frames maiores que 4 MiB indicam dessincronia de framing, não tráfego real.
const MAX_FRAME: usize = 4 * 1024 * 1024;

type WaiterEntry = (oneshot::Sender<Result<Object>>, Arc<AtomicI64>);

struct InflightGuard {
    shared: Arc<Shared>,
    msg_id: Arc<AtomicI64>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let id = self.msg_id.load(Ordering::Acquire);
        self.shared
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        self.shared
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }
}

/// Eventos entregues pela conexão à camada de cliente.
#[derive(Clone, Debug)]
pub enum ConnEvent {
    /// Objeto `updates`/`updatesCombined`/`updateShort*` decodificado.
    Updates(Object),
    /// Socket morreu ou o servidor encerrou.
    Disconnected,
}

struct Shared {
    session: tokio::sync::Mutex<Session>,
    waiters: StdMutex<HashMap<i64, WaiterEntry>>,
    /// Payloads TL em voo, para reenvio em `bad_server_salt` / `bad_msg_notification`.
    inflight: StdMutex<HashMap<i64, Vec<u8>>>,
    pending_acks: StdMutex<Vec<i64>>,
    time_offset: AtomicI64,
    outbox: mpsc::UnboundedSender<Vec<u8>>,
}

fn local_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Hora do servidor em ms: relógio local + offset aprendido dos `msg_ids`.
fn server_time_ms(shared: &Shared) -> i64 {
    local_unix_ms() + shared.time_offset.load(Ordering::Relaxed) * 1000
}

/// Credencial de um DC, persistida no store entre execuções.
#[derive(Clone)]
pub struct DcCredential {
    pub dc: i32,
    pub auth_key: [u8; 256],
    pub server_salt: i64,
    pub time_offset: i64,
}

impl std::fmt::Debug for DcCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DcCredential")
            .field("dc", &self.dc)
            .field("server_salt", &self.server_salt)
            .field("time_offset", &self.time_offset)
            .field("auth_key", &"<redacted>")
            .finish()
    }
}

/// Conexão cifrada ativa com um DC.
pub struct Connection {
    shared: Arc<Shared>,
    events_tx: broadcast::Sender<ConnEvent>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// DC ao qual esta conexão está ligada.
    pub dc: i32,
}

impl Connection {
    /// Abre TCP obfuscado para o DC; roda o handshake de auth key quando
    /// `auth` é `None` e devolve a credencial (nova ou reutilizada).
    pub async fn connect(dc: i32, auth: Option<&DcCredential>) -> Result<(Self, DcCredential)> {
        let addr = dc_addr(dc).ok_or_else(|| TgError::Internal(format!("dc {dc} desconhecido")))?;
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| TgError::RpcTimeout)??;
        stream.set_nodelay(true)?;
        let init = init_transport(TransportKind::Abridged, true)?;
        let mut obf = init.obfuscation;
        let (mut rd, mut wr) = stream.into_split();
        // bytes iniciais do transporte: tag do abridged embutida no payload
        // de obfuscação — vão em claro por definição do protocolo
        wr.write_all(&init.bytes).await?;

        let (auth_key, salt, time_offset) = if let Some(cred) = auth {
            (cred.auth_key, cred.server_salt, cred.time_offset)
        } else {
            let result = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                drive_handshake(dc, &mut rd, &mut wr, &mut obf),
            )
            .await
            .map_err(|_| TgError::RpcTimeout)??;
            let key: [u8; 256] = *result.auth_key;
            (key, result.server_salt, result.time_offset)
        };

        let session_id = {
            let mut b = [0u8; 8];
            getrandom::fill(&mut b).map_err(|_| TgError::Internal("rng".into()))?;
            i64::from_le_bytes(b)
        };
        let session = Session::new(auth_key, salt, session_id);
        let (events_tx, _) = broadcast::channel(256);
        let (outbox_tx, outbox_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            session: tokio::sync::Mutex::new(session),
            waiters: StdMutex::new(HashMap::new()),
            inflight: StdMutex::new(HashMap::new()),
            pending_acks: StdMutex::new(Vec::new()),
            time_offset: AtomicI64::new(time_offset),
            outbox: outbox_tx,
        });
        let mut conn = Self {
            shared: Arc::clone(&shared),
            events_tx,
            tasks: Vec::new(),
            dc,
        };
        conn.tasks.push(tokio::spawn(io_loop(
            rd,
            wr,
            obf,
            outbox_rx,
            Arc::clone(&shared),
            conn.events_tx.clone(),
        )));
        conn.tasks
            .push(tokio::spawn(ack_flusher(Arc::clone(&shared))));
        conn.tasks.push(tokio::spawn(keepalive(shared)));
        let cred = DcCredential {
            dc,
            auth_key,
            server_salt: salt,
            time_offset,
        };
        Ok((conn, cred))
    }

    /// Inscreve-se nos eventos da conexão (updates e quedas).
    pub fn events(&self) -> broadcast::Receiver<ConnEvent> {
        self.events_tx.subscribe()
    }

    /// Invoca uma RPC e aguarda o resultado desembrulhado (gzip transparente).
    pub async fn invoke(&self, query: &Object) -> Result<Object> {
        let schema = rz_tl::schema_ref();
        let payload = encode_object(schema, query)?;
        let packet = {
            let mut session = self.shared.session.lock().await;
            let now = server_time_ms(&self.shared);
            session.encrypt(&payload, true, now)?
        };
        let (tx, rx) = oneshot::channel();
        let tracked_id = Arc::new(AtomicI64::new(packet.msg_id));
        let _guard = InflightGuard {
            shared: Arc::clone(&self.shared),
            msg_id: Arc::clone(&tracked_id),
        };
        self.shared
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(packet.msg_id, (tx, tracked_id));
        self.shared
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(packet.msg_id, payload);
        self.shared
            .outbox
            .send(packet.bytes)
            .map_err(|_| TgError::Disconnected)?;
        match tokio::time::timeout(RPC_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(TgError::Disconnected),
            Err(_) => Err(TgError::RpcTimeout),
        }
    }

    /// Envia mensagem de serviço sem esperar resposta (ack, ping manual).
    pub async fn send_service(&self, obj: &Object, content_related: bool) -> Result<i64> {
        let schema = rz_tl::schema_ref();
        let payload = encode_object(schema, obj)?;
        let packet = {
            let mut session = self.shared.session.lock().await;
            let now = server_time_ms(&self.shared);
            session.encrypt(&payload, content_related, now)?
        };
        self.shared
            .outbox
            .send(packet.bytes)
            .map_err(|_| TgError::Disconnected)?;
        Ok(packet.msg_id)
    }

    /// Hora do servidor segundo esta conexão — usada em timestamps locais.
    pub fn server_unix_time(&self) -> i64 {
        local_unix_ms() / 1000 + self.shared.time_offset.load(Ordering::Relaxed)
    }

    /// Encerra as tarefas da conexão.
    pub fn shutdown(&self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Handshake plaintext (executado antes de existir sessão cifrada)
// ---------------------------------------------------------------------------

struct PlainIo<'a> {
    rd: &'a mut OwnedReadHalf,
    wr: &'a mut OwnedWriteHalf,
    obf: &'a mut Option<Obfuscated2>,
    decoder: FrameDecoder,
}

impl PlainIo<'_> {
    async fn roundtrip(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        let msg_id = (local_unix_ms() / 1000) << 32;
        let plain = encode_plain_message(payload, msg_id);
        let frame = encode_frame(TransportKind::Abridged, &plain, false)?;
        let mut frame = frame;
        if let Some(o) = self.obf.as_mut() {
            frame = o.encrypt(&frame);
        }
        self.wr.write_all(&frame).await?;
        let mut buf = [0u8; 8192];
        loop {
            while let Some(packet) = self.decoder.next_packet()? {
                if let TransportPacket::Payload(bytes) = packet {
                    if let Ok((_, payload)) = decode_plain_message(&bytes) {
                        return Ok(payload);
                    }
                }
            }
            let n = self.rd.read(&mut buf).await?;
            if n == 0 {
                return Err(TgError::Disconnected);
            }
            let mut data = buf[..n].to_vec();
            if let Some(o) = self.obf.as_mut() {
                o.decrypt(&mut data);
            }
            self.decoder.feed(&data);
        }
    }
}

async fn drive_handshake(
    dc: i32,
    rd: &mut OwnedReadHalf,
    wr: &mut OwnedWriteHalf,
    obf: &mut Option<Obfuscated2>,
) -> Result<AuthKeyResult> {
    let mut io = PlainIo {
        rd,
        wr,
        obf,
        decoder: FrameDecoder::new(TransportKind::Abridged),
    };
    let mut hs = Handshake::new(dc)?;

    let payload = hs.start()?;
    let response = io.roundtrip(&payload).await?;
    let payload = hs.handle_res_pq(&response)?;

    let response = io.roundtrip(&payload).await?;
    let client_time = local_unix_ms() / 1000;
    let mut payload = hs.handle_server_dh(&response, client_time)?;

    for _ in 0..5 {
        let response = io.roundtrip(&payload).await?;
        match hs.handle_dh_gen(&response)? {
            DhGenOutcome::Done(result) => return Ok(*result),
            DhGenOutcome::RetryNeeded => {
                payload = hs.retry_payload()?;
            }
        }
    }
    Err(TgError::Internal(
        "handshake excedeu tentativas de dh_gen_retry".into(),
    ))
}

// ---------------------------------------------------------------------------
// Loop de IO cifrado
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn fail_all_waiters(shared: &Shared) {
    let drained: Vec<_> = shared
        .waiters
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
        .collect();
    for (_, (tx, _)) in drained {
        let _ = tx.send(Err(TgError::Disconnected));
    }
    shared
        .inflight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

async fn io_loop(
    mut rd: OwnedReadHalf,
    mut wr: OwnedWriteHalf,
    mut obf: Option<Obfuscated2>,
    mut outbox: mpsc::UnboundedReceiver<Vec<u8>>,
    shared: Arc<Shared>,
    events: broadcast::Sender<ConnEvent>,
) {
    let mut decoder = FrameDecoder::new(TransportKind::Abridged);
    let mut buf = vec![0u8; 16384];
    loop {
        tokio::select! {
            read = rd.read(&mut buf) => {
                match read {
                    Ok(0) | Err(_) => {
                        fail_all_waiters(&shared);
                        let _ = events.send(ConnEvent::Disconnected);
                        return;
                    }
                    Ok(n) => {
                        let mut data = buf[..n].to_vec();
                        if let Some(o) = obf.as_mut() {
                            o.decrypt(&mut data);
                        }
                        decoder.feed(&data);
                        loop {
                            match decoder.next_packet() {
                                Ok(Some(TransportPacket::Payload(bytes))) => {
                                    if bytes.len() > MAX_FRAME {
                                        tracing::warn!(len = bytes.len(), "frame gigante — dessincronia");
                                        fail_all_waiters(&shared);
                                        let _ = events.send(ConnEvent::Disconnected);
                                        return;
                                    }
                                    handle_packet(&bytes, &shared, &events).await;
                                }
                                Ok(Some(_)) => {}
                                Ok(None) => break,
                                Err(_) => {
                                    fail_all_waiters(&shared);
                                    let _ = events.send(ConnEvent::Disconnected);
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            out = outbox.recv() => {
                let Some(bytes) = out else {
                    fail_all_waiters(&shared);
                    return;
                };
                let Ok(frame) = encode_frame(TransportKind::Abridged, &bytes, false) else {
                    continue;
                };
                let mut frame = frame;
                if let Some(o) = obf.as_mut() {
                    frame = o.encrypt(&frame);
                }
                if wr.write_all(&frame).await.is_err() {
                    fail_all_waiters(&shared);
                    let _ = events.send(ConnEvent::Disconnected);
                    return;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Classificação das mensagens recebidas
// ---------------------------------------------------------------------------

async fn handle_packet(bytes: &[u8], shared: &Arc<Shared>, events: &broadcast::Sender<ConnEvent>) {
    let plain = {
        let session = shared.session.lock().await;
        match session.decrypt(bytes) {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(%e, "mensagem indecifrável descartada");
                return;
            }
        }
    };
    process_message(&plain.payload, plain.msg_id, plain.seq_no, shared, events).await;
}

/// Processa mensagem decifrada; containers recursam nos filhos. A recursão
/// exige boxing explícito porque o tamanho do futuro não é conhecido.
fn process_message<'a>(
    payload: &'a [u8],
    msg_id: i64,
    seq_no: i32,
    shared: &'a Arc<Shared>,
    events: &'a broadcast::Sender<ConnEvent>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        // content-related (seq ímpar) exige ack — inclusive rpc_result e updates
        if seq_no % 2 == 1 {
            shared
                .pending_acks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(msg_id);
        }
        // sincroniza relógio: msg_id >> 32 é o unix time do servidor
        let server_unix = msg_id >> 32;
        if server_unix > 1_600_000_000 {
            let local_unix = local_unix_ms() / 1000;
            shared
                .time_offset
                .store(server_unix - local_unix, Ordering::Relaxed);
        }
        if payload.len() < 4 {
            return;
        }
        let id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        if id == MSG_CONTAINER_ID {
            if let Ok(entries) = decode_container(payload) {
                for entry in entries {
                    process_message(&entry.body, entry.msg_id, entry.seq_no, shared, events).await;
                }
            }
        } else if id == RPC_RESULT_ID {
            handle_rpc_result(payload, shared);
        } else if id == MSGS_ACK_ID || id == PONG_ID {
            // acks e pongs não precisam de tratamento — o ping é keepalive puro
        } else if id == NEW_SESSION_CREATED_ID {
            // ctor(4) + first_msg_id(8) + unique_id(8) + server_salt(8)
            if payload.len() >= 28 {
                let salt = i64::from_le_bytes([
                    payload[20],
                    payload[21],
                    payload[22],
                    payload[23],
                    payload[24],
                    payload[25],
                    payload[26],
                    payload[27],
                ]);
                shared.session.lock().await.server_salt = salt;
            }
        } else if id == BAD_SERVER_SALT_ID {
            handle_bad_server_salt(payload, shared).await;
        } else if id == BAD_MSG_NOTIFICATION_ID {
            // layout: ctor(4) + bad_msg_id(8) + bad_msg_seqno(4) + error_code(4) = 20 bytes
            if payload.len() >= 20 {
                let bad_msg_id = i64::from_le_bytes([
                    payload[4],
                    payload[5],
                    payload[6],
                    payload[7],
                    payload[8],
                    payload[9],
                    payload[10],
                    payload[11],
                ]);
                let code = i32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
                if code == 16 || code == 17 {
                    tracing::info!(
                        code,
                        "bad_msg corrigido pelo resync de relógio — reenviando"
                    );
                    resend_inflight(bad_msg_id, None, shared).await;
                } else {
                    tracing::warn!(code, "bad_msg_notification persistente");
                }
            }
        } else {
            let schema = rz_tl::schema_ref();
            match decode_object(schema, payload) {
                Ok(obj) if is_updates(&obj.name) => {
                    let _ = events.send(ConnEvent::Updates(obj));
                }
                Ok(obj) => {
                    tracing::debug!(name = %obj.name, "objeto solto ignorado");
                }
                Err(e) => {
                    tracing::debug!(%e, ctor = format_args!("{id:#x}"), "objeto desconhecido descartado");
                }
            }
        }
    })
}

fn is_updates(name: &str) -> bool {
    matches!(
        name,
        "updates"
            | "updatesCombined"
            | "updateShort"
            | "updateShortMessage"
            | "updateShortChatMessage"
            | "updateShortSentMessage"
            | "updatesTooLong"
    )
}

/// `rpc_result`: constructor + `req_msg_id`(8) + objeto de resultado.
fn handle_rpc_result(payload: &[u8], shared: &Arc<Shared>) {
    if payload.len() < 12 {
        return;
    }
    let req_msg_id = i64::from_le_bytes([
        payload[4],
        payload[5],
        payload[6],
        payload[7],
        payload[8],
        payload[9],
        payload[10],
        payload[11],
    ]);
    let schema = rz_tl::schema_ref();
    let result = match decode_object(schema, &payload[12..]) {
        Ok(obj) => {
            if obj.name == "rpc_error" {
                let code = obj.get_i32("error_code").unwrap_or(0);
                let message = obj.get_str("error_message").unwrap_or("").to_string();
                Err(TgError::from_rpc(code, message))
            } else {
                Ok(obj)
            }
        }
        Err(e) => Err(TgError::Tl(e)),
    };
    let waiter = shared
        .waiters
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&req_msg_id);
    if let Some((tx, _)) = waiter {
        let _ = tx.send(result);
    }
}

/// `bad_server_salt`: adota o salt novo e reenvia a mensagem afetada com
/// `msg_id` fresco, migrando o waiter para o id novo.
/// Layout TL: `ctor(4) + bad_msg_id(8) + bad_msg_seqno(4) + error_code(4) + new_server_salt(8)` = 28 bytes.
async fn handle_bad_server_salt(payload: &[u8], shared: &Arc<Shared>) {
    if payload.len() < 28 {
        return;
    }
    let bad_msg_id = i64::from_le_bytes([
        payload[4],
        payload[5],
        payload[6],
        payload[7],
        payload[8],
        payload[9],
        payload[10],
        payload[11],
    ]);
    let new_salt = i64::from_le_bytes([
        payload[20],
        payload[21],
        payload[22],
        payload[23],
        payload[24],
        payload[25],
        payload[26],
        payload[27],
    ]);
    resend_inflight(bad_msg_id, Some(new_salt), shared).await;
}

async fn resend_inflight(bad_msg_id: i64, new_salt: Option<i64>, shared: &Arc<Shared>) {
    let original = shared
        .inflight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&bad_msg_id);
    let Some(payload_bytes) = original else {
        if let Some(salt) = new_salt {
            shared.session.lock().await.server_salt = salt;
        }
        return;
    };
    let waiter = shared
        .waiters
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&bad_msg_id);
    let packet = {
        let mut session = shared.session.lock().await;
        if let Some(salt) = new_salt {
            session.server_salt = salt;
        }
        let now = server_time_ms(shared);
        match session.encrypt(&payload_bytes, true, now) {
            Ok(p) => p,
            Err(_) => return,
        }
    };
    if let Some((tx, tracked_id)) = waiter {
        tracked_id.store(packet.msg_id, Ordering::Release);
        shared
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(packet.msg_id, (tx, tracked_id));
    }
    shared
        .inflight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(packet.msg_id, payload_bytes);
    let _ = shared.outbox.send(packet.bytes);
}

// ---------------------------------------------------------------------------
// Tarefas de fundo
// ---------------------------------------------------------------------------

async fn ack_flusher(shared: Arc<Shared>) {
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let batch: Vec<i64> = {
            let mut pending = shared
                .pending_acks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *pending)
        };
        if batch.is_empty() {
            continue;
        }
        let obj = rz_tl::mtproto::msgs_ack(batch);
        let schema = rz_tl::schema_ref();
        let Ok(payload) = encode_object(schema, &obj) else {
            continue;
        };
        let packet = {
            let mut session = shared.session.lock().await;
            let now = server_time_ms(&shared);
            match session.encrypt(&payload, false, now) {
                Ok(p) => p,
                Err(_) => continue,
            }
        };
        let _ = shared.outbox.send(packet.bytes);
    }
}

async fn keepalive(shared: Arc<Shared>) {
    loop {
        tokio::time::sleep(PING_INTERVAL).await;
        let ping_id = {
            let mut b = [0u8; 8];
            if getrandom::fill(&mut b).is_err() {
                continue;
            }
            i64::from_le_bytes(b)
        };
        // 90s de disconnect_delay dá margem além do intervalo do ping
        let obj = rz_tl::mtproto::ping_delay_disconnect(ping_id, 90);
        let schema = rz_tl::schema_ref();
        let Ok(payload) = encode_object(schema, &obj) else {
            continue;
        };
        let packet = {
            let mut session = shared.session.lock().await;
            let now = server_time_ms(&shared);
            match session.encrypt(&payload, true, now) {
                Ok(p) => p,
                Err(_) => continue,
            }
        };
        if shared.outbox.send(packet.bytes).is_err() {
            return;
        }
    }
}
