//! Motor multi-provedor de IA para comandos `/` (`/ai`, `/ai-image-create`),
//! refinamento efêmero em múltiplos turnos e automações do scheduler.
//!
//! Suporta `OpenRouter`, `Gemini` (Google AI Studio), `OpenAI`, `Groq` e endpoints
//! customizados compatíveis com `OpenAI`.
//!
//! Nunca registra chaves de API, prompts ou respostas em logs.

use std::path::{Path, PathBuf};

/// Configuração consolidada de provedores de IA.
#[derive(Clone, Debug, Default)]
pub struct AiConfig {
    /// Provedor padrão: `openrouter`, `gemini`, `openai`, `groq` ou `custom`.
    pub default_provider: String,
    /// Modelo padrão de texto para `/ai` (vazio usa padrão do provedor).
    pub default_model: String,
    /// Modelo padrão de imagem para `/ai-image-create` (vazio usa padrão do provedor).
    pub image_model: String,
    pub openrouter_key: String,
    pub gemini_key: String,
    pub openai_key: String,
    pub groq_key: String,
    pub custom_url: String,
    pub custom_key: String,
}

/// Turno de uma conversa efêmera com a IA.
#[derive(Clone, Debug)]
pub struct AiTurn {
    pub role: String,
    pub content: String,
}

/// Resposta textual de uma chamada de IA.
#[derive(Clone, Debug)]
pub struct AiTextResult {
    pub provider: String,
    pub model: String,
    pub text: String,
}

/// Resultado de geração de imagem via `/ai-image-create`.
#[derive(Clone, Debug)]
pub struct AiImageResult {
    pub provider: String,
    pub model: String,
    pub path: PathBuf,
    pub caption: String,
}

/// Comando `/` interpretado a partir do compositor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlashCommand {
    /// `/ai ...`, `/ai-model:...`, `/ai-provider:...`
    Ai {
        provider: Option<String>,
        model: Option<String>,
        prompt: String,
    },
    /// `/ai-image-create ...`
    AiImage {
        provider: Option<String>,
        model: Option<String>,
        prompt: String,
    },
    /// `/schedule` (vazio abre o gerenciador) ou `/schedule <intervalo> <prompt>`
    Schedule {
        interval: Option<String>,
        prompt: Option<String>,
    },
    /// `/agendar <quando> <mensagem>`
    ScheduleMessage { when: String, body: String },
}

/// Interpreta comandos `/` do compositor (estilo Slack).
/// Retorna `None` quando o texto não é um comando reconhecido.
pub fn parse_slash_command(raw: &str) -> Option<SlashCommand> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (head, rest) = trimmed
        .find(char::is_whitespace)
        .map_or((trimmed, ""), |idx| {
            (&trimmed[..idx], trimmed[idx..].trim())
        });
    let head_lower = head.to_ascii_lowercase();

    if head_lower == "/ai" {
        return Some(SlashCommand::Ai {
            provider: None,
            model: None,
            prompt: rest.to_string(),
        });
    }
    if head_lower == "/ai-image-create" || head_lower.starts_with("/ai-image-create-") {
        let flags = head.get("/ai-image-create".len()..).unwrap_or("");
        let (provider, model) = parse_provider_model_flags(flags);
        return Some(SlashCommand::AiImage {
            provider,
            model,
            prompt: rest.to_string(),
        });
    }
    if head_lower.starts_with("/ai-") {
        let flags = head.get("/ai".len()..).unwrap_or("");
        let (provider, model) = parse_provider_model_flags(flags);
        if provider.is_some() || model.is_some() {
            return Some(SlashCommand::Ai {
                provider,
                model,
                prompt: rest.to_string(),
            });
        }
    }
    if head_lower == "/schedule" || head_lower == "/scheduler" {
        if rest.is_empty() {
            return Some(SlashCommand::Schedule {
                interval: None,
                prompt: None,
            });
        }
        let mut parts = rest.splitn(2, char::is_whitespace);
        let first = parts.next().unwrap_or("").trim();
        let second = parts.next().unwrap_or("").trim();
        if second.is_empty() {
            return Some(SlashCommand::Schedule {
                interval: Some("diario".into()),
                prompt: Some(first.to_string()),
            });
        }
        return Some(SlashCommand::Schedule {
            interval: Some(first.to_string()),
            prompt: Some(second.to_string()),
        });
    }
    if head_lower == "/agendar" || head_lower == "/send-at" {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let when = parts.next().unwrap_or("").trim().to_string();
        let body = parts.next().unwrap_or("").trim().to_string();
        return Some(SlashCommand::ScheduleMessage { when, body });
    }
    None
}

/// Extrai `-model:<m>` e `-provider:<p>` em qualquer ordem (preservando hífens no nome do modelo).
fn parse_provider_model_flags(flags: &str) -> (Option<String>, Option<String>) {
    let lower = flags.to_ascii_lowercase();
    let m_pos = lower.find("-model:");
    let p_pos = lower.find("-provider:");
    match (m_pos, p_pos) {
        (Some(mi), Some(pi)) if mi < pi => {
            let m = flags[mi + "-model:".len()..pi].trim();
            let p = flags[pi + "-provider:".len()..].trim();
            (non_empty(p), non_empty(m))
        }
        (Some(mi), Some(pi)) => {
            let p = flags[pi + "-provider:".len()..mi].trim();
            let m = flags[mi + "-model:".len()..].trim();
            (non_empty(p), non_empty(m))
        }
        (Some(mi), None) => {
            let m = flags[mi + "-model:".len()..].trim();
            (None, non_empty(m))
        }
        (None, Some(pi)) => {
            let p = flags[pi + "-provider:".len()..].trim();
            (non_empty(p), None)
        }
        (None, None) => (None, None),
    }
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

impl AiConfig {
    /// Resolve o provedor efetivo (override > padrão > primeiro com chave).
    pub fn resolve_provider(&self, override_prov: Option<&str>) -> String {
        if let Some(p) = override_prov.map(str::trim).filter(|s| !s.is_empty()) {
            return normalize_provider(p);
        }
        let def = normalize_provider(&self.default_provider);
        if !self.effective_key(&def).is_empty() {
            return def;
        }
        for cand in ["openrouter", "gemini", "openai", "groq", "custom"] {
            if !self.effective_key(cand).is_empty() {
                return cand.to_string();
            }
        }
        def
    }

    /// Resolve chave de API do provedor (configuração salva ou variável de ambiente).
    pub fn effective_key(&self, provider: &str) -> String {
        let p = normalize_provider(provider);
        let saved = match p.as_str() {
            "openrouter" => self.openrouter_key.trim(),
            "gemini" => self.gemini_key.trim(),
            "openai" => self.openai_key.trim(),
            "groq" => self.groq_key.trim(),
            "custom" => self.custom_key.trim(),
            _ => "",
        };
        if !saved.is_empty() {
            return saved.to_string();
        }
        let env_name = match p.as_str() {
            "openrouter" => "OPENROUTER_API_KEY",
            "gemini" => "GEMINI_API_KEY",
            "openai" => "OPENAI_API_KEY",
            "groq" => "GROQ_API_KEY",
            "custom" => "PULSO_AI_API_KEY",
            _ => return String::new(),
        };
        std::env::var(env_name)
            .ok()
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    }

    /// Resolve o modelo de texto efetivo para o provedor escolhido.
    pub fn resolve_model(&self, provider: &str, override_model: Option<&str>) -> String {
        if let Some(m) = override_model.map(str::trim).filter(|s| !s.is_empty()) {
            return m.to_string();
        }
        let norm_def = normalize_provider(&self.default_provider);
        if normalize_provider(provider) == norm_def && !self.default_model.trim().is_empty() {
            return self.default_model.trim().to_string();
        }
        default_text_model(provider).to_string()
    }

    /// Resolve o modelo de geração de imagem efetivo para o provedor escolhido.
    pub fn resolve_image_model(&self, provider: &str, override_model: Option<&str>) -> String {
        if let Some(m) = override_model.map(str::trim).filter(|s| !s.is_empty()) {
            return m.to_string();
        }
        if !self.image_model.trim().is_empty() {
            return self.image_model.trim().to_string();
        }
        default_image_model(provider).to_string()
    }

    /// Informa se há pelo menos um provedor capaz de gerar imagens com chave configurada.
    pub fn has_image_capable_provider(&self) -> bool {
        !self.effective_key("openai").is_empty()
            || !self.effective_key("gemini").is_empty()
            || !self.effective_key("openrouter").is_empty()
    }
}

pub fn normalize_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "gemini" | "google" | "aistudio" | "google-ai-studio" => "gemini".into(),
        "openai" | "gpt" => "openai".into(),
        "groq" => "groq".into(),
        "custom" | "local" | "ollama" => "custom".into(),
        _ => "openrouter".into(),
    }
}

pub fn default_text_model(provider: &str) -> &'static str {
    match normalize_provider(provider).as_str() {
        "gemini" => "gemini-2.5-flash",
        "openai" => "gpt-4o-mini",
        "groq" => "llama-3.3-70b-versatile",
        "custom" => "llama3.2",
        _ => "openrouter/free",
    }
}

pub fn default_image_model(provider: &str) -> &'static str {
    match normalize_provider(provider).as_str() {
        "gemini" => "gemini-2.0-flash-exp-image-generation",
        "openai" => "gpt-image-1",
        _ => "google/gemini-2.5-flash-image-preview",
    }
}

fn chat_endpoint(cfg: &AiConfig, provider: &str) -> Result<String, String> {
    let url = match provider {
        "openrouter" => "https://openrouter.ai/api/v1/chat/completions".to_string(),
        "openai" => "https://api.openai.com/v1/chat/completions".to_string(),
        "groq" => "https://api.groq.com/openai/v1/chat/completions".to_string(),
        "custom" => {
            let u = cfg.custom_url.trim();
            if u.is_empty() {
                return Err("URL do provedor customizado não configurada".into());
            }
            u.to_string()
        }
        other => return Err(format!("provedor '{other}' não suportado")),
    };
    validate_endpoint_url(&url)?;
    Ok(url)
}

fn validate_endpoint_url(url: &str) -> Result<(), String> {
    if url.starts_with("https://")
        || url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
    {
        Ok(())
    } else {
        Err("URL da API de IA deve usar HTTPS (ou localhost)".into())
    }
}

/// Executa uma chamada de chat completion com contexto de conversa e histórico de refinamento.
pub async fn chat_completion(
    cfg: &AiConfig,
    provider_override: Option<&str>,
    model_override: Option<&str>,
    turns: &[AiTurn],
    chat_context: &str,
) -> Result<AiTextResult, String> {
    let provider = cfg.resolve_provider(provider_override);
    let key = cfg.effective_key(&provider);
    if key.is_empty() && provider != "custom" {
        return Err(format!(
            "Chave de API não configurada para '{provider}'. Abra Configurações → IA e Transcrição."
        ));
    }
    let model = cfg.resolve_model(&provider, model_override);
    let system_prompt = if chat_context.trim().is_empty() {
        "Você é o assistente de IA integrado ao Pulso. Responda de forma clara, objetiva e em português (salvo se o usuário pedir outro idioma).".to_string()
    } else {
        format!(
            "Você é o assistente de IA integrado ao Pulso. Responda de forma clara, objetiva e em português (salvo se o usuário pedir outro idioma).\n\nContexto recente da conversa selecionada:\n{chat_context}"
        )
    };

    if provider == "gemini" {
        return gemini_chat(&key, &model, &system_prompt, turns).await;
    }

    let url = chat_endpoint(cfg, &provider)?;
    let mut messages = Vec::with_capacity(turns.len() + 1);
    messages.push(serde_json::json!({
        "role": "system",
        "content": system_prompt,
    }));
    for t in turns {
        messages.push(serde_json::json!({
            "role": t.role,
            "content": t.content,
        }));
    }
    let payload = serde_json::json!({
        "model": model,
        "messages": messages,
    });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(90))
        .build()
        .map_err(|e| format!("cliente http: {e}"))?;
    let mut req = client.post(&url).json(&payload);
    if !key.is_empty() {
        req = req.bearer_auth(&key);
    }
    if provider == "openrouter" {
        req = req
            .header("HTTP-Referer", "https://fksegundo.github.io/pulso/")
            .header("X-Title", "Pulso");
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("falha na API {provider}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let detail = extract_error_detail(resp).await;
        return Err(format_http_err(&provider, status, &detail));
    }
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("resposta JSON inválida ({provider}): {e}"))?;
    let text = json
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err(format!("resposta vazia retornada por {provider}"));
    }
    Ok(AiTextResult {
        provider,
        model,
        text,
    })
}

async fn gemini_chat(
    key: &str,
    model: &str,
    system_prompt: &str,
    turns: &[AiTurn],
) -> Result<AiTextResult, String> {
    let clean_model = model.trim().trim_start_matches("models/");
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{clean_model}:generateContent"
    );
    let contents: Vec<serde_json::Value> = turns
        .iter()
        .map(|t| {
            let role = if t.role == "assistant" {
                "model"
            } else {
                "user"
            };
            serde_json::json!({
                "role": role,
                "parts": [{ "text": t.content }]
            })
        })
        .collect();
    let payload = serde_json::json!({
        "systemInstruction": {
            "parts": [{ "text": system_prompt }]
        },
        "contents": contents,
    });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(90))
        .build()
        .map_err(|e| format!("cliente http: {e}"))?;
    let resp = client
        .post(&url)
        .header("x-goog-api-key", key)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("falha na API Gemini: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let detail = extract_error_detail(resp).await;
        return Err(format_http_err("gemini", status, &detail));
    }
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("resposta JSON inválida (gemini): {e}"))?;
    let mut parts_text = Vec::new();
    if let Some(parts) = json
        .get("candidates")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for p in parts {
            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                parts_text.push(t);
            }
        }
    }
    let text = parts_text.join("\n").trim().to_string();
    if text.is_empty() {
        return Err("resposta vazia retornada pelo Gemini".into());
    }
    Ok(AiTextResult {
        provider: "gemini".into(),
        model: clean_model.to_string(),
        text,
    })
}

/// Gera uma imagem com IA (`/ai-image-create`) e salva em disco para pré-visualização efêmera.
pub async fn generate_image(
    cfg: &AiConfig,
    provider_override: Option<&str>,
    model_override: Option<&str>,
    prompt: &str,
    out_dir: &Path,
) -> Result<AiImageResult, String> {
    let prompt_clean = prompt.trim();
    if prompt_clean.is_empty() {
        return Err("Descreva a imagem desejada após /ai-image-create".into());
    }
    let provider = if let Some(p) = provider_override {
        normalize_provider(p)
    } else {
        let pref = cfg.resolve_provider(None);
        if matches!(pref.as_str(), "openai" | "gemini" | "openrouter")
            && !cfg.effective_key(&pref).is_empty()
        {
            pref
        } else if !cfg.effective_key("openai").is_empty() {
            "openai".into()
        } else if !cfg.effective_key("gemini").is_empty() {
            "gemini".into()
        } else if !cfg.effective_key("openrouter").is_empty() {
            "openrouter".into()
        } else {
            return Err(
                "Configure uma chave OpenAI, Gemini ou OpenRouter para gerar imagens".into(),
            );
        }
    };
    let key = cfg.effective_key(&provider);
    if key.is_empty() {
        return Err(format!(
            "Chave de API não configurada para geração de imagem em '{provider}'"
        ));
    }
    let model = cfg.resolve_image_model(&provider, model_override);
    let bytes = match provider.as_str() {
        "openai" => generate_image_openai(&key, &model, prompt_clean).await?,
        "gemini" => generate_image_gemini(&key, &model, prompt_clean).await?,
        "openrouter" => generate_image_openrouter(&key, &model, prompt_clean).await?,
        other => {
            return Err(format!(
                "Provedor '{other}' não suporta geração de imagens; use openai, gemini ou openrouter"
            ));
        }
    };
    let _ = std::fs::create_dir_all(out_dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let path = out_dir.join(format!("ai_img_{ts}.png"));
    std::fs::write(&path, &bytes).map_err(|e| format!("falha ao salvar imagem gerada: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(AiImageResult {
        provider,
        model,
        path,
        caption: prompt_clean.to_string(),
    })
}

async fn generate_image_openai(key: &str, model: &str, prompt: &str) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| format!("cliente http: {e}"))?;
    let payload = serde_json::json!({
        "model": model,
        "prompt": prompt,
        "n": 1,
        "size": "1024x1024"
    });
    let resp = client
        .post("https://api.openai.com/v1/images/generations")
        .bearer_auth(key)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("falha OpenAI Images: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let detail = extract_error_detail(resp).await;
        return Err(format_http_err("openai", status, &detail));
    }
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("JSON inválido OpenAI Images: {e}"))?;
    if let Some(b64) = json
        .get("data")
        .and_then(|d| d.get(0))
        .and_then(|i| i.get("b64_json"))
        .and_then(|v| v.as_str())
    {
        return decode_base64(b64);
    }
    if let Some(url) = json
        .get("data")
        .and_then(|d| d.get(0))
        .and_then(|i| i.get("url"))
        .and_then(|v| v.as_str())
    {
        let dl = client
            .get(url)
            .send()
            .await
            .map_err(|e| format!("download imagem OpenAI: {e}"))?
            .bytes()
            .await
            .map_err(|e| format!("leitura imagem OpenAI: {e}"))?;
        return Ok(dl.to_vec());
    }
    Err("OpenAI não retornou dados de imagem".into())
}

async fn generate_image_gemini(key: &str, model: &str, prompt: &str) -> Result<Vec<u8>, String> {
    let clean_model = model.trim().trim_start_matches("models/");
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{clean_model}:generateContent"
    );
    let payload = serde_json::json!({
        "contents": [{ "parts": [{ "text": prompt }] }],
        "generationConfig": {
            "responseModalities": ["IMAGE", "TEXT"]
        }
    });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| format!("cliente http: {e}"))?;
    let resp = client
        .post(&url)
        .header("x-goog-api-key", key)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("falha Gemini Image: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let detail = extract_error_detail(resp).await;
        return Err(format_http_err("gemini", status, &detail));
    }
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("JSON inválido Gemini Image: {e}"))?;
    if let Some(parts) = json
        .get("candidates")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for part in parts {
            let inline = part.get("inlineData").or_else(|| part.get("inline_data"));
            if let Some(b64) = inline.and_then(|d| d.get("data")).and_then(|v| v.as_str()) {
                return decode_base64(b64);
            }
        }
    }
    Err("Gemini não retornou imagem na resposta (verifique o modelo configurado)".into())
}

async fn generate_image_openrouter(
    key: &str,
    model: &str,
    prompt: &str,
) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| format!("cliente http: {e}"))?;
    let payload = serde_json::json!({
        "model": model,
        "modalities": ["image", "text"],
        "messages": [
            { "role": "user", "content": prompt }
        ]
    });
    let resp = client
        .post("https://openrouter.ai/api/v1/chat/completions")
        .bearer_auth(key)
        .header("HTTP-Referer", "https://fksegundo.github.io/pulso/")
        .header("X-Title", "Pulso")
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("falha OpenRouter Image: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let detail = extract_error_detail(resp).await;
        return Err(format_http_err("openrouter", status, &detail));
    }
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("JSON inválido OpenRouter Image: {e}"))?;
    if let Some(url) = json
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("images"))
        .and_then(|imgs| imgs.get(0))
        .and_then(|img| img.get("image_url"))
        .and_then(|u| u.get("url"))
        .and_then(|v| v.as_str())
    {
        if let Some((_, b64)) = url.split_once("base64,") {
            return decode_base64(b64);
        }
        if url.starts_with("https://") {
            let dl = client
                .get(url)
                .send()
                .await
                .map_err(|e| format!("download imagem OpenRouter: {e}"))?
                .bytes()
                .await
                .map_err(|e| format!("leitura imagem OpenRouter: {e}"))?;
            return Ok(dl.to_vec());
        }
    }
    Err("OpenRouter não retornou imagem (use um modelo com saída de imagem)".into())
}

async fn extract_error_detail(resp: reqwest::Response) -> String {
    resp.json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

fn format_http_err(provider: &str, status: u16, detail: &str) -> String {
    if detail.is_empty() {
        format!("{provider} retornou HTTP {status}")
    } else {
        format!("{provider} HTTP {status}: {detail}")
    }
}

/// Decodifica base64 padrão (ignorando quebras de linha).
fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a' + 26),
            b'0'..=b'9' => u32::from(b - b'0' + 52),
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return Err("base64 inválido na imagem retornada".into()),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    if out.is_empty() {
        return Err("imagem base64 vazia".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn parse_comandos_ai_e_flags() {
        assert_eq!(
            parse_slash_command("/ai Resuma as mensagens de hoje"),
            Some(SlashCommand::Ai {
                provider: None,
                model: None,
                prompt: "Resuma as mensagens de hoje".into(),
            })
        );
        assert_eq!(
            parse_slash_command("/ai-model:gemini-2.5-flash-provider:gemini Busque ofertas"),
            Some(SlashCommand::Ai {
                provider: Some("gemini".into()),
                model: Some("gemini-2.5-flash".into()),
                prompt: "Busque ofertas".into(),
            })
        );
        assert_eq!(
            parse_slash_command("/ai-provider:openrouter-model:openrouter/free Oi"),
            Some(SlashCommand::Ai {
                provider: Some("openrouter".into()),
                model: Some("openrouter/free".into()),
                prompt: "Oi".into(),
            })
        );
        assert_eq!(
            parse_slash_command("/ai-image-create Um gato astronauta"),
            Some(SlashCommand::AiImage {
                provider: None,
                model: None,
                prompt: "Um gato astronauta".into(),
            })
        );
        assert_eq!(
            parse_slash_command("/agendar 18:30 Boa tarde pessoal"),
            Some(SlashCommand::ScheduleMessage {
                when: "18:30".into(),
                body: "Boa tarde pessoal".into(),
            })
        );
        assert_eq!(parse_slash_command("mensagem normal"), None);
    }

    #[test]
    fn decode_base64_roundtrip() {
        assert_eq!(decode_base64("SGVsbG8=").unwrap(), b"Hello");
    }
}
