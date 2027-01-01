//! Decodificador TL orientado a schema.

use std::collections::HashMap;
use std::io::Read;

use crate::error::{Result, TlError};
use crate::schema::{Schema, TypeExpr};
use crate::value::{Object, Value};
use crate::{BOOL_FALSE_ID, BOOL_TRUE_ID, GZIP_PACKED_ID, TRUE_ID, VECTOR_ID};

const DECOMPRESSION_LIMIT: usize = 16 * 1024 * 1024;
const MAX_VECTOR_ITEMS: usize = 1_000_000;
const MAX_DECODE_DEPTH: usize = 64;

/// Cursor de decodificação TL.
pub struct Decoder<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    #[must_use]
    pub fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0 }
    }

    #[must_use]
    pub fn position(&self) -> usize {
        self.pos
    }

    #[must_use]
    pub fn remaining(&self) -> usize {
        self.input.len().saturating_sub(self.pos)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    pub fn read_exact(&mut self, len: usize) -> Result<&'a [u8]> {
        if self.remaining() < len {
            return Err(TlError::UnexpectedEof {
                needed: len,
                remaining: self.remaining(),
            });
        }
        let start = self.pos;
        self.pos += len;
        Ok(&self.input[start..self.pos])
    }

    pub fn read_u32(&mut self) -> Result<u32> {
        let bytes = self.read_exact(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub fn read_i32(&mut self) -> Result<i32> {
        Ok(self.read_u32()? as i32)
    }

    pub fn read_i64(&mut self) -> Result<i64> {
        let bytes = self.read_exact(8)?;
        Ok(i64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    pub fn read_f64(&mut self) -> Result<f64> {
        let bytes = self.read_exact(8)?;
        Ok(f64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    pub fn read_tl_bytes(&mut self) -> Result<&'a [u8]> {
        let first = self.read_exact(1)?[0];
        let (len, header) = if first <= 253 {
            (usize::from(first), 1usize)
        } else if first == 254 {
            let rest = self.read_exact(3)?;
            (
                usize::from(rest[0]) | usize::from(rest[1]) << 8 | usize::from(rest[2]) << 16,
                4usize,
            )
        } else {
            return Err(TlError::InvalidValue(
                "prefixo de comprimento TL inválido (255)".into(),
            ));
        };
        let data = self.read_exact(len)?;
        let padding = (4 - (header + len) % 4) % 4;
        self.read_exact(padding)?;
        Ok(data)
    }
}

/// Decodifica um único objeto e exige consumo total do buffer.
pub fn decode_object(schema: &Schema, input: &[u8]) -> Result<Object> {
    let (object, consumed) = decode_object_prefix(schema, input)?;
    if consumed != input.len() {
        return Err(TlError::InvalidValue(format!(
            "{} bytes excedentes após {}",
            input.len() - consumed,
            object.name
        )));
    }
    Ok(object)
}

/// Decodifica um objeto no início do buffer e devolve também quantos bytes foram consumidos.
pub fn decode_object_prefix(schema: &Schema, input: &[u8]) -> Result<(Object, usize)> {
    let mut decoder = Decoder::new(input);
    let object = decode_object_from(schema, &mut decoder, 0, false)?;
    Ok((object, decoder.position()))
}

pub(crate) fn decode_object_from(
    schema: &Schema,
    decoder: &mut Decoder<'_>,
    depth: usize,
    in_gzip: bool,
) -> Result<Object> {
    if depth >= MAX_DECODE_DEPTH {
        return Err(TlError::InvalidValue(
            "profundidade máxima de decodificação TL excedida".into(),
        ));
    }
    let id = decoder.read_u32()?;
    if id == GZIP_PACKED_ID {
        if in_gzip {
            return Err(TlError::InvalidValue(
                "gzip_packed aninhado não é permitido".into(),
            ));
        }
        let packed = decoder.read_tl_bytes()?.to_vec();
        let inner = decompress_limited(&packed, DECOMPRESSION_LIMIT)?;
        let mut inner_dec = Decoder::new(&inner);
        let object = decode_object_from(schema, &mut inner_dec, depth + 1, true)?;
        return Ok(object);
    }
    let def = schema
        .constructor_by_id(id)
        .ok_or(TlError::UnknownConstructorId(id))?
        .clone();
    let mut object = Object::new(&def.name);
    let mut flags = HashMap::<String, u32>::new();
    for param in &def.params {
        if param.is_flags() {
            let bits = decoder.read_u32()?;
            flags.insert(param.name.clone(), bits);
            object.set(&param.name, Value::Int(bits as i32));
            continue;
        }
        let enabled = param.condition.as_ref().is_none_or(|(flag_name, bit)| {
            flags.get(flag_name).copied().unwrap_or(0) & (1u32 << bit) != 0
        });
        if !enabled {
            continue;
        }
        if param.ty == TypeExpr::True {
            object.set(&param.name, Value::Bool(true));
            continue;
        }
        let value = decode_value_from(schema, decoder, &param.ty, depth + 1, in_gzip)?;
        object.set(&param.name, value);
    }
    Ok(object)
}

/// Decodifica um valor no início do buffer segundo a expressão de tipo.
pub fn decode_value(schema: &Schema, input: &[u8], ty: &TypeExpr) -> Result<Value> {
    let mut decoder = Decoder::new(input);
    decode_value_from(schema, &mut decoder, ty, 0, false)
}

pub(crate) fn decode_value_from(
    schema: &Schema,
    decoder: &mut Decoder<'_>,
    ty: &TypeExpr,
    depth: usize,
    in_gzip: bool,
) -> Result<Value> {
    if depth >= MAX_DECODE_DEPTH {
        return Err(TlError::InvalidValue(
            "profundidade máxima de decodificação TL excedida".into(),
        ));
    }
    Ok(match ty {
        TypeExpr::Int => Value::Int(decoder.read_i32()?),
        TypeExpr::Long => Value::Long(decoder.read_i64()?),
        TypeExpr::Double => Value::Double(decoder.read_f64()?),
        TypeExpr::String => {
            let bytes = decoder.read_tl_bytes()?;
            // O schema usa `string` tanto para texto quanto para binário
            // (pq, nonces, encrypted_data). Se não for UTF-8 válido, preserva
            // como Bytes em vez de falhar — as duas formas serializam igual.
            std::str::from_utf8(bytes).map_or_else(
                |_| Value::Bytes(bytes.to_vec()),
                |text| Value::String(text.to_owned()),
            )
        }
        TypeExpr::Bytes => Value::Bytes(decoder.read_tl_bytes()?.to_vec()),
        TypeExpr::Int128 => {
            let bytes = decoder.read_exact(16)?;
            let mut out = [0u8; 16];
            out.copy_from_slice(bytes);
            Value::Int128(out)
        }
        TypeExpr::Int256 => {
            let bytes = decoder.read_exact(32)?;
            let mut out = [0u8; 32];
            out.copy_from_slice(bytes);
            Value::Int256(out)
        }
        TypeExpr::True => Value::Bool(true),
        TypeExpr::Flags => Value::Int(decoder.read_u32()? as i32),
        TypeExpr::Bool => {
            let id = decoder.read_u32()?;
            match id {
                BOOL_TRUE_ID | TRUE_ID => Value::Bool(true),
                BOOL_FALSE_ID => Value::Bool(false),
                _ => return Err(TlError::UnknownConstructorId(id)),
            }
        }
        TypeExpr::Vector(inner) => {
            let id = decoder.read_u32()?;
            if id != VECTOR_ID {
                return Err(TlError::InvalidValue(format!(
                    "vector esperado (0x{VECTOR_ID:08x}), encontrado 0x{id:08x}"
                )));
            }
            let count = decoder.read_i32()?;
            if count < 0 || count as usize > MAX_VECTOR_ITEMS {
                return Err(TlError::InvalidValue(format!(
                    "vector com tamanho inválido {count}"
                )));
            }
            let count_usize = count as usize;
            if **inner != TypeExpr::True && count_usize > decoder.remaining() {
                return Err(TlError::UnexpectedEof {
                    needed: count_usize,
                    remaining: decoder.remaining(),
                });
            }
            let mut items = Vec::with_capacity(count_usize.min(1024));
            for _ in 0..count_usize {
                items.push(decode_value_from(
                    schema,
                    decoder,
                    inner,
                    depth + 1,
                    in_gzip,
                )?);
            }
            Value::Vector(items)
        }
        TypeExpr::Named(_) | TypeExpr::Generic(_) => {
            Value::Object(decode_object_from(schema, decoder, depth + 1, in_gzip)?)
        }
    })
}

fn decompress_limited(input: &[u8], limit: usize) -> Result<Vec<u8>> {
    let decoder = flate2::read::GzDecoder::new(input);
    let mut limited = decoder.take((limit as u64) + 1);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| TlError::Gzip(e.to_string()))?;
    if out.len() > limit {
        return Err(TlError::DecompressionLimit(limit));
    }
    Ok(out)
}
