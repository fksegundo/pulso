use crate::jid::Jid;

/// Valor de um atributo: string simples ou JID tipado.
///
/// Quando uma string com cara de JID é decodificada do fio, ela permanece
/// string — a tipagem só existe para forçar a forma AD-JID na codificação
/// quando necessário.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeValue {
    String(String),
    Jid(Jid),
}

impl NodeValue {
    pub fn as_str(&self) -> &str {
        match self {
            Self::String(s) => s,
            Self::Jid(j) => j.user.as_str(),
        }
    }

    /// Interpreta o valor como string, serializando JIDs.
    pub fn as_string(&self) -> String {
        match self {
            Self::String(s) => s.clone(),
            Self::Jid(j) => j.to_string(),
        }
    }

    pub fn as_jid(&self) -> Option<Jid> {
        match self {
            Self::Jid(j) => Some(j.clone()),
            Self::String(s) => s.parse().ok(),
        }
    }
}

impl From<String> for NodeValue {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}

impl From<&str> for NodeValue {
    fn from(s: &str) -> Self {
        Self::String(s.to_owned())
    }
}

impl From<Jid> for NodeValue {
    fn from(j: Jid) -> Self {
        Self::Jid(j)
    }
}

impl From<u64> for NodeValue {
    fn from(v: u64) -> Self {
        Self::String(v.to_string())
    }
}

impl From<u32> for NodeValue {
    fn from(v: u32) -> Self {
        Self::String(v.to_string())
    }
}

impl From<usize> for NodeValue {
    fn from(v: usize) -> Self {
        Self::String(v.to_string())
    }
}

impl From<bool> for NodeValue {
    fn from(v: bool) -> Self {
        Self::String(v.to_string())
    }
}

impl std::fmt::Display for NodeValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::String(s) => write!(f, "{s}"),
            Self::Jid(j) => write!(f, "{j}"),
        }
    }
}

/// Conteúdo de um nó: bytes opacos ou filhos.
///
/// Strings em conteúdo são tratadas como bytes pelo protocolo; quem monta o
/// nó decide a codificação UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeContent {
    Bytes(Vec<u8>),
    Nodes(Vec<Node>),
}

impl From<Vec<u8>> for NodeContent {
    fn from(b: Vec<u8>) -> Self {
        Self::Bytes(b)
    }
}

impl From<&[u8]> for NodeContent {
    fn from(b: &[u8]) -> Self {
        Self::Bytes(b.to_vec())
    }
}

impl From<Vec<Node>> for NodeContent {
    fn from(n: Vec<Node>) -> Self {
        Self::Nodes(n)
    }
}

impl From<&str> for NodeContent {
    fn from(s: &str) -> Self {
        Self::Bytes(s.as_bytes().to_vec())
    }
}

impl From<String> for NodeContent {
    fn from(s: String) -> Self {
        Self::Bytes(s.into_bytes())
    }
}

/// Um nó do XML binário do `WhatsApp`.
///
/// Atributos guardam ordem de inserção para uma serialização determinística.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Node {
    pub tag: String,
    pub attrs: Vec<(String, NodeValue)>,
    pub content: Option<NodeContent>,
}

impl Node {
    pub fn new(tag: impl Into<String>) -> Self {
        Self {
            tag: tag.into(),
            attrs: Vec::new(),
            content: None,
        }
    }

    #[must_use]
    pub fn attr(mut self, key: impl Into<String>, value: impl Into<NodeValue>) -> Self {
        self.attrs.push((key.into(), value.into()));
        self
    }

    #[must_use]
    pub fn attr_opt(mut self, key: impl Into<String>, value: Option<impl Into<NodeValue>>) -> Self {
        if let Some(v) = value {
            self.attrs.push((key.into(), v.into()));
        }
        self
    }

    #[must_use]
    pub fn content(mut self, content: impl Into<NodeContent>) -> Self {
        self.content = Some(content.into());
        self
    }

    #[must_use]
    pub fn children(mut self, nodes: Vec<Self>) -> Self {
        self.content = Some(NodeContent::Nodes(nodes));
        self
    }

    #[must_use]
    pub fn bytes(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.content = Some(NodeContent::Bytes(bytes.into()));
        self
    }

    // ---- acesso ----

    pub fn get_attr(&self, key: &str) -> Option<&NodeValue> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn attr_string(&self, key: &str) -> Option<String> {
        self.get_attr(key).map(NodeValue::as_string)
    }

    pub fn attr_jid(&self, key: &str) -> Option<Jid> {
        self.get_attr(key).and_then(NodeValue::as_jid)
    }

    pub fn attr_u64(&self, key: &str) -> Option<u64> {
        self.attr_string(key)?.parse().ok()
    }

    /// Filhos, ou fatia vazia quando o conteúdo não é lista.
    pub fn child_nodes(&self) -> &[Self] {
        match &self.content {
            Some(NodeContent::Nodes(nodes)) => nodes,
            _ => &[],
        }
    }

    pub fn get_child(&self, tag: &str) -> Option<&Self> {
        self.child_nodes().iter().find(|n| n.tag == tag)
    }

    /// Bytes do conteúdo, quando houver.
    pub fn content_bytes(&self) -> Option<&[u8]> {
        match &self.content {
            Some(NodeContent::Bytes(b)) => Some(b),
            _ => None,
        }
    }

    /// Conteúdo como texto UTF-8 lossy, quando houver.
    pub fn content_string(&self) -> Option<String> {
        self.content_bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
}
