//! Gravação de áudio (PTT), player com forma de onda/progresso real,
//! viewfinder ao vivo da câmera, busca aberta de GIFs e figurinhas.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const CAM_W: u32 = 640;
pub const CAM_H: u32 = 480;
const CAM_FRAME_BYTES: usize = (CAM_W as usize) * (CAM_H as usize) * 4;
pub const WAVEFORM_BARS: usize = 20;

/// Cria um `Command` que no Windows não abre janela preta de console (`CREATE_NO_WINDOW`).
pub fn hidden_command(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Abre um arquivo local ou URL no aplicativo padrão do sistema operacional.
pub fn open_with_os(target: &str) {
    #[cfg(windows)]
    {
        let _ = hidden_command("cmd")
            .args(["/C", "start", "", target])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(target).spawn();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Ok(mut child) = Command::new("xdg-open").arg(target).spawn() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

pub fn fmt_mmss(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Verifica se existe dispositivo de câmera V4L2 disponível (`/dev/video*`).
pub fn has_camera() -> bool {
    (0..10).any(|i| Path::new(&format!("/dev/video{i}")).exists())
}

/// Stream ao vivo da webcam para o viewfinder interativo (espelhado horizontalmente).
pub struct CameraStream {
    stop_flag: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    latest_frame: Arc<Mutex<Option<Vec<u8>>>>,
    media_dir: PathBuf,
}

impl CameraStream {
    pub fn start(media_dir: &Path) -> Result<Self, String> {
        let mut last_err = String::from("nenhuma câmera disponível");
        for i in 0..10 {
            let dev = format!("/dev/video{i}");
            if !Path::new(&dev).exists() {
                continue;
            }
            let spawned = Command::new("ffmpeg")
                .args([
                    "-loglevel",
                    "error",
                    "-f",
                    "v4l2",
                    "-framerate",
                    "15",
                    "-video_size",
                    "640x480",
                    "-i",
                    &dev,
                    "-vf",
                    "hflip,scale=640:480",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "rgba",
                    "-",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();

            match spawned {
                Ok(mut child) => {
                    let Some(mut stdout) = child.stdout.take() else {
                        let _ = child.kill();
                        let _ = child.wait();
                        continue;
                    };
                    let stop_flag = Arc::new(AtomicBool::new(false));
                    let latest_frame = Arc::new(Mutex::new(None));
                    let child_arc = Arc::new(Mutex::new(Some(child)));

                    let stop_bg = Arc::clone(&stop_flag);
                    let frame_bg = Arc::clone(&latest_frame);
                    std::thread::spawn(move || {
                        let mut buf = vec![0u8; CAM_FRAME_BYTES];
                        while !stop_bg.load(Ordering::Relaxed) {
                            if stdout.read_exact(&mut buf).is_err() {
                                break;
                            }
                            if let Ok(mut guard) = frame_bg.lock() {
                                *guard = Some(buf.clone());
                            }
                        }
                    });

                    // Dá uma pequena chance do primeiro frame ou falha imediata aparecer
                    std::thread::sleep(std::time::Duration::from_millis(120));
                    let exited = child_arc
                        .lock()
                        .ok()
                        .and_then(|mut g| g.as_mut().and_then(|c| c.try_wait().ok().flatten()))
                        .is_some();
                    if exited {
                        last_err = format!("dispositivo {dev} não suportou captura");
                        continue;
                    }

                    return Ok(Self {
                        stop_flag,
                        child: child_arc,
                        latest_frame,
                        media_dir: media_dir.to_path_buf(),
                    });
                }
                Err(e) => last_err = format!("ffmpeg indisponível: {e}"),
            }
        }
        Err(last_err)
    }

    /// Retorna o frame mais recente como `slint::Image` para o viewfinder.
    pub fn latest_image(&self) -> Option<slint::Image> {
        let guard = self.latest_frame.lock().ok()?;
        let bytes = guard.as_ref()?;
        if bytes.len() != CAM_FRAME_BYTES {
            return None;
        }
        let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(CAM_W, CAM_H);
        pb.make_mut_bytes().copy_from_slice(bytes);
        Some(slint::Image::from_rgba8(pb))
    }

    /// Congela o frame atual e salva como JPEG de alta qualidade.
    pub fn snapshot_to_jpeg(&self) -> Result<PathBuf, String> {
        let bytes = self
            .latest_frame
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| "aguardando imagem da câmera…".to_string())?;
        if bytes.len() != CAM_FRAME_BYTES {
            return Err("frame da câmera incompleto".into());
        }
        let out =
            private_outgoing_dir(&self.media_dir).join(format!("pulso-photo-{}.jpg", unix_ms()));
        let mut child = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                "640x480",
                "-i",
                "-",
                "-frames:v",
                "1",
                "-q:v",
                "2",
            ])
            .arg(&out)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ffmpeg: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&bytes);
        }
        let ok = child.wait().is_ok_and(|s| s.success());
        if ok && out.exists() {
            restrict_file_0600(&out);
            Ok(out)
        } else {
            Err("falha ao codificar foto".into())
        }
    }

    pub fn stop(self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

/// Metadados extraídos de um arquivo de áudio: duração real + 20 barras de forma de onda.
#[derive(Clone, Debug)]
pub struct AudioMeta {
    pub duration_secs: f64,
    pub duration_label: String,
    pub waveform: Vec<f32>,
}

fn default_waveform() -> Vec<f32> {
    vec![
        0.28, 0.55, 0.78, 0.42, 0.90, 0.65, 0.35, 0.85, 0.60, 0.95, 0.50, 0.72, 0.38, 0.82, 0.58,
        0.45, 0.70, 0.48, 0.62, 0.30,
    ]
}

static AUDIO_CACHE: OnceLock<Mutex<HashMap<String, AudioMeta>>> = OnceLock::new();

pub fn probe_audio_meta(path: &str) -> AudioMeta {
    let cache = AUDIO_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = cache.lock() {
        if let Some(hit) = map.get(path) {
            return hit.clone();
        }
    }

    // 1. Duração real via ffprobe
    let duration_secs = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            "--",
        ])
        .arg(path)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(0.0);

    // 2. Picos reais da forma de onda via PCM mono 2000Hz
    let waveform = extract_waveform(path).unwrap_or_else(default_waveform);
    let duration_label = if duration_secs > 0.0 {
        fmt_mmss(duration_secs)
    } else {
        String::new()
    };

    let meta = AudioMeta {
        duration_secs,
        duration_label,
        waveform,
    };
    if let Ok(mut map) = cache.lock() {
        map.insert(path.to_string(), meta.clone());
    }
    meta
}

fn extract_waveform(path: &str) -> Option<Vec<f32>> {
    let out = Command::new("ffmpeg")
        .args([
            "-v", "quiet", "-i", path, "-t", "300", "-ac", "1", "-ar", "2000", "-f", "s16le", "-",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let bytes = out.stdout;
    if bytes.len() < WAVEFORM_BARS * 4 {
        return None;
    }
    let samples: Vec<f32> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
        .collect();
    let chunk_size = (samples.len() / WAVEFORM_BARS).max(1);
    let mut rms = Vec::with_capacity(WAVEFORM_BARS);
    let mut peak = 0.01f32;
    for i in 0..WAVEFORM_BARS {
        let start = i * chunk_size;
        let end = if i == WAVEFORM_BARS - 1 {
            samples.len()
        } else {
            (start + chunk_size).min(samples.len())
        };
        if start >= end {
            rms.push(0.18);
            continue;
        }
        let sum_sq: f32 = samples[start..end].iter().map(|v| v * v).sum();
        let val = (sum_sq / (end - start) as f32).sqrt();
        if val > peak {
            peak = val;
        }
        rms.push(val);
    }
    let normalized: Vec<f32> = rms
        .into_iter()
        .map(|v| (v / peak).clamp(0.18, 1.0))
        .collect();
    Some(normalized)
}

/// Gravador de mensagem de voz (OGG/Opus) via `ffmpeg` (PulseAudio/PipeWire).
pub struct AudioRecorder {
    child: Child,
    path: PathBuf,
    started_at: Instant,
}

impl AudioRecorder {
    pub fn start(media_dir: &Path) -> Result<Self, String> {
        let path = private_outgoing_dir(media_dir).join(format!("pulso-voice-{}.ogg", unix_ms()));
        let mut cmd = hidden_command("ffmpeg");
        cmd.args(["-y", "-loglevel", "quiet"]);
        #[cfg(windows)]
        cmd.args(["-f", "dshow", "-i", "audio=default"]);
        #[cfg(target_os = "macos")]
        cmd.args(["-f", "avfoundation", "-i", ":0"]);
        #[cfg(not(any(windows, target_os = "macos")))]
        cmd.args(["-f", "pulse", "-i", "default"]);
        let child = cmd
            .args(["-ac", "1", "-ar", "48000", "-c:a", "libopus", "-b:a", "32k"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("não foi possível iniciar gravação (ffmpeg): {e}"))?;

        Ok(Self {
            child,
            path,
            started_at: Instant::now(),
        })
    }

    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    pub fn stop(mut self) -> Result<PathBuf, String> {
        // Envia 'q' pelo stdin para o ffmpeg encerrar e gravar o trailer OGG
        // de forma limpa tanto no Linux quanto no Windows (sem SIGINT).
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }
        for _ in 0..30 {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                _ => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.path.exists() && std::fs::metadata(&self.path).is_ok_and(|m| m.len() > 0) {
            Ok(self.path)
        } else {
            let _ = std::fs::remove_file(&self.path);
            Err("áudio vazio ou gravação muito curta".into())
        }
    }

    pub fn cancel(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Controlador de reprodução de áudio/vídeo inline com acompanhamento de progresso.
#[derive(Default)]
pub struct MediaPlayer {
    current_id: Option<String>,
    child: Option<Child>,
    started_at: Option<Instant>,
    duration_secs: f64,
}

impl MediaPlayer {
    pub fn toggle(&mut self, msg_id: &str, path: &str) -> String {
        let same = self.current_id.as_deref() == Some(msg_id);
        self.stop();
        if same {
            return String::new();
        }
        let is_video = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                ["mp4", "mov", "mkv"]
                    .iter()
                    .any(|x| ext.eq_ignore_ascii_case(x))
            });
        let meta = if is_video {
            None
        } else {
            Some(probe_audio_meta(path))
        };
        let mut cmd = Command::new("ffplay");
        cmd.args(["-autoexit", "-loglevel", "quiet"]);
        if !is_video {
            cmd.arg("-nodisp");
        }
        if let Ok(child) = cmd
            .arg("--")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            self.child = Some(child);
            self.current_id = Some(msg_id.to_string());
            self.started_at = Some(Instant::now());
            self.duration_secs = meta.map_or(0.0, |m| m.duration_secs);
            msg_id.to_string()
        } else {
            open_with_os(path);
            String::new()
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.current_id = None;
        self.started_at = None;
        self.duration_secs = 0.0;
    }

    /// Retorna `(progress 0..1, label "0:03 / 0:15")` enquanto ativo, ou `None` se terminou.
    pub fn poll_state(&mut self) -> Option<(f32, String)> {
        let finished = self
            .child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten())
            .is_some();
        if finished {
            self.child = None;
            self.current_id = None;
            self.started_at = None;
            self.duration_secs = 0.0;
            return None;
        }
        let started = self.started_at?;
        let elapsed = started.elapsed().as_secs_f64();
        let (progress, label) = if self.duration_secs > 0.1 {
            let p = (elapsed / self.duration_secs).clamp(0.0, 1.0) as f32;
            (
                p,
                format!(
                    "{} / {}",
                    fmt_mmss(elapsed.min(self.duration_secs)),
                    fmt_mmss(self.duration_secs)
                ),
            )
        } else {
            (((elapsed % 4.0) / 4.0) as f32, fmt_mmss(elapsed))
        };
        Some((progress, label))
    }

    pub fn is_playing(&self) -> bool {
        self.current_id.is_some()
    }
}

/// Resultado de busca de GIF no provider aberto (Tenor web público).
#[derive(Clone, Debug)]
pub struct GifResult {
    pub mp4_url: String,
    pub thumb_path: PathBuf,
    pub title: String,
}

fn private_outgoing_dir(media_dir: &Path) -> PathBuf {
    let dir = media_dir.join("outgoing");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

fn private_tmp_dir(media_dir: &Path) -> PathBuf {
    let dir = media_dir.join(".tmp");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

fn restrict_file_0600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn gif_cache_dir() -> PathBuf {
    let base = std::env::var("XDG_CACHE_HOME").map_or_else(
        |_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            PathBuf::from(home).join(".cache")
        },
        PathBuf::from,
    );
    let dir = base.join("pulso").join("gifs");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

static SHARED_HTTP: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

/// Busca GIFs via API JSON pública do Tenor (com fallback para HTML atualizado).
pub async fn search_gifs(query: &str) -> Result<Vec<GifResult>, String> {
    let client = SHARED_HTTP.clone();

    let trimmed = query.trim();
    let mut candidates: Vec<(String, String, String)> = Vec::new(); // (title, mp4_url, thumb_url)

    // 1) API JSON pública do Tenor (v1) — retorna MP4 + tinygif confiáveis
    let api_url = if trimmed.is_empty() {
        "https://g.tenor.com/v1/trending?key=LIVDSRZULELA&limit=16&media_filter=basic&locale=pt_BR"
            .to_string()
    } else {
        let encoded = url_encode_query(trimmed);
        format!(
            "https://g.tenor.com/v1/search?q={encoded}&key=LIVDSRZULELA&limit=16&media_filter=basic&locale=pt_BR"
        )
    };
    if let Ok(resp) = client.get(&api_url).send().await {
        if resp.status().is_success() {
            if let Ok(json) = resp.json::<serde_json::Value>().await {
                if let Some(arr) = json.get("results").and_then(|v| v.as_array()) {
                    for item in arr {
                        let title = item
                            .get("content_description")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .or_else(|| item.get("title").and_then(|v| v.as_str()))
                            .unwrap_or("GIF")
                            .to_string();
                        let media0 = item.get("media").and_then(|m| m.get(0));
                        let mp4 = media0
                            .and_then(|m| m.get("tinymp4").or_else(|| m.get("mp4")))
                            .and_then(|x| x.get("url"))
                            .and_then(|u| u.as_str());
                        let thumb = media0
                            .and_then(|m| {
                                m.get("tinygif")
                                    .or_else(|| m.get("nanogif"))
                                    .or_else(|| m.get("gif"))
                            })
                            .and_then(|x| x.get("url"))
                            .and_then(|u| u.as_str());
                        if let (Some(mp4_u), Some(thumb_u)) = (mp4, thumb) {
                            candidates.push((title, mp4_u.to_string(), thumb_u.to_string()));
                        }
                    }
                }
            }
        }
    }

    // 2) Fallback: HTML do Tenor (suporta media.tenor.com e media1.tenor.com)
    if candidates.is_empty() {
        let html_url = if trimmed.is_empty() {
            "https://tenor.com/".to_string()
        } else {
            let slug: String = trimmed
                .to_lowercase()
                .chars()
                .map(|c| if c.is_alphanumeric() { c } else { '-' })
                .collect();
            format!("https://tenor.com/search/{slug}-gifs")
        };
        if let Ok(resp) = client.get(&html_url).send().await {
            if let Ok(html) = resp.text().await {
                let mut seen = HashSet::new();
                for host in ["https://media1.tenor.com/", "https://media.tenor.com/"] {
                    for part in html.split(host).skip(1) {
                        let end = part
                            .find(['"', '\'', '\\', '<', '>', ' ', '\n', '\r'])
                            .unwrap_or(part.len());
                        let rel = &part[..end];
                        if !rel.contains('/') {
                            continue;
                        }
                        if std::path::Path::new(rel)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
                        {
                            let full = format!("{host}{rel}");
                            let stem = rel
                                .rsplit_once('/')
                                .map_or("gif", |(_, f)| f.trim_end_matches(".gif"));
                            if seen.insert(stem.to_string()) {
                                candidates.push((stem.replace('-', " "), full.clone(), full));
                            }
                        }
                    }
                }
            }
        }
    }

    let cache = gif_cache_dir();
    let mut results = Vec::new();
    for (idx, (title, mp4_url, thumb_url)) in candidates.into_iter().take(16).enumerate() {
        let safe_name: String = title
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .take(28)
            .collect();
        let ext = if thumb_url.contains(".png") {
            "png"
        } else if thumb_url.contains(".jpg") || thumb_url.contains(".jpeg") {
            "jpg"
        } else {
            "gif"
        };
        let thumb_path = cache.join(format!("gif_{idx}_{safe_name}.{ext}"));
        if !thumb_path.exists() {
            if let Ok(resp) = client.get(&thumb_url).send().await {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if !bytes.is_empty() {
                            let _ = std::fs::write(&thumb_path, &bytes);
                        }
                    }
                }
            }
        }
        if thumb_path.exists() {
            results.push(GifResult {
                mp4_url,
                thumb_path,
                title,
            });
        }
    }
    Ok(results)
}

fn url_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Baixa os bytes MP4 de um GIF selecionado para envio via `WhatsApp`.
pub async fn download_gif_mp4(url: &str) -> Result<Vec<u8>, String> {
    SHARED_HTTP
        .get(url)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("download GIF: {e}"))?
        .bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("bytes GIF: {e}"))
}

/// Lista figurinhas já presentes localmente (recebidas/salvas) para reenvio rápido.
pub fn list_local_stickers(media_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(media_dir) else {
        return Vec::new();
    };
    let mut items: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".thumb.jpg") {
                return false;
            }
            matches!(p.extension().and_then(|e| e.to_str()), Some("png" | "webp"))
        })
        .map(|p| {
            let mtime = std::fs::metadata(&p)
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(UNIX_EPOCH);
            (mtime, p)
        })
        .collect();
    items.sort_by_key(|a| std::cmp::Reverse(a.0));
    items.into_iter().take(24).map(|(_, p)| p).collect()
}

/// Converte qualquer imagem local em WebP 512x512 para envio como figurinha.
pub fn image_to_webp_sticker(media_dir: &Path, path: &Path) -> Result<Vec<u8>, String> {
    if path.extension().and_then(|e| e.to_str()) == Some("webp") {
        return std::fs::read(path).map_err(|e| format!("ler webp: {e}"));
    }
    let out = private_tmp_dir(media_dir).join(format!("pulso-sticker-{}.webp", unix_ms()));
    let ok = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-i",
        ])
        .arg(path)
        .args([
            "-vf",
            "scale=512:512:force_original_aspect_ratio=decrease,pad=512:512:(ow-iw)/2:(oh-ih)/2:color=0x00000000",
            "-c:v",
            "libwebp",
            "-lossless",
            "0",
            "-q:v",
            "75",
        ])
        .arg(&out)
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok || !out.exists() {
        return Err("falha ao converter imagem para figurinha WebP".into());
    }
    let bytes = std::fs::read(&out).map_err(|e| format!("ler sticker: {e}"))?;
    let _ = std::fs::remove_file(&out);
    Ok(bytes)
}

/// Converte uma imagem para JPEG quadrado 640x640 para foto de perfil.
pub fn image_to_avatar_jpeg(media_dir: &Path, path: &Path) -> Result<Vec<u8>, String> {
    let out = private_tmp_dir(media_dir).join(format!("pulso-avatar-{}.jpg", unix_ms()));
    let ok = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-vf",
            "scale=640:640:force_original_aspect_ratio=increase,crop=640:640",
            "-q:v",
            "3",
        ])
        .arg(&out)
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok || !out.exists() {
        return Err("falha ao processar imagem de perfil".into());
    }
    let bytes = std::fs::read(&out).map_err(|e| format!("ler avatar: {e}"))?;
    let _ = std::fs::remove_file(&out);
    Ok(bytes)
}

/// Origem detectada de uma imagem na área de transferência (Wayland, X11 ou arquivo copiado).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardImageSource {
    WlPaste(String),
    Xclip(String),
    FilePath(PathBuf),
}

/// Imagem colada pronta para pré-visualização no Slint e envio via `WhatsApp`.
#[derive(Clone, Debug)]
pub struct PastedImage {
    pub path: PathBuf,
    pub mime: String,
}

const PREFERRED_IMAGE_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/webp",
    "image/bmp",
    "image/x-bmp",
    "image/tiff",
    "image/gif",
];

fn pick_image_mime(types: &[&str]) -> Option<String> {
    for &wanted in PREFERRED_IMAGE_MIMES {
        if types.iter().any(|t| t.trim().eq_ignore_ascii_case(wanted)) {
            return Some(wanted.to_string());
        }
    }
    None
}

fn is_supported_image_ext(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "bmp" | "tif" | "tiff" | "gif"
        )
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_file_uri_image(uri_list: &str) -> Option<PathBuf> {
    for raw_line in uri_list.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line == "copy" || line == "cut" {
            continue;
        }
        let rest = line
            .strip_prefix("file://localhost/")
            .map(|p| format!("/{p}"))
            .or_else(|| line.strip_prefix("file://").map(str::to_string));
        let Some(encoded_path) = rest else {
            continue;
        };
        let decoded = percent_decode(&encoded_path);
        let path = PathBuf::from(decoded);
        if is_supported_image_ext(&path) && path.is_file() {
            return Some(path);
        }
    }
    None
}

fn list_types_wl_paste() -> Option<Vec<String>> {
    let out = Command::new("wl-paste")
        .arg("--list-types")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    Some(
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn list_types_xclip() -> Option<Vec<String>> {
    let out = Command::new("xclip")
        .args(["-selection", "clipboard", "-o", "-t", "TARGETS"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    Some(
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn read_text_wl_paste(mime: &str) -> Option<String> {
    let out = Command::new("wl-paste")
        .args(["--no-newline", "--type", mime])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn read_text_xclip(mime: &str) -> Option<String> {
    let out = Command::new("xclip")
        .args(["-selection", "clipboard", "-o", "-t", mime])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn detect_from_backend(use_wayland: bool) -> Option<ClipboardImageSource> {
    let types = if use_wayland {
        list_types_wl_paste()?
    } else {
        list_types_xclip()?
    };
    let refs: Vec<&str> = types.iter().map(String::as_str).collect();
    if let Some(mime) = pick_image_mime(&refs) {
        return Some(if use_wayland {
            ClipboardImageSource::WlPaste(mime)
        } else {
            ClipboardImageSource::Xclip(mime)
        });
    }
    for uri_mime in ["text/uri-list", "x-special/gnome-copied-files"] {
        if refs.iter().any(|t| t.eq_ignore_ascii_case(uri_mime)) {
            let text = if use_wayland {
                read_text_wl_paste(uri_mime)
            } else {
                read_text_xclip(uri_mime)
            };
            if let Some(uri_list) = text {
                if let Some(path) = parse_file_uri_image(&uri_list) {
                    return Some(ClipboardImageSource::FilePath(path));
                }
            }
        }
    }
    None
}

/// Verifica rapidamente se a área de transferência contém uma imagem (ou arquivo de imagem).
pub fn detect_clipboard_image_source() -> Option<ClipboardImageSource> {
    let prefer_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let order = if prefer_wayland {
        [true, false]
    } else {
        [false, true]
    };
    for use_wayland in order {
        if let Some(src) = detect_from_backend(use_wayland) {
            return Some(src);
        }
    }
    None
}

fn mime_for_ext(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        _ => "image/png",
    }
}

fn transcode_bytes_to_png(
    media_dir: &Path,
    bytes: &[u8],
    src_ext: &str,
) -> Result<PathBuf, String> {
    let tmp = private_tmp_dir(media_dir).join(format!("pulso-paste-src-{}.{src_ext}", unix_ms()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("gravar imagem temporária: {e}"))?;
    restrict_file_0600(&tmp);

    let out = private_outgoing_dir(media_dir).join(format!("pulso-paste-{}.png", unix_ms()));
    let ok = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&tmp)
        .args(["-frames:v", "1"])
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());
    let _ = std::fs::remove_file(&tmp);
    if ok && out.exists() {
        restrict_file_0600(&out);
        Ok(out)
    } else {
        let _ = std::fs::remove_file(&out);
        Err("falha ao converter imagem colada (ffmpeg indisponível)".into())
    }
}

/// Lê a imagem detectada do clipboard e salva em `media/outgoing` em formato pronto para prévia e envio.
pub fn read_clipboard_image(
    media_dir: &Path,
    source: ClipboardImageSource,
) -> Result<PastedImage, String> {
    let (bytes, raw_mime) = match source {
        ClipboardImageSource::WlPaste(mime) => {
            let out = Command::new("wl-paste")
                .args(["--no-newline", "--type", &mime])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .map_err(|e| format!("wl-paste: {e}"))?;
            if !out.status.success() || out.stdout.is_empty() {
                return Err("área de transferência não retornou imagem".into());
            }
            (out.stdout, mime)
        }
        ClipboardImageSource::Xclip(mime) => {
            let out = Command::new("xclip")
                .args(["-selection", "clipboard", "-o", "-t", &mime])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .map_err(|e| format!("xclip: {e}"))?;
            if !out.status.success() || out.stdout.is_empty() {
                return Err("área de transferência não retornou imagem".into());
            }
            (out.stdout, mime)
        }
        ClipboardImageSource::FilePath(path) => {
            let bytes = std::fs::read(&path).map_err(|e| format!("ler imagem copiada: {e}"))?;
            if bytes.is_empty() {
                return Err("arquivo de imagem vazio".into());
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            (bytes, mime_for_ext(&ext).to_string())
        }
    };

    let lower = raw_mime.to_ascii_lowercase();
    let (direct_ext, direct_mime) = match lower.as_str() {
        "image/png" => (Some("png"), "image/png"),
        "image/jpeg" | "image/jpg" => (Some("jpg"), "image/jpeg"),
        _ => (None, "image/png"),
    };

    if let Some(ext) = direct_ext {
        let out = private_outgoing_dir(media_dir).join(format!("pulso-paste-{}.{ext}", unix_ms()));
        std::fs::write(&out, &bytes).map_err(|e| format!("salvar imagem colada: {e}"))?;
        restrict_file_0600(&out);
        return Ok(PastedImage {
            path: out,
            mime: direct_mime.to_string(),
        });
    }

    let src_ext = match lower.as_str() {
        "image/webp" => "webp",
        "image/bmp" | "image/x-bmp" => "bmp",
        "image/tiff" => "tiff",
        "image/gif" => "gif",
        _ => "bin",
    };

    match transcode_bytes_to_png(media_dir, &bytes, src_ext) {
        Ok(path) => Ok(PastedImage {
            path,
            mime: "image/png".to_string(),
        }),
        Err(_) if lower == "image/webp" => {
            let out =
                private_outgoing_dir(media_dir).join(format!("pulso-paste-{}.webp", unix_ms()));
            std::fs::write(&out, &bytes).map_err(|err| format!("salvar imagem colada: {err}"))?;
            restrict_file_0600(&out);
            Ok(PastedImage {
                path: out,
                mime: "image/webp".to_string(),
            })
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn picks_preferred_image_mime() {
        assert_eq!(
            pick_image_mime(&["text/html", "image/jpeg", "image/png"]),
            Some("image/png".to_string())
        );
        assert_eq!(pick_image_mime(&["text/plain", "UTF8_STRING"]), None);
        assert_eq!(
            pick_image_mime(&["image/webp", "image/bmp"]),
            Some("image/webp".to_string())
        );
    }

    #[test]
    fn percent_decodes_file_uris() {
        assert_eq!(
            percent_decode("/home/user/Captura%20de%20tela%201.png"),
            "/home/user/Captura de tela 1.png"
        );
    }

    #[test]
    fn parses_file_uri_image_only_when_image_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let img = dir.path().join("foto teste.png");
        std::fs::write(&img, b"fake").expect("write");
        let txt = dir.path().join("nota.txt");
        std::fs::write(&txt, b"hello").expect("write");

        let img_uri = format!(
            "file://{}\r\n",
            img.display().to_string().replace(' ', "%20")
        );
        assert_eq!(parse_file_uri_image(&img_uri), Some(img));

        let txt_uri = format!("file://{}\n", txt.display());
        assert_eq!(parse_file_uri_image(&txt_uri), None);
    }
}
