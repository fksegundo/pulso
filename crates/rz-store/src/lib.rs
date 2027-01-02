//! Persistência SQLite do Rustzap.
//!
//! Conteúdo sensível (chaves privadas) é gravado como blob opaco; a proteção
//! em repouso fica a cargo do sistema de arquivos do usuário — o banco fica
//! em diretório 0700 e nunca entra em logs.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use thiserror::Error;
use zeroize::Zeroizing;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("registro não encontrado")]
    NotFound,
    #[error("dado corrompido: {0}")]
    Corrupt(&'static str),
    #[error("io: {0}")]
    Io(std::io::Error),
    #[error("banco já em uso por outra instância (trava {0:?})")]
    Locked(std::path::PathBuf),
}

pub type Result<T> = std::result::Result<T, StoreError>;

const SCHEMA: &str = r"
CREATE TABLE IF NOT EXISTS device (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    jid TEXT,
    lid TEXT,
    registration_id INTEGER NOT NULL,
    identity_pub BLOB NOT NULL,
    identity_priv BLOB NOT NULL,
    spk_id INTEGER NOT NULL,
    spk_pub BLOB NOT NULL,
    spk_priv BLOB NOT NULL,
    spk_sig BLOB NOT NULL,
    noise_pub BLOB NOT NULL,
    noise_priv BLOB NOT NULL,
    adv_secret BLOB NOT NULL,
    account BLOB,
    business_name TEXT,
    platform TEXT,
    push_name TEXT
);
CREATE TABLE IF NOT EXISTS prekeys (
    id INTEGER PRIMARY KEY,
    pub BLOB NOT NULL,
    priv BLOB NOT NULL,
    uploaded INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS sessions (
    address TEXT PRIMARY KEY,
    record BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS identities (
    address TEXT PRIMARY KEY,
    key BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS sender_keys (
    group_id TEXT NOT NULL,
    sender TEXT NOT NULL,
    record BLOB NOT NULL,
    PRIMARY KEY (group_id, sender)
);
CREATE TABLE IF NOT EXISTS lid_map (
    pn TEXT PRIMARY KEY,
    lid TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_lid_map_lid ON lid_map(lid);
CREATE TABLE IF NOT EXISTS kv (
    key TEXT PRIMARY KEY,
    value BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS app_state_keys (
    key_id BLOB PRIMARY KEY,
    key_data BLOB NOT NULL,
    ts INTEGER NOT NULL,
    fingerprint BLOB
);
CREATE TABLE IF NOT EXISTS app_state_versions (
    name TEXT PRIMARY KEY,
    version INTEGER NOT NULL,
    hash BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS chats (
    jid TEXT PRIMARY KEY,
    name TEXT,
    last_ts INTEGER NOT NULL DEFAULT 0,
    unread INTEGER NOT NULL DEFAULT 0,
    archived INTEGER NOT NULL DEFAULT 0,
    pinned INTEGER NOT NULL DEFAULT 0,
    mute_until INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_chats_pinned_ts ON chats(pinned DESC, last_ts DESC);
CREATE TABLE IF NOT EXISTS messages (
    chat_jid TEXT NOT NULL,
    msg_id TEXT NOT NULL,
    sender TEXT NOT NULL,
    ts INTEGER NOT NULL,
    from_me INTEGER NOT NULL,
    type TEXT NOT NULL,
    body TEXT,
    raw BLOB,
    media_path TEXT,
                reactions TEXT,
    status TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (chat_jid, msg_id)
);
CREATE INDEX IF NOT EXISTS idx_messages_ts ON messages(chat_jid, ts);
CREATE INDEX IF NOT EXISTS idx_messages_msg_id ON messages(msg_id);
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    body, content='messages', content_rowid='rowid'
);
CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, body) VALUES (new.rowid, new.body);
END;
CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, body) VALUES('delete', old.rowid, old.body);
END;
CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE OF body ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, body) VALUES('delete', old.rowid, old.body);
    INSERT INTO messages_fts(rowid, body) VALUES (new.rowid, new.body);
END;
CREATE TABLE IF NOT EXISTS tg_session (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    user_id INTEGER,
    username TEXT,
    phone TEXT,
    display_name TEXT,
    is_bot INTEGER NOT NULL DEFAULT 0,
    dc INTEGER NOT NULL DEFAULT 0,
    pts INTEGER NOT NULL DEFAULT 0,
    qts INTEGER NOT NULL DEFAULT 0,
    seq INTEGER NOT NULL DEFAULT 0,
    date INTEGER NOT NULL DEFAULT 0,
    api_id INTEGER,
    api_hash TEXT
);
CREATE TABLE IF NOT EXISTS tg_dc_auth (
    dc INTEGER PRIMARY KEY,
    auth_key BLOB NOT NULL,
    server_salt INTEGER NOT NULL,
    time_offset INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS tg_peers (
    peer_key TEXT PRIMARY KEY,
    peer_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    access_hash INTEGER,
    username TEXT,
    phone TEXT,
    title TEXT,
    first_name TEXT,
    last_name TEXT,
    is_bot INTEGER NOT NULL DEFAULT 0,
    updated INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_tg_peers_username ON tg_peers(username COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_tg_peers_phone ON tg_peers(phone);
CREATE TABLE IF NOT EXISTS message_transcriptions (
    chat_jid TEXT NOT NULL,
    msg_id TEXT NOT NULL,
    transcript TEXT NOT NULL,
    updated_ts INTEGER NOT NULL,
    PRIMARY KEY (chat_jid, msg_id)
);
CREATE TABLE IF NOT EXISTS scheduled_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account TEXT NOT NULL,
    chat_jid TEXT NOT NULL,
    body TEXT NOT NULL,
    send_at INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    created_ts INTEGER NOT NULL,
    error TEXT
);
CREATE INDEX IF NOT EXISTS idx_scheduled_messages_due ON scheduled_messages(status, send_at);
CREATE TABLE IF NOT EXISTS scheduled_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    schedule TEXT NOT NULL,
    interval_secs INTEGER NOT NULL DEFAULT 86400,
    next_run_ts INTEGER NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    prompt TEXT NOT NULL,
    provider TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL DEFAULT '',
    read_chats_json TEXT NOT NULL DEFAULT '[]',
    write_chats_json TEXT NOT NULL DEFAULT '[]',
    last_run_ts INTEGER NOT NULL DEFAULT 0,
    last_status TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_due ON scheduled_jobs(enabled, next_run_ts);
UPDATE chats
   SET last_ts = COALESCE((SELECT MAX(ts) FROM messages WHERE messages.chat_jid = chats.jid), 0)
 WHERE last_ts = 0
   AND EXISTS (SELECT 1 FROM messages WHERE messages.chat_jid = chats.jid);
";

/// Credenciais do dispositivo — tudo que o pareamento produz e o login reusa.
#[derive(Clone)]
pub struct Device {
    pub jid: Option<String>,
    pub lid: Option<String>,
    pub registration_id: u32,
    pub identity: rz_signal::KeyPair,
    pub signed_pre_key: rz_signal::KeyPair,
    pub signed_pre_key_id: u32,
    pub signed_pre_key_signature: [u8; 64],
    pub noise_key: rz_signal::KeyPair,
    pub adv_secret: [u8; 32],
    pub account: Option<Vec<u8>>,
    pub business_name: Option<String>,
    pub platform: Option<String>,
    pub push_name: Option<String>,
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("jid", &self.jid)
            .field("lid", &self.lid)
            .field("registration_id", &self.registration_id)
            .field("signed_pre_key_id", &self.signed_pre_key_id)
            .field("push_name", &self.push_name)
            .field("secrets", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl Device {
    /// Novo dispositivo sem pareamento: chaves frescas, sem JID.
    pub fn generate() -> Self {
        let identity = rz_signal::KeyPair::generate();
        let signed_pre_key = rz_signal::KeyPair::generate();
        let noise_key = rz_signal::KeyPair::generate();
        let mut randomness = [0u8; 64];
        #[allow(clippy::expect_used)]
        getrandom::fill(&mut randomness).expect("rng");
        let signed_pre_key_signature = rz_signal::xeddsa_sign(
            &identity.private,
            &rz_signal::tagged_key(&signed_pre_key.public),
            &randomness,
        );
        let mut adv_secret = [0u8; 32];
        #[allow(clippy::expect_used)]
        getrandom::fill(&mut adv_secret).expect("rng");
        let mut registration = [0u8; 4];
        #[allow(clippy::expect_used)]
        getrandom::fill(&mut registration).expect("rng");
        Self {
            jid: None,
            lid: None,
            registration_id: (u32::from_be_bytes(registration) % 16380) + 1,
            identity,
            signed_pre_key,
            signed_pre_key_id: 1,
            signed_pre_key_signature,
            noise_key,
            adv_secret,
            account: None,
            business_name: None,
            platform: None,
            push_name: None,
        }
    }
}

/// Acesso thread-safe ao banco. Métodos são síncronos e rápidos; o cliente
/// isola operações pesadas em `spawn_blocking` quando necessário.
pub struct Store {
    conn: Mutex<Connection>,
    /// trava de instância única (flock em `<db>.lock`); solta no drop ou
    /// quando o processo morre
    _lock: Option<std::fs::File>,
}

impl Store {
    /// Abre o banco com trava exclusiva: duas instâncias no mesmo banco
    /// corrompem o ratchet Signal. O `flock` (Unix) / `LockFileEx` (Windows)
    /// é liberado automaticamente pelo kernel quando o processo morre.
    /// Nunca apague `<db>.lock` com instância viva.
    #[allow(unsafe_code)]
    #[allow(clippy::used_underscore_binding)] // _lock é guard RAII: escrito uma vez, segurado pela vida do Store
    pub fn open_locked(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_private_dir(parent)?;
            }
        }
        let lock_path = path.with_extension("lock");
        let lock_file = acquire_exclusive_lock(&lock_path)?;
        let mut store = Self::open(path)?;
        store._lock = Some(lock_file);
        Ok(store)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_private_dir(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "journal_size_limit", 67_108_864)?;
        conn.pragma_update(None, "cache_size", -16_000)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.execute_batch(SCHEMA)?;
        // migra o trigger FTS5 em bancos existentes para disparar somente em UPDATE OF body
        let _ = conn.execute_batch(
            "DROP TRIGGER IF EXISTS messages_au;
             CREATE TRIGGER messages_au AFTER UPDATE OF body ON messages BEGIN
                 INSERT INTO messages_fts(messages_fts, rowid, body) VALUES('delete', old.rowid, old.body);
                 INSERT INTO messages_fts(rowid, body) VALUES (new.rowid, new.body);
             END;",
        );
        // migrações idempotentes para bancos criados antes das colunas novas
        for migration in [
            "ALTER TABLE messages ADD COLUMN reactions TEXT",
            "ALTER TABLE messages ADD COLUMN quoted_id TEXT",
            "ALTER TABLE messages ADD COLUMN quoted_body TEXT",
        ] {
            let _ = conn.execute(migration, []);
        }
        restrict_sqlite_files(path);
        Ok(Self {
            conn: Mutex::new(conn),
            _lock: None,
        })
    }

    /// Banco em memória para testes.
    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        // migrações idempotentes para bancos criados antes das colunas novas
        for migration in [
            "ALTER TABLE messages ADD COLUMN reactions TEXT",
            "ALTER TABLE messages ADD COLUMN quoted_id TEXT",
            "ALTER TABLE messages ADD COLUMN quoted_body TEXT",
        ] {
            let _ = conn.execute(migration, []);
        }
        Ok(Self {
            conn: Mutex::new(conn),
            _lock: None,
        })
    }

    // ---------- device ----------

    pub fn device(&self) -> Result<Option<Device>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let row = conn
            .query_row(
                "SELECT jid, lid, registration_id, identity_pub, identity_priv,
                        spk_id, spk_pub, spk_priv, spk_sig,
                        noise_pub, noise_priv, adv_secret,
                        account, business_name, platform, push_name
                 FROM device WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, u32>(2)?,
                        row.get::<_, Vec<u8>>(3)?,
                        row.get::<_, Vec<u8>>(4)?,
                        row.get::<_, u32>(5)?,
                        row.get::<_, Vec<u8>>(6)?,
                        row.get::<_, Vec<u8>>(7)?,
                        row.get::<_, Vec<u8>>(8)?,
                        row.get::<_, Vec<u8>>(9)?,
                        row.get::<_, Vec<u8>>(10)?,
                        row.get::<_, Vec<u8>>(11)?,
                        row.get::<_, Option<Vec<u8>>>(12)?,
                        row.get::<_, Option<String>>(13)?,
                        row.get::<_, Option<String>>(14)?,
                        row.get::<_, Option<String>>(15)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            jid,
            lid,
            registration_id,
            identity_pub,
            identity_priv,
            spk_id,
            spk_pub,
            spk_priv,
            spk_sig,
            noise_pub,
            noise_priv,
            adv_secret,
            account,
            business_name,
            platform,
            push_name,
        )) = row
        else {
            return Ok(None);
        };
        Ok(Some(Device {
            jid,
            lid,
            registration_id,
            identity: rz_signal::KeyPair {
                public: arr32(&identity_pub)?,
                private: arr32(&identity_priv)?,
            },
            signed_pre_key: rz_signal::KeyPair {
                public: arr32(&spk_pub)?,
                private: arr32(&spk_priv)?,
            },
            signed_pre_key_id: spk_id,
            signed_pre_key_signature: arr64(&spk_sig)?,
            noise_key: rz_signal::KeyPair {
                public: arr32(&noise_pub)?,
                private: arr32(&noise_priv)?,
            },
            adv_secret: arr32(&adv_secret)?,
            account,
            business_name,
            platform,
            push_name,
        }))
    }

    pub fn save_device(&self, d: &Device) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO device (id, jid, lid, registration_id, identity_pub, identity_priv,
                                 spk_id, spk_pub, spk_priv, spk_sig, noise_pub, noise_priv,
                                 adv_secret, account, business_name, platform, push_name)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT (id) DO UPDATE SET
                jid=excluded.jid, lid=excluded.lid, registration_id=excluded.registration_id,
                identity_pub=excluded.identity_pub, identity_priv=excluded.identity_priv,
                spk_id=excluded.spk_id, spk_pub=excluded.spk_pub, spk_priv=excluded.spk_priv,
                spk_sig=excluded.spk_sig, noise_pub=excluded.noise_pub, noise_priv=excluded.noise_priv,
                adv_secret=excluded.adv_secret, account=excluded.account,
                business_name=excluded.business_name, platform=excluded.platform,
                push_name=excluded.push_name",
            params![
                d.jid,
                d.lid,
                d.registration_id,
                d.identity.public.as_slice(),
                d.identity.private.as_slice(),
                d.signed_pre_key_id,
                d.signed_pre_key.public.as_slice(),
                d.signed_pre_key.private.as_slice(),
                d.signed_pre_key_signature.as_slice(),
                d.noise_key.public.as_slice(),
                d.noise_key.private.as_slice(),
                d.adv_secret.as_slice(),
                d.account,
                d.business_name,
                d.platform,
                d.push_name,
            ],
        )?;
        Ok(())
    }

    /// Remove identidade do dispositivo (logout) — apaga tudo vinculado à conta.
    pub fn wipe_account(&self) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute_batch(
            "DELETE FROM device; DELETE FROM prekeys; DELETE FROM sessions;
             DELETE FROM identities; DELETE FROM sender_keys; DELETE FROM lid_map;
             DELETE FROM app_state_keys; DELETE FROM app_state_versions;
             DELETE FROM chats; DELETE FROM messages; DELETE FROM kv;
             DELETE FROM tg_session; DELETE FROM tg_dc_auth; DELETE FROM tg_peers;",
        )?;
        Ok(())
    }

    // ---------- prekeys ----------

    pub fn store_prekey(&self, id: u32, key: &rz_signal::KeyPair, uploaded: bool) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT OR REPLACE INTO prekeys (id, pub, priv, uploaded) VALUES (?1, ?2, ?3, ?4)",
            params![
                id,
                key.public.as_slice(),
                key.private.as_slice(),
                uploaded as i64
            ],
        )?;
        Ok(())
    }

    pub fn prekey(&self, id: u32) -> Result<Option<rz_signal::KeyPair>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.query_row(
            "SELECT pub, priv FROM prekeys WHERE id = ?1",
            params![id],
            |row| {
                Ok(rz_signal::KeyPair {
                    public: arr32(&row.get::<_, Vec<u8>>(0)?).map_err(|_| {
                        rusqlite::Error::InvalidColumnType(
                            0,
                            "pub".into(),
                            rusqlite::types::Type::Blob,
                        )
                    })?,
                    private: arr32(&row.get::<_, Vec<u8>>(1)?).map_err(|_| {
                        rusqlite::Error::InvalidColumnType(
                            1,
                            "priv".into(),
                            rusqlite::types::Type::Blob,
                        )
                    })?,
                })
            },
        )
        .optional()
        .map_err(StoreError::from)
    }

    pub fn delete_prekey(&self, id: u32) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute("DELETE FROM prekeys WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn last_prekey_id(&self) -> Result<u32> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn
            .query_row("SELECT MAX(id) FROM prekeys", [], |row| {
                row.get::<_, Option<u32>>(0)
            })?
            .unwrap_or(0))
    }

    pub fn unuploaded_prekey_count(&self) -> Result<u32> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM prekeys WHERE uploaded = 0",
            [],
            |row| row.get::<_, u32>(0),
        )?)
    }

    pub fn mark_prekeys_uploaded(&self) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute("UPDATE prekeys SET uploaded = 1 WHERE uploaded = 0", [])?;
        Ok(())
    }

    // ---------- sessões signal ----------

    pub fn session(&self, address: &str) -> Result<Option<rz_signal::SessionRecord>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes: Option<Vec<u8>> = conn
            .query_row(
                "SELECT record FROM sessions WHERE address = ?1",
                params![address],
                |row| row.get(0),
            )
            .optional()?;
        match bytes {
            Some(b) => {
                let record = rz_signal::SessionRecord::decode(&b)
                    .map_err(|_| StoreError::Corrupt("sessão"))?;
                Ok(Some(record))
            }
            None => Ok(None),
        }
    }

    pub fn save_session(&self, address: &str, record: &rz_signal::SessionRecord) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT OR REPLACE INTO sessions (address, record) VALUES (?1, ?2)",
            params![address, record.encode()],
        )?;
        Ok(())
    }

    pub fn delete_session(&self, address: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute("DELETE FROM sessions WHERE address = ?1", params![address])?;
        Ok(())
    }

    // ---------- identidades ----------

    pub fn identity(&self, address: &str) -> Result<Option<[u8; 32]>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes: Option<Vec<u8>> = conn
            .query_row(
                "SELECT key FROM identities WHERE address = ?1",
                params![address],
                |row| row.get(0),
            )
            .optional()?;
        match bytes {
            Some(b) => Ok(Some(arr32(&b)?)),
            None => Ok(None),
        }
    }

    pub fn save_identity(&self, address: &str, key: &[u8; 32]) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT OR REPLACE INTO identities (address, key) VALUES (?1, ?2)",
            params![address, key.as_slice()],
        )?;
        Ok(())
    }

    pub fn delete_identity(&self, address: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "DELETE FROM identities WHERE address = ?1",
            params![address],
        )?;
        Ok(())
    }

    // ---------- sender keys ----------

    pub fn sender_key(
        &self,
        group: &str,
        sender: &str,
    ) -> Result<Option<rz_signal::SenderKeyRecord>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes: Option<Vec<u8>> = conn
            .query_row(
                "SELECT record FROM sender_keys WHERE group_id = ?1 AND sender = ?2",
                params![group, sender],
                |row| row.get(0),
            )
            .optional()?;
        match bytes {
            Some(b) => {
                let record = rz_signal::SenderKeyRecord::decode(&b)
                    .map_err(|_| StoreError::Corrupt("sender key"))?;
                Ok(Some(record))
            }
            None => Ok(None),
        }
    }

    pub fn save_sender_key(
        &self,
        group: &str,
        sender: &str,
        record: &rz_signal::SenderKeyRecord,
    ) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT OR REPLACE INTO sender_keys (group_id, sender, record) VALUES (?1, ?2, ?3)",
            params![group, sender, record.encode()],
        )?;
        Ok(())
    }

    // ---------- mapa PN<->LID ----------

    pub fn lid_for_pn(&self, pn: &str) -> Result<Option<String>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn
            .query_row(
                "SELECT lid FROM lid_map WHERE pn = ?1",
                params![pn],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn pn_for_lid(&self, lid: &str) -> Result<Option<String>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached("SELECT pn FROM lid_map WHERE lid = ?1")?;
        Ok(stmt.query_row(params![lid], |row| row.get(0)).optional()?)
    }

    pub fn save_lid_mapping(&self, pn: &str, lid: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT OR REPLACE INTO lid_map (pn, lid) VALUES (?1, ?2)",
            params![pn, lid],
        )?;
        Ok(())
    }

    // ---------- conversas e mensagens ----------

    pub fn upsert_chat(&self, jid: &str, name: Option<&str>, last_ts: i64) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO chats (jid, name, last_ts) VALUES (?1, ?2, ?3)
             ON CONFLICT (jid) DO UPDATE SET
                name = COALESCE(?2, chats.name),
                last_ts = MAX(chats.last_ts, ?3)",
            params![jid, name, last_ts],
        )?;
        Ok(())
    }

    pub fn chats(&self) -> Result<Vec<ChatRow>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt =
            conn.prepare("SELECT jid, name, last_ts, unread FROM chats ORDER BY last_ts DESC")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, u32>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn chat_exists(&self, jid: &str) -> Result<bool> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM chats WHERE jid = ?1 LIMIT 1",
                params![jid],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn chat_name(&self, jid: &str) -> Result<Option<String>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn
            .query_row(
                "SELECT name FROM chats WHERE jid = ?1",
                params![jid],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn chat_set_unread(&self, jid: &str, unread: u32) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "UPDATE chats SET unread = ?2 WHERE jid = ?1",
            params![jid, unread],
        )?;
        Ok(())
    }

    pub fn list_chats(&self) -> Result<Vec<ChatSummary>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare(
            "SELECT jid, name, last_ts, unread, pinned, archived FROM chats
             ORDER BY pinned DESC, last_ts DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ChatSummary {
                jid: row.get(0)?,
                name: row.get(1)?,
                last_ts: row.get(2)?,
                unread: row.get(3)?,
                pinned: row.get::<_, i64>(4)? != 0,
                archived: row.get::<_, i64>(5)? != 0,
            })
        })?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_message(&self, msg: &StoredMessage) -> Result<bool> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = conn.execute(
            "INSERT OR IGNORE INTO messages
                (chat_jid, msg_id, sender, ts, from_me, type, body, raw, media_path, status, quoted_id, quoted_body)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                msg.chat_jid,
                msg.msg_id,
                msg.sender,
                msg.ts,
                msg.from_me as i64,
                msg.kind,
                msg.body,
                msg.raw,
                msg.media_path,
                msg.status,
                msg.quoted_id,
                msg.quoted_body,
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn chat_set_mute(&self, jid: &str, until: i64) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO chats (jid, mute_until, last_ts) VALUES (?1, ?2, 0)
             ON CONFLICT(jid) DO UPDATE SET mute_until = ?2",
            params![jid, until],
        )?;
        Ok(())
    }

    pub fn chat_set_archived(&self, jid: &str, archived: bool) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO chats (jid, archived, last_ts) VALUES (?1, ?2, 0)
             ON CONFLICT(jid) DO UPDATE SET archived = ?2",
            params![jid, archived as i64],
        )?;
        Ok(())
    }

    pub fn chat_set_pinned(&self, jid: &str, pinned: bool) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO chats (jid, pinned, last_ts) VALUES (?1, ?2, 0)
             ON CONFLICT(jid) DO UPDATE SET pinned = ?2",
            params![jid, pinned as i64],
        )?;
        Ok(())
    }

    /// Lista conversas com metadados de fixação e silenciamento, ordenadas
    /// por `pinned DESC, last_ts DESC`.
    pub fn chats_with_meta(&self) -> Result<Vec<ChatMetaRow>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            "SELECT jid, name, last_ts, unread, pinned, mute_until FROM chats
             ORDER BY pinned DESC, last_ts DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ChatMetaRow {
                jid: row.get(0)?,
                name: row.get(1)?,
                last_ts: row.get(2)?,
                unread: row.get(3)?,
                pinned: row.get::<_, i64>(4)? != 0,
                mute_until: row.get(5)?,
            })
        })?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    /// Retorna `(pinned, mute_until)` da conversa (ou `(false, 0)` se ausente).
    pub fn chat_meta(&self, jid: &str) -> Result<(bool, i64)> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let row = conn
            .query_row(
                "SELECT pinned, mute_until FROM chats WHERE jid = ?1",
                params![jid],
                |row| Ok((row.get::<_, i64>(0)? != 0, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        Ok(row.unwrap_or((false, 0)))
    }

    /// Indica se as notificações da conversa estão silenciadas no instante `now_ts`.
    pub fn chat_is_muted(&self, jid: &str, now_ts: i64) -> bool {
        self.chat_meta(jid)
            .is_ok_and(|(_, mute_until)| mute_until > now_ts)
    }

    /// Recupera transcrição em cache de uma mensagem de áudio.
    pub fn get_transcription(&self, chat_jid: &str, msg_id: &str) -> Result<Option<String>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            "SELECT transcript FROM message_transcriptions WHERE chat_jid = ?1 AND msg_id = ?2",
        )?;
        Ok(stmt
            .query_row(params![chat_jid, msg_id], |row| row.get(0))
            .optional()?)
    }

    /// Persiste a transcrição em cache de uma mensagem de áudio.
    pub fn save_transcription(
        &self,
        chat_jid: &str,
        msg_id: &str,
        transcript: &str,
        updated_ts: i64,
    ) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO message_transcriptions (chat_jid, msg_id, transcript, updated_ts)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat_jid, msg_id) DO UPDATE SET
                 transcript = excluded.transcript,
                 updated_ts = excluded.updated_ts",
            params![chat_jid, msg_id, transcript, updated_ts],
        )?;
        Ok(())
    }

    pub fn chat_inc_unread(&self, jid: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO chats (jid, unread) VALUES (?1, 1)
             ON CONFLICT(jid) DO UPDATE SET unread = unread + 1",
            params![jid],
        )?;
        Ok(())
    }

    pub fn unread_message_ids(&self, chat_jid: &str, limit: u32) -> Result<Vec<String>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare(
            "SELECT msg_id FROM messages WHERE chat_jid = ?1 AND from_me = 0
             ORDER BY ts DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![chat_jid, limit], |row| row.get(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn save_appstate_key(&self, key_id: &[u8], key_data: &[u8]) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        conn.execute(
            "INSERT OR REPLACE INTO app_state_keys (key_id, key_data, ts) VALUES (?1, ?2, ?3)",
            params![key_id, key_data, now],
        )?;
        Ok(())
    }

    pub fn appstate_key(&self, key_id: &[u8]) -> Result<Option<Vec<u8>>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare("SELECT key_data FROM app_state_keys WHERE key_id = ?1")?;
        let mut rows = stmt.query(params![key_id])?;
        Ok(rows.next()?.map(|row| row.get(0)).transpose()?)
    }

    /// Registra reação na mensagem alvo — guarda mapa simples emoji→número
    /// na coluna reactions (formato "❤️x2 👍x1"). Reação vazia remove a do
    /// remetente; simplificação: última reação vence.
    /// Reações são por (mensagem, remetente): cada pessoa tem no máximo
    /// uma, e trocar de emoji substitui a anterior. Guardamos um mapa
    /// JSON remetente→emoji; a UI agrega na hora de exibir.
    pub fn message_set_reaction(&self, msg_id: &str, sender: &str, emoji: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current: Option<String> = conn
            .query_row(
                "SELECT reactions FROM messages WHERE msg_id = ?1",
                params![msg_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let mut map: std::collections::BTreeMap<String, String> = current
            .as_deref()
            .and_then(|c| serde_json::from_str(c).ok())
            .unwrap_or_default();
        if emoji.is_empty() {
            map.remove(sender);
        } else {
            map.insert(sender.to_string(), emoji.to_string());
        }
        if map.is_empty() {
            conn.execute(
                "UPDATE messages SET reactions = NULL WHERE msg_id = ?1",
                params![msg_id],
            )?;
        } else {
            conn.execute(
                "UPDATE messages SET reactions = ?2 WHERE msg_id = ?1",
                params![msg_id, serde_json::to_string(&map).unwrap_or_default()],
            )?;
        }
        Ok(())
    }

    pub fn message_delete(&self, msg_id: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "UPDATE messages SET body = NULL, type = 'revoked' WHERE msg_id = ?1",
            params![msg_id],
        )?;
        Ok(())
    }

    /// Remove a mensagem apenas localmente ("apagar para mim").
    pub fn message_delete_local(&self, msg_id: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute("DELETE FROM messages WHERE msg_id = ?1", params![msg_id])?;
        Ok(())
    }

    /// Remove a mensagem apenas localmente escopada por chat (evita colisão de `msg_id` entre canais Telegram).
    pub fn message_delete_local_in_chat(&self, chat_jid: &str, msg_id: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "DELETE FROM messages WHERE chat_jid = ?1 AND msg_id = ?2",
            params![chat_jid, msg_id],
        )?;
        Ok(())
    }

    pub fn message_edit_body(&self, msg_id: &str, body: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "UPDATE messages SET body = ?2 WHERE msg_id = ?1",
            params![msg_id, body],
        )?;
        Ok(())
    }

    pub fn message_edit_body_in_chat(
        &self,
        chat_jid: &str,
        msg_id: &str,
        body: &str,
    ) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "UPDATE messages SET body = ?3 WHERE chat_jid = ?1 AND msg_id = ?2",
            params![chat_jid, msg_id, body],
        )?;
        Ok(())
    }

    pub fn message_set_status(&self, msg_id: &str, status: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // recibos chegam fora de ordem — o status só avança na hierarquia,
        // nunca regride (read não volta para delivered, etc.)
        conn.execute(
            "UPDATE messages SET status = ?2 WHERE msg_id = ?1 AND (
                CASE status
                    WHEN 'played' THEN 5 WHEN 'read' THEN 4 WHEN 'delivered' THEN 3
                    WHEN 'server_ack' THEN 2 WHEN 'sent' THEN 2 WHEN 'pending' THEN 1
                    WHEN 'failed' THEN 1 ELSE 0
                END
            ) <= (
                CASE ?2
                    WHEN 'played' THEN 5 WHEN 'read' THEN 4 WHEN 'delivered' THEN 3
                    WHEN 'server_ack' THEN 2 WHEN 'sent' THEN 2 WHEN 'pending' THEN 1
                    WHEN 'failed' THEN 1 ELSE 0
                END
            )",
            params![msg_id, status],
        )?;
        Ok(())
    }

    pub fn message_set_media_path(&self, msg_id: &str, path: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "UPDATE messages SET media_path = ?2 WHERE msg_id = ?1",
            params![msg_id, path],
        )?;
        Ok(())
    }

    pub fn message_set_media_path_in_chat(
        &self,
        chat_jid: &str,
        msg_id: &str,
        path: &str,
    ) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "UPDATE messages SET media_path = ?3 WHERE chat_jid = ?1 AND msg_id = ?2",
            params![chat_jid, msg_id, path],
        )?;
        Ok(())
    }

    pub fn message_by_chat_and_id(
        &self,
        chat_jid: &str,
        msg_id: &str,
    ) -> Result<Option<StoredMessage>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn
            .query_row(
                "SELECT chat_jid, msg_id, sender, ts, from_me, type, body, raw, media_path, status, quoted_id, quoted_body, reactions
                 FROM messages WHERE chat_jid = ?1 AND msg_id = ?2 LIMIT 1",
                params![chat_jid, msg_id],
                |row| {
                    Ok(StoredMessage {
                        chat_jid: row.get(0)?,
                        msg_id: row.get(1)?,
                        sender: row.get(2)?,
                        ts: row.get(3)?,
                        from_me: row.get::<_, i64>(4)? != 0,
                        kind: row.get(5)?,
                        body: row.get(6)?,
                        raw: row.get(7)?,
                        media_path: row.get(8)?,
                        status: row.get(9)?,
                        quoted_id: row.get(10).ok().flatten(),
                        quoted_body: row.get(11).ok().flatten(),
                        reactions: row.get(12).ok().flatten(),
                    })
                },
            )
            .optional()?)
    }

    pub fn message_by_id(&self, msg_id: &str) -> Result<Option<StoredMessage>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn
            .query_row(
                "SELECT chat_jid, msg_id, sender, ts, from_me, type, body, raw, media_path, status, quoted_id, quoted_body, reactions
                 FROM messages WHERE msg_id = ?1 ORDER BY ts DESC LIMIT 1",
                params![msg_id],
                |row| {
                    Ok(StoredMessage {
                        chat_jid: row.get(0)?,
                        msg_id: row.get(1)?,
                        sender: row.get(2)?,
                        ts: row.get(3)?,
                        from_me: row.get::<_, i64>(4)? != 0,
                        kind: row.get(5)?,
                        body: row.get(6)?,
                        raw: row.get(7)?,
                        media_path: row.get(8)?,
                        status: row.get(9)?,
                        quoted_id: row.get(10).ok().flatten(),
                        quoted_body: row.get(11).ok().flatten(),
                        reactions: row.get(12).ok().flatten(),
                    })
                },
            )
            .optional()?)
    }

    pub fn message_raw(&self, msg_id: &str) -> Result<Option<Vec<u8>>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn
            .query_row(
                "SELECT raw FROM messages WHERE msg_id = ?1 ORDER BY ts DESC LIMIT 1",
                params![msg_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Retorna `(type, body, from_me, status)` da última mensagem visível do chat,
    /// sem ler o BLOB `raw` (otimizado para prévia na lista de conversas).
    #[allow(clippy::type_complexity)]
    pub fn last_message_preview(
        &self,
        chat_jid: &str,
    ) -> Result<Option<(String, Option<String>, bool, String)>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            "SELECT type, body, from_me, status
             FROM messages
             WHERE chat_jid = ?1 AND type != 'hidden'
             ORDER BY ts DESC LIMIT 1",
        )?;
        Ok(stmt
            .query_row(params![chat_jid], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)? != 0,
                    row.get::<_, String>(3)?,
                ))
            })
            .optional()?)
    }

    pub fn messages_for_chat(
        &self,
        chat_jid: &str,
        limit: u32,
        before_ts: Option<i64>,
    ) -> Result<Vec<StoredMessage>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            "SELECT chat_jid, msg_id, sender, ts, from_me, type, body, raw, media_path, status, quoted_id, quoted_body, reactions
             FROM messages
             WHERE chat_jid = ?1 AND ts < ?2 AND type != 'hidden'
             ORDER BY ts DESC LIMIT ?3",
        )?;
        let before = before_ts.unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![chat_jid, before, limit], |row| {
            Ok(StoredMessage {
                chat_jid: row.get(0)?,
                msg_id: row.get(1)?,
                sender: row.get(2)?,
                ts: row.get(3)?,
                from_me: row.get::<_, i64>(4)? != 0,
                kind: row.get(5)?,
                body: row.get(6)?,
                raw: row.get(7)?,
                media_path: row.get(8)?,
                status: row.get(9)?,
                quoted_id: row.get(10).ok().flatten(),
                quoted_body: row.get(11).ok().flatten(),
                reactions: row.get(12).ok().flatten(),
            })
        })?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    pub fn search_messages(&self, query: &str, limit: u32) -> Result<Vec<StoredMessage>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(fts_query) = build_fts5_query(q) {
            let mut stmt = conn.prepare(
                "SELECT m.chat_jid, m.msg_id, m.sender, m.ts, m.from_me, m.type, m.body, m.raw, m.media_path, m.status, m.quoted_id, m.quoted_body, m.reactions
                 FROM messages m
                 JOIN messages_fts f ON f.rowid = m.rowid
                 WHERE messages_fts MATCH ?1
                   AND m.type != 'hidden' AND m.type != 'revoked' AND m.chat_jid != 'status@broadcast'
                 ORDER BY m.ts DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![fts_query, limit], map_stored_message)?;
            let results: Vec<StoredMessage> = rows.filter_map(std::result::Result::ok).collect();
            if !results.is_empty() {
                return Ok(results);
            }
        }
        let pattern = format!("%{}%", q.to_lowercase());
        let mut stmt = conn.prepare(
            "SELECT chat_jid, msg_id, sender, ts, from_me, type, body, raw, media_path, status, quoted_id, quoted_body, reactions
             FROM messages
             WHERE type != 'hidden' AND type != 'revoked' AND chat_jid != 'status@broadcast'
               AND body IS NOT NULL AND LOWER(body) LIKE ?1
             ORDER BY ts DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pattern, limit], map_stored_message)?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    pub fn search_messages_in_chat(
        &self,
        chat_jid: &str,
        query: &str,
        limit: u32,
    ) -> Result<Vec<StoredMessage>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(fts_query) = build_fts5_query(q) {
            let mut stmt = conn.prepare(
                "SELECT m.chat_jid, m.msg_id, m.sender, m.ts, m.from_me, m.type, m.body, m.raw, m.media_path, m.status, m.quoted_id, m.quoted_body, m.reactions
                 FROM messages m
                 JOIN messages_fts f ON f.rowid = m.rowid
                 WHERE messages_fts MATCH ?1
                   AND m.chat_jid = ?2 AND m.type != 'hidden' AND m.type != 'revoked'
                 ORDER BY m.ts ASC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![fts_query, chat_jid, limit], map_stored_message)?;
            let results: Vec<StoredMessage> = rows.filter_map(std::result::Result::ok).collect();
            if !results.is_empty() {
                return Ok(results);
            }
        }
        let pattern = format!("%{}%", q.to_lowercase());
        let mut stmt = conn.prepare(
            "SELECT chat_jid, msg_id, sender, ts, from_me, type, body, raw, media_path, status, quoted_id, quoted_body, reactions
             FROM messages
             WHERE chat_jid = ?1 AND type != 'hidden' AND type != 'revoked'
               AND body IS NOT NULL AND LOWER(body) LIKE ?2
             ORDER BY ts ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![chat_jid, pattern, limit], map_stored_message)?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    /// Lista/busca contatos conhecidos do `WhatsApp` (tabela `chats` + `pushname:*` em `kv`)
    /// por nome ou número, deduplicados por JID canônico.
    pub fn search_contacts(&self, query: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let needle = query.trim().to_lowercase();
        let needle_digits: String = needle.chars().filter(char::is_ascii_digit).collect();
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut lid_to_pn: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if let Ok(mut stmt) = conn.prepare("SELECT lid, pn FROM lid_map") {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for (lid, pn) in rows.flatten() {
                    lid_to_pn.insert(lid, pn);
                }
            }
        }

        let mut by_jid: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        let mut known_lids: std::collections::HashSet<String> = std::collections::HashSet::new();

        // 1. Contatos da tabela chats (appstate + conversas)
        if let Ok(mut stmt) = conn.prepare("SELECT jid, name FROM chats") {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            }) {
                for (jid, name) in rows.flatten() {
                    if jid.ends_with("@g.us") || jid == "status@broadcast" {
                        continue;
                    }
                    if let Some(lid_user) = jid.strip_suffix("@lid") {
                        known_lids.insert(lid_user.to_string());
                    }
                    let Some(name) = name.filter(|s| !s.trim().is_empty()) else {
                        continue;
                    };
                    let canon = if let Some(lid_user) = jid.strip_suffix("@lid") {
                        lid_to_pn
                            .get(lid_user)
                            .map(|pn| format!("{pn}@s.whatsapp.net"))
                            .unwrap_or(jid)
                    } else {
                        jid
                    };
                    by_jid.insert(canon, name);
                }
            }
        }

        // 2. Pushnames sincronizados do WhatsApp em kv (pushname:<user>)
        if let Ok(mut stmt) = conn.prepare("SELECT key, value FROM kv WHERE key LIKE 'pushname:%'")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                let k: String = r.get(0)?;
                let v = match r.get_ref(1)? {
                    rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                    rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                    _ => String::new(),
                };
                Ok((k, v))
            }) {
                for (k, v) in rows.flatten() {
                    let Some(user) = k.strip_prefix("pushname:") else {
                        continue;
                    };
                    let name = v.trim().to_string();
                    if user.is_empty() || name.is_empty() || user.contains(':') {
                        continue;
                    }
                    let jid = lid_to_pn.get(user).map_or_else(
                        || {
                            if known_lids.contains(user) {
                                format!("{user}@lid")
                            } else {
                                format!("{user}@s.whatsapp.net")
                            }
                        },
                        |pn| format!("{pn}@s.whatsapp.net"),
                    );
                    by_jid.entry(jid).or_insert(name);
                }
            }
        }

        let mut results: Vec<(String, String)> = by_jid
            .into_iter()
            .filter(|(jid, name)| {
                if needle.is_empty() {
                    return true;
                }
                let hay_name = name.to_lowercase();
                let hay_num = jid.split('@').next().unwrap_or(jid).to_lowercase();
                hay_name.contains(&needle)
                    || hay_num.contains(&needle)
                    || (!needle_digits.is_empty() && hay_num.contains(&needle_digits))
            })
            .collect();

        results.sort_by_key(|a| a.1.to_lowercase());
        results.truncate(limit);
        Ok(results)
    }

    // ---------- kv genérico ----------

    pub fn save_pushname(&self, user: &str, name: &str) -> Result<()> {
        self.kv_set(&format!("pushname:{user}"), name.as_bytes())
    }

    pub fn pushname(&self, user: &str) -> Result<Option<String>> {
        Ok(self
            .kv_get(&format!("pushname:{user}"))?
            .and_then(|b| String::from_utf8(b).ok()))
    }

    pub fn kv_delete(&self, key: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute("DELETE FROM kv WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn kv_get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached("SELECT value FROM kv WHERE key = ?1")?;
        Ok(stmt
            .query_row(params![key], |row| {
                // tolera valores gravados como TEXT (edição manual do banco)
                use rusqlite::types::Value;
                Ok(match row.get::<_, Value>(0)? {
                    Value::Blob(b) => b,
                    Value::Text(t) => t.into_bytes(),
                    _ => Vec::new(),
                })
            })
            .optional()?)
    }

    pub fn kv_set(&self, key: &str, value: &[u8]) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT OR REPLACE INTO kv (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    // ---------- telegram: sessão, auth keys por DC e peers ----------

    pub fn save_tg_session(&self, sess: &TgSession) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT OR REPLACE INTO tg_session
             (id, user_id, username, phone, display_name, is_bot, dc,
              pts, qts, seq, date, api_id, api_hash)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                sess.user_id,
                sess.username,
                sess.phone,
                sess.display_name,
                sess.is_bot as i64,
                sess.dc,
                sess.pts,
                sess.qts,
                sess.seq,
                sess.date,
                sess.api_id,
                sess.api_hash,
            ],
        )?;
        Ok(())
    }

    pub fn tg_session(&self) -> Result<Option<TgSession>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn
            .query_row(
                "SELECT user_id, username, phone, display_name, is_bot, dc,
                        pts, qts, seq, date, api_id, api_hash
                 FROM tg_session WHERE id = 1",
                [],
                |row| {
                    Ok(TgSession {
                        user_id: row.get(0)?,
                        username: row.get(1)?,
                        phone: row.get(2)?,
                        display_name: row.get(3)?,
                        is_bot: row.get::<_, i64>(4)? != 0,
                        dc: row.get(5)?,
                        pts: row.get(6)?,
                        qts: row.get(7)?,
                        seq: row.get(8)?,
                        date: row.get(9)?,
                        api_id: row.get(10)?,
                        api_hash: row.get(11)?,
                    })
                },
            )
            .optional()?)
    }

    /// Atualiza apenas os cursores de updates — caminho quente a cada lote.
    pub fn tg_save_update_cursors(&self, pts: i64, qts: i64, seq: i64, date: i64) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO tg_session (id, pts, qts, seq, date) VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET pts = ?1, qts = ?2, seq = ?3, date = ?4",
            params![pts, qts, seq, date],
        )?;
        Ok(())
    }

    pub fn wipe_tg_session(&self) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute_batch(
            "DELETE FROM tg_session; DELETE FROM tg_dc_auth; DELETE FROM tg_peers;",
        )?;
        Ok(())
    }

    /// Persiste a auth key de um DC. Nunca logar `auth.auth_key`.
    pub fn save_tg_dc_auth(&self, auth: &TgDcAuth) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT OR REPLACE INTO tg_dc_auth (dc, auth_key, server_salt, time_offset)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                auth.dc,
                auth.auth_key.as_slice(),
                auth.server_salt,
                auth.time_offset
            ],
        )?;
        Ok(())
    }

    pub fn tg_dc_auth(&self, dc: i32) -> Result<Option<TgDcAuth>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn
            .query_row(
                "SELECT auth_key, server_salt, time_offset FROM tg_dc_auth WHERE dc = ?1",
                params![dc],
                |row| {
                    Ok(TgDcAuth {
                        dc,
                        auth_key: row.get::<_, Vec<u8>>(0)?,
                        server_salt: row.get(1)?,
                        time_offset: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Todos os DCs com auth key — o pool multi-DC de download/upload usa.
    pub fn tg_dc_auths(&self) -> Result<Vec<TgDcAuth>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt =
            conn.prepare("SELECT dc, auth_key, server_salt, time_offset FROM tg_dc_auth")?;
        let rows = stmt.query_map([], |row| {
            Ok(TgDcAuth {
                dc: row.get(0)?,
                auth_key: row.get::<_, Vec<u8>>(1)?,
                server_salt: row.get(2)?,
                time_offset: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_tg_peer(&self, peer: &TgPeer) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO tg_peers
             (peer_key, peer_id, kind, access_hash, username, phone, title,
              first_name, last_name, is_bot, updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (peer_key) DO UPDATE SET
                access_hash = COALESCE(?4, tg_peers.access_hash),
                username = COALESCE(?5, tg_peers.username),
                phone = COALESCE(?6, tg_peers.phone),
                title = COALESCE(?7, tg_peers.title),
                first_name = COALESCE(?8, tg_peers.first_name),
                last_name = COALESCE(?9, tg_peers.last_name),
                is_bot = ?10,
                updated = ?11",
            params![
                peer.peer_key,
                peer.peer_id,
                peer.kind,
                peer.access_hash,
                peer.username,
                peer.phone,
                peer.title,
                peer.first_name,
                peer.last_name,
                peer.is_bot as i64,
                peer.updated,
            ],
        )?;
        Ok(())
    }

    pub fn tg_peer(&self, peer_key: &str) -> Result<Option<TgPeer>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(conn
            .query_row(
                "SELECT peer_id, kind, access_hash, username, phone, title,
                        first_name, last_name, is_bot, updated
                 FROM tg_peers WHERE peer_key = ?1",
                params![peer_key],
                |row| {
                    Ok(TgPeer {
                        peer_key: peer_key.to_string(),
                        peer_id: row.get(0)?,
                        kind: row.get(1)?,
                        access_hash: row.get(2)?,
                        username: row.get(3)?,
                        phone: row.get(4)?,
                        title: row.get(5)?,
                        first_name: row.get(6)?,
                        last_name: row.get(7)?,
                        is_bot: row.get::<_, i64>(8)? != 0,
                        updated: row.get(9)?,
                    })
                },
            )
            .optional()?)
    }

    /// Resolve `@username` (com ou sem @) ou telefone para peer conhecido.
    pub fn tg_resolve_peer(&self, username_or_phone: &str) -> Result<Option<TgPeer>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let query = username_or_phone.trim_start_matches('@');
        let row = conn
            .query_row(
                "SELECT peer_key, peer_id, kind, access_hash, username, phone, title,
                        first_name, last_name, is_bot, updated
                 FROM tg_peers
                 WHERE username = ?1 COLLATE NOCASE OR phone = ?1
                 LIMIT 1",
                params![query],
                tg_peer_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Lista peers conhecidos para preencher a lista de contatos.
    pub fn tg_peers(&self, limit: u32) -> Result<Vec<TgPeer>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare(
            "SELECT peer_key, peer_id, kind, access_hash, username, phone, title,
                    first_name, last_name, is_bot, updated
             FROM tg_peers ORDER BY updated DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], tg_peer_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Marca se um canal/conversa é somente leitura (ex.: canal `WhatsApp` sem permissão de admin).
    pub fn set_chat_read_only(&self, chat_jid: &str, read_only: bool) -> Result<()> {
        self.kv_set(
            &format!("channel:readonly:{chat_jid}"),
            if read_only { b"1" } else { b"0" },
        )
    }

    /// Retorna verdadeiro quando o usuário não tem permissão de envio na conversa/canal.
    pub fn chat_is_read_only(&self, chat_jid: &str) -> bool {
        if let Ok(Some(bytes)) = self.kv_get(&format!("channel:readonly:{chat_jid}")) {
            return bytes.as_slice() == b"1";
        }
        chat_jid.ends_with("@newsletter")
    }

    /// Lista mídias de uma conversa com filtro por tipo (`image`, `video`, `audio`, `document`, `sticker`)
    /// e busca textual opcional em legenda/nome do arquivo.
    pub fn chat_media_messages(
        &self,
        chat_jid: &str,
        kind_filter: Option<&str>,
        query: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<StoredMessage>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let kind_clean = kind_filter.map(str::trim).filter(|s| !s.is_empty());
        let query_clean = query.map(str::trim).filter(|s| !s.is_empty());
        let like_pattern = query_clean.map(|q| format!("%{}%", q.to_lowercase()));
        let mut stmt = conn.prepare(
            "SELECT chat_jid, msg_id, sender, ts, from_me, type, body, raw, media_path, status, quoted_id, quoted_body, reactions
             FROM messages
             WHERE chat_jid = ?1
               AND type NOT IN ('text', 'revoked', 'hidden', 'reaction')
               AND (?2 IS NULL OR type = ?2 OR (?2 = 'audio' AND type IN ('audio', 'ptt')))
               AND (?3 IS NULL OR LOWER(COALESCE(body, '')) LIKE ?3 OR LOWER(COALESCE(media_path, '')) LIKE ?3)
             ORDER BY ts DESC
             LIMIT ?4 OFFSET ?5",
        )?;
        let rows = stmt.query_map(
            params![chat_jid, kind_clean, like_pattern, limit, offset],
            |row| {
                Ok(StoredMessage {
                    chat_jid: row.get(0)?,
                    msg_id: row.get(1)?,
                    sender: row.get(2)?,
                    ts: row.get(3)?,
                    from_me: row.get::<_, i64>(4)? != 0,
                    kind: row.get(5)?,
                    body: row.get(6)?,
                    raw: row.get(7)?,
                    media_path: row.get(8)?,
                    status: row.get(9)?,
                    quoted_id: row.get(10).ok().flatten(),
                    quoted_body: row.get(11).ok().flatten(),
                    reactions: row.get(12).ok().flatten(),
                })
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Agenda uma mensagem para envio futuro.
    pub fn schedule_message_add(
        &self,
        account: &str,
        chat_jid: &str,
        body: &str,
        send_at: i64,
        created_ts: i64,
    ) -> Result<i64> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO scheduled_messages (account, chat_jid, body, send_at, status, created_ts)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            params![account, chat_jid, body, send_at, created_ts],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Lista mensagens agendadas (opcionalmente filtradas por conversa).
    pub fn scheduled_messages_list(&self, chat_jid: Option<&str>) -> Result<Vec<ScheduledMessage>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare(
            "SELECT id, account, chat_jid, body, send_at, status, created_ts, error
             FROM scheduled_messages
             WHERE (?1 IS NULL OR chat_jid = ?1)
             ORDER BY send_at ASC",
        )?;
        let rows = stmt.query_map(params![chat_jid], scheduled_message_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Retorna mensagens agendadas pendentes cujo horário de envio já venceu.
    pub fn scheduled_messages_due(&self, now_ts: i64) -> Result<Vec<ScheduledMessage>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare(
            "SELECT id, account, chat_jid, body, send_at, status, created_ts, error
             FROM scheduled_messages
             WHERE status = 'pending' AND send_at <= ?1
             ORDER BY send_at ASC",
        )?;
        let rows = stmt.query_map(params![now_ts], scheduled_message_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Atualiza status de uma mensagem agendada (`sent`, `failed`, `cancelled`).
    pub fn scheduled_message_set_status(
        &self,
        id: i64,
        status: &str,
        error: Option<&str>,
    ) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "UPDATE scheduled_messages SET status = ?2, error = ?3 WHERE id = ?1",
            params![id, status, error],
        )?;
        Ok(())
    }

    /// Remove uma mensagem agendada.
    pub fn scheduled_message_delete(&self, id: i64) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute("DELETE FROM scheduled_messages WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Cria uma tarefa recorrente (scheduler com permissões explícitas de leitura/escrita).
    #[allow(clippy::too_many_arguments)]
    pub fn scheduled_job_add(
        &self,
        name: &str,
        schedule: &str,
        interval_secs: i64,
        next_run_ts: i64,
        prompt: &str,
        provider: &str,
        model: &str,
        read_chats: &[String],
        write_chats: &[String],
    ) -> Result<i64> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let read_json = serde_json::to_string(read_chats).unwrap_or_else(|_| "[]".into());
        let write_json = serde_json::to_string(write_chats).unwrap_or_else(|_| "[]".into());
        conn.execute(
            "INSERT INTO scheduled_jobs
             (name, schedule, interval_secs, next_run_ts, enabled, prompt, provider, model, read_chats_json, write_chats_json)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8, ?9)",
            params![
                name,
                schedule,
                interval_secs.max(60),
                next_run_ts,
                prompt,
                provider,
                model,
                read_json,
                write_json
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Lista todas as tarefas do scheduler.
    pub fn scheduled_jobs_list(&self) -> Result<Vec<ScheduledJob>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare(
            "SELECT id, name, schedule, interval_secs, next_run_ts, enabled, prompt,
                    provider, model, read_chats_json, write_chats_json, last_run_ts, last_status
             FROM scheduled_jobs
             ORDER BY id DESC",
        )?;
        let rows = stmt.query_map([], scheduled_job_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Retorna tarefas ativas prontas para execução.
    pub fn scheduled_jobs_due(&self, now_ts: i64) -> Result<Vec<ScheduledJob>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare(
            "SELECT id, name, schedule, interval_secs, next_run_ts, enabled, prompt,
                    provider, model, read_chats_json, write_chats_json, last_run_ts, last_status
             FROM scheduled_jobs
             WHERE enabled = 1 AND next_run_ts <= ?1
             ORDER BY next_run_ts ASC",
        )?;
        let rows = stmt.query_map(params![now_ts], scheduled_job_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Atualiza resultado da última execução e agenda a próxima.
    pub fn scheduled_job_update_run(
        &self,
        id: i64,
        next_run_ts: i64,
        last_run_ts: i64,
        last_status: &str,
    ) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "UPDATE scheduled_jobs SET next_run_ts = ?2, last_run_ts = ?3, last_status = ?4 WHERE id = ?1",
            params![id, next_run_ts, last_run_ts, last_status],
        )?;
        Ok(())
    }

    /// Ativa ou pausa uma tarefa do scheduler.
    pub fn scheduled_job_set_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "UPDATE scheduled_jobs SET enabled = ?2 WHERE id = ?1",
            params![id, i64::from(enabled)],
        )?;
        Ok(())
    }

    /// Exclui uma tarefa do scheduler.
    pub fn scheduled_job_delete(&self, id: i64) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute("DELETE FROM scheduled_jobs WHERE id = ?1", params![id])?;
        Ok(())
    }
}

/// Mensagem agendada para envio futuro.
#[derive(Clone, Debug)]
pub struct ScheduledMessage {
    pub id: i64,
    pub account: String,
    pub chat_jid: String,
    pub body: String,
    pub send_at: i64,
    pub status: String,
    pub created_ts: i64,
    pub error: Option<String>,
}

fn scheduled_message_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledMessage> {
    Ok(ScheduledMessage {
        id: row.get(0)?,
        account: row.get(1)?,
        chat_jid: row.get(2)?,
        body: row.get(3)?,
        send_at: row.get(4)?,
        status: row.get(5)?,
        created_ts: row.get(6)?,
        error: row.get(7)?,
    })
}

/// Tarefa recorrente de automação/IA com permissões explícitas de leitura e escrita.
#[derive(Clone, Debug)]
pub struct ScheduledJob {
    pub id: i64,
    pub name: String,
    pub schedule: String,
    pub interval_secs: i64,
    pub next_run_ts: i64,
    pub enabled: bool,
    pub prompt: String,
    pub provider: String,
    pub model: String,
    pub read_chats: Vec<String>,
    pub write_chats: Vec<String>,
    pub last_run_ts: i64,
    pub last_status: String,
}

fn scheduled_job_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledJob> {
    let read_json: String = row.get(9)?;
    let write_json: String = row.get(10)?;
    Ok(ScheduledJob {
        id: row.get(0)?,
        name: row.get(1)?,
        schedule: row.get(2)?,
        interval_secs: row.get(3)?,
        next_run_ts: row.get(4)?,
        enabled: row.get::<_, i64>(5)? != 0,
        prompt: row.get(6)?,
        provider: row.get(7)?,
        model: row.get(8)?,
        read_chats: serde_json::from_str(&read_json).unwrap_or_default(),
        write_chats: serde_json::from_str(&write_json).unwrap_or_default(),
        last_run_ts: row.get(11)?,
        last_status: row.get(12)?,
    })
}

fn tg_peer_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TgPeer> {
    Ok(TgPeer {
        peer_key: row.get(0)?,
        peer_id: row.get(1)?,
        kind: row.get(2)?,
        access_hash: row.get(3)?,
        username: row.get(4)?,
        phone: row.get(5)?,
        title: row.get(6)?,
        first_name: row.get(7)?,
        last_name: row.get(8)?,
        is_bot: row.get::<_, i64>(9)? != 0,
        updated: row.get(10)?,
    })
}

/// Sessão Telegram: identidade do usuário e cursores do fluxo de updates.
#[derive(Clone, Debug, Default)]
pub struct TgSession {
    pub user_id: Option<i64>,
    pub username: Option<String>,
    pub phone: Option<String>,
    pub display_name: Option<String>,
    pub is_bot: bool,
    /// DC "casa" da conta — para onde novas conexões primárias vão.
    pub dc: i32,
    /// Cursores do canal de updates (pts/qts/seq/date) — persistir antes de
    /// confirmar processamento, senão updates se perdem em crash.
    pub pts: i64,
    pub qts: i64,
    pub seq: i64,
    pub date: i64,
    pub api_id: Option<i32>,
    pub api_hash: Option<String>,
}

/// Auth key de um DC do Telegram. O conteúdo nunca entra em logs/Debug.
#[derive(Clone)]
pub struct TgDcAuth {
    pub dc: i32,
    pub auth_key: Vec<u8>,
    pub server_salt: i64,
    /// Diferença (segundos) entre o relógio do servidor e o local — o `msg_id`
    /// depende do tempo do servidor, derivado na resposta do handshake.
    pub time_offset: i32,
}

impl std::fmt::Debug for TgDcAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TgDcAuth")
            .field("dc", &self.dc)
            .field("server_salt", &self.server_salt)
            .field("time_offset", &self.time_offset)
            .field("auth_key", &"<redacted>")
            .finish()
    }
}

/// Peer do Telegram (usuário, grupo legado ou canal/supergrupo) com o
/// `access_hash` exigido pelas RPCs — sem ele o Telegram recusa operações.
#[derive(Clone, Debug)]
pub struct TgPeer {
    /// Chave canônica `tg:user:<id>`, `tg:chat:<id>` ou `tg:channel:<id>` —
    /// a mesma usada como `jid` em chats/messages para reaproveitar FTS5.
    pub peer_key: String,
    pub peer_id: i64,
    pub kind: String,
    pub access_hash: Option<i64>,
    pub username: Option<String>,
    pub phone: Option<String>,
    pub title: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub is_bot: bool,
    pub updated: i64,
}

impl TgPeer {
    /// Nome de exibição: título do grupo/canal ou nome completo do usuário.
    pub fn display_name(&self) -> Option<String> {
        if let Some(t) = &self.title {
            return Some(t.clone());
        }
        match (&self.first_name, &self.last_name) {
            (Some(f), Some(l)) => Some(format!("{f} {l}")),
            (Some(f), None) => Some(f.clone()),
            (None, Some(l)) => Some(l.clone()),
            (None, None) => self.username.as_ref().map(|u| format!("@{u}")),
        }
    }
}

/// Chave canônica de peer — usada como `jid` nas tabelas chats/messages.
pub fn tg_peer_key(kind: &str, id: i64) -> String {
    format!("tg:{kind}:{id}")
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ChatSummary {
    pub jid: String,
    pub name: Option<String>,
    pub last_ts: i64,
    pub unread: u32,
    pub pinned: bool,
    pub archived: bool,
}

/// Linha agregada de conversa: (jid, nome, ts da última, não-lidas).
pub type ChatRow = (String, Option<String>, i64, u32);

/// Linha de conversa com metadados de fixação e silenciamento.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ChatMetaRow {
    pub jid: String,
    pub name: Option<String>,
    pub last_ts: i64,
    pub unread: u32,
    pub pinned: bool,
    pub mute_until: i64,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct StoredMessage {
    pub chat_jid: String,
    pub msg_id: String,
    pub sender: String,
    pub ts: i64,
    pub from_me: bool,
    pub kind: String,
    pub body: Option<String>,
    #[serde(skip)]
    pub raw: Option<Vec<u8>>,
    pub media_path: Option<String>,
    pub status: String,
    /// stanza id da mensagem citada, quando é resposta
    pub quoted_id: Option<String>,
    /// prévia do texto da mensagem citada
    pub quoted_body: Option<String>,
    /// emoji da última reação (o banco guarda uma só — suficiente para a bolha)
    pub reactions: Option<String>,
}

fn arr32(v: &[u8]) -> Result<[u8; 32]> {
    v.try_into().map_err(|_| StoreError::Corrupt("chave 32"))
}

fn arr64(v: &[u8]) -> Result<[u8; 64]> {
    v.try_into().map_err(|_| StoreError::Corrupt("chave 64"))
}

fn map_stored_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
    Ok(StoredMessage {
        chat_jid: row.get(0)?,
        msg_id: row.get(1)?,
        sender: row.get(2)?,
        ts: row.get(3)?,
        from_me: row.get::<_, i64>(4)? != 0,
        kind: row.get(5)?,
        body: row.get(6)?,
        raw: row.get(7)?,
        media_path: row.get(8)?,
        status: row.get(9)?,
        quoted_id: row.get(10).ok().flatten(),
        quoted_body: row.get(11).ok().flatten(),
        reactions: row.get(12).ok().flatten(),
    })
}

/// Constrói uma consulta FTS5 segura (sem risco de sintaxe inválida/injeção),
/// envolvendo cada termo alfanumérico em aspas com busca por prefixo.
fn build_fts5_query(raw: &str) -> Option<String> {
    let mut terms = Vec::new();
    for token in raw.split_whitespace() {
        let cleaned: String = token
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !cleaned.is_empty() {
            terms.push(format!("\"{cleaned}\"*"));
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn acquire_exclusive_lock(lock_path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(lock_path)
        .map_err(StoreError::Io)?;
    restrict_file_0600(lock_path);
    // SAFETY: fd válido enquanto `lock_file` vive
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(StoreError::Locked(lock_path.to_path_buf()));
    }
    Ok(lock_file)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn acquire_exclusive_lock(lock_path: &Path) -> Result<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(StoreError::Io)?;
    // SAFETY: OVERLAPPED é POD zerado e o handle pertence a `lock_file` vivo
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            lock_file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &raw mut overlapped,
        )
    };
    if ok == 0 {
        return Err(StoreError::Locked(lock_path.to_path_buf()));
    }
    Ok(lock_file)
}

#[cfg(not(any(unix, windows)))]
fn acquire_exclusive_lock(lock_path: &Path) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .map_err(StoreError::Io)
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(StoreError::Io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn restrict_file_0600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn restrict_sqlite_files(db_path: &Path) {
    restrict_file_0600(db_path);
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    restrict_file_0600(Path::new(&wal));
    let mut shm = db_path.as_os_str().to_os_string();
    shm.push("-shm");
    restrict_file_0600(Path::new(&shm));
}

fn _unused_zeroizing(_b: Zeroizing<Vec<u8>>) {}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn dispositivo_roundtrip() {
        let store = Store::open_memory().unwrap();
        let device = Device::generate();
        store.save_device(&device).unwrap();
        let loaded = store.device().unwrap().unwrap();
        assert_eq!(loaded.registration_id, device.registration_id);
        assert_eq!(loaded.identity.public, device.identity.public);
        assert!(loaded.jid.is_none());
    }

    #[test]
    fn registration_id_no_intervalo() {
        for _ in 0..20 {
            let d = Device::generate();
            assert!(d.registration_id >= 1 && d.registration_id <= 16380);
        }
    }

    #[test]
    fn prekeys_ciclo() {
        let store = Store::open_memory().unwrap();
        let kp = rz_signal::KeyPair::generate();
        store.store_prekey(5, &kp, false).unwrap();
        let loaded = store.prekey(5).unwrap().unwrap();
        assert_eq!(loaded.public, kp.public);
        assert_eq!(store.unuploaded_prekey_count().unwrap(), 1);
        store.mark_prekeys_uploaded().unwrap();
        assert_eq!(store.unuploaded_prekey_count().unwrap(), 0);
        store.delete_prekey(5).unwrap();
        assert!(store.prekey(5).unwrap().is_none());
    }

    #[test]
    fn sessao_roundtrip() {
        let store = Store::open_memory().unwrap();
        let record = rz_signal::SessionRecord::default();
        store.save_session("123.0", &record).unwrap();
        assert!(store.session("123.0").unwrap().is_some());
        store.delete_session("123.0").unwrap();
        assert!(store.session("123.0").unwrap().is_none());
    }

    #[test]
    fn mapa_lid() {
        let store = Store::open_memory().unwrap();
        store.save_lid_mapping("5511", "999888").unwrap();
        assert_eq!(store.lid_for_pn("5511").unwrap().as_deref(), Some("999888"));
        assert_eq!(store.pn_for_lid("999888").unwrap().as_deref(), Some("5511"));
    }

    #[test]
    fn open_locked_exclusivo() {
        let dir = std::env::temp_dir().join(format!("rz-store-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");
        let first = Store::open_locked(&db).unwrap();
        assert!(matches!(
            Store::open_locked(&db),
            Err(StoreError::Locked(_))
        ));
        drop(first);
        assert!(Store::open_locked(&db).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn tg_session_roundtrip() {
        let store = Store::open_memory().unwrap();
        assert!(store.tg_session().unwrap().is_none());
        let sess = TgSession {
            user_id: Some(123_456_789),
            username: Some("testbot".into()),
            phone: Some("+5511999999999".into()),
            display_name: Some("Teste".into()),
            is_bot: false,
            dc: 2,
            pts: 100,
            qts: 50,
            seq: 30,
            date: 1_700_000_000,
            api_id: Some(12345),
            api_hash: Some("hash".into()),
        };
        store.save_tg_session(&sess).unwrap();
        let loaded = store.tg_session().unwrap().unwrap();
        assert_eq!(loaded.user_id, Some(123_456_789));
        assert_eq!(loaded.dc, 2);
        assert_eq!(loaded.pts, 100);
        assert_eq!(loaded.api_id, Some(12345));
        // cursores atualizam sem perder identidade
        store
            .tg_save_update_cursors(200, 100, 60, 1_700_000_100)
            .unwrap();
        let loaded = store.tg_session().unwrap().unwrap();
        assert_eq!(loaded.pts, 200);
        assert_eq!(loaded.user_id, Some(123_456_789), "identidade preservada");
    }

    #[test]
    fn tg_dc_auth_roundtrip_e_wipe() {
        let store = Store::open_memory().unwrap();
        let auth = TgDcAuth {
            dc: 2,
            auth_key: vec![7u8; 256],
            server_salt: 12_345_678_901_234_567,
            time_offset: -3,
        };
        store.save_tg_dc_auth(&auth).unwrap();
        let loaded = store.tg_dc_auth(2).unwrap().unwrap();
        assert_eq!(loaded.auth_key, vec![7u8; 256]);
        assert_eq!(loaded.server_salt, 12_345_678_901_234_567);
        assert_eq!(loaded.time_offset, -3);
        // auth key de 256 bytes sobrevive intacta (não truncar é crítico)
        assert_eq!(loaded.auth_key.len(), 256);
        assert!(store.tg_dc_auth(4).unwrap().is_none());
        // wipe remove sessão, auth e peers de telegram
        store.wipe_tg_session().unwrap();
        assert!(store.tg_dc_auth(2).unwrap().is_none());
    }

    #[test]
    fn tg_peers_resolve_por_username_e_phone() {
        let store = Store::open_memory().unwrap();
        let user = TgPeer {
            peer_key: tg_peer_key("user", 111),
            peer_id: 111,
            kind: "user".into(),
            access_hash: Some(987_654_321),
            username: Some("FulanoDev".into()),
            phone: Some("+5511987654321".into()),
            title: None,
            first_name: Some("Fulano".into()),
            last_name: Some("Silva".into()),
            is_bot: false,
            updated: 1_700_000_000,
        };
        store.upsert_tg_peer(&user).unwrap();
        // case-insensitive no username, com ou sem @
        let by_user = store.tg_resolve_peer("@fulanodev").unwrap().unwrap();
        assert_eq!(by_user.peer_id, 111);
        assert_eq!(by_user.access_hash, Some(987_654_321));
        assert_eq!(by_user.display_name().as_deref(), Some("Fulano Silva"));
        let by_phone = store.tg_resolve_peer("+5511987654321").unwrap().unwrap();
        assert_eq!(by_phone.peer_key, "tg:user:111");
        // chave canônica convive nas tabelas compartilhadas de chat/mensagem
        store
            .upsert_chat(&user.peer_key, user.display_name().as_deref(), 42)
            .unwrap();
        let chats = store.list_chats().unwrap();
        assert_eq!(chats[0].jid, "tg:user:111");
        // upsert preserva access_hash quando novo valor é None
        let mut update = user;
        update.access_hash = None;
        update.updated = 1_700_000_001;
        store.upsert_tg_peer(&update).unwrap();
        let reloaded = store.tg_peer("tg:user:111").unwrap().unwrap();
        assert_eq!(
            reloaded.access_hash,
            Some(987_654_321),
            "access_hash preservado"
        );
    }

    #[test]
    fn tg_channel_display_name_usa_titulo() {
        let channel = TgPeer {
            peer_key: tg_peer_key("channel", 222),
            peer_id: 222,
            kind: "channel".into(),
            access_hash: None,
            username: None,
            phone: None,
            title: Some("Canal Teste".into()),
            first_name: None,
            last_name: None,
            is_bot: false,
            updated: 0,
        };
        assert_eq!(channel.display_name().as_deref(), Some("Canal Teste"));
    }

    #[test]
    fn chats_with_meta_ordena_fixados_primeiro_e_respeita_mute() {
        let store = Store::open_memory().unwrap();
        store
            .upsert_chat("a@s.whatsapp.net", Some("Antiga"), 100)
            .unwrap();
        store
            .upsert_chat("b@s.whatsapp.net", Some("Recente"), 500)
            .unwrap();
        store.chat_set_pinned("a@s.whatsapp.net", true).unwrap();
        store.chat_set_mute("b@s.whatsapp.net", 1000).unwrap();

        let rows = store.chats_with_meta().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].jid, "a@s.whatsapp.net");
        assert!(rows[0].pinned);
        assert_eq!(rows[1].jid, "b@s.whatsapp.net");
        assert_eq!(rows[1].mute_until, 1000);
        assert!(store.chat_is_muted("b@s.whatsapp.net", 999));
        assert!(!store.chat_is_muted("b@s.whatsapp.net", 1000));
        assert!(!store.chat_is_muted("a@s.whatsapp.net", 500));
    }

    #[test]
    fn transcription_cache_roundtrip() {
        let store = Store::open_memory().unwrap();
        assert_eq!(
            store.get_transcription("c@s.whatsapp.net", "m1").unwrap(),
            None
        );
        store
            .save_transcription("c@s.whatsapp.net", "m1", "olá mundo", 1234)
            .unwrap();
        assert_eq!(
            store
                .get_transcription("c@s.whatsapp.net", "m1")
                .unwrap()
                .as_deref(),
            Some("olá mundo")
        );
        store
            .save_transcription("c@s.whatsapp.net", "m1", "olá atualizado", 1235)
            .unwrap();
        assert_eq!(
            store
                .get_transcription("c@s.whatsapp.net", "m1")
                .unwrap()
                .as_deref(),
            Some("olá atualizado")
        );
    }
}
