//! Endereços dos datacenters de produção do Telegram.
//!
//! Fonte: documentação pública do `MTProto` (DC options). Cada DC tem IP
//! dedicado; a porta 443 recebe os transportes abridged/intermediate e o
//! obfuscado. Em redes que bloqueiam esses IPs há fallback WebSocket em
//! `kws{dc}.web.telegram.org` — implementado quando necessário.

/// Endereço `(ip, porta)` de um DC de produção (1..=5).
#[must_use]
pub fn dc_addr(dc: i32) -> Option<&'static str> {
    match dc {
        1 => Some("149.154.175.53:443"),
        2 => Some("149.154.167.51:443"),
        3 => Some("149.154.175.100:443"),
        4 => Some("149.154.167.91:443"),
        5 => Some("91.108.56.130:443"),
        _ => None,
    }
}

/// DCs conhecidos, em ordem de preferência para bootstrap sem sessão.
pub const KNOWN_DCS: [i32; 5] = [2, 1, 3, 4, 5];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todos_os_dcs_tem_endereco() {
        for dc in KNOWN_DCS {
            assert!(dc_addr(dc).is_some(), "dc {dc} sem endereço");
        }
        assert!(dc_addr(99).is_none());
    }
}
