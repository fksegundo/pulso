//! Formatos de fio das mensagens do Signal Protocol usadas pelo `WhatsApp`.
//!
//! Codificação protobuf manual: os campos são fixos e poucos, então a
//! serialização própria evita ambiguidades de ordem/presença. O byte inicial
//! repete a versão nos dois nibbles (`0x33` para versão 3).

use crate::error::{Result, SignalError};
use crate::keys::{decode_public, tagged_key};

pub const VERSION: u8 = 3;

// ---------- protobuf manual ----------

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        out.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

fn uint(out: &mut Vec<u8>, number: u32, value: u64) {
    varint(out, u64::from(number) << 3);
    varint(out, value);
}

fn bytes_field(out: &mut Vec<u8>, number: u32, value: &[u8]) {
    varint(out, (u64::from(number) << 3) | 2);
    varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

pub(crate) struct Fields<'a> {
    bytes: &'a [u8],
}

impl<'a> Fields<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    fn varint(&mut self) -> Result<u64> {
        let (&first, rest) = self
            .bytes
            .split_first()
            .ok_or(SignalError::Encoding("varint truncado"))?;
        self.bytes = rest;
        if first < 128 {
            return Ok(u64::from(first));
        }
        let mut value = u64::from(first & 127);
        for i in 1..10 {
            let (&byte, rest) = self
                .bytes
                .split_first()
                .ok_or(SignalError::Encoding("varint truncado"))?;
            self.bytes = rest;
            value |= u64::from(byte & 127) << (7 * i);
            if byte & 128 == 0 {
                return Ok(value);
            }
        }
        Err(SignalError::Encoding("varint estourado"))
    }

    fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        if size > self.bytes.len() {
            return Err(SignalError::Encoding("campo truncado"));
        }
        let (v, rest) = self.bytes.split_at(size);
        self.bytes = rest;
        Ok(v)
    }

    /// Próximo campo como (número, valor). Ignora wire types desconhecidos.
    pub fn next(&mut self) -> Result<Option<(u32, Value<'a>)>> {
        if self.bytes.is_empty() {
            return Ok(None);
        }
        let tag = self.varint()?;
        let number = u32::try_from(tag >> 3).map_err(|_| SignalError::Encoding("campo"))?;
        let value = match tag & 7 {
            0 => Value::Varint(self.varint()?),
            1 => {
                self.take(8)?;
                Value::Skipped
            }
            2 => {
                let size = usize::try_from(self.varint()?)
                    .map_err(|_| SignalError::Encoding("tamanho"))?;
                Value::Bytes(self.take(size)?)
            }
            5 => {
                self.take(4)?;
                Value::Skipped
            }
            _ => return Err(SignalError::Encoding("wire type inválido")),
        };
        Ok(Some((number, value)))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Skipped,
}

pub(crate) fn as_u32(v: Value<'_>) -> Result<u32> {
    match v {
        Value::Varint(n) => u32::try_from(n).map_err(|_| SignalError::Encoding("u32")),
        _ => Err(SignalError::Encoding("esperado varint")),
    }
}

pub(crate) fn as_bytes(v: Value<'_>) -> Result<&[u8]> {
    match v {
        Value::Bytes(b) => Ok(b),
        _ => Err(SignalError::Encoding("esperado bytes")),
    }
}

fn versioned(bytes: &[u8], trailer: usize) -> Result<(&[u8], &[u8])> {
    let (&version, rest) = bytes
        .split_first()
        .ok_or(SignalError::Encoding("versão ausente"))?;
    if version >> 4 != VERSION {
        return Err(SignalError::Version(version >> 4));
    }
    if rest.len() < trailer {
        return Err(SignalError::Encoding("trailer ausente"));
    }
    Ok(rest.split_at(rest.len() - trailer))
}

// ---------- SignalMessage (1:1) ----------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalMessage {
    pub ratchet: [u8; 32],
    pub counter: u32,
    pub previous_counter: u32,
    pub ciphertext: Vec<u8>,
    pub mac: [u8; 8],
}

impl SignalMessage {
    /// Serializa sem o MAC (para calcular ou verificar a autenticação).
    pub fn unsigned(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.ciphertext.len());
        out.push((VERSION << 4) | VERSION);
        bytes_field(&mut out, 1, &tagged_key(&self.ratchet));
        uint(&mut out, 2, u64::from(self.counter));
        uint(&mut out, 3, u64::from(self.previous_counter));
        varint(&mut out, (4 << 3) | 2);
        varint(&mut out, self.ciphertext.len() as u64);
        out.extend_from_slice(&self.ciphertext);
        out
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = self.unsigned();
        out.extend_from_slice(&self.mac);
        out
    }

    /// Decodifica, preservando os bytes originais para verificação do MAC.
    pub fn decode(input: &[u8]) -> Result<(Self, &[u8])> {
        let (body, mac) = versioned(input, 8)?;
        let mut fields = Fields::new(body);
        let (mut ratchet, mut counter, mut previous, mut ciphertext) = (None, None, 0, None);
        while let Some((n, v)) = fields.next()? {
            match n {
                1 => ratchet = Some(decode_public(as_bytes(v)?)?),
                2 => counter = Some(as_u32(v)?),
                3 => previous = as_u32(v)?,
                4 => ciphertext = Some(as_bytes(v)?.to_vec()),
                _ => {}
            }
        }
        let unsigned = &input[..input.len() - 8];
        Ok((
            Self {
                ratchet: ratchet.ok_or(SignalError::MissingKey)?,
                counter: counter.ok_or(SignalError::Encoding("counter"))?,
                previous_counter: previous,
                ciphertext: ciphertext.ok_or(SignalError::Encoding("ciphertext"))?,
                mac: mac.try_into().map_err(|_| SignalError::Encoding("mac"))?,
            },
            unsigned,
        ))
    }
}

// ---------- PreKeySignalMessage ----------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreKeySignalMessage {
    pub registration: u32,
    pub pre_key_id: Option<u32>,
    pub signed_pre_key_id: u32,
    pub base_key: [u8; 32],
    pub identity: [u8; 32],
    pub message: Vec<u8>,
}

impl PreKeySignalMessage {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128 + self.message.len());
        out.push((VERSION << 4) | VERSION);
        if let Some(id) = self.pre_key_id {
            uint(&mut out, 1, u64::from(id));
        }
        bytes_field(&mut out, 2, &tagged_key(&self.base_key));
        bytes_field(&mut out, 3, &tagged_key(&self.identity));
        bytes_field(&mut out, 4, &self.message);
        uint(&mut out, 5, u64::from(self.registration));
        uint(&mut out, 6, u64::from(self.signed_pre_key_id));
        out
    }

    pub fn decode(input: &[u8]) -> Result<Self> {
        let (body, _) = versioned(input, 0)?;
        let mut fields = Fields::new(body);
        let (mut registration, mut pre_key_id, mut signed, mut base, mut identity, mut message) =
            (0u32, None, None, None, None, None);
        while let Some((n, v)) = fields.next()? {
            match n {
                1 => pre_key_id = Some(as_u32(v)?),
                2 => base = Some(decode_public(as_bytes(v)?)?),
                3 => identity = Some(decode_public(as_bytes(v)?)?),
                4 => message = Some(as_bytes(v)?.to_vec()),
                5 => registration = as_u32(v)?,
                6 => signed = Some(as_u32(v)?),
                _ => {}
            }
        }
        Ok(Self {
            registration,
            pre_key_id,
            signed_pre_key_id: signed.ok_or(SignalError::MissingKey)?,
            base_key: base.ok_or(SignalError::MissingKey)?,
            identity: identity.ok_or(SignalError::MissingKey)?,
            message: message.ok_or(SignalError::MissingKey)?,
        })
    }
}

// ---------- SenderKeyDistributionMessage ----------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SenderKeyDistribution {
    pub id: u32,
    pub iteration: u32,
    pub chain_key: [u8; 32],
    pub signing_key: [u8; 32],
}

impl SenderKeyDistribution {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(96);
        out.push((VERSION << 4) | VERSION);
        uint(&mut out, 1, u64::from(self.id));
        uint(&mut out, 2, u64::from(self.iteration));
        bytes_field(&mut out, 3, &self.chain_key);
        bytes_field(&mut out, 4, &tagged_key(&self.signing_key));
        out
    }

    pub fn decode(input: &[u8]) -> Result<Self> {
        let (body, _) = versioned(input, 0)?;
        let mut fields = Fields::new(body);
        let (mut id, mut iteration, mut chain, mut signing) = (None, None, None, None);
        while let Some((n, v)) = fields.next()? {
            match n {
                1 => id = Some(as_u32(v)?),
                2 => iteration = Some(as_u32(v)?),
                3 => {
                    chain = Some(
                        as_bytes(v)?
                            .try_into()
                            .map_err(|_| SignalError::Encoding("chain key"))?,
                    );
                }
                4 => signing = Some(decode_public(as_bytes(v)?)?),
                _ => {}
            }
        }
        Ok(Self {
            id: id.ok_or(SignalError::MissingKey)?,
            iteration: iteration.ok_or(SignalError::MissingKey)?,
            chain_key: chain.ok_or(SignalError::MissingKey)?,
            signing_key: signing.ok_or(SignalError::MissingKey)?,
        })
    }
}

// ---------- SenderKeyMessage (grupo) ----------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SenderKeyMessage {
    pub id: u32,
    pub iteration: u32,
    pub ciphertext: Vec<u8>,
    pub signature: [u8; 64],
}

impl SenderKeyMessage {
    pub fn unsigned(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32 + self.ciphertext.len());
        out.push((VERSION << 4) | VERSION);
        uint(&mut out, 1, u64::from(self.id));
        uint(&mut out, 2, u64::from(self.iteration));
        bytes_field(&mut out, 3, &self.ciphertext);
        out
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = self.unsigned();
        out.extend_from_slice(&self.signature);
        out
    }

    /// Decodifica, retornando também a fatia assinada original.
    pub fn decode(input: &[u8]) -> Result<(Self, &[u8])> {
        let (body, sig) = versioned(input, 64)?;
        let mut fields = Fields::new(body);
        let (mut id, mut iteration, mut ciphertext) = (None, None, None);
        while let Some((n, v)) = fields.next()? {
            match n {
                1 => id = Some(as_u32(v)?),
                2 => iteration = Some(as_u32(v)?),
                3 => ciphertext = Some(as_bytes(v)?.to_vec()),
                _ => {}
            }
        }
        let unsigned = &input[..input.len() - 64];
        Ok((
            Self {
                id: id.ok_or(SignalError::MissingKey)?,
                iteration: iteration.ok_or(SignalError::MissingKey)?,
                ciphertext: ciphertext.ok_or(SignalError::MissingKey)?,
                signature: sig.try_into().map_err(|_| SignalError::Encoding("sig"))?,
            },
            unsigned,
        ))
    }
}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn signal_message_roundtrip() {
        let msg = SignalMessage {
            ratchet: [7; 32],
            counter: 42,
            previous_counter: 10,
            ciphertext: vec![1, 2, 3, 4],
            mac: [9; 8],
        };
        let bytes = msg.encode();
        assert_eq!(bytes[0], 0x33);
        let (decoded, unsigned) = SignalMessage::decode(&bytes).unwrap();
        assert_eq!(decoded, msg);
        assert_eq!(unsigned, &bytes[..bytes.len() - 8]);
    }

    #[test]
    fn prekey_roundtrip() {
        let msg = PreKeySignalMessage {
            registration: 1234,
            pre_key_id: Some(77),
            signed_pre_key_id: 88,
            base_key: [1; 32],
            identity: [2; 32],
            message: vec![0x33, 9, 9],
        };
        let decoded = PreKeySignalMessage::decode(&msg.encode()).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn skdm_roundtrip() {
        let msg = SenderKeyDistribution {
            id: 456,
            iteration: 3,
            chain_key: [5; 32],
            signing_key: [6; 32],
        };
        let decoded = SenderKeyDistribution::decode(&msg.encode()).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn skmsg_roundtrip() {
        let msg = SenderKeyMessage {
            id: 1,
            iteration: 2,
            ciphertext: vec![9; 48],
            signature: [3; 64],
        };
        let encoded = msg.encode();
        let (decoded, unsigned) = SenderKeyMessage::decode(&encoded).unwrap();
        assert_eq!(decoded, msg);
        assert_eq!(unsigned.len(), encoded.len() - 64);
    }

    #[test]
    fn versao_errada_rejeita() {
        let msg = SignalMessage {
            ratchet: [7; 32],
            counter: 0,
            previous_counter: 0,
            ciphertext: vec![1],
            mac: [0; 8],
        };
        let mut bytes = msg.encode();
        bytes[0] = 0x22;
        assert!(SignalMessage::decode(&bytes).is_err());
    }
}
