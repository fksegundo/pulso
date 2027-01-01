//! Sender keys: criptografia de grupo com cadeias assinadas.

use prost::Message;
use rz_proto::signal_records as pb;
use zeroize::{Zeroize, Zeroizing};

use crate::crypto;
use crate::error::{Result, SignalError};
use crate::keys::{xeddsa_sign, xeddsa_verify, KeyPair};
use crate::session::{SkippedKey, MAX_SKIPPED};
use crate::wire::{SenderKeyDistribution, SenderKeyMessage};

pub const MAX_SENDER_STATES: usize = 5;
pub const PEER_FUTURE_LIMIT: u32 = 2000;

#[derive(Clone)]
pub struct SenderKeyState {
    pub id: u32,
    pub iteration: u32,
    pub chain_key: [u8; 32],
    pub signing_public: [u8; 32],
    /// Presente apenas no estado de envio (nosso).
    pub signing_private: Option<[u8; 32]>,
    pub skipped: Vec<SkippedKey>,
}

impl std::fmt::Debug for SenderKeyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SenderKeyState")
            .field("id", &self.id)
            .field("iteration", &self.iteration)
            .field("has_signing_private", &self.signing_private.is_some())
            .field("skipped_len", &self.skipped.len())
            .finish_non_exhaustive()
    }
}

impl Drop for SenderKeyState {
    fn drop(&mut self) {
        self.chain_key.zeroize();
        if let Some(ref mut priv_key) = self.signing_private {
            priv_key.zeroize();
        }
    }
}

impl SenderKeyState {
    fn step(&mut self) -> Result<(u32, [u8; 32])> {
        let next = self
            .iteration
            .checked_add(1)
            .ok_or(SignalError::CounterExhausted)?;
        let (seed, next_key) = crypto::chain_step(&self.chain_key);
        let iteration = self.iteration;
        self.chain_key = next_key;
        self.iteration = next;
        Ok((iteration, seed))
    }

    /// Obtém a semente para `iteration` (consumindo pulada ou avançando).
    fn take(&mut self, iteration: u32) -> Result<[u8; 32]> {
        if iteration < self.iteration {
            let pos = self
                .skipped
                .iter()
                .position(|k| k.index == iteration)
                .ok_or(SignalError::Duplicate)?;
            return Ok(self.skipped.remove(pos).seed);
        }
        if iteration - self.iteration > PEER_FUTURE_LIMIT {
            return Err(SignalError::FutureMessage);
        }
        while self.iteration < iteration {
            let (idx, seed) = self.step()?;
            self.skipped.push(SkippedKey { index: idx, seed });
            if self.skipped.len() > MAX_SKIPPED {
                self.skipped.remove(0);
            }
        }
        Ok(self.step()?.1)
    }
}

/// Registro de sender key para um grupo (estados de envio e recebimento).
#[derive(Clone, Debug, Default)]
pub struct SenderKeyRecord {
    pub states: Vec<SenderKeyState>,
}

impl SenderKeyRecord {
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    /// Cria o estado de envio se não existir e retorna a mensagem de
    /// distribuição serializada para compartilhar com os participantes.
    pub fn create_distribution(&mut self) -> Vec<u8> {
        if self
            .states
            .first()
            .is_none_or(|s| s.signing_private.is_none())
        {
            let signing = KeyPair::generate();
            let mut key = [0u8; 32];
            crate::random_bytes(&mut key);
            let mut id = [0u8; 4];
            crate::random_bytes(&mut id);
            self.states.insert(
                0,
                SenderKeyState {
                    id: u32::from_le_bytes(id) & 0x7FFF_FFFF,
                    iteration: 0,
                    chain_key: key,
                    signing_public: signing.public,
                    signing_private: Some(signing.private),
                    skipped: Vec::new(),
                },
            );
            self.states.truncate(MAX_SENDER_STATES);
        }
        let state = &self.states[0];
        SenderKeyDistribution {
            id: state.id,
            iteration: state.iteration,
            chain_key: state.chain_key,
            signing_key: state.signing_public,
        }
        .encode()
    }

    /// Processa uma distribuição recebida de outro participante.
    pub fn process_distribution(&mut self, input: &[u8]) -> Result<()> {
        let distribution = SenderKeyDistribution::decode(input)?;
        // Um estado já conhecido preserva posição e chaves puladas.
        let dist_signing_public = distribution.signing_key;
        let retained = self
            .states
            .iter()
            .position(|s| s.id == distribution.id && s.signing_public == dist_signing_public)
            .map(|i| self.states.remove(i));
        self.states.retain(|s| s.id != distribution.id);
        let state = retained.unwrap_or(SenderKeyState {
            id: distribution.id,
            iteration: distribution.iteration,
            chain_key: distribution.chain_key,
            signing_public: distribution.signing_key,
            signing_private: None,
            skipped: Vec::new(),
        });
        self.states.insert(0, state);
        self.states.truncate(MAX_SENDER_STATES);
        Ok(())
    }

    /// Criptografa para o grupo. O chamador persiste o estado antes de enviar.
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let state = self.states.first_mut().ok_or(SignalError::MissingKey)?;
        let private = state.signing_private.ok_or(SignalError::MissingKey)?;
        let (iteration, seed) = state.step()?;
        let (cipher, iv) = crypto::expand_sender_keys(&Zeroizing::new(seed))?;
        let ciphertext = crypto::encrypt_cbc(&cipher, &iv, plaintext);
        let mut msg = SenderKeyMessage {
            id: state.id,
            iteration,
            ciphertext,
            signature: [0; 64],
        };
        let unsigned = msg.unsigned();
        let mut randomness = [0u8; 64];
        crate::random_bytes(&mut randomness);
        msg.signature = xeddsa_sign(&private, &unsigned, &randomness);
        Ok(msg.encode())
    }

    /// Descriptografa uma mensagem de grupo.
    pub fn decrypt(&mut self, input: &[u8]) -> Result<Vec<u8>> {
        let (message, unsigned) = SenderKeyMessage::decode(input)?;
        let index = self
            .states
            .iter()
            .position(|s| s.id == message.id)
            .ok_or(SignalError::MissingKey)?;
        // Verifica a assinatura antes de consumir qualquer cadeia.
        xeddsa_verify(
            &self.states[index].signing_public,
            unsigned,
            &message.signature,
        )?;
        // Trabalha numa cópia: só persiste se o CBC abrir.
        let mut state = self.states[index].clone();
        let seed = state.take(message.iteration)?;
        let (cipher, iv) = crypto::expand_sender_keys(&Zeroizing::new(seed))?;
        let plaintext = crypto::decrypt_cbc(&cipher, &iv, &message.ciphertext)?;
        self.states[index] = state;
        Ok(plaintext)
    }

    pub fn encode(&self) -> Vec<u8> {
        self.to_proto().encode_to_vec()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let p =
            pb::SenderKeyRecord::decode(bytes).map_err(|_| SignalError::Encoding("sk record"))?;
        Ok(Self {
            states: p
                .states
                .into_iter()
                .map(state_from_proto)
                .collect::<Result<Vec<_>>>()?,
        })
    }

    fn to_proto(&self) -> pb::SenderKeyRecord {
        pb::SenderKeyRecord {
            states: self.states.iter().map(state_to_proto).collect(),
        }
    }
}

fn state_to_proto(s: &SenderKeyState) -> pb::SenderKeyState {
    pb::SenderKeyState {
        id: s.id,
        iteration: s.iteration,
        chain_key: s.chain_key.to_vec(),
        signing_public: s.signing_public.to_vec(),
        signing_private: s.signing_private.map(|k| k.to_vec()).unwrap_or_default(),
        skipped: s
            .skipped
            .iter()
            .map(|k| pb::SkippedKey {
                index: k.index,
                seed: k.seed.to_vec(),
            })
            .collect(),
    }
}

fn state_from_proto(p: pb::SenderKeyState) -> Result<SenderKeyState> {
    let arr =
        |v: &[u8]| -> Result<[u8; 32]> { v.try_into().map_err(|_| SignalError::Encoding("array")) };
    Ok(SenderKeyState {
        id: p.id,
        iteration: p.iteration,
        chain_key: arr(&p.chain_key)?,
        signing_public: arr(&p.signing_public)?,
        signing_private: if p.signing_private.is_empty() {
            None
        } else {
            Some(arr(&p.signing_private)?)
        },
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

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn distribuicao_cripto_e_descripto() {
        let mut sender = SenderKeyRecord::default();
        let distribution = sender.create_distribution();

        let mut receiver = SenderKeyRecord::default();
        receiver.process_distribution(&distribution).unwrap();

        let ciphertext = sender.encrypt(b"ola grupo").unwrap();
        let plaintext = receiver.decrypt(&ciphertext).unwrap();
        assert_eq!(plaintext, b"ola grupo");
    }

    #[test]
    fn mensagem_fora_de_ordem() {
        let mut sender = SenderKeyRecord::default();
        let distribution = sender.create_distribution();
        let mut receiver = SenderKeyRecord::default();
        receiver.process_distribution(&distribution).unwrap();

        let c1 = sender.encrypt(b"um").unwrap();
        let c2 = sender.encrypt(b"dois").unwrap();
        // chega fora de ordem
        assert_eq!(receiver.decrypt(&c2).unwrap(), b"dois");
        assert_eq!(receiver.decrypt(&c1).unwrap(), b"um");
        // repetida falha
        assert!(matches!(receiver.decrypt(&c1), Err(SignalError::Duplicate)));
    }

    #[test]
    fn adulterada_falha_assinatura() {
        let mut sender = SenderKeyRecord::default();
        let distribution = sender.create_distribution();
        let mut receiver = SenderKeyRecord::default();
        receiver.process_distribution(&distribution).unwrap();

        let mut ciphertext = sender.encrypt(b"teste").unwrap();
        let n = ciphertext.len();
        ciphertext[n - 70] ^= 1;
        assert!(receiver.decrypt(&ciphertext).is_err());
    }

    #[test]
    fn persistencia_roundtrip() {
        let mut sender = SenderKeyRecord::default();
        sender.create_distribution();
        sender.encrypt(b"x").unwrap();
        let bytes = sender.encode();
        let restored = SenderKeyRecord::decode(&bytes).unwrap();
        assert_eq!(restored.states.len(), 1);
        assert_eq!(restored.states[0].iteration, sender.states[0].iteration);
    }
}
