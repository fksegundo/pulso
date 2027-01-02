//! Player de vídeo inline para Status e vídeos no chat usando `ffprobe`,
//! `ffmpeg` (decodificação de frames RGBA em pipe) e `ffplay` (áudio
//! sincronizado). Degrada graciosamente se `ffmpeg`/`ffprobe` não estiverem
//! instalados.

use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer, SharedString, Weak};

use crate::AppWindow;

const TARGET_FPS: f64 = 20.0;
const STORY_MAX_W: u32 = 720;
const STORY_MAX_H: u32 = 720;
const MODAL_MAX_W: u32 = 960;
const MODAL_MAX_H: u32 = 720;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VideoTarget {
    Story,
    Modal,
}

struct ActivePlayback {
    target: VideoTarget,
    cancel: Arc<AtomicBool>,
    video_child: Arc<Mutex<Option<Child>>>,
    audio_child: Arc<Mutex<Option<Child>>>,
    path: String,
    duration_secs: f64,
    pos_ms: Arc<AtomicU64>,
    muted: bool,
    paused: bool,
}

#[derive(Clone, Default)]
pub struct VideoPlayer {
    inner: Arc<Mutex<Option<ActivePlayback>>>,
}

impl VideoPlayer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop(&self, weak: Option<&Weak<AppWindow>>) {
        let prev = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let target = prev.as_ref().map(|p| p.target);
        if let Some(p) = prev {
            p.cancel.store(true, Ordering::SeqCst);
            kill_child(&p.video_child);
            kill_child(&p.audio_child);
        }
        if let Some(w) = weak.cloned() {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = w.upgrade() {
                    if target != Some(VideoTarget::Modal) {
                        app.set_story_video_active(false);
                        app.set_story_video_paused(false);
                        app.set_story_video_progress(0.0);
                        app.set_story_video_time(SharedString::from(""));
                    }
                    if target != Some(VideoTarget::Story) {
                        app.set_video_modal_open(false);
                        app.set_video_modal_paused(false);
                        app.set_video_modal_progress(0.0);
                        app.set_video_modal_time(SharedString::from(""));
                    }
                }
            });
        }
    }

    pub fn play(&self, weak: Weak<AppWindow>, path: String, start_secs: f64, muted: bool) {
        self.play_in(VideoTarget::Story, weak, path, start_secs, muted);
    }

    pub fn play_modal(&self, weak: Weak<AppWindow>, path: String, start_secs: f64, muted: bool) {
        self.play_in(VideoTarget::Modal, weak, path, start_secs, muted);
    }

    fn play_in(
        &self,
        target: VideoTarget,
        weak: Weak<AppWindow>,
        path: String,
        start_secs: f64,
        muted: bool,
    ) {
        self.stop(None);
        if path.is_empty() || !std::path::Path::new(&path).exists() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let video_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let audio_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let pos_ms = Arc::new(AtomicU64::new((start_secs.max(0.0) * 1000.0) as u64));

        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Some(ActivePlayback {
                target,
                cancel: Arc::clone(&cancel),
                video_child: Arc::clone(&video_child),
                audio_child: Arc::clone(&audio_child),
                path: path.clone(),
                duration_secs: 0.0,
                pos_ms: Arc::clone(&pos_ms),
                muted,
                paused: false,
            });
        }

        let player_clone = self.clone();
        let inner_ref = Arc::clone(&self.inner);
        std::thread::spawn(move || {
            let Some((src_w, src_h, duration)) = probe_video(&path) else {
                return;
            };
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let (max_w, max_h) = match target {
                VideoTarget::Story => (STORY_MAX_W, STORY_MAX_H),
                VideoTarget::Modal => (MODAL_MAX_W, MODAL_MAX_H),
            };
            let (w, h) = fit_even_dimensions(src_w, src_h, max_w, max_h);
            let start = start_secs.clamp(0.0, (duration - 0.1).max(0.0));
            pos_ms.store((start * 1000.0) as u64, Ordering::Relaxed);
            if let Ok(mut guard) = inner_ref.lock() {
                if let Some(p) = guard.as_mut() {
                    if Arc::ptr_eq(&p.cancel, &cancel) {
                        p.duration_secs = duration;
                    }
                }
            }

            let weak_ui = weak.clone();
            let dur_label = fmt_mmss(duration);
            let start_label = fmt_mmss(start);
            let init_prog = if duration > 0.0 {
                (start / duration) as f32
            } else {
                0.0
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak_ui.upgrade() {
                    let time_s = SharedString::from(format!("{start_label} / {dur_label}"));
                    match target {
                        VideoTarget::Story => {
                            app.set_story_video_active(true);
                            app.set_story_video_muted(muted);
                            app.set_story_video_paused(false);
                            app.set_story_video_progress(init_prog);
                            app.set_story_video_time(time_s);
                        }
                        VideoTarget::Modal => {
                            app.set_video_modal_open(true);
                            app.set_video_modal_muted(muted);
                            app.set_video_modal_paused(false);
                            app.set_video_modal_progress(init_prog);
                            app.set_video_modal_time(time_s);
                        }
                    }
                }
            });
            if !muted {
                if let Ok(ac) = crate::media_io::hidden_command("ffplay")
                    .args([
                        "-nodisp",
                        "-autoexit",
                        "-loglevel",
                        "quiet",
                        "-ss",
                        &format!("{start:.2}"),
                    ])
                    .arg(&path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    *audio_child
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ac);
                }
            }

            let Ok(mut vc) = crate::media_io::hidden_command("ffmpeg")
                .args(["-loglevel", "quiet", "-ss", &format!("{start:.2}"), "-i"])
                .arg(&path)
                .args([
                    "-vf",
                    &format!("scale={w}:{h}"),
                    "-r",
                    "20",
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
            else {
                return;
            };

            let Some(mut stdout) = vc.stdout.take() else {
                let _ = vc.kill();
                let _ = vc.wait();
                return;
            };
            *video_child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(vc);

            let frame_bytes = (w as usize) * (h as usize) * 4;
            let mut buf = vec![0u8; frame_bytes];
            let frame_period = Duration::from_secs_f64(1.0 / TARGET_FPS);
            let started_at = Instant::now();
            let mut frame_idx: u64 = 0;
            let frame_pending = Arc::new(AtomicBool::new(false));

            while !cancel.load(Ordering::Relaxed) {
                if stdout.read_exact(&mut buf).is_err() {
                    break;
                }
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let elapsed = start + (frame_idx as f64 / TARGET_FPS);
                pos_ms.store((elapsed * 1000.0) as u64, Ordering::Relaxed);
                let progress = if duration > 0.0 {
                    (elapsed / duration).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let time_str = format!(
                    "{} / {}",
                    fmt_mmss(elapsed.min(duration)),
                    fmt_mmss(duration)
                );
                // Backpressure: não empilha frames RGBA na fila da UI se o anterior ainda não foi renderizado
                if !frame_pending.swap(true, Ordering::AcqRel) {
                    let frame_copy = buf.clone();
                    let weak_frame = weak.clone();
                    let pending_flag = Arc::clone(&frame_pending);
                    let _ = slint::invoke_from_event_loop(move || {
                        pending_flag.store(false, Ordering::Release);
                        if let Some(app) = weak_frame.upgrade() {
                            let px = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                                &frame_copy,
                                w,
                                h,
                            );
                            let img = Image::from_rgba8(px);
                            match target {
                                VideoTarget::Story => {
                                    app.set_story_video_frame(img);
                                    app.set_story_video_progress(progress);
                                    app.set_story_video_time(SharedString::from(time_str));
                                }
                                VideoTarget::Modal => {
                                    app.set_video_modal_frame(img);
                                    app.set_video_modal_progress(progress);
                                    app.set_video_modal_time(SharedString::from(time_str));
                                }
                            }
                        }
                    });
                }

                frame_idx += 1;
                let target_t = frame_period.mul_f64(frame_idx as f64);
                let now_elapsed = started_at.elapsed();
                if let Some(rem) = target_t.checked_sub(now_elapsed) {
                    std::thread::sleep(rem);
                }
            }

            kill_child(&video_child);
            kill_child(&audio_child);

            if !cancel.load(Ordering::Relaxed) {
                player_clone.play_in(target, weak, path, 0.0, muted);
            }
        });
    }

    pub fn toggle_mute(&self, weak: Weak<AppWindow>) {
        let info = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(p) = guard.as_mut() else {
                return;
            };
            let target = p.target;
            p.muted = !p.muted;
            if p.muted {
                kill_child(&p.audio_child);
                let w = weak;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = w.upgrade() {
                        match target {
                            VideoTarget::Story => app.set_story_video_muted(true),
                            VideoTarget::Modal => app.set_video_modal_muted(true),
                        }
                    }
                });
                return;
            }
            (
                target,
                p.path.clone(),
                p.pos_ms.load(Ordering::Relaxed) as f64 / 1000.0,
                p.paused,
            )
        };
        if info.3 {
            let target = info.0;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    match target {
                        VideoTarget::Story => app.set_story_video_muted(false),
                        VideoTarget::Modal => app.set_video_modal_muted(false),
                    }
                }
            });
        } else {
            self.play_in(info.0, weak, info.1, info.2, false);
        }
    }

    pub fn toggle_pause(&self, weak: Weak<AppWindow>) {
        let action = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(p) = guard.as_mut() else {
                return;
            };
            let target = p.target;
            if p.paused {
                Ok((
                    target,
                    p.path.clone(),
                    p.pos_ms.load(Ordering::Relaxed) as f64 / 1000.0,
                    p.muted,
                ))
            } else {
                p.paused = true;
                p.cancel.store(true, Ordering::SeqCst);
                kill_child(&p.video_child);
                kill_child(&p.audio_child);
                Err(target)
            }
        };
        match action {
            Ok((target, path, pos, muted)) => self.play_in(target, weak, path, pos, muted),
            Err(target) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = weak.upgrade() {
                        match target {
                            VideoTarget::Story => app.set_story_video_paused(true),
                            VideoTarget::Modal => app.set_video_modal_paused(true),
                        }
                    }
                });
            }
        }
    }

    pub fn seek(&self, weak: Weak<AppWindow>, fraction: f32) {
        let info = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(p) = guard.as_ref() else {
                return;
            };
            (
                p.target,
                p.path.clone(),
                p.duration_secs * f64::from(fraction.clamp(0.0, 1.0)),
                p.muted,
            )
        };
        self.play_in(info.0, weak, info.1, info.2, info.3);
    }
}

fn kill_child(slot: &Arc<Mutex<Option<Child>>>) {
    let child = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(mut c) = child {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn probe_video(path: &str) -> Option<(u32, u32, f64)> {
    let out = crate::media_io::hidden_command("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            path,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let w: u32 = lines.next()?.parse().ok()?;
    let h: u32 = lines.next()?.parse().ok()?;
    let dur: f64 = lines
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(15.0_f64)
        .max(0.5);
    if w == 0 || h == 0 {
        return None;
    }
    Some((w, h, dur))
}

fn fit_even_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let rw = f64::from(max_w) / f64::from(src_w);
    let rh = f64::from(max_h) / f64::from(src_h);
    let scale = rw.min(rh).min(1.0);
    let w = ((f64::from(src_w) * scale).round() as u32).max(2) & !1;
    let h = ((f64::from(src_h) * scale).round() as u32).max(2) & !1;
    (w.max(2), h.max(2))
}

fn fmt_mmss(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}
