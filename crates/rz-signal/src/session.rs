//! Sessão `Double Ratchet` 1:1: `X3DH`, envio, recebimento e chaves puladas.
//!
//! Limites do perfil `WhatsApp`: até 2000 chaves puladas por cadeia, 5 cadeias
//! receptoras, limite de 2000 mensagens futuras (25000 para o próprio usuário).

use prost::Message;
use rz_proto::signal_records as pb;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::crypto;
use crate::error::{Result, SignalError};
use crate::keys::{agreement, tagged_key, KeyPair};
use crate::wire::{PreKeySignalMessage, SignalMessage};

pub const MAX_SKIPPED: usize = 2000;
pub const MAX_RECEIVER_CHAINS: usize = 5;
pub const MAX_ARCHIVED_SESSIONS: usize = 20;
pub const PEER_FUTURE_LIMIT: u32 = 2000;
pub const SELF_FUTURE_LIMIT: u32 = 25000;

#[allow(dead_code)]
#[derive(Clone, PartialEq, Eq)]
pub struct ChainKey {
    pub index: u32,
    pub key: [u8; 32],
}

impl std::fmt::Debug for ChainKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChainKey")
            .field("index", &self.index)
            .field("key", &"<redacted>")
            .finish()
    }
}

impl Drop for ChainKey {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

#[derive(Clone)]
pub struct SkippedKey {
    pub index: u32,
    pub seed: [u8; 32],
}

impl std::fmt::Debug for SkippedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkippedKey")
            .field("index", &self.index)
            .field("seed", &"<redacted>")
            .finish()
    }
}

impl Drop for SkippedKey {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

#[derive(Clone)]
pub struct Chain {
    /// Chave pública do ratchet desta cadeia.
    pub ratchet: [u8; 32],
    /// Presente apenas na cadeia de envio.
    pub private: Option<[u8; 32]>,
    pub index: u32,
    pub key: [u8; 32],
    pub skipped: Vec<SkippedKey>,
}

impl std::fmt::Debug for Chain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chain")
            .field("index", &self.index)
            .field("has_private", &self.private.is_some())
            .field("skipped_len", &self.skipped.len())
            .finish_non_exhaustive()
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        if let Some(ref mut priv_key) = self.private {
            priv_key.zeroize();
        }
        self.key.zeroize();
    }
}

impl Chain {
    fn new(ratchet: [u8; 32], private: Option<[u8; 32]>, key: [u8; 32]) -> Self {
        Self {
            ratchet,
            private,
            index: 0,
            key,
            skipped: Vec::new(),
        }
    }

    /// Avança a cadeia e produz a semente da mensagem corrente.
    fn step(&mut self) -> Result<(u32, [u8; 32])> {
        let next = self
            .index
            .checked_add(1)
            .ok_or(SignalError::CounterExhausted)?;
        let (seed, next_key) = crypto::chain_step(&self.key);
        let index = self.index;
        self.key = next_key;
        self.index = next;
        Ok((index, seed))
    }

    /// Obtém a semente para `index`, avançando a cadeia se necessário e
    /// guardando chaves puladas; consome a pulada se já existir.
    #[allow(dead_code)]
    fn take(&mut self, index: u32, future_limit: u32) -> Result<(u32, [u8; 32])> {
        if index < self.index {
            if let Some(pos) = self.skipped.iter().position(|k| k.index == index) {
                let key = self.skipped.remove(pos);
                return Ok((key.index, key.seed));
            }
            return Err(SignalError::Duplicate);
        }
        if index - self.index > future_limit {
            return Err(SignalError::FutureMessage);
        }
        while self.index < index {
            let (idx, seed) = self.step()?;
            self.skipped.push(SkippedKey { index: idx, seed });
            if self.skipped.len() > MAX_SKIPPED {
                self.skipped.remove(0);
            }
        }
        self.step()
    }
}

#[derive(Clone, Debug)]
pub struct PendingPreKey {
    pub pre_key_id: Option<u32>,
    pub signed_pre_key_id: u32,
    pub base_key: [u8; 32],
}

#[derive(Clone)]
pub struct SessionState {
    pub version: u32,
    pub local_identity: [u8; 32],
    pub remote_identity: [u8; 32],
    pub root_key: [u8; 32],
    pub previous_counter: u32,
    pub local_registration: u32,
    pub remote_registration: u32,
    pub sender_chain: Option<Chain>,
    pub receiver_chains: Vec<Chain>,
    pub pending_pre_key: Option<PendingPreKey>,
    pub alice_base_key: Option<[u8; 32]>,
}

impl std::fmt::Debug for SessionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionState")
            .field("version", &self.version)
            .field("local_registration", &self.local_registration)
            .field("remote_registration", &self.remote_registration)
            .field("receiver_chains_len", &self.receiver_chains.len())
            .field("root_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl Drop for SessionState {
    fn drop(&mut self) {
        self.root_key.zeroize();
    }
}

/// Resultado de uma descriptografia que criou sessão nova a partir de prekey.
pub struct DecryptOutcome {
    pub plaintext: Vec<u8>,
    /// ID do prekey único consumido — o chamador deve apagá-lo do armazenamento.
    pub consumed_prekey_id: Option<u32>,
}

impl SessionState {
    /// `X3DH` lado do iniciador (Alice), versão clássica curve25519.
    ///
    /// Verifica a assinatura do prekey assinado antes de derivar qualquer coisa.
    #[allow(clippy::too_many_arguments)]
    pub fn initialize_initiator(
        local_identity: &KeyPair,
        local_registration: u32,
        remote_identity: [u8; 32],
        remote_registration: u32,
        remote_signed_pre_key: [u8; 32],
        remote_signed_pre_key_id: u32,
        remote_signed_pre_key_signature: &[u8; 64],
        remote_one_time_pre_key: Option<(u32, [u8; 32])>,
        base_key: &KeyPair,
    ) -> Result<Self> {
        crate::keys::xeddsa_verify(
            &remote_identity,
            &tagged_key(&remote_signed_pre_key),
            remote_signed_pre_key_signature,
        )?;

        let dh1 = agreement(&local_identity.private, &remote_signed_pre_key)?;
        let dh2 = agreement(&base_key.private, &remote_identity)?;
        let dh3 = agreement(&base_key.private, &remote_signed_pre_key)?;
        let dh4 = match remote_one_time_pre_key {
            Some((_, pubk)) => Some(agreement(&base_key.private, &pubk)?),
            None => None,
        };
        let (root, initial_chain) = x3dh_secrets(&dh1, &dh2, &dh3, dh4.as_ref())?;

        // Primeiro passo de ratchet: chave nova contra o prekey assinado remoto.
        let ratchet = KeyPair::generate();
        let shared = agreement(&ratchet.private, &remote_signed_pre_key)?;
        let (next_root, sending) = crypto::root_step_from_shared(&root, &shared)?;

        let mut receiver = Chain::new(remote_signed_pre_key, None, initial_chain);
        receiver.index = 0;
        Ok(Self {
            version: 3,
            local_identity: local_identity.public,
            remote_identity,
            root_key: next_root,
            previous_counter: 0,
            local_registration,
            remote_registration,
            sender_chain: Some(Chain::new(ratchet.public, Some(ratchet.private), sending)),
            receiver_chains: vec![receiver],
            pending_pre_key: Some(PendingPreKey {
                pre_key_id: remote_one_time_pre_key.map(|(id, _)| id),
                signed_pre_key_id: remote_signed_pre_key_id,
                base_key: base_key.public,
            }),
            alice_base_key: Some(base_key.public),
        })
    }

    /// `X3DH` lado do respondedor (Bob), a partir de um `PreKeySignalMessage`.
    #[allow(clippy::too_many_arguments)]
    pub fn initialize_responder(
        local_identity: &KeyPair,
        local_registration: u32,
        local_signed_pre_key: &KeyPair,
        local_one_time_pre_key: Option<&KeyPair>,
        remote_identity: [u8; 32],
        remote_base_key: [u8; 32],
        remote_registration: u32,
    ) -> Result<Self> {
        if !crate::keys::is_canonical_public_key(&remote_base_key) {
            return Err(SignalError::NonCanonicalKey);
        }
        let dh1 = agreement(&local_signed_pre_key.private, &remote_identity)?;
        let dh2 = agreement(&local_identity.private, &remote_base_key)?;
        let dh3 = agreement(&local_signed_pre_key.private, &remote_base_key)?;
        let dh4 = match local_one_time_pre_key {
            Some(key) => Some(agreement(&key.private, &remote_base_key)?),
            None => None,
        };
        let (root, chain) = x3dh_secrets(&dh1, &dh2, &dh3, dh4.as_ref())?;
        Ok(Self {
            version: 3,
            local_identity: local_identity.public,
            remote_identity,
            root_key: root,
            previous_counter: 0,
            local_registration,
            remote_registration,
            sender_chain: Some(Chain::new(
                local_signed_pre_key.public,
                Some(local_signed_pre_key.private),
                chain,
            )),
            receiver_chains: Vec::new(),
            pending_pre_key: None,
            alice_base_key: Some(remote_base_key),
        })
    }

    /// Criptografa `plaintext`. Se houver prekey pendente, embala como
    /// `PreKeySignalMessage`. Retorna os bytes e se é mensagem de prekey.
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<(Vec<u8>, bool)> {
        let sender = self.sender_chain.as_mut().ok_or(SignalError::MissingKey)?;
        let (index, seed) = sender.step()?;
        let ratchet = sender.ratchet;
        let (cipher, mac, iv) = crypto::expand_message_keys(&Zeroizing::new(seed))?;
        let ciphertext = crypto::encrypt_cbc(&cipher, &iv, plaintext);

        let mut msg = SignalMessage {
            ratchet,
            counter: index,
            previous_counter: self.previous_counter,
            ciphertext,
            mac: [0; 8],
        };
        let unsigned = msg.unsigned();
        let authentication = crypto::hmac_sha256(
            &mac,
            &[
                &tagged_key(&self.local_identity),
                &tagged_key(&self.remote_identity),
                &unsigned,
            ],
        );
        msg.mac.copy_from_slice(&authentication[..8]);
        let inner = msg.encode();

        if let Some(pending) = &self.pending_pre_key {
            let wrapper = PreKeySignalMessage {
                registration: self.local_registration,
                pre_key_id: pending.pre_key_id,
                signed_pre_key_id: pending.signed_pre_key_id,
                base_key: pending.base_key,
                identity: self.local_identity,
                message: inner,
            };
            Ok((wrapper.encode(), true))
        } else {
            Ok((inner, false))
        }
    }

    /// Descriptografa um `SignalMessage` (sem envelope de prekey).
    pub fn decrypt(&mut self, input: &[u8]) -> Result<Vec<u8>> {
        let (message, unsigned) = SignalMessage::decode(input)?;
        self.decrypt_message(&message, unsigned)
    }

    fn decrypt_message(&mut self, message: &SignalMessage, unsigned: &[u8]) -> Result<Vec<u8>> {
        let prepared = self.prepare_receive(message, unsigned)?;
        let plaintext = crypto::decrypt_cbc(&prepared.cipher, &prepared.iv, &message.ciphertext)?;
        // Só aplica a transição de cadeia depois de tudo verificado.
        self.pending_pre_key = None;
        prepared.update.apply(self);
        Ok(plaintext)
    }

    /// Autentica a mensagem e planeja a transição sem mutar a sessão.
    fn prepare_receive(&self, message: &SignalMessage, unsigned: &[u8]) -> Result<PreparedReceive> {
        let limit = if self.local_identity == self.remote_identity {
            SELF_FUTURE_LIMIT
        } else {
            PEER_FUTURE_LIMIT
        };

        if let Some(pos) = self
            .receiver_chains
            .iter()
            .position(|c| c.ratchet == message.ratchet)
        {
            let mut chain = self.receiver_chains[pos].clone();
            let auth = authenticate_chain(&mut chain, self, message, unsigned, limit)?;
            return Ok(PreparedReceive {
                cipher: auth.cipher,
                iv: auth.iv,
                update: ReceiveUpdate::Existing { index: pos, chain },
            });
        }

        // Nova chave de ratchet: deriva a cadeia receptora da raiz com a chave
        // privada de envio atual, autentica e só então ratcheia a resposta.
        let sender = self.sender_chain.as_ref().ok_or(SignalError::MissingKey)?;
        let private = sender.private.ok_or(SignalError::MissingKey)?;
        let shared = agreement(&private, &message.ratchet)?;
        let (receiving_root, receiving_key) =
            crypto::root_step_from_shared(&self.root_key, &shared)?;

        let mut receiving = Chain::new(message.ratchet, None, receiving_key);
        let auth = authenticate_chain(&mut receiving, self, message, unsigned, limit)?;

        let fresh = KeyPair::generate();
        let shared2 = agreement(&fresh.private, &message.ratchet)?;
        let (new_root, sending_key) = crypto::root_step_from_shared(&receiving_root, &shared2)?;

        Ok(PreparedReceive {
            cipher: auth.cipher,
            iv: auth.iv,
            update: ReceiveUpdate::Ratchet {
                receiving,
                fresh,
                new_root,
                sending_key,
                previous_counter: sender.index.saturating_sub(1),
            },
        })
    }

    /// Descriptografa um `PreKeySignalMessage`, criando a sessão se necessário.
    ///
    /// `lookup` resolve os prekeys locais pelos IDs do envelope.
    pub fn decrypt_pre_key(
        record: &mut SessionRecord,
        input: &[u8],
        local_identity: &KeyPair,
        local_registration: u32,
        signed_pre_key: &KeyPair,
        one_time_pre_key: Option<&KeyPair>,
    ) -> Result<DecryptOutcome> {
        let wrapper = PreKeySignalMessage::decode(input)?;

        // Se já existe sessão com esta base key, só descriptografa o interno.
        if let Some(current) = &mut record.current {
            if current.remote_identity == wrapper.identity
                && current.alice_base_key == Some(wrapper.base_key)
            {
                let plaintext = current.decrypt(&wrapper.message)?;
                return Ok(DecryptOutcome {
                    plaintext,
                    consumed_prekey_id: None,
                });
            }
        }
        for index in 0..record.previous.len() {
            let matches_base = {
                let archived = &record.previous[index];
                archived.remote_identity == wrapper.identity
                    && archived.alice_base_key == Some(wrapper.base_key)
            };
            if matches_base {
                let mut promoted = record.previous.remove(index);
                let plaintext = promoted.decrypt(&wrapper.message)?;
                record.install(promoted);
                return Ok(DecryptOutcome {
                    plaintext,
                    consumed_prekey_id: None,
                });
            }
        }

        // Nova sessão: valida prekeys declarados no envelope.
        if wrapper.pre_key_id.is_some() != one_time_pre_key.is_some() {
            return Err(SignalError::MissingKey);
        }
        if !crate::keys::is_canonical_public_key(&wrapper.base_key) {
            return Err(SignalError::NonCanonicalKey);
        }
        if record
            .current
            .as_ref()
            .is_some_and(|s| s.remote_identity != wrapper.identity)
        {
            return Err(SignalError::IdentityChanged);
        }

        let mut candidate = record.clone();
        let state = Self::initialize_responder(
            local_identity,
            local_registration,
            signed_pre_key,
            one_time_pre_key,
            wrapper.identity,
            wrapper.base_key,
            wrapper.registration,
        )?;
        candidate.install(state);
        let current = candidate.current.as_mut().ok_or(SignalError::MissingKey)?;
        let plaintext = current.decrypt(&wrapper.message)?;
        *record = candidate;
        Ok(DecryptOutcome {
            plaintext,
            consumed_prekey_id: wrapper.pre_key_id,
        })
    }

    // ---------- persistência ----------

    pub fn to_proto(&self) -> pb::SessionState {
        pb::SessionState {
            version: self.version,
            local_identity: self.local_identity.to_vec(),
            remote_identity: self.remote_identity.to_vec(),
            root_key: self.root_key.to_vec(),
            previous_counter: self.previous_counter,
            local_registration: self.local_registration,
            remote_registration: self.remote_registration,
            sender_chain: self.sender_chain.as_ref().map(chain_to_proto),
            receiver_chains: self.receiver_chains.iter().map(chain_to_proto).collect(),
            pending_pre_key: self.pending_pre_key.as_ref().map(|p| pb::PendingPreKey {
                pre_key_id: p.pre_key_id,
                signed_pre_key_id: Some(p.signed_pre_key_id as i32),
                base_key: p.base_key.to_vec(),
            }),
            alice_base_key: self.alice_base_key.map(|k| k.to_vec()).unwrap_or_default(),
        }
    }

    pub fn from_proto(p: pb::SessionState) -> Result<Self> {
        Ok(Self {
            version: p.version,
            local_identity: arr(&p.local_identity)?,
            remote_identity: arr(&p.remote_identity)?,
            root_key: arr(&p.root_key)?,
            previous_counter: p.previous_counter,
            local_registration: p.local_registration,
            remote_registration: p.remote_registration,
            sender_chain: p.sender_chain.map(chain_from_proto).transpose()?,
            receiver_chains: p
                .receiver_chains
                .into_iter()
                .map(chain_from_proto)
                .collect::<Result<Vec<_>>>()?,
            pending_pre_key: p
                .pending_pre_key
                .map(|pp| {
                    Ok(PendingPreKey {
                        pre_key_id: pp.pre_key_id,
                        signed_pre_key_id: pp.signed_pre_key_id.unwrap_or_default() as u32,
                        base_key: arr(&pp.base_key)?,
                    })
                })
                .transpose()?,
            alice_base_key: if p.alice_base_key.is_empty() {
                None
            } else {
                Some(arr(&p.alice_base_key)?)
            },
        })
    }
}

struct PreparedReceive {
    cipher: [u8; 32],
    iv: [u8; 16],
    update: ReceiveUpdate,
}

enum ReceiveUpdate {
    Existing {
        index: usize,
        chain: Chain,
    },
    Ratchet {
        receiving: Chain,
        fresh: KeyPair,
        new_root: [u8; 32],
        sending_key: [u8; 32],
        previous_counter: u32,
    },
}

impl ReceiveUpdate {
    fn apply(self, session: &mut SessionState) {
        match self {
            Self::Existing { index, chain } => {
                session.receiver_chains[index] = chain;
            }
            Self::Ratchet {
                receiving,
                fresh,
                new_root,
                sending_key,
                previous_counter,
            } => {
                if session.receiver_chains.len() >= MAX_RECEIVER_CHAINS {
                    session.receiver_chains.remove(0);
                }
                session.receiver_chains.push(receiving);
                session.root_key = new_root;
                session.previous_counter = previous_counter;
                session.sender_chain =
                    Some(Chain::new(fresh.public, Some(fresh.private), sending_key));
            }
        }
    }
}

struct ChainAuth {
    cipher: [u8; 32],
    iv: [u8; 16],
}

/// Resolve a semente da mensagem na cadeia (consumindo pulada ou avançando),
/// expande as chaves e verifica o MAC. A cadeia passada já é uma cópia de
/// trabalho — as mutações só chegam à sessão se tudo for aplicado.
fn authenticate_chain(
    chain: &mut Chain,
    session: &SessionState,
    message: &SignalMessage,
    unsigned: &[u8],
    limit: u32,
) -> Result<ChainAuth> {
    let seed = if message.counter < chain.index {
        let pos = chain
            .skipped
            .iter()
            .position(|k| k.index == message.counter)
            .ok_or(SignalError::Duplicate)?;
        chain.skipped.remove(pos).seed
    } else {
        if message.counter - chain.index > limit {
            return Err(SignalError::FutureMessage);
        }
        while chain.index < message.counter {
            let (idx, seed) = chain.step()?;
            chain.skipped.push(SkippedKey { index: idx, seed });
            if chain.skipped.len() > MAX_SKIPPED {
                chain.skipped.remove(0);
            }
        }
        chain.step()?.1
    };
    let (cipher, mac, iv) = crypto::expand_message_keys(&Zeroizing::new(seed))?;
    let authentication = crypto::hmac_sha256(
        &mac,
        &[
            &tagged_key(&session.remote_identity),
            &tagged_key(&session.local_identity),
            unsigned,
        ],
    );
    if !bool::from(authentication[..8].ct_eq(&message.mac)) {
        return Err(SignalError::InvalidMac);
    }
    Ok(ChainAuth { cipher, iv })
}

fn arr<const N: usize>(v: &[u8]) -> Result<[u8; N]> {
    v.try_into().map_err(|_| SignalError::Encoding("array"))
}

fn chain_to_proto(c: &Chain) -> pb::ChainState {
    pb::ChainState {
        ratchet_key: c.ratchet.to_vec(),
        private_key: c.private.map(|k| k.to_vec()).unwrap_or_default(),
        index: c.index,
        chain_key: c.key.to_vec(),
        skipped: c
            .skipped
            .iter()
            .map(|k| pb::SkippedKey {
                index: k.index,
                seed: k.seed.to_vec(),
            })
            .collect(),
    }
}

fn chain_from_proto(p: pb::ChainState) -> Result<Chain> {
    Ok(Chain {
        ratchet: arr(&p.ratchet_key)?,
        private: if p.private_key.is_empty() {
            None
        } else {
            Some(arr(&p.private_key)?)
        },
        index: p.index,
        key: arr(&p.chain_key)?,
        skipped: p
            .skipped
            .into_iter()
            .map(|k| {
                Ok(SkippedKey {
                    index: k.index,
                    seed: arr(&k.seed)?,
                })
            })
            .collect::<Result<Vec<_>>>()?,
    })
}

/// Segredos iniciais `X3DH`: `HKDF` zero-salt sobre F || DH1..DH4, info `WhisperText`.
fn x3dh_secrets(
    dh1: &[u8; 32],
    dh2: &[u8; 32],
    dh3: &[u8; 32],
    dh4: Option<&[u8; 32]>,
) -> Result<([u8; 32], [u8; 32])> {
    let mut input = Zeroizing::new(Vec::with_capacity(160));
    input.extend_from_slice(&[0xFFu8; 32]);
    input.extend_from_slice(dh1);
    input.extend_from_slice(dh2);
    input.extend_from_slice(dh3);
    if let Some(dh4) = dh4 {
        input.extend_from_slice(dh4);
    }
    let mut expanded = Zeroizing::new([0u8; 64]);
    crypto::hkdf_sha256_zero_salt(&input, b"WhisperText", &mut *expanded)?;
    let mut root = [0; 32];
    let mut chain = [0; 32];
    root.copy_from_slice(&expanded[..32]);
    chain.copy_from_slice(&expanded[32..]);
    Ok((root, chain))
}

/// Registro de sessão: atual + arquivo de sessões anteriores.
#[derive(Clone, Debug, Default)]
pub struct SessionRecord {
    pub current: Option<SessionState>,
    pub previous: Vec<SessionState>,
}

impl SessionRecord {
    pub fn install(&mut self, state: SessionState) {
        if let Some(old) = self.current.take() {
            self.previous.insert(0, old);
            self.previous.truncate(MAX_ARCHIVED_SESSIONS);
        }
        self.current = Some(state);
    }

    pub fn has_session(&self) -> bool {
        self.current.is_some()
    }

    pub fn encode(&self) -> Vec<u8> {
        self.to_proto().encode_to_vec()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let p = pb::SessionRecord::decode(bytes).map_err(|_| SignalError::Encoding("record"))?;
        Self::from_proto(p)
    }

    pub fn to_proto(&self) -> pb::SessionRecord {
        pb::SessionRecord {
            current: self.current.as_ref().map(SessionState::to_proto),
            previous: self.previous.iter().map(SessionState::to_proto).collect(),
        }
    }

    pub fn from_proto(p: pb::SessionRecord) -> Result<Self> {
        Ok(Self {
            current: p.current.map(SessionState::from_proto).transpose()?,
            previous: p
                .previous
                .into_iter()
                .map(SessionState::from_proto)
                .collect::<Result<Vec<_>>>()?,
        })
    }
}
