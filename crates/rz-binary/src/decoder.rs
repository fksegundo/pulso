use crate::error::{BinaryError, Result};
use crate::jid::Jid;
use crate::node::{Node, NodeContent, NodeValue};
use crate::token;

enum Value {
    None,
    Str(String),
    Bytes(Vec<u8>),
    Jid(Jid),
    List(Vec<Node>),
}

/// Profundidade máxima de aninhamento de nós binários.
const MAX_DEPTH: usize = 64;

/// Decodificador do formato XML binário, com cursor sobre um buffer.
pub struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Decoder<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            depth: 0,
        }
    }

    fn check(&self, len: usize) -> Result<()> {
        if self.data.len().saturating_sub(self.pos) < len {
            Err(BinaryError::UnexpectedEof)
        } else {
            Ok(())
        }
    }

    fn read_u8(&mut self) -> Result<u8> {
        self.check(1)?;
        let b = self.data[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn read_int_n(&mut self, n: usize) -> Result<u64> {
        self.check(n)?;
        let mut ret: u64 = 0;
        for i in 0..n {
            ret |= u64::from(self.data[self.pos + i]) << ((n - i - 1) * 8);
        }
        self.pos += n;
        Ok(ret)
    }

    fn read_int20(&mut self) -> Result<u64> {
        self.check(3)?;
        let ret = (u64::from(self.data[self.pos] & 0x0F) << 16)
            | (u64::from(self.data[self.pos + 1]) << 8)
            | u64::from(self.data[self.pos + 2]);
        self.pos += 3;
        Ok(ret)
    }

    fn read_raw(&mut self, len: usize) -> Result<&'a [u8]> {
        self.check(len)?;
        let out = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(out)
    }

    fn read_packed(&mut self, tag: u8) -> Result<String> {
        let start = self.read_u8()?;
        let count = usize::from(start & 0x7F);
        let mut out = String::with_capacity(count * 2);
        for _ in 0..count {
            let byte = self.read_u8()?;
            out.push(unpack_half(tag, byte >> 4)?);
            out.push(unpack_half(tag, byte & 0x0F)?);
        }
        if start & 0x80 != 0 {
            out.pop();
        }
        Ok(out)
    }

    fn read_list_size(&mut self, tag: u8) -> Result<usize> {
        match tag {
            token::LIST_EMPTY => Ok(0),
            token::LIST_8 => Ok(usize::from(self.read_u8()?)),
            token::LIST_16 => Ok(self.read_int_n(2)? as usize),
            _ => Err(BinaryError::InvalidToken { tag, pos: self.pos }),
        }
    }

    /// Lê um valor genérico. `as_string` controla se blobs binários viram
    /// `String` (atributos) ou permanecem bytes (conteúdo).
    fn read_value(&mut self, as_string: bool) -> Result<Value> {
        let pos = self.pos;
        let tag = self.read_u8()?;
        match tag {
            token::LIST_EMPTY => Ok(Value::None),
            token::LIST_8 | token::LIST_16 => {
                let size = self.read_list_size(tag)?;
                let remaining = self.data.len().saturating_sub(self.pos);
                let mut nodes = Vec::with_capacity(size.min(remaining));
                for _ in 0..size {
                    nodes.push(self.read_node()?);
                }
                Ok(Value::List(nodes))
            }
            token::BINARY_8 => {
                let len = usize::from(self.read_u8()?);
                self.read_bytes_or_string(len, as_string)
            }
            token::BINARY_20 => {
                let len = self.read_int20()? as usize;
                self.read_bytes_or_string(len, as_string)
            }
            token::BINARY_32 => {
                let len = self.read_int_n(4)? as usize;
                self.read_bytes_or_string(len, as_string)
            }
            token::DICTIONARY_0..=token::DICTIONARY_3 => {
                let idx = self.read_u8()?;
                let dict = tag - token::DICTIONARY_0;
                token::double_token(dict, idx)
                    .map(|s| Value::Str(s.to_owned()))
                    .ok_or(BinaryError::InvalidToken { tag, pos })
            }
            token::FB_JID => self.read_fb_jid(),
            token::INTEROP_JID => self.read_interop_jid(),
            token::JID_PAIR => self.read_jid_pair(),
            token::AD_JID => self.read_ad_jid(),
            token::NIBBLE_8 | token::HEX_8 => Ok(Value::Str(self.read_packed(tag)?)),
            _ => {
                if usize::from(tag) < token::SINGLE_BYTE_TOKENS.len() && tag != 0 {
                    let s = token::SINGLE_BYTE_TOKENS[usize::from(tag)];
                    if s.is_empty() {
                        Err(BinaryError::InvalidToken { tag, pos })
                    } else {
                        Ok(Value::Str(s.to_owned()))
                    }
                } else {
                    Err(BinaryError::InvalidToken { tag, pos })
                }
            }
        }
    }

    fn read_bytes_or_string(&mut self, len: usize, as_string: bool) -> Result<Value> {
        let data = self.read_raw(len)?;
        if as_string {
            Ok(Value::Str(String::from_utf8_lossy(data).into_owned()))
        } else {
            Ok(Value::Bytes(data.to_vec()))
        }
    }

    fn read_jid_pair(&mut self) -> Result<Value> {
        let user = match self.read_value(true)? {
            Value::Str(s) => s,
            Value::None => String::new(),
            _ => return Err(BinaryError::InvalidJid("user inesperado".into())),
        };
        let server = match self.read_value(true)? {
            Value::Str(s) => s,
            _ => return Err(BinaryError::InvalidJid("server inesperado".into())),
        };
        Ok(Value::Jid(Jid::new(user, server)))
    }

    fn read_interop_jid(&mut self) -> Result<Value> {
        let user = match self.read_value(true)? {
            Value::Str(s) => s,
            _ => return Err(BinaryError::InvalidJid("interop user".into())),
        };
        let device = self.read_int_n(2)? as u16;
        let integrator = self.read_int_n(2)? as u16;
        let server = match self.read_value(true)? {
            Value::Str(s) => s,
            _ => return Err(BinaryError::InvalidJid("interop server".into())),
        };
        let mut jid = Jid::new(user, server);
        jid.device = device;
        jid.integrator = integrator;
        Ok(Value::Jid(jid))
    }

    fn read_fb_jid(&mut self) -> Result<Value> {
        let user = match self.read_value(true)? {
            Value::Str(s) => s,
            _ => return Err(BinaryError::InvalidJid("fb user".into())),
        };
        let device = self.read_int_n(2)? as u16;
        let server = match self.read_value(true)? {
            Value::Str(s) => s,
            _ => return Err(BinaryError::InvalidJid("fb server".into())),
        };
        let mut jid = Jid::new(user, server);
        jid.device = device;
        Ok(Value::Jid(jid))
    }

    fn read_ad_jid(&mut self) -> Result<Value> {
        let agent = self.read_u8()?;
        let device = self.read_u8()?;
        let user = match self.read_value(true)? {
            Value::Str(s) => s,
            Value::None => String::new(),
            _ => return Err(BinaryError::InvalidJid("ad user".into())),
        };
        Ok(Value::Jid(Jid::from_ad(user, agent, device)))
    }

    pub fn read_node(&mut self) -> Result<Node> {
        if self.depth >= MAX_DEPTH {
            return Err(BinaryError::MaxDepthExceeded);
        }
        self.depth += 1;
        let res = self.read_node_inner();
        self.depth -= 1;
        res
    }

    fn read_node_inner(&mut self) -> Result<Node> {
        let size_tag = self.read_u8()?;
        let list_size = self.read_list_size(size_tag)?;
        let tag = match self.read_value(true)? {
            Value::Str(s) => s,
            _ => String::new(),
        };
        if list_size == 0 || tag.is_empty() {
            return Err(BinaryError::InvalidNode);
        }
        let mut node = Node::new(tag);
        let attr_count = (list_size - 1) >> 1;
        for _ in 0..attr_count {
            let key = match self.read_value(true)? {
                Value::Str(s) => s,
                _ => return Err(BinaryError::NonStringKey),
            };
            let value = match self.read_value(true)? {
                Value::Str(s) => NodeValue::String(s),
                Value::Jid(j) => NodeValue::Jid(j),
                Value::Bytes(b) => NodeValue::String(String::from_utf8_lossy(&b).into_owned()),
                _ => NodeValue::String(String::new()),
            };
            node.attrs.push((key, value));
        }
        if list_size % 2 == 0 {
            node.content = match self.read_value(false)? {
                Value::Bytes(b) => Some(NodeContent::Bytes(b)),
                Value::Str(s) => Some(NodeContent::Bytes(s.into_bytes())),
                Value::List(nodes) => Some(NodeContent::Nodes(nodes)),
                Value::None | Value::Jid(_) => None,
            };
        }
        Ok(node)
    }
}

fn unpack_half(tag: u8, value: u8) -> Result<char> {
    match tag {
        token::NIBBLE_8 => match value {
            0..=9 => Ok((b'0' + value) as char),
            10 => Ok('-'),
            11 => Ok('.'),
            12 => Ok(':'),
            15 => Ok('\0'),
            _ => Err(BinaryError::InvalidPacked(format!("nibble {value}"))),
        },
        token::HEX_8 => match value {
            0..=9 => Ok((b'0' + value) as char),
            10..=15 => Ok((b'A' + value - 10) as char),
            _ => Err(BinaryError::InvalidPacked(format!("hex {value}"))),
        },
        _ => Err(BinaryError::InvalidPacked(format!("tag {tag}"))),
    }
}
