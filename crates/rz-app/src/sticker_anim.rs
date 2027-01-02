//! Decodificação e animação inline de figurinhas (`.webp` animados e `.webm`)
//! + detecção da faixa de áudio de figurinhas com áudio.
//!
//! Usa decodificação WebP em Rust puro (`image` / `image-webp`) — funciona em
//! Linux e Windows sem depender de `ffmpeg` ou `python3` para stickers `.webp`.

use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};

use image::AnimationDecoder;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const MAX_CACHED_ANIM: usize = 16;
const MAX_ANIM_FRAMES: usize = 60;
const WEBM_STICKER_SIZE: u32 = 184;
const WEBM_STICKER_FPS: u32 = 15;

/// Quadro RGBA pré-decodificado de uma figurinha animada (`Send + Sync`).
pub struct AnimFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub delay_ms: u32,
}

/// Sequência de quadros em memória de uma figurinha animada.
pub struct AnimatedSticker {
    pub frames: Vec<AnimFrame>,
    pub total_ms: u32,
}

impl AnimatedSticker {
    /// Devolve o índice do quadro correspondente ao instante `elapsed_ms` (em loop).
    pub fn frame_index_at(&self, elapsed_ms: u64) -> Option<usize> {
        if self.frames.is_empty() {
            return None;
        }
        let total = u64::from(self.total_ms.max(1));
        let mut cursor = elapsed_ms % total;
        for (idx, f) in self.frames.iter().enumerate() {
            let d = u64::from(f.delay_ms.max(30));
            if cursor < d {
                return Some(idx);
            }
            cursor -= d;
        }
        Some(0)
    }

    /// Constrói o `slint::Image` para um índice de quadro específico.
    pub fn image_for_frame(&self, idx: usize) -> Option<Image> {
        let f = self.frames.get(idx)?;
        Some(Image::from_rgba8(
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&f.rgba, f.width, f.height),
        ))
    }
}

static ANIM_CACHE: LazyLock<Mutex<HashMap<String, Option<Arc<AnimatedSticker>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Retorna o caminho do `.webp` original (ou `.webm`) associado a um sticker,
/// mesmo quando `media_path` aponta para o `.png` de fallback.
pub fn find_animated_source(media_path: Option<&str>) -> Option<PathBuf> {
    let raw = media_path?;
    if raw.is_empty() {
        return None;
    }
    let p = Path::new(raw);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "webp" && p.exists() {
        return Some(p.to_path_buf());
    }
    if ext == "png" {
        let webp = p.with_extension("webp");
        if webp.exists() {
            return Some(webp);
        }
    }
    if ext == "webm" && p.exists() {
        return Some(p.to_path_buf());
    }
    None
}

/// Verifica rapidamente nos cabeçalhos RIFF/WEBP se o arquivo possui chunk `ANIM`.
pub fn is_animated_webp(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4096];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    if n < 16 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WEBP" {
        return false;
    }
    buf[12..n].windows(4).any(|w| w == b"ANIM")
}

/// Decodifica um `.webp` (estático ou primeiro quadro de animado) em `slint::Image`
/// usando Rust puro, sem exigir `ffmpeg` nem `python3`.
pub fn load_webp_image(path: &Path) -> Option<Image> {
    let file = std::fs::File::open(path).ok()?;
    let decoder = image::codecs::webp::WebPDecoder::new(BufReader::new(file)).ok()?;
    if decoder.has_animation() {
        let mut frames = decoder.into_frames();
        let first = frames.next()?.ok()?;
        let rgba = first.into_buffer();
        return Some(rgba_to_slint(&rgba));
    }
    let dyn_img = image::DynamicImage::from_decoder(decoder).ok()?;
    let rgba = dyn_img.to_rgba8();
    Some(rgba_to_slint(&rgba))
}

/// Obtém do cache (ou decodifica sob demanda) a animação de um sticker `.webp`/`.webm`.
/// Retorna `None` para figurinhas estáticas ou se a decodificação falhar.
pub fn get_or_decode_animation(path: &Path) -> Option<Arc<AnimatedSticker>> {
    let key = path.to_string_lossy().into_owned();
    let cached = ANIM_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(entry) = cached {
        return entry;
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let decoded = if ext == "webp" {
        if is_animated_webp(path) {
            decode_animated_webp(path).map(Arc::new)
        } else {
            None
        }
    } else if ext == "webm" {
        decode_animated_webm(path).map(Arc::new)
    } else {
        None
    };

    let mut cache = ANIM_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() >= MAX_CACHED_ANIM {
        cache.clear();
    }
    cache.insert(key, decoded.clone());
    decoded
}

fn decode_animated_webp(path: &Path) -> Option<AnimatedSticker> {
    let file = std::fs::File::open(path).ok()?;
    let decoder = image::codecs::webp::WebPDecoder::new(BufReader::new(file)).ok()?;
    if !decoder.has_animation() {
        return None;
    }
    let mut frames = Vec::new();
    let mut total_ms = 0u32;
    for frame_res in decoder.into_frames().take(MAX_ANIM_FRAMES) {
        let Ok(frame) = frame_res else {
            break;
        };
        let (num, den) = frame.delay().numer_denom_ms();
        let delay = num.checked_div(den).map_or(80, |d| d.clamp(33, 1000));
        let mut rgba = frame.into_buffer();
        let (orig_w, orig_h) = rgba.dimensions();
        if orig_w > WEBM_STICKER_SIZE || orig_h > WEBM_STICKER_SIZE {
            let scale = (f64::from(WEBM_STICKER_SIZE) / f64::from(orig_w.max(1)))
                .min(f64::from(WEBM_STICKER_SIZE) / f64::from(orig_h.max(1)));
            let nw = ((f64::from(orig_w) * scale).round() as u32).max(1);
            let nh = ((f64::from(orig_h) * scale).round() as u32).max(1);
            rgba = image::imageops::resize(&rgba, nw, nh, image::imageops::FilterType::Triangle);
        }
        let (width, height) = rgba.dimensions();
        total_ms = total_ms.saturating_add(delay);
        frames.push(AnimFrame {
            width,
            height,
            rgba: rgba.into_raw(),
            delay_ms: delay,
        });
    }
    if frames.len() < 2 {
        return None;
    }
    Some(AnimatedSticker { frames, total_ms })
}

fn decode_animated_webm(path: &Path) -> Option<AnimatedSticker> {
    let mut cmd = crate::media_io::hidden_command("ffmpeg");
    let mut child = cmd
        .args(["-loglevel", "quiet", "-i"])
        .arg(path)
        .args([
            "-vf",
            &format!(
                "fps={WEBM_STICKER_FPS},scale={WEBM_STICKER_SIZE}:{WEBM_STICKER_SIZE}:force_original_aspect_ratio=decrease,pad={WEBM_STICKER_SIZE}:{WEBM_STICKER_SIZE}:(ow-iw)/2:(oh-ih)/2:color=0x00000000"
            ),
            "-frames:v",
            &MAX_ANIM_FRAMES.to_string(),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let frame_bytes = (WEBM_STICKER_SIZE as usize) * (WEBM_STICKER_SIZE as usize) * 4;
    let mut buf = vec![0u8; frame_bytes];
    let mut frames = Vec::new();
    let delay_ms = 1000 / WEBM_STICKER_FPS;
    let mut total_ms = 0u32;
    while frames.len() < MAX_ANIM_FRAMES && stdout.read_exact(&mut buf).is_ok() {
        total_ms = total_ms.saturating_add(delay_ms);
        frames.push(AnimFrame {
            width: WEBM_STICKER_SIZE,
            height: WEBM_STICKER_SIZE,
            rgba: buf.clone(),
            delay_ms,
        });
    }
    let _ = child.kill();
    let _ = child.wait();
    if frames.len() < 2 {
        return None;
    }
    Some(AnimatedSticker { frames, total_ms })
}

fn rgba_to_pixel_buffer(rgba: &image::RgbaImage) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = rgba.dimensions();
    let mut pb = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    pb.make_mut_bytes().copy_from_slice(rgba.as_raw());
    pb
}

fn rgba_to_slint(rgba: &image::RgbaImage) -> Image {
    Image::from_rgba8(rgba_to_pixel_buffer(rgba))
}

/// Verifica (com cache em memória) se um arquivo de mídia contém faixa de áudio
/// reproduzível — usado para exibir botão de unmute em figurinhas com áudio.
pub fn probe_has_audio(path: &str) -> bool {
    static CACHE: LazyLock<Mutex<HashMap<String, bool>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    if path.is_empty() || !Path::new(path).exists() {
        return false;
    }
    if let Some(&cached) = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(path)
    {
        return cached;
    }
    let has = crate::media_io::hidden_command("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            path,
        ])
        .output()
        .is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty());
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() >= 512 {
        cache.clear();
    }
    cache.insert(path.to_string(), has);
    has
}

/// Procura faixa de áudio de um sticker:
/// 1. Arquivo irmão `<stem>.sticker-audio.{ogg,opus,m4a,mp3,mp4,webm}` (`WhatsApp` `StickerMessage.audio`).
/// 2. `<media_dir>/<safe_msg_id>.sticker-audio.*`.
/// 3. Próprio arquivo (ex.: Telegram video sticker `.webm` com áudio).
pub fn resolve_sticker_audio(
    media_dir: &Path,
    msg_id: &str,
    media_path: Option<&str>,
) -> Option<String> {
    let safe_id: String = msg_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    for ext in ["ogg", "opus", "m4a", "mp3", "mp4", "webm"] {
        let cand = media_dir.join(format!("{safe_id}.sticker-audio.{ext}"));
        if cand.exists() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    let p = media_path?;
    if p.is_empty() {
        return None;
    }
    let path = Path::new(p);
    if let (Some(parent), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str())) {
        for ext in ["ogg", "opus", "m4a", "mp3", "mp4", "webm"] {
            let cand = parent.join(format!("{stem}.sticker-audio.{ext}"));
            if cand.exists() {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "webm" | "mp4" | "ogg" | "opus" | "m4a") && probe_has_audio(p) {
        return Some(p.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_header_webp_animado_vs_estatico() {
        let dir = tempfile::tempdir().ok();
        let Some(dir) = dir else { return };
        let anim = dir.path().join("a.webp");
        let stat = dir.path().join("s.webp");
        let _ = std::fs::write(
            &anim,
            b"RIFF\x24\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00ANIM\x00\x00",
        );
        let _ = std::fs::write(
            &stat,
            b"RIFF\x18\x00\x00\x00WEBPVP8 \x0a\x00\x00\x00\x00\x00",
        );
        assert!(is_animated_webp(&anim));
        assert!(!is_animated_webp(&stat));
    }
}
