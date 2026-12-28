//! Tokens do formato binário: constantes de controle e acesso às tabelas.

pub use crate::tokens_generated::{DICT_VERSION, DOUBLE_BYTE_TOKENS, SINGLE_BYTE_TOKENS};

pub const LIST_EMPTY: u8 = 0;
pub const DICTIONARY_0: u8 = 236;
pub const DICTIONARY_1: u8 = 237;
pub const DICTIONARY_2: u8 = 238;
pub const DICTIONARY_3: u8 = 239;
pub const INTEROP_JID: u8 = 245;
pub const FB_JID: u8 = 246;
pub const AD_JID: u8 = 247;
pub const LIST_8: u8 = 248;
pub const LIST_16: u8 = 249;
pub const JID_PAIR: u8 = 250;
pub const HEX_8: u8 = 251;
pub const BINARY_8: u8 = 252;
pub const BINARY_20: u8 = 253;
pub const BINARY_32: u8 = 254;
pub const NIBBLE_8: u8 = 255;

pub const PACKED_MAX: usize = 127;

/// Token de byte único para uma string, se existir.
pub fn single_token_index(s: &str) -> Option<u8> {
    if s.is_empty() {
        return None;
    }
    SINGLE_BYTE_TOKENS
        .iter()
        .position(|&t| t == s)
        .and_then(|i| u8::try_from(i).ok())
}

/// (dicionário, índice) de token de dois bytes para uma string, se existir.
pub fn double_token_index(s: &str) -> Option<(u8, u8)> {
    for (dict, tokens) in DOUBLE_BYTE_TOKENS.iter().enumerate() {
        if let Some(idx) = tokens.iter().position(|&t| t == s) {
            return Some((dict as u8, idx as u8));
        }
    }
    None
}

/// String de um token de dois bytes.
pub fn double_token(dict: u8, idx: u8) -> Option<&'static str> {
    DOUBLE_BYTE_TOKENS
        .get(dict as usize)?
        .get(idx as usize)
        .copied()
}
