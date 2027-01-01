//! Codificador TL orientado a schema.

use crate::error::{Result, TlError};
use crate::schema::{ConstructorDef, Schema, TypeExpr};
use crate::value::{Object, Value};
use crate::{BOOL_FALSE_ID, BOOL_TRUE_ID, TRUE_ID, VECTOR_ID};

/// Buffer de saída do encoder.
#[derive(Default)]
pub struct Encoder {
    out: Vec<u8>,
}

impl Encoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        self.out
    }

    pub fn write_bytes_raw(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }
}

/// Serializa um objeto/método TL completo.
pub fn encode_object(schema: &Schema, object: &Object) -> Result<Vec<u8>> {
    let mut encoder = Encoder::new();
    encode_object_into(schema, object, &mut encoder.out)?;
    Ok(encoder.into_vec())
}

pub(crate) fn encode_object_into(
    schema: &Schema,
    object: &Object,
    out: &mut Vec<u8>,
) -> Result<()> {
    let def = schema
        .constructor(&object.name)
        .ok_or_else(|| TlError::UnknownConstructor(object.name.clone()))?;
    out.extend_from_slice(&def.id.to_le_bytes());
    encode_params(schema, def, object, out)
}

fn encode_params(
    schema: &Schema,
    def: &ConstructorDef,
    object: &Object,
    out: &mut Vec<u8>,
) -> Result<()> {
    for param in &def.params {
        if param.is_flags() {
            let bits = compute_flags(def, object, &param.name);
            out.extend_from_slice(&bits.to_le_bytes());
            continue;
        }
        let enabled = param.condition.as_ref().is_none_or(|(flag_name, bit)| {
            compute_flags(def, object, flag_name) & (1u32 << bit) != 0
        });
        if !enabled {
            continue;
        }
        if param.ty == TypeExpr::True {
            continue;
        }
        let value = object.require(&param.name)?;
        encode_value_into(schema, value, &param.ty, out, &param.name)?;
    }
    Ok(())
}

fn compute_flags(def: &ConstructorDef, object: &Object, flag_name: &str) -> u32 {
    let mut bits = object
        .get(flag_name)
        .and_then(Value::as_i64)
        .and_then(|v| {
            u32::try_from(v)
                .ok()
                .or_else(|| i32::try_from(v).ok().map(i32::cast_unsigned))
        })
        .unwrap_or(0);
    for param in &def.params {
        let Some((cond_flag, bit)) = &param.condition else {
            continue;
        };
        if cond_flag != flag_name || *bit >= 32 {
            continue;
        }
        let Some(value) = object.get(&param.name) else {
            continue;
        };
        let enabled = if param.ty == TypeExpr::True {
            value.as_bool().unwrap_or(true)
        } else {
            !matches!(value, Value::Null)
        };
        if enabled {
            bits |= 1u32 << bit;
        }
    }
    bits
}

/// Codifica um valor de acordo com uma expressão de tipo.
pub fn encode_value(schema: &Schema, value: &Value, ty: &TypeExpr) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    encode_value_into(schema, value, ty, &mut out, "value")?;
    Ok(out)
}

pub(crate) fn encode_value_into(
    schema: &Schema,
    value: &Value,
    ty: &TypeExpr,
    out: &mut Vec<u8>,
    field: &str,
) -> Result<()> {
    match ty {
        TypeExpr::Int => {
            let Some(v) = value.as_i32() else {
                return Err(mismatch(field, ty, value));
            };
            out.extend_from_slice(&v.to_le_bytes());
        }
        TypeExpr::Long => {
            let Some(v) = value.as_i64() else {
                return Err(mismatch(field, ty, value));
            };
            out.extend_from_slice(&v.to_le_bytes());
        }
        TypeExpr::Double => {
            let Value::Double(v) = value else {
                return Err(mismatch(field, ty, value));
            };
            out.extend_from_slice(&v.to_le_bytes());
        }
        TypeExpr::String | TypeExpr::Bytes => {
            let Some(bytes) = value.as_bytes() else {
                return Err(mismatch(field, ty, value));
            };
            write_tl_bytes(out, bytes)?;
        }
        TypeExpr::Int128 => {
            let bytes = fixed_bytes::<16>(value, field, ty)?;
            out.extend_from_slice(&bytes);
        }
        TypeExpr::Int256 => {
            let bytes = fixed_bytes::<32>(value, field, ty)?;
            out.extend_from_slice(&bytes);
        }
        TypeExpr::True => {
            // flags verdadeiras não têm payload.
        }
        TypeExpr::Flags => {
            let Some(v) = value.as_i64().and_then(|v| u32::try_from(v).ok()) else {
                return Err(mismatch(field, ty, value));
            };
            out.extend_from_slice(&v.to_le_bytes());
        }
        TypeExpr::Bool => {
            let Some(v) = value.as_bool() else {
                return Err(mismatch(field, ty, value));
            };
            let id = if v { BOOL_TRUE_ID } else { BOOL_FALSE_ID };
            out.extend_from_slice(&id.to_le_bytes());
        }
        TypeExpr::Vector(inner) => {
            let Some(items) = value.as_vector() else {
                return Err(mismatch(field, ty, value));
            };
            out.extend_from_slice(&VECTOR_ID.to_le_bytes());
            let len =
                i32::try_from(items.len()).map_err(|_| TlError::LengthOverflow(items.len()))?;
            out.extend_from_slice(&len.to_le_bytes());
            for (idx, item) in items.iter().enumerate() {
                encode_value_into(schema, item, inner, out, &format!("{field}[{idx}]"))?;
            }
        }
        TypeExpr::Named(name) if name == "Bool" => {
            encode_value_into(schema, value, &TypeExpr::Bool, out, field)?;
        }
        TypeExpr::Named(_) => {
            let Value::Object(object) = value else {
                return Err(mismatch(field, ty, value));
            };
            encode_object_into(schema, object, out)?;
        }
        TypeExpr::Generic(_) => match value {
            Value::Object(object) => encode_object_into(schema, object, out)?,
            Value::Bool(v) => {
                let id = if *v { BOOL_TRUE_ID } else { BOOL_FALSE_ID };
                out.extend_from_slice(&id.to_le_bytes());
            }
            _ => return Err(mismatch(field, ty, value)),
        },
    }
    Ok(())
}

fn fixed_bytes<const N: usize>(value: &Value, field: &str, ty: &TypeExpr) -> Result<[u8; N]> {
    let bytes: Option<[u8; N]> = match value {
        Value::Int128(v) if N == 16 => (*v).as_slice().try_into().ok(),
        Value::Int256(v) if N == 32 => (*v).as_slice().try_into().ok(),
        Value::Bytes(v) => v.as_slice().try_into().ok(),
        _ => None,
    };
    bytes.ok_or_else(|| mismatch(field, ty, value))
}

pub(crate) fn write_tl_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    let len = bytes.len();
    if len <= 253 {
        out.push(u8::try_from(len).map_err(|_| TlError::LengthOverflow(len))?);
    } else if len <= 0x00ff_ffff {
        let len_u32 = u32::try_from(len).map_err(|_| TlError::LengthOverflow(len))?;
        out.push(254);
        out.extend_from_slice(&len_u32.to_le_bytes()[..3]);
    } else {
        return Err(TlError::LengthOverflow(len));
    }
    out.extend_from_slice(bytes);
    let written = if len <= 253 { 1 + len } else { 4 + len };
    let padding = (4 - written % 4) % 4;
    out.extend(std::iter::repeat_n(0, padding));
    Ok(())
}

fn mismatch(field: &str, expected: &TypeExpr, actual: &Value) -> TlError {
    TlError::TypeMismatch {
        field: field.to_owned(),
        expected: expected.to_string(),
        actual: actual.kind().to_owned(),
    }
}

/// Escreve o construtor singleton `true`.
#[allow(dead_code)]
pub(crate) fn write_true(out: &mut Vec<u8>) {
    out.extend_from_slice(&TRUE_ID.to_le_bytes());
}
