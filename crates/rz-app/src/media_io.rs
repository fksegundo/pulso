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

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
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
}

impl CameraStream {
    pub fn start() -> Result<Self, String> {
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
        let out = private_outgoing_dir().join(format!("pulso-photo-{}.jpg", unix_ms()));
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
        let ok = child.wait().map(|s| s.success()).unwrap_or(false);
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
        .chunks_exact(2)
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
    pub fn start() -> Result<Self, String> {
        let path = private_outgoing_dir().join(format!("pulso-voice-{}.ogg", unix_ms()));
        let child = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "quiet",
                "-f",
                "pulse",
                "-i",
                "default",
                "-ac",
                "1",
                "-ar",
                "48000",
                "-c:a",
                "libopus",
                "-b:a",
                "32k",
            ])
            .arg(&path)
            .stdin(Stdio::null())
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
        let pid = self.child.id() as libc::pid_t;
        #[allow(unsafe_code)]
        unsafe {
            libc::kill(pid, libc::SIGINT);
        }
        for _ in 0..30 {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                _ => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.path.exists()
            && std::fs::metadata(&self.path)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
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
        let is_video = path.ends_with(".mp4") || path.ends_with(".mov") || path.ends_with(".mkv");
        let meta = if !is_video {
            Some(probe_audio_meta(path))
        } else {
            None
        };
        let mut cmd = Command::new("ffplay");
        cmd.args(["-autoexit", "-loglevel", "quiet"]);
        if !is_video {
            cmd.arg("-nodisp");
        }
        match cmd
            .arg("--")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                self.child = Some(child);
                self.current_id = Some(msg_id.to_string());
                self.started_at = Some(Instant::now());
                self.duration_secs = meta.map(|m| m.duration_secs).unwrap_or(0.0);
                msg_id.to_string()
            }
            Err(_) => {
                let _ = Command::new("xdg-open").arg("--").arg(path).spawn();
                String::new()
            }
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

fn private_outgoing_dir() -> PathBuf {
    let dir = rz_client::media_dir().join("outgoing");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

fn private_tmp_dir() -> PathBuf {
    let dir = rz_client::media_dir().join(".tmp");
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
}

fn gif_cache_dir() -> PathBuf {
    let base = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            PathBuf::from(home).join(".cache")
        });
    let dir = base.join("pulso").join("gifs");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

/// Busca GIFs no Tenor público (sem necessidade de chave de API).
pub async fn search_gifs(query: &str) -> Result<Vec<GifResult>, String> {
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36")
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("http: {e}"))?;

    let trimmed = query.trim();
    let url = if trimmed.is_empty() {
        "https://tenor.com/".to_string()
    } else {
        let slug: String = trimmed
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .collect();
        format!("https://tenor.com/search/{slug}-gifs")
    };

    let html = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("falha ao buscar GIFs: {e}"))?
        .text()
        .await
        .map_err(|e| format!("leitura GIFs: {e}"))?;

    // Extrai pares únicos (media_id -> mp4 + gif) de https://media.tenor.com/<id>/<slug>.(mp4|gif)
    let mut mp4_by_slug: HashMap<String, String> = HashMap::new();
    let mut gif_by_slug: HashMap<String, String> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut seen_order: HashSet<String> = HashSet::new();

    for part in html.split("https://media.tenor.com/").skip(1) {
        let end = part
            .find(|c: char| matches!(c, '"' | '\'' | '\\' | '<' | '>' | ' ' | '\n' | '\r'))
            .unwrap_or(part.len());
        let rel = &part[..end];
        if !rel.contains('/') {
            continue;
        }
        let full = format!("https://media.tenor.com/{rel}");
        if let Some((_, fname)) = rel.rsplit_once('/') {
            if let Some(stem) = fname.strip_suffix(".mp4") {
                if seen_order.insert(stem.to_string()) {
                    order.push(stem.to_string());
                }
                mp4_by_slug.entry(stem.to_string()).or_insert(full);
            } else if let Some(stem) = fname.strip_suffix(".gif") {
                gif_by_slug.entry(stem.to_string()).or_insert(full);
            }
        }
    }

    let cache = gif_cache_dir();
    let mut results = Vec::new();
    for stem in order.into_iter().take(12) {
        let Some(mp4_url) = mp4_by_slug.get(&stem).cloned() else {
            continue;
        };
        let thumb_url = gif_by_slug.get(&stem).cloned();
        let safe_name: String = stem
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .take(40)
            .collect();
        let thumb_path = cache.join(format!("{safe_name}.gif"));
        if !thumb_path.exists() {
            if let Some(turl) = thumb_url {
                if let Ok(resp) = client.get(&turl).send().await {
                    if let Ok(bytes) = resp.bytes().await {
                        let _ = std::fs::write(&thumb_path, &bytes);
                    }
                }
            }
        }
        if thumb_path.exists() {
            results.push(GifResult {
                mp4_url,
                thumb_path,
                title: stem.replace('-', " "),
            });
        }
    }
    Ok(results)
}

/// Baixa os bytes MP4 de um GIF selecionado para envio via WhatsApp.
pub async fn download_gif_mp4(url: &str) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (X11; Linux x86_64)")
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("http: {e}"))?;
    client
        .get(url)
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
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".thumb.jpg") {
                return false;
            }
            matches!(p.extension().and_then(|e| e.to_str()), Some("png" | "webp"))
        })
        .filter_map(|p| {
            let mtime = std::fs::metadata(&p)
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(UNIX_EPOCH);
            Some((mtime, p))
        })
        .collect();
    items.sort_by(|a, b| b.0.cmp(&a.0));
    items.into_iter().take(24).map(|(_, p)| p).collect()
}

/// Converte qualquer imagem local em WebP 512x512 para envio como figurinha.
pub fn image_to_webp_sticker(path: &Path) -> Result<Vec<u8>, String> {
    if path.extension().and_then(|e| e.to_str()) == Some("webp") {
        return std::fs::read(path).map_err(|e| format!("ler webp: {e}"));
    }
    let out = private_tmp_dir().join(format!("pulso-sticker-{}.webp", unix_ms()));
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
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok || !out.exists() {
        return Err("falha ao converter imagem para figurinha WebP".into());
    }
    let bytes = std::fs::read(&out).map_err(|e| format!("ler sticker: {e}"))?;
    let _ = std::fs::remove_file(&out);
    Ok(bytes)
}

/// Converte uma imagem para JPEG quadrado 640x640 para foto de perfil.
pub fn image_to_avatar_jpeg(path: &Path) -> Result<Vec<u8>, String> {
    let out = private_tmp_dir().join(format!("pulso-avatar-{}.jpg", unix_ms()));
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
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok || !out.exists() {
        return Err("falha ao processar imagem de perfil".into());
    }
    let bytes = std::fs::read(&out).map_err(|e| format!("ler avatar: {e}"))?;
    let _ = std::fs::remove_file(&out);
    Ok(bytes)
}
