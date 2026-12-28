use crate::error::{BinaryError, Result};
use crate::jid::{
    Jid, SERVER_HOSTED, SERVER_HOSTED_LID, SERVER_INTEROP, SERVER_LID, SERVER_MESSENGER,
    SERVER_USER,
};
use crate::node::{Node, NodeContent, NodeValue};
use crate::token;

/// Codificador de nós para o formato XML binário.
pub struct Encoder<'a> {
    buf: &'a mut Vec<u8>,
}

impl<'a> Encoder<'a> {
    pub fn new(buf: &'a mut Vec<u8>) -> Self {
        Self { buf }
    }

    fn push(&mut self, b: u8) {
        self.buf.push(b);
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn push_int_n(&mut self, value: u64, n: usize) {
        for i in 0..n {
            let shift = (n - i - 1) * 8;
            self.push((value >> shift) as u8);
        }
    }

    pub fn write_node(&mut self, node: &Node) -> Result<()> {
        let has_content = usize::from(node.content.is_some());
        let n_attrs = node
            .attrs
            .iter()
            .filter(|(_, v)| !matches!(v, NodeValue::String(s) if s.is_empty()))
            .count();
        let list_size = 2 * n_attrs + 1 + has_content;
        self.write_list_start(list_size);
        self.write_string(&node.tag)?;
        for (key, value) in &node.attrs {
            if matches!(value, NodeValue::String(s) if s.is_empty()) {
                continue;
            }
            self.write_string(key)?;
            match value {
                NodeValue::String(s) => self.write_string(s)?,
                NodeValue::Jid(jid) => self.write_jid(jid)?,
            }
        }
        if let Some(content) = &node.content {
            match content {
                NodeContent::Bytes(b) => self.write_bytes_raw(b)?,
                NodeContent::Nodes(nodes) => {
                    self.write_list_start(nodes.len());
                    for child in nodes {
                        self.write_node(child)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn write_list_start(&mut self, size: usize) {
        if size == 0 {
            self.push(token::LIST_EMPTY);
        } else if size < 256 {
            self.push(token::LIST_8);
            self.push(size as u8);
        } else {
            self.push(token::LIST_16);
            self.push_int_n(size as u64, 2);
        }
    }

    fn write_string(&mut self, s: &str) -> Result<()> {
        if let Some(idx) = token::single_token_index(s) {
            self.push(idx);
        } else if let Some((dict, idx)) = token::double_token_index(s) {
            self.push(token::DICTIONARY_0 + dict);
            self.push(idx);
        } else if validate_nibble(s) {
            self.write_packed(s, token::NIBBLE_8)?;
        } else if validate_hex(s) {
            self.write_packed(s, token::HEX_8)?;
        } else {
            self.write_bytes_raw(s.as_bytes())?;
        }
        Ok(())
    }

    fn write_bytes_raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.write_byte_length(bytes.len());
        self.push_bytes(bytes);
        Ok(())
    }

    fn write_byte_length(&mut self, len: usize) {
        if len < 256 {
            self.push(token::BINARY_8);
            self.push(len as u8);
        } else if len < (1 << 20) {
            self.push(token::BINARY_20);
            self.push(((len >> 16) & 0x0F) as u8);
            self.push((len >> 8) as u8);
            self.push(len as u8);
        } else {
            self.push(token::BINARY_32);
            self.push_int_n(len as u64, 4);
        }
    }

    fn write_jid(&mut self, jid: &Jid) -> Result<()> {
        let is_ad = ((jid.server == SERVER_USER || jid.server == SERVER_LID) && jid.device > 0)
            || jid.server == SERVER_HOSTED
            || jid.server == SERVER_HOSTED_LID;
        if is_ad {
            self.push(token::AD_JID);
            self.push(jid.actual_agent());
            self.push(u8::try_from(jid.device).unwrap_or(0));
            self.write_string(&jid.user)?;
        } else if jid.server == SERVER_MESSENGER {
            self.push(token::FB_JID);
            self.write_string(&jid.user)?;
            self.push_int_n(u64::from(jid.device), 2);
            self.write_string(&jid.server)?;
        } else if jid.server == SERVER_INTEROP {
            self.push(token::INTEROP_JID);
            self.write_string(&jid.user)?;
            self.push_int_n(u64::from(jid.device), 2);
            self.push_int_n(u64::from(jid.integrator), 2);
            self.write_string(&jid.server)?;
        } else {
            self.push(token::JID_PAIR);
            if jid.user.is_empty() {
                self.push(token::LIST_EMPTY);
            } else {
                self.write_string(&jid.user)?;
            }
            self.write_string(&jid.server)?;
        }
        Ok(())
    }

    fn write_packed(&mut self, value: &str, data_type: u8) -> Result<()> {
        if value.len() > token::PACKED_MAX {
            return Err(BinaryError::PackedTooLong(value.len()));
        }
        self.push(data_type);
        let mut len_byte = (value.len() / 2 + value.len() % 2) as u8;
        if value.len() % 2 != 0 {
            len_byte |= 0x80;
        }
        self.push(len_byte);

        let packer: fn(u8) -> Result<u8> = if data_type == token::NIBBLE_8 {
            pack_nibble
        } else {
            pack_hex
        };
        let bytes = value.as_bytes();
        for pair in bytes.chunks_exact(2) {
            self.push((packer(pair[0])? << 4) | packer(pair[1])?);
        }
        if value.len() % 2 != 0 {
            self.push((packer(bytes[bytes.len() - 1])? << 4) | 0x0F);
        }
        Ok(())
    }
}

fn validate_nibble(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= token::PACKED_MAX
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || c == b'-' || c == b'.')
}

fn validate_hex(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= token::PACKED_MAX
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'A'..=b'F').contains(&c))
}

fn pack_nibble(value: u8) -> Result<u8> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'-' => Ok(10),
        b'.' => Ok(11),
        _ => Err(BinaryError::PackedInvalidChar(value as char)),
    }
}

fn pack_hex(value: u8) -> Result<u8> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'A'..=b'F' => Ok(10 + value - b'A'),
        _ => Err(BinaryError::PackedInvalidChar(value as char)),
    }
}
