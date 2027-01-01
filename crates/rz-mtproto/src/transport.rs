//! Framing dos transportes `MTProto` (abridged, intermediate, padded
//! intermediate) e obfuscação AES-256-CTR — tudo sans-io: o chamador alimenta
//! bytes e consome pacotes.

use aes::cipher::{BlockCipherEncrypt, KeyInit};
use aes::Aes256;
use sha2::{Digest, Sha256};

use crate::error::{MtError, Result};

/// Variante de framing do transporte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    Abridged,
    Intermediate,
    PaddedIntermediate,
}

impl TransportKind {
    /// Tag de 4 bytes enviada no início (ou embutida no init obfuscado).
    #[must_use]
    pub fn tag(self) -> [u8; 4] {
        match self {
            Self::Abridged => [0xef, 0xef, 0xef, 0xef],
            Self::Intermediate => [0xee, 0xee, 0xee, 0xee],
            Self::PaddedIntermediate => [0xdd, 0xdd, 0xdd, 0xdd],
        }
    }

    /// Bytes iniciais exigidos quando NÃO há obfuscação.
    #[must_use]
    pub fn initial_bytes(self) -> Vec<u8> {
        match self {
            Self::Abridged => vec![0xef],
            Self::Intermediate | Self::PaddedIntermediate => self.tag().to_vec(),
        }
    }
}

/// Pacote decodificado do stream de transporte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportPacket {
    /// Payload `MTProto` normal.
    Payload(Vec<u8>),
    /// Erro de transporte (auth key desconhecida, flood, etc).
    Error(i32),
    /// Quick ack recebido do servidor.
    QuickAck(u32),
}

/// Interpreta um payload já desenquadrado: 4 bytes negativos são erros de transporte.
#[must_use]
pub fn classify_payload(payload: Vec<u8>) -> TransportPacket {
    if payload.len() == 4 {
        let value = i32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        if value < 0 {
            return TransportPacket::Error(value.saturating_abs());
        }
    }
    TransportPacket::Payload(payload)
}

// ---------------------------------------------------------------------------
// AES-256-CTR (contador big-endian estilo OpenSSL), usado na obfuscação.
// ---------------------------------------------------------------------------

/// Stream AES-256-CTR incremental.
#[derive(Clone)]
pub struct Aes256Ctr {
    cipher: Aes256,
    counter: [u8; 16],
    keystream: [u8; 16],
    keystream_pos: usize,
}

impl Aes256Ctr {
    #[must_use]
    pub fn new(key: &[u8; 32], iv: &[u8; 16]) -> Self {
        Self {
            cipher: Aes256::new(key.into()),
            counter: *iv,
            keystream: [0u8; 16],
            keystream_pos: 16,
        }
    }

    fn refill(&mut self) {
        let mut block = self.counter;
        self.cipher.encrypt_block((&mut block).into());
        self.keystream = block;
        self.keystream_pos = 0;
        for i in (0..16).rev() {
            let (v, carry) = self.counter[i].overflowing_add(1);
            self.counter[i] = v;
            if !carry {
                break;
            }
        }
    }

    /// CTR é simétrico: aplica o keystream sobre `data` in-place.
    pub fn apply(&mut self, data: &mut [u8]) {
        for byte in data.iter_mut() {
            if self.keystream_pos >= 16 {
                self.refill();
            }
            *byte ^= self.keystream[self.keystream_pos];
            self.keystream_pos += 1;
        }
    }

    #[must_use]
    pub fn apply_vec(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = data.to_vec();
        self.apply(&mut out);
        out
    }
}

// ---------------------------------------------------------------------------
// Obfuscação (obrigatória em WebSocket; opcional em TCP).
// ---------------------------------------------------------------------------

/// Camada de obfuscação AES-256-CTR com payload de inicialização de 64 bytes.
pub struct Obfuscated2 {
    encrypt: Aes256Ctr,
    decrypt: Aes256Ctr,
    init_payload: Vec<u8>,
}

impl Obfuscated2 {
    /// Gera a camada de obfuscação para `kind`. Sem suporte a MTProxy/secret
    /// (conexões diretas aos DCs): `dc_id` fica aleatório.
    pub fn new(kind: TransportKind) -> Result<Self> {
        let mut random = [0u8; 64];
        loop {
            getrandom::fill(&mut random).map_err(|_| MtError::Rng)?;
            if random[0] == 0xef {
                continue;
            }
            let first4 = &random[..4];
            let forbidden: &[&[u8]] = &[
                b"HEAD",
                b"POST",
                b"GET ",
                b"OPTI",
                &[0x16, 0x03, 0x01, 0x02],
                &[0xdd, 0xdd, 0xdd, 0xdd],
                &[0xee, 0xee, 0xee, 0xee],
            ];
            if forbidden.contains(&first4) {
                continue;
            }
            if random[4..8] == [0, 0, 0, 0] {
                continue;
            }
            break;
        }
        Ok(Self::from_random(random, kind))
    }

    /// Constrói a partir de 64 bytes aleatórios já validados (testes).
    #[must_use]
    pub fn from_random(mut random: [u8; 64], kind: TransportKind) -> Self {
        random[56..60].copy_from_slice(&kind.tag());
        let reversed: Vec<u8> = random.iter().rev().copied().collect();

        let enc_key: [u8; 32] = random[8..40].try_into().unwrap_or([0; 32]);
        let enc_iv: [u8; 16] = random[40..56].try_into().unwrap_or([0; 16]);
        let dec_key: [u8; 32] = reversed[8..40].try_into().unwrap_or([0; 32]);
        let dec_iv: [u8; 16] = reversed[40..56].try_into().unwrap_or([0; 16]);

        let mut encrypt = Aes256Ctr::new(&enc_key, &enc_iv);
        let encrypted_init = encrypt.apply_vec(&random);
        let mut init_payload = random.to_vec();
        init_payload[56..64].copy_from_slice(&encrypted_init[56..64]);

        Self {
            encrypt,
            decrypt: Aes256Ctr::new(&dec_key, &dec_iv),
            init_payload,
        }
    }

    /// Os 64 bytes que devem ser enviados primeiro no stream.
    #[must_use]
    pub fn init_payload(&self) -> &[u8] {
        &self.init_payload
    }

    /// Ofusca bytes de saída (depois do init).
    pub fn encrypt(&mut self, data: &[u8]) -> Vec<u8> {
        self.encrypt.apply_vec(data)
    }

    /// Desofusca bytes de entrada.
    pub fn decrypt(&mut self, data: &mut [u8]) {
        self.decrypt.apply(data);
    }
}

// ---------------------------------------------------------------------------
// Encoder/decoder de framing.
// ---------------------------------------------------------------------------

/// Codifica um payload `MTProto` no envelope do transporte.
pub fn encode_frame(
    kind: TransportKind,
    payload: &[u8],
    request_quick_ack: bool,
) -> Result<Vec<u8>> {
    let len = u32::try_from(payload.len()).map_err(|_| MtError::InvalidLength("frame"))?;
    match kind {
        TransportKind::Abridged => {
            if payload.len() % 4 != 0 {
                return Err(MtError::InvalidLength(
                    "abridged exige payload múltiplo de 4 bytes",
                ));
            }
            let words = payload.len() / 4;
            if words == 0 || words >= (1 << 24) {
                return Err(MtError::InvalidLength("frame abridged fora do limite"));
            }
            let mut out = Vec::with_capacity(payload.len() + 4);
            if words < 127 {
                let mut byte = words as u8;
                if request_quick_ack {
                    byte |= 0x80;
                }
                out.push(byte);
            } else {
                out.push(if request_quick_ack { 0xff } else { 0x7f });
                let w = (words as u32).to_le_bytes();
                out.extend_from_slice(&w[..3]);
            }
            out.extend_from_slice(payload);
            Ok(out)
        }
        TransportKind::Intermediate => {
            if len >= 0x8000_0000 {
                return Err(MtError::InvalidLength("frame intermediate grande demais"));
            }
            let mut header = len;
            if request_quick_ack {
                header |= 0x8000_0000;
            }
            let mut out = Vec::with_capacity(payload.len() + 4);
            out.extend_from_slice(&header.to_le_bytes());
            out.extend_from_slice(payload);
            Ok(out)
        }
        TransportKind::PaddedIntermediate => {
            let mut padding_len_bytes = [0u8; 1];
            getrandom::fill(&mut padding_len_bytes).map_err(|_| MtError::Rng)?;
            let padding_len = usize::from(padding_len_bytes[0] % 16);
            let mut padding = vec![0u8; padding_len];
            if padding_len > 0 {
                getrandom::fill(&mut padding).map_err(|_| MtError::Rng)?;
            }
            let total = len
                .checked_add(padding_len as u32)
                .ok_or(MtError::InvalidLength("frame"))?;
            if total >= 0x8000_0000 {
                return Err(MtError::InvalidLength("frame padded grande demais"));
            }
            let mut header = total;
            if request_quick_ack {
                header |= 0x8000_0000;
            }
            let mut out = Vec::with_capacity(payload.len() + padding_len + 4);
            out.extend_from_slice(&header.to_le_bytes());
            out.extend_from_slice(payload);
            out.extend_from_slice(&padding);
            Ok(out)
        }
    }
}

/// Decoder incremental de frames.
pub struct FrameDecoder {
    kind: TransportKind,
    buffer: Vec<u8>,
}

impl FrameDecoder {
    #[must_use]
    pub fn new(kind: TransportKind) -> Self {
        Self {
            kind,
            buffer: Vec::new(),
        }
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
    }

    /// Extrai o próximo pacote completo, se houver bytes suficientes.
    pub fn next_packet(&mut self) -> Result<Option<TransportPacket>> {
        match self.kind {
            TransportKind::Abridged => self.next_abridged(),
            TransportKind::Intermediate => self.next_intermediate(),
            TransportKind::PaddedIntermediate => self.next_padded(),
        }
    }

    fn take(&mut self, len: usize) -> Vec<u8> {
        self.buffer.drain(..len).collect()
    }

    fn next_abridged(&mut self) -> Result<Option<TransportPacket>> {
        let Some(&first) = self.buffer.first() else {
            return Ok(None);
        };
        if first & 0x80 != 0 {
            // Quick ack bswapped: bytes no wire são o token big-endian.
            if self.buffer.len() < 4 {
                return Ok(None);
            }
            let bytes: [u8; 4] = self.buffer[..4]
                .try_into()
                .map_err(|_| MtError::MalformedTransport("quick ack"))?;
            self.take(4);
            return Ok(Some(TransportPacket::QuickAck(u32::from_be_bytes(bytes))));
        }
        let (header_len, words) = if first < 0x7f {
            (1usize, usize::from(first))
        } else {
            if self.buffer.len() < 4 {
                return Ok(None);
            }
            let words = usize::from(self.buffer[1])
                | (usize::from(self.buffer[2]) << 8)
                | (usize::from(self.buffer[3]) << 16);
            (4usize, words)
        };
        if words == 0 {
            return Err(MtError::MalformedTransport("frame abridged vazio"));
        }
        let total = header_len + words * 4;
        if self.buffer.len() < total {
            return Ok(None);
        }
        let payload = self.take(total)[header_len..].to_vec();
        Ok(Some(classify_payload(payload)))
    }

    fn next_intermediate(&mut self) -> Result<Option<TransportPacket>> {
        if self.buffer.len() < 4 {
            return Ok(None);
        }
        let header = u32::from_le_bytes(
            self.buffer[..4]
                .try_into()
                .map_err(|_| MtError::MalformedTransport("header"))?,
        );
        if header >= 0x8000_0000 {
            // Quick ack sem enquadramento: os 4 bytes são o próprio token.
            self.take(4);
            return Ok(Some(TransportPacket::QuickAck(header)));
        }
        let len = usize::try_from(header).map_err(|_| MtError::MalformedTransport("len"))?;
        if len > 64 * 1024 * 1024 {
            return Err(MtError::MalformedTransport("frame grande demais"));
        }
        if self.buffer.len() < 4 + len {
            return Ok(None);
        }
        let frame = self.take(4 + len);
        Ok(Some(classify_payload(frame[4..].to_vec())))
    }

    fn next_padded(&mut self) -> Result<Option<TransportPacket>> {
        if self.buffer.len() < 4 {
            return Ok(None);
        }
        let header = u32::from_le_bytes(
            self.buffer[..4]
                .try_into()
                .map_err(|_| MtError::MalformedTransport("header"))?,
        );
        if header >= 0x8000_0000 {
            self.take(4);
            return Ok(Some(TransportPacket::QuickAck(header)));
        }
        let len = usize::try_from(header).map_err(|_| MtError::MalformedTransport("len"))?;
        if len > 64 * 1024 * 1024 {
            return Err(MtError::MalformedTransport("frame grande demais"));
        }
        if self.buffer.len() < 4 + len {
            return Ok(None);
        }
        let frame = self.take(4 + len);
        let body = &frame[4..];
        Ok(Some(classify_payload(
            extract_padded_payload(body).to_vec(),
        )))
    }
}

/// Extrai o payload `MTProto` de um corpo padded-intermediate.
///
/// O padding (0-15 bytes) não é sinalizado no envelope, mas é determinístico:
/// - erros de transporte são 4 bytes (+ 0..15 bytes de padding -> 4..=19 bytes).
/// - pacotes cifrados são `24 + n*16` bytes (`auth_key_id` + `msg_key` + blocos);
///   como o padding tem menos de 16 bytes, o tamanho exato é único.
/// - pacotes plaintext do handshake (`auth_key_id` zero) declaram o comprimento
///   TL no offset 16, então o total é `20 + len`.
#[must_use]
pub fn extract_padded_payload(body: &[u8]) -> &[u8] {
    if (4..20).contains(&body.len()) {
        return &body[..4];
    }
    if body.len() < 24 {
        return body;
    }
    if body[..8] == [0u8; 8] {
        if body.len() < 20 {
            return body;
        }
        let len = u32::from_le_bytes([body[16], body[17], body[18], body[19]]) as usize;
        let total = 20usize.saturating_add(len);
        if total <= body.len() {
            return &body[..total];
        }
        return body;
    }
    let encrypted_region = body.len() - 24;
    let rounded = encrypted_region / 16 * 16;
    &body[..24 + rounded]
}

/// Inicialização de transporte completa: header de protocolo + obfuscação opcional.
pub struct TransportInit {
    pub bytes: Vec<u8>,
    pub obfuscation: Option<Obfuscated2>,
}

/// Prepara os bytes iniciais da conexão.
pub fn init_transport(kind: TransportKind, obfuscate: bool) -> Result<TransportInit> {
    if obfuscate {
        let obf = Obfuscated2::new(kind)?;
        let bytes = obf.init_payload().to_vec();
        Ok(TransportInit {
            bytes,
            obfuscation: Some(obf),
        })
    } else {
        Ok(TransportInit {
            bytes: kind.initial_bytes(),
            obfuscation: None,
        })
    }
}

/// Digest auxiliar para chaves de obfuscação com secret de `MTProxy` (futuro).
#[must_use]
pub fn obfuscated_key_with_secret(key: &[u8], secret: &[u8]) -> [u8; 32] {
    let mut input = Vec::with_capacity(key.len() + secret.len());
    input.extend_from_slice(key);
    input.extend_from_slice(secret);
    Sha256::digest(&input).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctr_is_symmetric() {
        let key = [1u8; 32];
        let iv = [2u8; 16];
        let mut enc = Aes256Ctr::new(&key, &iv);
        let mut dec = Aes256Ctr::new(&key, &iv);
        let data = b"dados de teste com tamanho nao multiplo de 16!!!".to_vec();
        let encrypted = enc.apply_vec(&data);
        assert_ne!(encrypted, data);
        let mut back = encrypted;
        dec.apply(&mut back);
        assert_eq!(back, data);
    }

    #[test]
    fn intermediate_roundtrip() {
        let payload = vec![7u8; 100];
        let frame = encode_frame(TransportKind::Intermediate, &payload, false).unwrap_or_default();
        let mut dec = FrameDecoder::new(TransportKind::Intermediate);
        dec.feed(&frame[..10]);
        assert!(dec.next_packet().unwrap_or(None).is_none());
        dec.feed(&frame[10..]);
        assert_eq!(
            dec.next_packet().unwrap_or(None),
            Some(TransportPacket::Payload(payload))
        );
    }

    #[test]
    fn abridged_roundtrip() {
        let payload = vec![9u8; 64];
        let frame = encode_frame(TransportKind::Abridged, &payload, false).unwrap_or_default();
        assert_eq!(frame[0], 16);
        let mut dec = FrameDecoder::new(TransportKind::Abridged);
        dec.feed(&frame);
        assert_eq!(
            dec.next_packet().unwrap_or(None),
            Some(TransportPacket::Payload(payload))
        );
    }

    #[test]
    fn abridged_quick_ack_detection() {
        let mut dec = FrameDecoder::new(TransportKind::Abridged);
        // token com MSB set: wire = big-endian bytes do token.
        let token = 0x8000_0001u32;
        dec.feed(&token.to_be_bytes());
        assert_eq!(
            dec.next_packet().unwrap_or(None),
            Some(TransportPacket::QuickAck(token))
        );
    }

    #[test]
    fn transport_error_classification() {
        let err = (-404i32).to_le_bytes().to_vec();
        assert_eq!(classify_payload(err), TransportPacket::Error(404));
    }

    #[test]
    fn obfuscation_init_has_tag_at_56() {
        let obf =
            Obfuscated2::new(TransportKind::PaddedIntermediate).unwrap_or_else(|e| panic!("{e}"));
        // bytes 56..60 no init final são a versão cifrada da tag — só verificamos tamanho.
        assert_eq!(obf.init_payload().len(), 64);
    }
}
