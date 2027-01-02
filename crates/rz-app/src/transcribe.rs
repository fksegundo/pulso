//! Transcrição híbrida de mensagens de áudio sob demanda:
//! 1. API compatível com `OpenAI` / Groq Whisper (`/v1/audio/transcriptions`), configurável.
//! 2. Motor Whisper local offline em Rust puro (`candle-transformers`), baixando
//!    `openai/whisper-base` sob demanda na primeira execução em `<data_dir>/models/whisper-base/`.
//!
//! Nunca registra o conteúdo transcrito em logs.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};

use candle_core::{Device, IndexOp, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::whisper::{self as m, audio, Config};
use tokenizers::Tokenizer;

/// Configuração ativa de transcrição.
#[derive(Clone, Debug)]
pub struct TranscribeConfig {
    /// 0 = Híbrido (TG nativo -> API se chave configurada -> Local offline)
    /// 1 = Somente Whisper Local (Offline)
    /// 2 = Somente API Externa (Groq / `OpenAI` / Custom)
    pub mode: i32,
    pub api_url: String,
    pub api_key: String,
    pub api_model: String,
    pub language: String,
    /// Ordem de execução no modo híbrido (CSV de `telegram`, `api`, `local`).
    pub hybrid_order: String,
}

impl TranscribeConfig {
    /// Retorna os passos do modo híbrido na ordem escolhida pelo usuário.
    pub fn hybrid_steps(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for tok in self.hybrid_order.split(',') {
            let step = match tok.trim().to_ascii_lowercase().as_str() {
                "telegram" | "tg" => "telegram",
                "api" | "cloud" => "api",
                "local" | "whisper" => "local",
                _ => continue,
            };
            if !out.contains(&step) {
                out.push(step);
            }
        }
        for def in ["telegram", "api", "local"] {
            if !out.contains(&def) {
                out.push(def);
            }
        }
        out
    }

    /// Resolve a chave de API priorizando a configuração salva e, como fallback,
    /// variáveis de ambiente `PULSO_STT_API_KEY`, `GEMINI_API_KEY`,
    /// `OPENROUTER_API_KEY`, `GROQ_API_KEY` ou `OPENAI_API_KEY`.
    pub fn effective_api_key(&self) -> String {
        if !self.api_key.trim().is_empty() {
            return self.api_key.trim().to_string();
        }
        std::env::var("PULSO_STT_API_KEY")
            .or_else(|_| std::env::var("GEMINI_API_KEY"))
            .or_else(|_| std::env::var("OPENROUTER_API_KEY"))
            .or_else(|_| std::env::var("GROQ_API_KEY"))
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .unwrap_or_default()
            .trim()
            .to_string()
    }
}

/// Transcreve via endpoint compatível com `OpenAI`/Groq `/v1/audio/transcriptions`
/// ou via `OpenRouter` (`/api/v1/chat/completions` com `input_audio`, suportando
/// modelos `:free` e modelos customizados).
pub async fn transcribe_via_api(
    audio_path: &Path,
    cfg: &TranscribeConfig,
) -> Result<String, String> {
    let key = cfg.effective_api_key();
    if key.is_empty() {
        return Err("Chave de API de transcrição não configurada".into());
    }
    let url = cfg.api_url.trim();
    if !url.starts_with("https://")
        && !url.starts_with("http://127.0.0.1")
        && !url.starts_with("http://localhost")
    {
        return Err("URL da API de transcrição deve usar HTTPS (ou localhost)".into());
    }
    if url.contains("generativelanguage.googleapis.com") {
        return transcribe_via_gemini(audio_path, &key, cfg).await;
    }
    if url.contains("openrouter.ai") || url.ends_with("/chat/completions") {
        return transcribe_via_openrouter(audio_path, url, &key, cfg).await;
    }
    let bytes = tokio::fs::read(audio_path)
        .await
        .map_err(|e| format!("erro lendo áudio: {e}"))?;
    let file_name = audio_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("audio.ogg")
        .to_string();
    let mime = mime_guess::from_path(audio_path)
        .first_or_octet_stream()
        .to_string();
    let part = reqwest::multipart::Part::bytes(bytes)
        .file_name(file_name)
        .mime_str(&mime)
        .map_err(|e| format!("mime inválido: {e}"))?;
    let mut form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("model", cfg.api_model.trim().to_string())
        .text("response_format", "json".to_string());
    let lang = cfg.language.trim();
    if !lang.is_empty() {
        form = form.text("language", lang.to_string());
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(90))
        .build()
        .map_err(|e| format!("cliente http: {e}"))?;
    let resp = client
        .post(url)
        .bearer_auth(key)
        .multipart(form)
        .send()
        .await
        .map_err(|e| format!("falha na API de transcrição: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return Err(format!("API de transcrição retornou HTTP {status}"));
    }
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("resposta JSON inválida: {e}"))?;
    let text = json
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err("nenhuma fala detectada no áudio".into());
    }
    Ok(text)
}

/// Transcreve áudio diretamente via Gemini (Google AI Studio `generateContent`
/// com `inlineData`).
async fn transcribe_via_gemini(
    audio_path: &Path,
    key: &str,
    cfg: &TranscribeConfig,
) -> Result<String, String> {
    let path_owned = audio_path.to_path_buf();
    let (bytes, format) =
        tokio::task::spawn_blocking(move || encode_audio_for_openrouter(&path_owned))
            .await
            .map_err(|e| format!("preparar áudio para Gemini: {e}"))??;
    let mime = match format {
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        _ => "audio/ogg",
    };
    let b64 = base64_encode(&bytes);
    let model = if cfg.api_model.trim().is_empty() {
        "gemini-2.5-flash"
    } else {
        cfg.api_model.trim().trim_start_matches("models/")
    };
    let lang = cfg.language.trim();
    let prompt = if lang.is_empty() {
        "Transcreva fielmente o áudio a seguir no idioma falado. Retorne apenas o texto transcrito, sem comentários ou formatação extra.".to_string()
    } else {
        format!(
            "Transcreva fielmente o áudio a seguir no idioma '{lang}'. Retorne apenas o texto transcrito, sem comentários ou formatação extra."
        )
    };
    let url =
        format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent");
    let payload = serde_json::json!({
        "contents": [{
            "parts": [
                { "text": prompt },
                { "inlineData": { "mimeType": mime, "data": b64 } }
            ]
        }]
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
        .map_err(|e| format!("falha na API Gemini STT: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return Err(format!("Gemini STT retornou HTTP {status}"));
    }
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("resposta JSON inválida do Gemini STT: {e}"))?;
    let text = json
        .get("candidates")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.get(0))
        .and_then(|p| p.get("text"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err("nenhuma fala detectada no áudio".into());
    }
    Ok(text)
}

/// Transcreve usando a API multimodal do `OpenRouter` (`POST /api/v1/chat/completions`
/// com bloco `input_audio`), aceitando modelos `:free` (ex.: `openrouter/free`,
/// `google/gemini-2.0-flash-exp:free`) ou qualquer modelo definido pelo usuário.
async fn transcribe_via_openrouter(
    audio_path: &Path,
    url: &str,
    key: &str,
    cfg: &TranscribeConfig,
) -> Result<String, String> {
    let path_owned = audio_path.to_path_buf();
    let (bytes, format) =
        tokio::task::spawn_blocking(move || encode_audio_for_openrouter(&path_owned))
            .await
            .map_err(|e| format!("preparar áudio para OpenRouter: {e}"))??;
    let b64 = base64_encode(&bytes);
    let model = if cfg.api_model.trim().is_empty() {
        "openrouter/free"
    } else {
        cfg.api_model.trim()
    };
    let lang = cfg.language.trim();
    let prompt = if lang.is_empty() {
        "Transcreva fielmente o áudio a seguir no idioma falado. Retorne apenas o texto transcrito, sem comentários ou formatação extra.".to_string()
    } else {
        format!(
            "Transcreva fielmente o áudio a seguir no idioma '{lang}'. Retorne apenas o texto transcrito, sem comentários ou formatação extra."
        )
    };

    let payload = serde_json::json!({
        "model": model,
        "messages": [
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": prompt },
                    {
                        "type": "input_audio",
                        "input_audio": {
                            "data": b64,
                            "format": format
                        }
                    }
                ]
            }
        ]
    });

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(90))
        .build()
        .map_err(|e| format!("cliente http: {e}"))?;
    let resp = client
        .post(url)
        .bearer_auth(key)
        .header("HTTP-Referer", "https://fksegundo.github.io/pulso/")
        .header("X-Title", "Pulso")
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("falha na API OpenRouter: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let detail = resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        if detail.is_empty() {
            return Err(format!("OpenRouter retornou HTTP {status}"));
        }
        return Err(format!("OpenRouter HTTP {status}: {detail}"));
    }
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("resposta JSON inválida do OpenRouter: {e}"))?;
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
        return Err("nenhuma fala detectada no áudio".into());
    }
    Ok(text)
}

/// Converte áudio (ex.: `.ogg` Opus) para WAV 16 kHz mono via `ffmpeg` para
/// máxima compatibilidade com `input_audio` do `OpenRouter`, com fallback cru.
fn encode_audio_for_openrouter(path: &Path) -> Result<(Vec<u8>, &'static str), String> {
    if let Ok(out) = crate::media_io::hidden_command("ffmpeg")
        .args(["-loglevel", "error", "-i"])
        .arg(path)
        .args(["-ar", "16000", "-ac", "1", "-f", "wav", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() && out.stdout.len() > 44 {
            return Ok((out.stdout, "wav"));
        }
    }
    let raw = std::fs::read(path).map_err(|e| format!("erro lendo áudio: {e}"))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("ogg")
        .to_ascii_lowercase();
    let fmt = match ext.as_str() {
        "mp3" => "mp3",
        "wav" => "wav",
        "m4a" => "m4a",
        _ => "ogg",
    };
    Ok((raw, fmt))
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Motor Whisper Local Offline (Rust puro via candle-transformers)
// ---------------------------------------------------------------------------

const HF_BASE_URL: &str = "https://huggingface.co/openai/whisper-base/resolve/main";
const MODEL_FILES: [(&str, &str); 3] = [
    ("config.json", "config.json"),
    ("tokenizer.json", "tokenizer.json"),
    ("model.safetensors", "model.safetensors"),
];

struct CachedWhisper {
    model: m::model::Whisper,
    tokenizer: Tokenizer,
    config: Config,
    mel_filters: Vec<f32>,
    last_used: std::time::Instant,
}

static LOCAL_WHISPER: LazyLock<Mutex<Option<CachedWhisper>>> = LazyLock::new(|| Mutex::new(None));

/// Verifica se os arquivos do modelo Whisper local já estão baixados em disco.
pub fn local_whisper_installed(models_dir: &Path) -> bool {
    let dir = models_dir.join("whisper-base");
    MODEL_FILES.iter().all(|(_, local)| {
        let p = dir.join(local);
        p.exists() && std::fs::metadata(&p).is_ok_and(|m| m.len() > 256)
    })
}

/// Descarrega o modelo Whisper local (~290 MB) da RAM se estiver ocioso há mais de `max_idle`.
pub fn evict_idle_local_whisper(max_idle: std::time::Duration) {
    if let Ok(mut guard) = LOCAL_WHISPER.try_lock() {
        if let Some(ref w) = *guard {
            if w.last_used.elapsed() >= max_idle {
                *guard = None;
            }
        }
    }
}

/// Garante os arquivos do modelo `openai/whisper-base` em `<models_dir>/whisper-base/`,
/// baixando sob demanda na primeira execução.
async fn ensure_local_model_files(
    models_dir: &Path,
    on_status: &(dyn Fn(&str) + Send + Sync),
) -> Result<PathBuf, String> {
    let dir = models_dir.join("whisper-base");
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("criar diretório de modelos: {e}"))?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| format!("cliente http: {e}"))?;
    for (remote, local) in MODEL_FILES {
        let dest = dir.join(local);
        if dest.exists() && std::fs::metadata(&dest).is_ok_and(|m| m.len() > 256) {
            continue;
        }
        on_status(&format!("Baixando modelo Whisper offline ({local})…"));
        let url = format!("{HF_BASE_URL}/{remote}");
        let resp = client
            .get(&url)
            .header("User-Agent", "pulso-whisper/1.0")
            .send()
            .await
            .map_err(|e| format!("falha ao baixar {local}: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "download de {local} retornou HTTP {}",
                resp.status()
            ));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("erro lendo {local}: {e}"))?;
        let tmp = dir.join(format!("{local}.part"));
        tokio::fs::write(&tmp, &bytes)
            .await
            .map_err(|e| format!("erro gravando {local}: {e}"))?;
        tokio::fs::rename(&tmp, &dest)
            .await
            .map_err(|e| format!("erro movendo {local}: {e}"))?;
    }
    Ok(dir)
}

/// Decodifica qualquer arquivo de áudio (`.ogg` Opus, `.mp3`, `.m4a`, `.wav`…)
/// para PCM mono `f32` a 16 kHz usando `ffmpeg` em pipe (sem janela no Windows).
fn decode_audio_pcm_16k(path: &Path) -> Result<Vec<f32>, String> {
    let output = crate::media_io::hidden_command("ffmpeg")
        .args(["-loglevel", "error", "-i"])
        .arg(path)
        .args(["-ar", "16000", "-ac", "1", "-f", "f32le", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("ffmpeg necessário para decodificar áudio: {e}"))?;
    if !output.status.success() || output.stdout.len() < 4 {
        return Err("falha ao decodificar áudio com ffmpeg".into());
    }
    let samples = output
        .stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| f32::from_le_bytes(c))
        .collect::<Vec<f32>>();
    Ok(samples)
}

/// Gera banco de filtros Mel (Slaney, 80 bins, 16 kHz, `N_FFT=400`) em Rust puro.
fn build_mel_filters(num_mel_bins: usize) -> Vec<f32> {
    let n_fft = m::N_FFT;
    let n_freqs = 1 + n_fft / 2;
    let sr = m::SAMPLE_RATE as f64;
    let f_min = 0.0_f64;
    let f_max = sr / 2.0;

    let hz_to_mel = |f: f64| -> f64 {
        let f_sp = 200.0 / 3.0;
        let min_log_hz = 1000.0;
        let min_log_mel = min_log_hz / f_sp;
        let logstep = (6.4_f64).ln() / 27.0;
        if f >= min_log_hz {
            min_log_mel + (f / min_log_hz).ln() / logstep
        } else {
            f / f_sp
        }
    };
    let mel_to_hz = |mel: f64| -> f64 {
        let f_sp = 200.0 / 3.0;
        let min_log_hz = 1000.0;
        let min_log_mel = min_log_hz / f_sp;
        let logstep = (6.4_f64).ln() / 27.0;
        if mel >= min_log_mel {
            min_log_hz * (logstep * (mel - min_log_mel)).exp()
        } else {
            f_sp * mel
        }
    };

    let mel_min = hz_to_mel(f_min);
    let mel_max = hz_to_mel(f_max);
    let m_pts: Vec<f64> = (0..=num_mel_bins + 1)
        .map(|i| mel_min + (mel_max - mel_min) * (i as f64) / ((num_mel_bins + 1) as f64))
        .map(mel_to_hz)
        .collect();
    let fft_freqs: Vec<f64> = (0..n_freqs)
        .map(|i| f_max * (i as f64) / ((n_freqs - 1) as f64))
        .collect();

    let mut weights = vec![0.0_f32; num_mel_bins * n_freqs];
    for m_idx in 0..num_mel_bins {
        let f_left = m_pts[m_idx];
        let f_center = m_pts[m_idx + 1];
        let f_right = m_pts[m_idx + 2];
        let enorm = 2.0 / (f_right - f_left).max(1e-9);
        for (k, &freq) in fft_freqs.iter().enumerate() {
            let lower = (freq - f_left) / (f_center - f_left).max(1e-9);
            let upper = (f_right - freq) / (f_right - f_center).max(1e-9);
            let w = lower.min(upper).max(0.0) * enorm;
            weights[m_idx * n_freqs + k] = w as f32;
        }
    }
    weights
}

/// Transcreve localmente com Whisper (`openai/whisper-base`) em Rust puro (`candle`).
pub async fn transcribe_local_whisper(
    audio_path: &Path,
    models_dir: &Path,
    language: &str,
    on_status: impl Fn(&str) + Send + Sync,
) -> Result<String, String> {
    let model_dir = ensure_local_model_files(models_dir, &on_status).await?;
    on_status("Transcrevendo localmente…");
    let audio_owned = audio_path.to_path_buf();
    let lang_owned = language.trim().to_ascii_lowercase();
    tokio::task::spawn_blocking(move || run_whisper_blocking(&audio_owned, &model_dir, &lang_owned))
        .await
        .map_err(|e| format!("tarefa de transcrição interrompida: {e}"))?
}

fn run_whisper_blocking(
    audio_path: &Path,
    model_dir: &Path,
    language: &str,
) -> Result<String, String> {
    let pcm = decode_audio_pcm_16k(audio_path)?;
    if pcm.is_empty() {
        return Err("áudio vazio".into());
    }

    let mut guard = LOCAL_WHISPER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_none() {
        let cfg_bytes = std::fs::read(model_dir.join("config.json"))
            .map_err(|e| format!("ler config.json: {e}"))?;
        let config: Config =
            serde_json::from_slice(&cfg_bytes).map_err(|e| format!("parse config.json: {e}"))?;
        let tokenizer = Tokenizer::from_file(model_dir.join("tokenizer.json"))
            .map_err(|e| format!("carregar tokenizer.json: {e}"))?;
        let weights_bytes = std::fs::read(model_dir.join("model.safetensors"))
            .map_err(|e| format!("ler model.safetensors: {e}"))?;
        let vb = VarBuilder::from_buffered_safetensors(weights_bytes, m::DTYPE, &Device::Cpu)
            .map_err(|e| format!("carregar pesos Whisper: {e}"))?;
        let model = m::model::Whisper::load(&vb, config.clone())
            .map_err(|e| format!("inicializar Whisper: {e}"))?;
        let mel_filters = build_mel_filters(config.num_mel_bins);
        *guard = Some(CachedWhisper {
            model,
            tokenizer,
            config,
            mel_filters,
            last_used: std::time::Instant::now(),
        });
    }
    let Some(engine) = guard.as_mut() else {
        return Err("modelo Whisper indisponível".into());
    };
    engine.last_used = std::time::Instant::now();

    let mel = audio::pcm_to_mel(&engine.config, &pcm, &engine.mel_filters);
    let mel_len = mel.len();
    let n_frames = mel_len / engine.config.num_mel_bins;
    let mel_tensor = Tensor::from_vec(mel, (1, engine.config.num_mel_bins, n_frames), &Device::Cpu)
        .map_err(|e| format!("tensor mel: {e}"))?;

    let sot_token = token_id(&engine.tokenizer, m::SOT_TOKEN)?;
    let transcribe_token = token_id(&engine.tokenizer, m::TRANSCRIBE_TOKEN)?;
    let eot_token = token_id(&engine.tokenizer, m::EOT_TOKEN)?;
    let no_timestamps_token = token_id(&engine.tokenizer, m::NO_TIMESTAMPS_TOKEN)?;
    let lang_token = if language.is_empty() {
        None
    } else {
        engine.tokenizer.token_to_id(&format!("<|{language}|>"))
    };

    let mut full_text = String::new();
    let mut seek = 0usize;
    let chunk_frames = m::N_FRAMES; // 3000 frames = 30s

    while seek < n_frames {
        let segment_size = (n_frames - seek).min(chunk_frames);
        let mel_seg = mel_tensor
            .narrow(2, seek, segment_size)
            .map_err(|e| format!("segmento mel: {e}"))?;
        let mel_seg = if segment_size < chunk_frames {
            mel_seg
                .pad_with_zeros(2, 0, chunk_frames - segment_size)
                .map_err(|e| format!("pad mel: {e}"))?
        } else {
            mel_seg
        };

        engine.model.reset_kv_cache();
        let audio_features = engine
            .model
            .encoder
            .forward(&mel_seg, true)
            .map_err(|e| format!("encoder Whisper: {e}"))?;

        let mut tokens = vec![sot_token];
        if let Some(lt) = lang_token {
            tokens.push(lt);
        }
        tokens.push(transcribe_token);
        tokens.push(no_timestamps_token);

        let sample_len = engine.config.max_target_positions / 2;
        for step in 0..sample_len {
            let tokens_t = Tensor::new(tokens.as_slice(), &Device::Cpu)
                .and_then(|t| t.unsqueeze(0))
                .map_err(|e| format!("tensor tokens: {e}"))?;
            let ys = engine
                .model
                .decoder
                .forward(&tokens_t, &audio_features, step == 0)
                .map_err(|e| format!("decoder Whisper: {e}"))?;
            let (_, seq_len, _) = ys.dims3().map_err(|e| format!("dims decoder: {e}"))?;
            let logits = engine
                .model
                .decoder
                .final_linear(
                    &ys.i((..1, seq_len - 1..))
                        .map_err(|e| format!("slice: {e}"))?,
                )
                .and_then(|t| t.i(0))
                .and_then(|t| t.i(0))
                .map_err(|e| format!("logits: {e}"))?;
            let logits_v: Vec<f32> = logits.to_vec1().map_err(|e| format!("logits vec: {e}"))?;
            let next_token = logits_v
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .map_or(eot_token, |(idx, _)| idx as u32);
            if next_token == eot_token {
                break;
            }
            tokens.push(next_token);
        }

        let decoded = engine
            .tokenizer
            .decode(&tokens, true)
            .map_err(|e| format!("decode tokens: {e}"))?;
        let trimmed = decoded.trim();
        if !trimmed.is_empty() {
            if !full_text.is_empty() {
                full_text.push(' ');
            }
            full_text.push_str(trimmed);
        }
        seek += chunk_frames;
    }

    if full_text.trim().is_empty() {
        return Err("nenhuma fala detectada no áudio".into());
    }
    Ok(full_text.trim().to_string())
}

fn token_id(tokenizer: &Tokenizer, token: &str) -> Result<u32, String> {
    tokenizer
        .token_to_id(token)
        .ok_or_else(|| format!("token {token} ausente no tokenizer Whisper"))
}
