//! Configurações parametrizáveis do Pulso, persistidas no SQLite via `kv_get`/`kv_set`.

use rz_store::Store;

/// Preferências do usuário aplicadas em tempo real na interface e no cliente.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSettings {
    /// Habilita notificações desktop para novas mensagens em conversas fora de foco.
    pub notifications_enabled: bool,
    /// Exibe o conteúdo da mensagem no corpo da notificação desktop.
    pub notifications_preview: bool,
    /// Notifica novos Status (`status@broadcast`). Desativado por padrão.
    pub notify_status: bool,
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
    /// Modo de transcrição de áudio: 0 = Híbrido, 1 = Local Offline, 2 = API Externa.
    pub stt_mode: i32,
    /// Endpoint compatível com OpenAI/Groq `/v1/audio/transcriptions`.
    pub stt_api_url: String,
    /// Chave da API de transcrição (armazenada localmente em `kv`).
    pub stt_api_key: String,
    /// Modelo da API de transcrição (ex.: `whisper-large-v3-turbo` ou `whisper-1`).
    pub stt_api_model: String,
    /// Idioma preferencial da transcrição (`pt`, `en`, `es` ou vazio para automático).
    pub stt_language: String,
    /// Ordem de execução no modo híbrido de transcrição (CSV de `telegram`, `api`, `local`).
    pub stt_hybrid_order: String,
    /// Provedor padrão de IA para `/ai`: `openrouter`, `gemini`, `openai`, `groq`, `custom`.
    pub ai_default_provider: String,
    /// Modelo padrão de texto para `/ai`.
    pub ai_default_model: String,
    /// Modelo padrão de geração de imagem para `/ai-image-create`.
    pub ai_image_model: String,
    /// Chaves de API salvas por provedor (nunca vão para logs).
    pub ai_openrouter_key: String,
    pub ai_gemini_key: String,
    pub ai_openai_key: String,
    pub ai_groq_key: String,
    pub ai_custom_url: String,
    pub ai_custom_key: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            notifications_enabled: true,
            notifications_preview: true,
            notify_status: false,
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
            stt_mode: 0,
            stt_api_url: "https://api.groq.com/openai/v1/audio/transcriptions".into(),
            stt_api_key: String::new(),
            stt_api_model: "whisper-large-v3-turbo".into(),
            stt_language: "pt".into(),
            stt_hybrid_order: "telegram,api,local".into(),
            ai_default_provider: "openrouter".into(),
            ai_default_model: "openrouter/free".into(),
            ai_image_model: String::new(),
            ai_openrouter_key: String::new(),
            ai_gemini_key: String::new(),
            ai_openai_key: String::new(),
            ai_groq_key: String::new(),
            ai_custom_url: String::new(),
            ai_custom_key: String::new(),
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
        if let Some(v) = get_bool(store, "cfg:notify_status") {
            s.notify_status = v;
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
        if let Some(v) = get_i32(store, "cfg:stt_mode") {
            s.stt_mode = v.clamp(0, 2);
        }
        if let Some(v) = get_str(store, "cfg:stt_api_url") {
            if !v.is_empty() {
                s.stt_api_url = v;
            }
        }
        if let Some(v) = get_str(store, "cfg:stt_api_key") {
            s.stt_api_key = v;
        }
        if let Some(v) = get_str(store, "cfg:stt_api_model") {
            if !v.is_empty() {
                s.stt_api_model = v;
            }
        }
        if let Some(v) = get_str(store, "cfg:stt_language") {
            s.stt_language = v;
        }
        if let Some(v) = get_str(store, "cfg:stt_hybrid_order") {
            if !v.trim().is_empty() {
                s.stt_hybrid_order = v;
            }
        }
        if let Some(v) = get_str(store, "cfg:ai_default_provider") {
            if !v.trim().is_empty() {
                s.ai_default_provider = v;
            }
        }
        if let Some(v) = get_str(store, "cfg:ai_default_model") {
            s.ai_default_model = v;
        }
        if let Some(v) = get_str(store, "cfg:ai_image_model") {
            s.ai_image_model = v;
        }
        if let Some(v) = get_str(store, "cfg:ai_openrouter_key") {
            s.ai_openrouter_key = v;
        }
        if let Some(v) = get_str(store, "cfg:ai_gemini_key") {
            s.ai_gemini_key = v;
        }
        if let Some(v) = get_str(store, "cfg:ai_openai_key") {
            s.ai_openai_key = v;
        }
        if let Some(v) = get_str(store, "cfg:ai_groq_key") {
            s.ai_groq_key = v;
        }
        if let Some(v) = get_str(store, "cfg:ai_custom_url") {
            s.ai_custom_url = v;
        }
        if let Some(v) = get_str(store, "cfg:ai_custom_key") {
            s.ai_custom_key = v;
        }
        s
    }

    /// Aplica uma atualização individual por chave e persiste no banco.
    pub fn set_bool_key(&mut self, store: &Store, key: &str, value: bool) {
        match key {
            "notifications_enabled" => self.notifications_enabled = value,
            "notifications_preview" => self.notifications_preview = value,
            "notify_status" => self.notify_status = value,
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

    /// Atualiza o modo de transcrição de áudio (0 = Híbrido, 1 = Local, 2 = API).
    pub fn set_stt_mode(&mut self, store: &Store, mode: i32) {
        self.stt_mode = mode.clamp(0, 2);
        set_i32(store, "cfg:stt_mode", self.stt_mode);
    }

    /// Atualiza apenas o idioma da transcrição (valendo para Whisper local e APIs).
    pub fn set_stt_language(&mut self, store: &Store, language: &str) {
        self.stt_language = language.trim().to_ascii_lowercase();
        set_str(store, "cfg:stt_language", &self.stt_language);
    }

    /// Atualiza a ordem de execução no modo híbrido de transcrição.
    pub fn set_stt_hybrid_order(&mut self, store: &Store, order: &str) {
        let clean = order.trim().to_ascii_lowercase();
        if !clean.is_empty() {
            self.stt_hybrid_order = clean;
            set_str(store, "cfg:stt_hybrid_order", &self.stt_hybrid_order);
        }
    }

    /// Salva configurações de IA (provedor padrão, modelos e chaves de API).
    #[allow(clippy::too_many_arguments)]
    pub fn set_ai_config(
        &mut self,
        store: &Store,
        default_provider: &str,
        default_model: &str,
        image_model: &str,
        openrouter_key: &str,
        gemini_key: &str,
        openai_key: &str,
        groq_key: &str,
        custom_url: &str,
        custom_key: &str,
    ) {
        self.ai_default_provider = crate::ai::normalize_provider(default_provider);
        self.ai_default_model = default_model.trim().to_string();
        self.ai_image_model = image_model.trim().to_string();
        self.ai_openrouter_key = openrouter_key.trim().to_string();
        self.ai_gemini_key = gemini_key.trim().to_string();
        self.ai_openai_key = openai_key.trim().to_string();
        self.ai_groq_key = groq_key.trim().to_string();
        self.ai_custom_url = custom_url.trim().to_string();
        self.ai_custom_key = custom_key.trim().to_string();
        set_str(store, "cfg:ai_default_provider", &self.ai_default_provider);
        set_str(store, "cfg:ai_default_model", &self.ai_default_model);
        set_str(store, "cfg:ai_image_model", &self.ai_image_model);
        set_str(store, "cfg:ai_openrouter_key", &self.ai_openrouter_key);
        set_str(store, "cfg:ai_gemini_key", &self.ai_gemini_key);
        set_str(store, "cfg:ai_openai_key", &self.ai_openai_key);
        set_str(store, "cfg:ai_groq_key", &self.ai_groq_key);
        set_str(store, "cfg:ai_custom_url", &self.ai_custom_url);
        set_str(store, "cfg:ai_custom_key", &self.ai_custom_key);
    }

    pub fn ai_config(&self) -> crate::ai::AiConfig {
        crate::ai::AiConfig {
            default_provider: self.ai_default_provider.clone(),
            default_model: self.ai_default_model.clone(),
            image_model: self.ai_image_model.clone(),
            openrouter_key: self.ai_openrouter_key.clone(),
            gemini_key: self.ai_gemini_key.clone(),
            openai_key: self.ai_openai_key.clone(),
            groq_key: self.ai_groq_key.clone(),
            custom_url: self.ai_custom_url.clone(),
            custom_key: self.ai_custom_key.clone(),
        }
    }

    /// Atualiza os parâmetros da API de transcrição (URL, chave, modelo, idioma).
    pub fn set_stt_api_config(
        &mut self,
        store: &Store,
        url: &str,
        key: &str,
        model: &str,
        language: &str,
    ) {
        let u = url.trim();
        if !u.is_empty() {
            self.stt_api_url = u.to_string();
            set_str(store, "cfg:stt_api_url", &self.stt_api_url);
        }
        self.stt_api_key = key.trim().to_string();
        set_str(store, "cfg:stt_api_key", &self.stt_api_key);
        let m = model.trim();
        if !m.is_empty() {
            self.stt_api_model = m.to_string();
            set_str(store, "cfg:stt_api_model", &self.stt_api_model);
        }
        self.stt_language = language.trim().to_string();
        set_str(store, "cfg:stt_language", &self.stt_language);
    }

    pub fn transcribe_config(&self) -> crate::transcribe::TranscribeConfig {
        let mut api_key = self.stt_api_key.clone();
        if api_key.trim().is_empty() {
            if self
                .stt_api_url
                .contains("generativelanguage.googleapis.com")
            {
                api_key.clone_from(&self.ai_gemini_key);
            } else if self.stt_api_url.contains("openrouter.ai") {
                api_key.clone_from(&self.ai_openrouter_key);
            } else if self.stt_api_url.contains("api.openai.com") {
                api_key.clone_from(&self.ai_openai_key);
            } else if self.stt_api_url.contains("api.groq.com") {
                api_key.clone_from(&self.ai_groq_key);
            }
        }
        crate::transcribe::TranscribeConfig {
            mode: self.stt_mode,
            api_url: self.stt_api_url.clone(),
            api_key,
            api_model: self.stt_api_model.clone(),
            language: self.stt_language.clone(),
            hybrid_order: self.stt_hybrid_order.clone(),
        }
    }
}

fn get_str(store: &Store, key: &str) -> Option<String> {
    let bytes = store.kv_get(key).ok().flatten()?;
    String::from_utf8(bytes).ok()
}

fn set_str(store: &Store, key: &str, value: &str) {
    let _ = store.kv_set(key, value.as_bytes());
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
