//! Persistência SQLite do Rustzap.
//!
//! Conteúdo sensível (chaves privadas) é gravado como blob opaco; a proteção
//! em repouso fica a cargo do sistema de arquivos do usuário — o banco fica
//! em diretório 0700 e nunca entra em logs.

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
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    body, content='messages', content_rowid='rowid'
);
CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, body) VALUES (new.rowid, new.body);
END;
CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, body) VALUES('delete', old.rowid, old.body);
END;
CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, body) VALUES('delete', old.rowid, old.body);
    INSERT INTO messages_fts(rowid, body) VALUES (new.rowid, new.body);
END;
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
        getrandom::fill(&mut randomness).expect("rng");
        let signed_pre_key_signature = rz_signal::xeddsa_sign(
            &identity.private,
            &rz_signal::tagged_key(&signed_pre_key.public),
            &randomness,
        );
        let mut adv_secret = [0u8; 32];
        getrandom::fill(&mut adv_secret).expect("rng");
        let mut registration = [0u8; 4];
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
/// isola operações pesadas em spawn_blocking quando necessário.
pub struct Store {
    conn: Mutex<Connection>,
    /// trava de instância única (flock em `<db>.lock`); solta no drop ou
    /// quando o processo morre
    _lock: Option<std::fs::File>,
}

impl Store {
    /// Abre o banco com trava exclusiva: duas instâncias no mesmo banco
    /// corrompem o ratchet Signal. O `flock` é do inode e o kernel o solta
    /// mesmo com `kill -9`. Nunca apague `<db>.lock` com instância viva.
    #[allow(unsafe_code)]
    pub fn open_locked(path: &Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_private_dir(parent)?;
            }
        }
        let lock_path = path.with_extension("lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&lock_path)
            .map_err(StoreError::Io)?;
        restrict_file_0600(&lock_path);
        // SAFETY: fd válido enquanto `lock_file` vive
        if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(StoreError::Locked(lock_path));
        }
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
        conn.execute_batch(SCHEMA)?;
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute_batch(
            "DELETE FROM device; DELETE FROM prekeys; DELETE FROM sessions;
             DELETE FROM identities; DELETE FROM sender_keys; DELETE FROM lid_map;
             DELETE FROM app_state_keys; DELETE FROM app_state_versions;
             DELETE FROM chats; DELETE FROM messages; DELETE FROM kv;",
        )?;
        Ok(())
    }

    // ---------- prekeys ----------

    pub fn store_prekey(&self, id: u32, key: &rz_signal::KeyPair, uploaded: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("DELETE FROM prekeys WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn last_prekey_id(&self) -> Result<u32> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn
            .query_row("SELECT MAX(id) FROM prekeys", [], |row| {
                row.get::<_, Option<u32>>(0)
            })?
            .unwrap_or(0))
    }

    pub fn unuploaded_prekey_count(&self) -> Result<u32> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM prekeys WHERE uploaded = 0",
            [],
            |row| row.get::<_, u32>(0),
        )?)
    }

    pub fn mark_prekeys_uploaded(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("UPDATE prekeys SET uploaded = 1 WHERE uploaded = 0", [])?;
        Ok(())
    }

    // ---------- sessões signal ----------

    pub fn session(&self, address: &str) -> Result<Option<rz_signal::SessionRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR REPLACE INTO sessions (address, record) VALUES (?1, ?2)",
            params![address, record.encode()],
        )?;
        Ok(())
    }

    pub fn delete_session(&self, address: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("DELETE FROM sessions WHERE address = ?1", params![address])?;
        Ok(())
    }

    // ---------- identidades ----------

    pub fn identity(&self, address: &str) -> Result<Option<[u8; 32]>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR REPLACE INTO identities (address, key) VALUES (?1, ?2)",
            params![address, key.as_slice()],
        )?;
        Ok(())
    }

    pub fn delete_identity(&self, address: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR REPLACE INTO sender_keys (group_id, sender, record) VALUES (?1, ?2, ?3)",
            params![group, sender, record.encode()],
        )?;
        Ok(())
    }

    // ---------- mapa PN<->LID ----------

    pub fn lid_for_pn(&self, pn: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn
            .query_row(
                "SELECT lid FROM lid_map WHERE pn = ?1",
                params![pn],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn pn_for_lid(&self, lid: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn
            .query_row(
                "SELECT pn FROM lid_map WHERE lid = ?1",
                params![lid],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn save_lid_mapping(&self, pn: &str, lid: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR REPLACE INTO lid_map (pn, lid) VALUES (?1, ?2)",
            params![pn, lid],
        )?;
        Ok(())
    }

    // ---------- conversas e mensagens ----------

    pub fn upsert_chat(&self, jid: &str, name: Option<&str>, last_ts: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO chats (jid, name, last_ts) VALUES (?1, ?2, ?3)
             ON CONFLICT (jid) DO UPDATE SET
                name = COALESCE(?2, chats.name),
                last_ts = MAX(chats.last_ts, ?3)",
            params![jid, name, last_ts],
        )?;
        Ok(())
    }

    pub fn chats(&self) -> Result<Vec<(String, Option<String>, i64, u32)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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

    pub fn chat_name(&self, jid: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn
            .query_row(
                "SELECT name FROM chats WHERE jid = ?1",
                params![jid],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn chat_set_unread(&self, jid: &str, unread: u32) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "UPDATE chats SET unread = ?2 WHERE jid = ?1",
            params![jid, unread],
        )?;
        Ok(())
    }

    pub fn list_chats(&self) -> Result<Vec<ChatSummary>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_message(&self, msg: &StoredMessage) -> Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO chats (jid, mute_until, last_ts) VALUES (?1, ?2, 0)
             ON CONFLICT(jid) DO UPDATE SET mute_until = ?2",
            params![jid, until],
        )?;
        Ok(())
    }

    pub fn chat_set_archived(&self, jid: &str, archived: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO chats (jid, archived, last_ts) VALUES (?1, ?2, 0)
             ON CONFLICT(jid) DO UPDATE SET archived = ?2",
            params![jid, archived as i64],
        )?;
        Ok(())
    }

    pub fn chat_set_pinned(&self, jid: &str, pinned: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO chats (jid, pinned, last_ts) VALUES (?1, ?2, 0)
             ON CONFLICT(jid) DO UPDATE SET pinned = ?2",
            params![jid, pinned as i64],
        )?;
        Ok(())
    }

    pub fn chat_inc_unread(&self, jid: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO chats (jid, unread) VALUES (?1, 1)
             ON CONFLICT(jid) DO UPDATE SET unread = unread + 1",
            params![jid],
        )?;
        Ok(())
    }

    pub fn unread_message_ids(&self, chat_jid: &str, limit: u32) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        conn.execute(
            "INSERT OR REPLACE INTO app_state_keys (key_id, key_data, ts) VALUES (?1, ?2, ?3)",
            params![key_id, key_data, now],
        )?;
        Ok(())
    }

    pub fn appstate_key(&self, key_id: &[u8]) -> Result<Option<Vec<u8>>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "UPDATE messages SET body = NULL, type = 'revoked' WHERE msg_id = ?1",
            params![msg_id],
        )?;
        Ok(())
    }

    /// Remove a mensagem apenas localmente ("apagar para mim").
    pub fn message_delete_local(&self, msg_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("DELETE FROM messages WHERE msg_id = ?1", params![msg_id])?;
        Ok(())
    }

    pub fn message_edit_body(&self, msg_id: &str, body: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "UPDATE messages SET body = ?2 WHERE msg_id = ?1",
            params![msg_id, body],
        )?;
        Ok(())
    }

    pub fn message_set_status(&self, msg_id: &str, status: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "UPDATE messages SET media_path = ?2 WHERE msg_id = ?1",
            params![msg_id, path],
        )?;
        Ok(())
    }

    pub fn message_by_id(&self, msg_id: &str) -> Result<Option<StoredMessage>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn
            .query_row(
                "SELECT raw FROM messages WHERE msg_id = ?1 ORDER BY ts DESC LIMIT 1",
                params![msg_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn messages_for_chat(
        &self,
        chat_jid: &str,
        limit: u32,
        before_ts: Option<i64>,
    ) -> Result<Vec<StoredMessage>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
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
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn search_messages(&self, query: &str, limit: u32) -> Result<Vec<StoredMessage>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
            let results: Vec<StoredMessage> = rows.filter_map(|r| r.ok()).collect();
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
        Ok(rows.filter_map(|r| r.ok()).collect())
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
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
            let results: Vec<StoredMessage> = rows.filter_map(|r| r.ok()).collect();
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
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Lista/busca contatos conhecidos do WhatsApp (tabela `chats` + `pushname:*` em `kv`)
    /// por nome ou número, deduplicados por JID canônico.
    pub fn search_contacts(&self, query: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let needle = query.trim().to_lowercase();
        let needle_digits: String = needle.chars().filter(|c| c.is_ascii_digit()).collect();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());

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
                    let jid = if let Some(pn) = lid_to_pn.get(user) {
                        format!("{pn}@s.whatsapp.net")
                    } else if known_lids.contains(user) {
                        format!("{user}@lid")
                    } else {
                        format!("{user}@s.whatsapp.net")
                    };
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

        results.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("DELETE FROM kv WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn kv_get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |row| {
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
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR REPLACE INTO kv (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }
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
}
