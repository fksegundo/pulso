//! Codificação XML binária do `WhatsApp` Web: nós, JIDs e a tabela de tokens.
//!
//! Este crate é sans-io: apenas transformações de bytes, sem relógio nem rede.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod decoder;
mod encoder;
mod error;
mod jid;
mod node;
pub mod token;
mod tokens_generated;

pub use decoder::Decoder;
pub use encoder::Encoder;
pub use error::{BinaryError, Result};
pub use jid::{
    server_jid, status_broadcast_jid, Jid, SERVER_BOT, SERVER_BROADCAST, SERVER_GROUP,
    SERVER_HOSTED, SERVER_HOSTED_LID, SERVER_INTEROP, SERVER_LEGACY_USER, SERVER_LID,
    SERVER_MESSENGER, SERVER_NEWSLETTER, SERVER_USER,
};
pub use node::{Node, NodeContent, NodeValue};

/// Limite máximo de descompressão zlib por frame (16 MiB) contra zip bombs.
pub const MAX_UNPACK_BYTES: usize = 16 * 1024 * 1024;

/// Descompacta um frame descriptografado: o primeiro byte é um indicador de
/// compressão (bit 1 = zlib); o restante é o payload binário do nó.
pub fn unpack(data: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Err(BinaryError::UnexpectedEof);
    }
    let (flag, payload) = (data[0], &data[1..]);
    if flag & 2 != 0 {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(payload)
            .take((MAX_UNPACK_BYTES as u64) + 1)
            .read_to_end(&mut out)
            .map_err(BinaryError::Zlib)?;
        if out.len() > MAX_UNPACK_BYTES {
            return Err(BinaryError::DecompressedTooLarge);
        }
        Ok(out)
    } else {
        Ok(payload.to_vec())
    }
}

/// Serializa um nó para o formato de frame: byte inicial 0 (sem compressão)
/// seguido da codificação binária.
pub fn marshal(node: &Node) -> Result<Vec<u8>> {
    let mut buf = vec![0u8];
    Encoder::new(&mut buf).write_node(node)?;
    Ok(buf)
}

/// Desserializa um nó a partir dos bytes já desempacotados (sem o byte de
/// compressão — veja [`unpack`]).
pub fn unmarshal(data: &[u8]) -> Result<Node> {
    Decoder::new(data).read_node()
}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn roundtrip(node: &Node) -> Node {
        let bytes = marshal(node).unwrap();
        assert_eq!(bytes[0], 0);
        unmarshal(&bytes[1..]).unwrap()
    }

    #[test]
    fn roundtrip_simples() {
        let node = Node::new("iq")
            .attr("to", "s.whatsapp.net")
            .attr("type", "get")
            .attr("id", "123.45-6")
            .children(vec![Node::new("ping")]);
        let out = roundtrip(&node);
        assert_eq!(out.tag, "iq");
        assert_eq!(out.attr_string("to").as_deref(), Some("s.whatsapp.net"));
        assert_eq!(out.attr_string("id").as_deref(), Some("123.45-6"));
        assert_eq!(out.child_nodes()[0].tag, "ping");
    }

    #[test]
    fn roundtrip_jid_tipado() {
        let jid = Jid::pn_device("5511987654321", 26);
        let node = Node::new("message").attr("from", jid.clone());
        let bytes = marshal(&node).unwrap();
        assert!(bytes.contains(&token::AD_JID), "device>0 deve usar AD_JID");
        let out = unmarshal(&bytes[1..]).unwrap();
        let decoded = out.attr_jid("from").unwrap();
        assert_eq!(decoded.user, jid.user);
        assert_eq!(decoded.device, 26);
        assert_eq!(decoded.server, jid.server);
    }

    #[test]
    fn roundtrip_jid_sem_device() {
        let jid = Jid::new("", "s.whatsapp.net");
        let node = Node::new("iq").attr("to", jid);
        let bytes = marshal(&node).unwrap();
        assert!(bytes.contains(&token::JID_PAIR));
        let out = unmarshal(&bytes[1..]).unwrap();
        assert_eq!(out.attr_jid("to").unwrap().server, crate::jid::SERVER_USER);
    }

    #[test]
    fn roundtrip_bytes_conteudo() {
        let payload: Vec<u8> = (0..500u32).map(|i| (i % 251) as u8).collect();
        let node = Node::new("enc").bytes(payload.clone());
        let out = roundtrip(&node);
        assert_eq!(out.content_bytes().unwrap(), payload.as_slice());
    }

    #[test]
    fn roundtrip_bytes_grandes() {
        let payload = vec![0xABu8; 300_000];
        let node = Node::new("enc").bytes(payload);
        let out = roundtrip(&node);
        assert_eq!(out.content_bytes().unwrap().len(), 300_000);
    }

    #[test]
    fn nibble_compactado() {
        let node = Node::new("x").attr("user", "5511987654321");
        let bytes = marshal(&node).unwrap();
        assert!(bytes.contains(&token::NIBBLE_8));
        let out = unmarshal(&bytes[1..]).unwrap();
        assert_eq!(out.attr_string("user").as_deref(), Some("5511987654321"));
    }

    #[test]
    fn hex_compactado() {
        let node = Node::new("x").attr("hash", "ABCDEF0123456789");
        let bytes = marshal(&node).unwrap();
        assert!(bytes.contains(&token::HEX_8));
        let out = unmarshal(&bytes[1..]).unwrap();
        assert_eq!(out.attr_string("hash").as_deref(), Some("ABCDEF0123456789"));
    }

    #[test]
    fn string_com_arroba_nao_jid() {
        let node = Node::new("x").attr("email", "alice@example.com");
        let bytes = marshal(&node).unwrap();
        assert!(!bytes.contains(&token::JID_PAIR));
        let out = unmarshal(&bytes[1..]).unwrap();
        assert_eq!(
            out.attr_string("email").as_deref(),
            Some("alice@example.com")
        );
    }

    #[test]
    fn token_dicionario_duplo() {
        let node = Node::new("message").attr("mediatype", "reaction");
        let bytes = marshal(&node).unwrap();
        assert!(bytes.contains(&token::DICTIONARY_0));
        let out = unmarshal(&bytes[1..]).unwrap();
        assert_eq!(out.attr_string("mediatype").as_deref(), Some("reaction"));
    }

    #[test]
    fn unpack_zlib() {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;
        let node = Node::new("iq").attr("xmlns", "urn:xmpp:ping");
        let bytes = marshal(&node).unwrap();
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&bytes[1..]).unwrap();
        let compressed = enc.finish().unwrap();
        let mut frame = vec![2u8];
        frame.extend_from_slice(&compressed);
        let unpacked = unpack(&frame).unwrap();
        let decoded = unmarshal(&unpacked).unwrap();
        assert_eq!(decoded.tag, "iq");
    }

    #[test]
    fn lista_grande() {
        let children: Vec<Node> = (0..300)
            .map(|i| Node::new("item").attr("n", i as u64))
            .collect();
        let node = Node::new("list").children(children);
        let out = roundtrip(&node);
        assert_eq!(out.child_nodes().len(), 300);
        assert_eq!(
            out.child_nodes()[299].attr_string("n").as_deref(),
            Some("299")
        );
    }

    #[test]
    fn string_unicode() {
        let node = Node::new("x").attr("texto", "olá 🦀 zap");
        let out = roundtrip(&node);
        assert_eq!(out.attr_string("texto").as_deref(), Some("olá 🦀 zap"));
    }
}
