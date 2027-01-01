use std::fmt;
use std::str::FromStr;

use crate::error::BinaryError;

pub const SERVER_USER: &str = "s.whatsapp.net";
pub const SERVER_GROUP: &str = "g.us";
pub const SERVER_LEGACY_USER: &str = "c.us";
pub const SERVER_BROADCAST: &str = "broadcast";
pub const SERVER_LID: &str = "lid";
pub const SERVER_MESSENGER: &str = "msgr";
pub const SERVER_INTEROP: &str = "interop";
pub const SERVER_NEWSLETTER: &str = "newsletter";
pub const SERVER_HOSTED: &str = "hosted";
pub const SERVER_HOSTED_LID: &str = "hosted.lid";
pub const SERVER_BOT: &str = "bot";

/// Domínio principal do `WhatsApp` no byte de agente de um AD-JID.
pub const DOMAIN_WHATSAPP: u8 = 0;
pub const DOMAIN_LID: u8 = 1;
pub const DOMAIN_HOSTED: u8 = 128;
pub const DOMAIN_HOSTED_LID: u8 = 129;

/// JID (identificador de entidade) do `WhatsApp`.
///
/// Um par `user@server`, opcionalmente com agente e dispositivo no formato
/// `user[.agent][:device]@server`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Jid {
    pub user: String,
    pub server: String,
    pub agent: u8,
    pub device: u16,
    pub integrator: u16,
}

impl Jid {
    pub fn new(user: impl Into<String>, server: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            server: server.into(),
            agent: 0,
            device: 0,
            integrator: 0,
        }
    }

    /// JID de usuário comum no servidor principal, com dispositivo opcional.
    pub fn pn(user: impl Into<String>) -> Self {
        Self::new(user, SERVER_USER)
    }

    pub fn pn_device(user: impl Into<String>, device: u16) -> Self {
        let mut jid = Self::pn(user);
        jid.device = device;
        jid
    }

    /// Constrói a partir da forma AD (agent+device) lida do fio.
    pub fn from_ad(user: impl Into<String>, agent: u8, device: u8) -> Self {
        let user = user.into();
        let (server, agent) = match agent {
            DOMAIN_LID => (SERVER_LID, 0),
            DOMAIN_HOSTED => (SERVER_HOSTED, 0),
            DOMAIN_HOSTED_LID => (SERVER_HOSTED_LID, 0),
            _ => (SERVER_USER, agent),
        };
        Self {
            user,
            server: server.to_owned(),
            agent,
            device: u16::from(device),
            integrator: 0,
        }
    }

    /// O agente efetivo a codificar, derivado do servidor quando o servidor
    /// determina o domínio.
    pub fn actual_agent(&self) -> u8 {
        match self.server.as_str() {
            SERVER_USER => DOMAIN_WHATSAPP,
            SERVER_LID => DOMAIN_LID,
            SERVER_HOSTED => DOMAIN_HOSTED,
            SERVER_HOSTED_LID => DOMAIN_HOSTED_LID,
            _ => self.agent,
        }
    }

    /// Sem agente nem dispositivo — a identidade "da conta".
    #[must_use]
    pub fn to_non_ad(&self) -> Self {
        Self {
            user: self.user.clone(),
            server: self.server.clone(),
            agent: 0,
            device: 0,
            integrator: self.integrator,
        }
    }

    pub fn is_group(&self) -> bool {
        self.server == SERVER_GROUP
    }

    pub fn is_user(&self) -> bool {
        self.server == SERVER_USER
    }

    pub fn is_lid(&self) -> bool {
        self.server == SERVER_LID
    }

    /// Usuário no formato usado pelo endereço Signal (`user` ou `user_agent`).
    pub fn signal_address_user(&self) -> String {
        let agent = self.actual_agent();
        if agent != 0 {
            format!("{}_{}", self.user, agent)
        } else {
            self.user.clone()
        }
    }

    /// O endereço Signal canônico `"user[_agent].device"`.
    pub fn signal_address(&self) -> String {
        format!("{}.{}", self.signal_address_user(), self.device)
    }

    /// Cópia com outro número de dispositivo.
    #[must_use]
    pub fn with_device(&self, device: u16) -> Self {
        let mut out = self.clone();
        out.device = device;
        out
    }

    pub fn user_int(&self) -> u64 {
        self.user.parse().unwrap_or(0)
    }
}

impl fmt::Display for Jid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.user)?;
        if self.agent != 0 {
            write!(f, ".{}", self.agent)?;
        }
        if self.device != 0 {
            write!(f, ":{}", self.device)?;
        }
        write!(f, "@{}", self.server)
    }
}

impl FromStr for Jid {
    type Err = BinaryError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = |msg: &str| BinaryError::InvalidJid(format!("{msg} em {s:?}"));
        let Some((user_part, server)) = s.split_once('@') else {
            // Sem @: dígitos puros são um usuário do servidor padrão
            // (número de telefone digitado na UI); o resto é servidor
            // (ex.: "g.us").
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                return Ok(Self::new(s, SERVER_USER));
            }
            return Ok(Self::new("", s));
        };
        let mut jid = Self::new("", server);
        let user = user_part;
        if user.contains('.') {
            let (u, ad) = user.split_once('.').ok_or_else(|| invalid("pontos"))?;
            if ad.contains('.') {
                return Err(invalid("excesso de pontos"));
            }
            u.clone_into(&mut jid.user);
            let (agent, device) = match ad.split_once(':') {
                Some((a, d)) => (a, Some(d)),
                None => (ad, None),
            };
            jid.agent = agent.parse().map_err(|_| invalid("agente não numérico"))?;
            if let Some(d) = device {
                jid.device = d.parse().map_err(|_| invalid("device não numérico"))?;
            }
        } else if user.contains(':') {
            let (u, d) = user.split_once(':').ok_or_else(|| invalid("dois-pontos"))?;
            if d.contains(':') {
                return Err(invalid("excesso de dois-pontos"));
            }
            u.clone_into(&mut jid.user);
            jid.device = d.parse().map_err(|_| invalid("device não numérico"))?;
        } else {
            user.clone_into(&mut jid.user);
        }
        Ok(jid)
    }
}

/// O servidor raiz para onde IQs são enviados.
pub fn server_jid() -> Jid {
    Jid::new("", SERVER_USER)
}

/// Destino das mensagens de status.
pub fn status_broadcast_jid() -> Jid {
    Jid::new("status", SERVER_BROADCAST)
}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn parse_simples() {
        let jid: Jid = "5511987654321@s.whatsapp.net".parse().unwrap();
        assert_eq!(jid.user, "5511987654321");
        assert_eq!(jid.server, SERVER_USER);
        assert_eq!(jid.device, 0);
    }

    #[test]
    fn parse_com_device() {
        let jid: Jid = "5511987654321:26@s.whatsapp.net".parse().unwrap();
        assert_eq!(jid.device, 26);
        assert_eq!(jid.to_string(), "5511987654321:26@s.whatsapp.net");
    }

    #[test]
    fn parse_com_agente_e_device() {
        let jid: Jid = "5511987654321.1:26@lid".parse().unwrap();
        assert_eq!(jid.agent, 1);
        assert_eq!(jid.device, 26);
        assert_eq!(jid.to_string(), "5511987654321.1:26@lid");
    }

    #[test]
    fn parse_servidor_so() {
        let jid: Jid = "g.us".parse().unwrap();
        assert_eq!(jid.user, "");
        assert_eq!(jid.server, "g.us");
    }

    #[test]
    fn ad_lid_resolve_servidor() {
        let jid = Jid::from_ad("12345", DOMAIN_LID, 3);
        assert_eq!(jid.server, SERVER_LID);
        assert_eq!(jid.agent, 0);
        assert_eq!(jid.device, 3);
    }

    #[test]
    fn endereco_signal_lid_leva_agente() {
        let jid = Jid::from_ad("12345", DOMAIN_LID, 2);
        assert_eq!(jid.signal_address(), "12345_1.2");
    }

    #[test]
    fn endereco_signal_pn_sem_agente() {
        let jid = Jid::pn_device("12345", 2);
        assert_eq!(jid.signal_address(), "12345.2");
    }
}
