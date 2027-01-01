//! Parser do schema TL embutido.

use std::collections::HashMap;
use std::fmt;

use crate::error::{Result, TlError};

/// Expressão de tipo TL necessária ao codec.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TypeExpr {
    Int,
    Long,
    Double,
    String,
    Bytes,
    Int128,
    Int256,
    /// Campo `true` condicional: só existe como bit de flags, sem payload.
    True,
    /// Campo de flags (`flags:#`), serializado como u32 little-endian.
    Flags,
    Bool,
    Vector(Box<Self>),
    /// Tipo nominal/boxed, ex.: `InputPeer`, `auth.SentCode`.
    Named(String),
    /// Parâmetro genérico `!X`; na prática sempre carrega um objeto concreto.
    Generic(String),
}

impl fmt::Display for TypeExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int => write!(f, "int"),
            Self::Long => write!(f, "long"),
            Self::Double => write!(f, "double"),
            Self::String => write!(f, "string"),
            Self::Bytes => write!(f, "bytes"),
            Self::Int128 => write!(f, "int128"),
            Self::Int256 => write!(f, "int256"),
            Self::True => write!(f, "true"),
            Self::Flags => write!(f, "#"),
            Self::Bool => write!(f, "Bool"),
            Self::Vector(inner) => write!(f, "Vector<{inner}>"),
            Self::Named(name) | Self::Generic(name) => write!(f, "{name}"),
        }
    }
}

/// Parâmetro de um construtor/método.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub ty: TypeExpr,
    /// `(campo_de_flags, bit)` quando o parâmetro é condicional.
    pub condition: Option<(String, u32)>,
}

impl Param {
    #[must_use]
    pub fn is_flags(&self) -> bool {
        self.ty == TypeExpr::Flags
    }
}

/// Definição de construtor ou método do schema.
#[derive(Clone, Debug)]
pub struct ConstructorDef {
    pub name: String,
    pub id: u32,
    pub params: Vec<Param>,
    pub result_type: String,
    pub is_method: bool,
}

/// Schema TL dinâmico.
#[derive(Clone, Debug, Default)]
pub struct Schema {
    constructors: HashMap<String, ConstructorDef>,
    by_id: HashMap<u32, String>,
}

impl Schema {
    /// Interpreta os dois arquivos de schema (primeiro `MTProto`, depois API).
    pub fn parse_combined(mtproto: &str, api: &str) -> Result<Self> {
        let mut schema = Self::default();
        schema.parse_into(mtproto)?;
        schema.parse_into(api)?;
        Ok(schema)
    }

    /// Interpreta um arquivo de schema e incorpora suas definições.
    pub fn parse_into(&mut self, input: &str) -> Result<()> {
        let mut is_method = false;
        for (idx, original) in input.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_comment(original).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with("---") {
                if line.contains("functions") {
                    is_method = true;
                } else if line.contains("types") {
                    is_method = false;
                }
                continue;
            }
            let Some((left, right)) = line.split_once('=') else {
                continue;
            };
            let result_type = right.trim().trim_end_matches(';').trim().to_owned();
            let mut tokens = left.split_whitespace();
            let Some(head) = tokens.next() else {
                continue;
            };
            let Some((name, id_hex)) = head.split_once('#') else {
                // Declarações de primitivas (`int ? = Int`) e construtores
                // auxiliares sem id não são serializáveis pelo codec.
                continue;
            };
            if name.eq_ignore_ascii_case("vector") {
                // vector é especial e implementado nativamente.
                continue;
            }
            let id = u32::from_str_radix(id_hex, 16).map_err(|_| TlError::InvalidSchema {
                line: line_no,
                reason: format!("id hexadecimal inválido em {head}"),
            })?;
            let mut params = Vec::new();
            for token in tokens {
                if token.starts_with('{') || token == "#" || token.starts_with('[') || token == "]"
                {
                    continue;
                }
                let Some((param_name, raw_ty)) = token.split_once(':') else {
                    continue;
                };
                let (condition, ty_text) = parse_condition(raw_ty);
                let ty = parse_type(ty_text).map_err(|reason| TlError::InvalidSchema {
                    line: line_no,
                    reason: format!("{reason} em {token}"),
                })?;
                params.push(Param {
                    name: param_name.to_owned(),
                    ty,
                    condition,
                });
            }
            let def = ConstructorDef {
                name: name.to_owned(),
                id,
                params,
                result_type,
                is_method,
            };
            self.by_id.insert(id, name.to_owned());
            self.constructors.insert(name.to_owned(), def);
        }
        Ok(())
    }

    #[must_use]
    pub fn constructor(&self, name: &str) -> Option<&ConstructorDef> {
        self.constructors.get(name)
    }

    #[must_use]
    pub fn constructor_by_id(&self, id: u32) -> Option<&ConstructorDef> {
        self.by_id
            .get(&id)
            .and_then(|name| self.constructors.get(name))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.constructors.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.constructors.is_empty()
    }
}

fn strip_comment(line: &str) -> &str {
    line.split_once("//").map_or(line, |(before, _)| before)
}

fn parse_condition(raw: &str) -> (Option<(String, u32)>, &str) {
    if let Some((cond, ty)) = raw.split_once('?') {
        if let Some((flag, bit)) = cond.split_once('.') {
            if let Ok(bit) = bit.parse::<u32>() {
                return (Some((flag.to_owned(), bit)), ty);
            }
        }
    }
    (None, raw)
}

fn parse_type(raw: &str) -> std::result::Result<TypeExpr, String> {
    let raw = raw.trim().trim_end_matches(';');
    if raw.is_empty() {
        return Err("tipo vazio".into());
    }
    if let Some(inner) = strip_vector(raw) {
        return Ok(TypeExpr::Vector(Box::new(parse_type(inner)?)));
    }
    if let Some(generic) = raw.strip_prefix('!').or_else(|| raw.strip_prefix('%')) {
        return Ok(TypeExpr::Generic(generic.to_owned()));
    }
    Ok(match raw {
        "int" => TypeExpr::Int,
        "long" => TypeExpr::Long,
        "double" => TypeExpr::Double,
        "string" => TypeExpr::String,
        "bytes" => TypeExpr::Bytes,
        "int128" => TypeExpr::Int128,
        "int256" => TypeExpr::Int256,
        "true" => TypeExpr::True,
        "#" => TypeExpr::Flags,
        "Bool" => TypeExpr::Bool,
        _ => TypeExpr::Named(raw.to_owned()),
    })
}

fn strip_vector(raw: &str) -> Option<&str> {
    for prefix in ["Vector<", "vector<"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            return rest.strip_suffix('>');
        }
    }
    None
}

#[cfg(test)]
mod tests {

    #[test]
    fn parses_embedded_schema() {
        let schema = crate::schema();
        assert!(schema.len() > 1000);
        let send = schema
            .constructor("messages.sendMessage")
            .unwrap_or_else(|| panic!("sendMessage"));
        assert!(send.is_method);
        assert!(send.params.iter().any(|p| p.name == "peer"));
        assert!(send.params.iter().any(|p| p.name == "flags"));
        let user = schema.constructor("user").unwrap_or_else(|| panic!("user"));
        assert!(user.params.iter().any(|p| p.name == "flags2"));
    }
}
