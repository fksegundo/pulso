//! Valores dinâmicos TL.

use std::collections::BTreeMap;
use std::fmt;

use crate::error::{Result, TlError};

/// Valor TL dinâmico.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Int(i32),
    Long(i64),
    Double(f64),
    String(String),
    Bytes(Vec<u8>),
    Bool(bool),
    Int128([u8; 16]),
    Int256([u8; 32]),
    Vector(Vec<Self>),
    Object(Object),
    /// Ausência de valor (usada apenas como marcador interno; nunca serializa).
    Null,
}

impl Value {
    /// Nome aproximado do tipo para diagnósticos.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Int(_) => "int",
            Self::Long(_) => "long",
            Self::Double(_) => "double",
            Self::String(_) => "string",
            Self::Bytes(_) => "bytes",
            Self::Bool(_) => "Bool",
            Self::Int128(_) => "int128",
            Self::Int256(_) => "int256",
            Self::Vector(_) => "Vector",
            Self::Object(_) => "Object",
            Self::Null => "Null",
        }
    }

    #[must_use]
    pub fn as_i32(&self) -> Option<i32> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Long(v) => Some(*v),
            Self::Int(v) => Some(i64::from(*v)),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(v) => Some(v),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(v) => Some(v),
            Self::String(v) => Some(v.as_bytes()),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_vector(&self) -> Option<&[Self]> {
        match self {
            Self::Vector(v) => Some(v),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_object(&self) -> Option<&Object> {
        match self {
            Self::Object(v) => Some(v),
            _ => None,
        }
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::Int(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Long(value)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Double(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<Vec<u8>> for Value {
    fn from(value: Vec<u8>) -> Self {
        Self::Bytes(value)
    }
}

impl From<&[u8]> for Value {
    fn from(value: &[u8]) -> Self {
        Self::Bytes(value.to_vec())
    }
}

impl From<Vec<Self>> for Value {
    fn from(value: Vec<Self>) -> Self {
        Self::Vector(value)
    }
}

impl From<Object> for Value {
    fn from(value: Object) -> Self {
        Self::Object(value)
    }
}

/// Objeto/método TL com nome de construtor e campos dinâmicos.
#[derive(Clone, PartialEq)]
pub struct Object {
    /// Nome completo do construtor/método, ex.: `messages.sendMessage`.
    pub name: String,
    /// Campos nomeados. A ordem real de serialização vem do schema.
    pub fields: BTreeMap<String, Value>,
}

impl fmt::Debug for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct(&self.name);
        for (k, v) in &self.fields {
            // bytes podem ser gigantes/chave material em alguns fluxos; truncar
            match v {
                Value::Bytes(bytes) if bytes.len() > 64 => {
                    d.field(k, &format!("<{} bytes>", bytes.len()));
                }
                _ => {
                    d.field(k, v);
                }
            }
        }
        d.finish()
    }
}

impl Object {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            fields: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn field(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.fields.insert(name.into(), value.into());
        self
    }

    pub fn set(&mut self, name: impl Into<String>, value: impl Into<Value>) {
        self.fields.insert(name.into(), value.into());
    }

    /// Marca uma flag booleana (`foo:flags.N?true`).
    #[must_use]
    pub fn flag(mut self, name: impl Into<String>, enabled: bool) -> Self {
        self.fields.insert(name.into(), Value::Bool(enabled));
        self
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.fields.get(name)
    }

    pub fn require(&self, name: &str) -> Result<&Value> {
        self.get(name)
            .ok_or_else(|| TlError::MissingField(format!("{}.{}", self.name, name)))
    }

    #[must_use]
    pub fn get_i32(&self, name: &str) -> Option<i32> {
        self.get(name).and_then(Value::as_i32)
    }

    #[must_use]
    pub fn get_i64(&self, name: &str) -> Option<i64> {
        self.get(name).and_then(Value::as_i64)
    }

    #[must_use]
    pub fn get_str(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(Value::as_str)
    }

    #[must_use]
    pub fn get_bytes(&self, name: &str) -> Option<&[u8]> {
        self.get(name).and_then(Value::as_bytes)
    }

    #[must_use]
    pub fn get_object(&self, name: &str) -> Option<&Self> {
        self.get(name).and_then(Value::as_object)
    }

    #[must_use]
    pub fn get_vector(&self, name: &str) -> Option<&[Value]> {
        self.get(name).and_then(Value::as_vector)
    }

    #[must_use]
    pub fn bool_field(&self, name: &str) -> bool {
        self.get(name).and_then(Value::as_bool).unwrap_or(false)
    }
}
