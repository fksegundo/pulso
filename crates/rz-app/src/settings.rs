//! Configurações parametrizáveis do Pulso, persistidas no SQLite via `kv_get`/`kv_set`.

use rz_store::Store;

/// Preferências do usuário aplicadas em tempo real na interface e no cliente.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSettings {
    /// Habilita notificações desktop para novas mensagens em conversas fora de foco.
    pub notifications_enabled: bool,
    /// Exibe o conteúdo da mensagem no corpo da notificação desktop.
    pub notifications_preview: bool,
    /// Exibe tiques de confirmação de envio/entrega/leitura (✓ / ✓✓) na tela.
    pub show_delivery_status: bool,
    /// Envia confirmação de leitura ao abrir ou receber mensagens na conversa ativa.
    pub send_read_receipts: bool,
    /// Envia indicador de "digitando…" enquanto o usuário escreve.
    pub send_typing_indicator: bool,
    /// `Enter` envia a mensagem (`Shift+Enter` quebra linha). Quando falso, `Ctrl+Enter` envia.
    pub enter_to_send: bool,
    /// Escala da fonte das mensagens: 0 = Compacto (13px), 1 = Padrão (14px), 2 = Grande (16px).
    pub font_size_level: i32,
    /// Lista de conversas em densidade compacta.
    pub compact_chat_list: bool,
    /// Reabre automaticamente a última conversa ao iniciar o aplicativo.
    pub reopen_last_chat: bool,
    /// Ao fechar a janela, minimiza para a bandeja do sistema em segundo plano.
    pub minimize_to_tray: bool,
    /// Idioma da interface: 0 = Português, 1 = English, 2 = Español.
    pub language: i32,
    /// Baixa mídias recebidas automaticamente em segundo plano.
    pub auto_download_media: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            notifications_enabled: true,
            notifications_preview: true,
            show_delivery_status: true,
            send_read_receipts: true,
            send_typing_indicator: true,
            enter_to_send: true,
            font_size_level: 1,
            compact_chat_list: false,
            reopen_last_chat: true,
            minimize_to_tray: true,
            language: detect_system_language(),
            auto_download_media: true,
        }
    }
}

/// Detecta o idioma inicial a partir das variáveis de ambiente do sistema.
pub fn detect_system_language() -> i32 {
    let raw = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default()
        .to_lowercase();
    if raw.starts_with("en") {
        1
    } else if raw.starts_with("es") {
        2
    } else {
        0
    }
}

impl AppSettings {
    pub fn load(store: &Store) -> Self {
        let mut s = Self::default();
        if let Some(v) = get_bool(store, "cfg:notifications_enabled") {
            s.notifications_enabled = v;
        }
        if let Some(v) = get_bool(store, "cfg:notifications_preview") {
            s.notifications_preview = v;
        }
        if let Some(v) = get_bool(store, "cfg:show_delivery_status") {
            s.show_delivery_status = v;
        }
        if let Some(v) = get_bool(store, "cfg:send_read_receipts") {
            s.send_read_receipts = v;
        }
        if let Some(v) = get_bool(store, "cfg:send_typing_indicator") {
            s.send_typing_indicator = v;
        }
        if let Some(v) = get_bool(store, "cfg:enter_to_send") {
            s.enter_to_send = v;
        }
        if let Some(v) = get_i32(store, "cfg:font_size_level") {
            s.font_size_level = v.clamp(0, 2);
        }
        if let Some(v) = get_bool(store, "cfg:compact_chat_list") {
            s.compact_chat_list = v;
        }
        if let Some(v) = get_bool(store, "cfg:reopen_last_chat") {
            s.reopen_last_chat = v;
        }
        if let Some(v) = get_bool(store, "cfg:minimize_to_tray") {
            s.minimize_to_tray = v;
        }
        if let Some(v) = get_i32(store, "cfg:language") {
            s.language = v.clamp(0, 2);
        }
        if let Some(v) = get_bool(store, "cfg:auto_download_media") {
            s.auto_download_media = v;
        }
        s
    }

    /// Aplica uma atualização individual por chave e persiste no banco.
    pub fn set_bool_key(&mut self, store: &Store, key: &str, value: bool) {
        match key {
            "notifications_enabled" => self.notifications_enabled = value,
            "notifications_preview" => self.notifications_preview = value,
            "show_delivery_status" => self.show_delivery_status = value,
            "send_read_receipts" => self.send_read_receipts = value,
            "send_typing_indicator" => self.send_typing_indicator = value,
            "enter_to_send" => self.enter_to_send = value,
            "compact_chat_list" => self.compact_chat_list = value,
            "reopen_last_chat" => self.reopen_last_chat = value,
            "minimize_to_tray" => self.minimize_to_tray = value,
            "auto_download_media" => self.auto_download_media = value,
            _ => return,
        }
        set_bool(store, &format!("cfg:{key}"), value);
    }

    /// Atualiza a escala de fonte e persiste no banco.
    pub fn set_font_size_level(&mut self, store: &Store, level: i32) {
        self.font_size_level = level.clamp(0, 2);
        set_i32(store, "cfg:font_size_level", self.font_size_level);
    }

    /// Atualiza o idioma da interface (0 = PT, 1 = EN, 2 = ES) e persiste no banco.
    pub fn set_language(&mut self, store: &Store, lang: i32) {
        self.language = lang.clamp(0, 2);
        set_i32(store, "cfg:language", self.language);
    }
}

fn get_bool(store: &Store, key: &str) -> Option<bool> {
    let bytes = store.kv_get(key).ok().flatten()?;
    match std::str::from_utf8(&bytes).ok()?.trim() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

fn set_bool(store: &Store, key: &str, value: bool) {
    let v = if value { b"1" } else { b"0" };
    let _ = store.kv_set(key, v);
}

fn get_i32(store: &Store, key: &str) -> Option<i32> {
    let bytes = store.kv_get(key).ok().flatten()?;
    std::str::from_utf8(&bytes).ok()?.trim().parse().ok()
}

fn set_i32(store: &Store, key: &str, value: i32) {
    let _ = store.kv_set(key, value.to_string().as_bytes());
}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn defaults_sensatos() {
        let s = AppSettings::default();
        assert!(s.notifications_enabled);
        assert!(s.notifications_preview);
        assert!(s.show_delivery_status);
        assert!(s.send_read_receipts);
        assert!(s.send_typing_indicator);
        assert!(s.enter_to_send);
        assert_eq!(s.font_size_level, 1);
        assert!(!s.compact_chat_list);
        assert!(s.reopen_last_chat);
    }

    #[test]
    fn roundtrip_persistencia() {
        let store = Store::open_memory().expect("store em memória");
        let mut s = AppSettings::load(&store);
        assert_eq!(s, AppSettings::default());

        s.set_bool_key(&store, "notifications_enabled", false);
        s.set_bool_key(&store, "show_delivery_status", false);
        s.set_bool_key(&store, "compact_chat_list", true);
        s.set_font_size_level(&store, 2);
        s.set_language(&store, 1);

        let reloaded = AppSettings::load(&store);
        assert!(!reloaded.notifications_enabled);
        assert!(!reloaded.show_delivery_status);
        assert!(reloaded.compact_chat_list);
        assert_eq!(reloaded.font_size_level, 2);
        assert_eq!(reloaded.language, 1);
        assert!(reloaded.send_read_receipts);
    }
}
