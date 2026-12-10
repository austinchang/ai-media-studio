//! 主視窗與所有 UI 邏輯。
//!
//! 架構：
//! - UI 執行緒只做繪製與輕量運算（預覽縮圖上的即時調色）。
//! - 所有耗時工作（全解析度運算、存檔、AI 請求、ffmpeg）在背景執行緒執行，
//!   以 mpsc channel 回傳 `JobOutput`，同時只允許一個主要工作，避免狀態競爭。
//! - 影片預覽畫面擷取使用獨立的輕量通道，拖曳時間軸時不會被主要工作阻塞。

use crate::config::{self, ApiBackend, AppConfig, ASPECT_RATIOS, IMAGE_SIZES, KNOWN_MODELS};
use crate::gemini::{EditRequest, GeminiClient, GeminiError};
use crate::history::History;
use crate::imageops::{self, Adjustments, Filter, Transform};
use crate::video::{self, AiVideoJob, OutputFormat, SharedProgress, VideoEdit, VideoInfo};
use egui::{
    Color32, ColorImage, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2,
};
use image::{GrayImage, RgbaImage};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DISPLAY_MAX_SIDE: u32 = 4096;
const PROXY_MAX_SIDE: u32 = 1600;
const MASK_MAX_SIDE: u32 = 2048;
/// 讀檔上限：3 億像素（約 1.2 GB RGBA），防止惡意或誤選的超大圖拖垮系統。
const MAX_LOAD_PIXELS: u64 = 300_000_000;

pub const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "tif", "tiff", "gif"];
pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "mov", "mkv", "avi", "webm", "m4v", "wmv", "flv", "mts", "m2ts", "ts", "3gp",
];

const PHOTO_PRESETS: &[(&str, &str)] = &[
    ("自訂（自行輸入）", ""),
    ("畫質增強", "Enhance this photo: increase clarity and fine detail, reduce noise and compression artifacts, and correct white balance and exposure naturally. Keep the content, composition and every person's identity exactly the same."),
    ("移除背景（白底）", "Remove the background completely and keep only the main subject, placed on a pure white background with clean, precise edges. Do not alter the subject."),
    ("移除遮罩區域物件", "Remove the object(s) in the highlighted area and fill the region with a realistic, seamless continuation of the surrounding background. Do not change anything else."),
    ("老照片修復上色", "Restore this old photo: remove scratches, dust, stains and creases, repair damaged areas, sharpen faces naturally, and colorize it with realistic, historically plausible colors. Keep composition and identities unchanged."),
    ("替換天空（夕陽）", "Replace the sky with a dramatic golden-hour sunset sky and adjust the scene's lighting and color temperature so it matches naturally."),
    ("證件照", "Turn this into a professional ID-photo style headshot: plain light-gray background, even soft studio lighting, neat appearance. Keep the person's identity and facial features exactly the same."),
    ("電商產品照", "Turn this into a clean e-commerce product photo: pure white seamless background, soft natural shadow under the product, studio lighting, sharp focus. Do not change the product itself."),
    ("手繪動畫風格", "Redraw this image in a warm, hand-drawn Japanese anime film style with soft painted backgrounds, keeping the same composition and characters."),
    ("水彩畫", "Repaint this image as a delicate watercolor painting with visible paper texture and soft color bleeding, keeping the same composition."),
    ("油畫", "Repaint this image as a rich impasto oil painting with expressive brush strokes, keeping the same composition."),
    ("擴展畫面（外延）", "Extend the scene beyond the current borders to fill the requested aspect ratio, continuing the content seamlessly and realistically. Keep the original area unchanged."),
    ("白天變夜晚", "Transform this scene from daytime to night time with realistic artificial lighting, glowing windows and a dark blue sky. Keep all objects and composition."),
];

const VIDEO_PRESETS: &[(&str, &str)] = &[
    ("自訂（自行輸入）", ""),
    ("手繪動畫風格", "Redraw this video frame in a hand-drawn Japanese anime film style. Keep the exact composition, poses and camera framing of the frame."),
    ("賽博龐克霓虹", "Restyle this video frame as a cyberpunk scene with neon lighting, rainy reflective surfaces and teal-magenta color grading. Keep the composition and poses exactly."),
    ("黏土動畫", "Restyle this video frame as a claymation stop-motion scene. Keep the composition, poses and framing exactly."),
    ("鉛筆素描", "Convert this video frame into a detailed pencil sketch on white paper. Keep the composition exactly."),
    ("老電影", "Make this video frame look like a 1920s black-and-white silent film still with film grain and vignette. Keep the composition exactly."),
];

// ---------------------------------------------------------------------------
// 背景工作
// ---------------------------------------------------------------------------

enum JobOutput {
    /// 推入歷史紀錄的新影像狀態
    Image {
        label: String,
        image: RgbaImage,
    },
    /// AI 結果（附模型文字回覆）
    Ai {
        label: String,
        image: RgbaImage,
        text: String,
        secs: f32,
    },
    /// 開啟新文件
    NewDocument {
        path: Option<PathBuf>,
        label: String,
        image: RgbaImage,
    },
    /// 存檔完成
    Saved {
        path: PathBuf,
    },
    VideoLoaded(VideoInfo),
    Message(String),
    ConnTest(Result<String, String>),
    Error(String),
}

struct RunningJob {
    label: String,
    cancel: Arc<AtomicBool>,
    progress: SharedProgress,
    rx: Receiver<JobOutput>,
    started: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Photo,
    Video,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Pan,
    Crop,
    MaskBrush,
    MaskErase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Info,
    Error,
}

enum Confirm {
    DiscardAndOpen(PathBuf),
    DiscardAndExit,
    RunAiVideo { frames: u32, out: PathBuf },
}

struct RefImage {
    name: String,
    image: RgbaImage,
    tex: TextureHandle,
}

pub struct MediaApp {
    cfg: AppConfig,
    mode: Mode,

    // ---- 照片 ----
    history: History,
    file_path: Option<PathBuf>,
    dirty: bool,
    /// 目前顯示用貼圖對應的影像（以 Arc 指標判斷是否需重建）
    shown_ptr: usize,
    display_tex: Option<TextureHandle>,
    original_tex: Option<TextureHandle>,
    original_ptr: usize,
    proxy: Option<RgbaImage>,
    proxy_scale: f32,
    adj: Adjustments,
    adj_preview_tex: Option<TextureHandle>,
    adj_dirty: bool,
    compare_original: bool,
    zoom: f32,
    pan: Vec2,
    fit_requested: bool,
    tool: Tool,
    crop_sel: Option<[f32; 4]>,
    drag_anchor: Option<Pos2>,
    mask: Option<GrayImage>,
    mask_scale: f32,
    mask_tex: Option<TextureHandle>,
    mask_dirty: bool,
    brush_px: f32,
    last_paint: Option<(f32, f32)>,
    resize_w: u32,
    resize_h: u32,
    resize_lock: bool,
    pixelate_px: u32,
    posterize_lv: u8,
    blur_sigma: f32,
    hover_img_pos: Option<(u32, u32)>,

    // ---- AI ----
    ai_prompt: String,
    ai_preset: usize,
    ai_use_mask: bool,
    ai_composite: bool,
    ai_feather: f32,
    ai_keep_size: bool,
    ai_refs: Vec<RefImage>,
    ai_last_text: String,

    // ---- 影片 ----
    video: Option<VideoInfo>,
    video_t: f64,
    video_frame_tex: Option<TextureHandle>,
    video_frame_size: (u32, u32),
    frame_rx: Option<Receiver<Result<(f64, RgbaImage), String>>>,
    frame_pending: Option<f64>,
    frame_shown_t: f64,
    vedit: VideoEdit,
    ai_video: AiVideoJob,
    ai_video_preset: usize,

    // ---- 共用 ----
    job: Option<RunningJob>,
    toasts: Vec<(String, Instant, ToastKind)>,
    confirm: Option<Confirm>,
    allow_close: bool,
    settings_open: bool,
    settings_key_input: String,
    settings_msg: String,
    custom_model: String,
    about_open: bool,
    font_loaded: Option<PathBuf>,
    resize_open: bool,
}

/// 依副檔名存檔；JPEG 會將透明區域合成到白色背景。先寫暫存檔再改名（原子寫入）。
pub fn save_image_file(img: &RgbaImage, path: &Path) -> anyhow::Result<()> {
    use anyhow::Context;
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let fmt = image::ImageFormat::from_extension(&ext)
        .ok_or_else(|| anyhow::anyhow!("不支援的副檔名：{ext}"))?;
    let tmp = path.with_file_name(format!(
        ".{}.saving.{ext}",
        path.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let res = (|| -> anyhow::Result<()> {
        let file =
            std::fs::File::create(&tmp).with_context(|| format!("無法建立 {}", tmp.display()))?;
        let mut w = std::io::BufWriter::new(file);
        match fmt {
            image::ImageFormat::Jpeg => {
                let mut rgb = image::RgbImage::new(img.width(), img.height());
                for (o, p) in rgb.pixels_mut().zip(img.pixels()) {
                    let a = p[3] as u32;
                    for c in 0..3 {
                        o[c] = ((p[c] as u32 * a + 255 * (255 - a) + 127) / 255) as u8;
                    }
                }
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut w, 92)
                    .encode_image(&rgb)?;
            }
            image::ImageFormat::Bmp | image::ImageFormat::Gif => {
                image::DynamicImage::ImageRgba8(img.clone()).write_to(&mut w, fmt)?;
            }
            _ => {
                img.write_to(&mut w, fmt)?;
            }
        }
        use std::io::Write;
        w.flush()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if path.exists() {
        std::fs::remove_file(path)
            .with_context(|| format!("無法覆寫 {}（檔案是否被其他程式開啟？）", path.display()))?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("無法寫入 {}", path.display()))?;
    Ok(())
}

fn load_image_file(path: &Path) -> anyhow::Result<RgbaImage> {
    use anyhow::Context;
    let mut reader = image::ImageReader::open(path)
        .with_context(|| format!("無法開啟 {}", path.display()))?
        .with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_LOAD_PIXELS * 4 + 64 * 1024 * 1024);
    reader.limits(limits);
    let (w, h) = reader.into_dimensions().context("無法讀取影像尺寸")?;
    if w as u64 * h as u64 > MAX_LOAD_PIXELS {
        anyhow::bail!("影像過大（{w}×{h}），上限為 3 億像素");
    }
    let mut reader = image::ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_LOAD_PIXELS * 4 + 64 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader
        .decode()
        .context("影像解碼失敗（檔案可能損毀或格式不支援）")?
        .to_rgba8())
}

fn ext_of(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_video(p: &Path) -> bool {
    VIDEO_EXTS.contains(&ext_of(p).as_str())
}

fn to_color_image(img: &RgbaImage) -> ColorImage {
    ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw())
}

fn fmt_time(t: f64) -> String {
    let t = t.max(0.0);
    let h = (t / 3600.0) as u64;
    let m = ((t % 3600.0) / 60.0) as u64;
    let s = t % 60.0;
    if h > 0 {
        format!("{h}:{m:02}:{s:06.3}")
    } else {
        format!("{m:02}:{s:06.3}")
    }
}

fn fmt_bytes(n: u64) -> String {
    let n = n as f64;
    if n >= 1e9 {
        format!("{:.2} GB", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.1} MB", n / 1e6)
    } else {
        format!("{:.0} KB", n / 1e3)
    }
}

impl MediaApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial: Option<PathBuf>) -> Self {
        let cfg = AppConfig::load();
        let font_loaded = crate::fonts::install(&cc.egui_ctx, &cfg.ui_font_path);
        cc.egui_ctx.set_visuals(if cfg.dark_mode {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        });
        let history = History::new(cfg.history_limit_mb * 1024 * 1024, cfg.history_max_steps);
        let custom_model = cfg.model.clone();
        let mut app = Self {
            mode: Mode::Photo,
            history,
            file_path: None,
            dirty: false,
            shown_ptr: 0,
            display_tex: None,
            original_tex: None,
            original_ptr: 0,
            proxy: None,
            proxy_scale: 1.0,
            adj: Adjustments::default(),
            adj_preview_tex: None,
            adj_dirty: false,
            compare_original: false,
            zoom: 1.0,
            pan: Vec2::ZERO,
            fit_requested: true,
            tool: Tool::Pan,
            crop_sel: None,
            drag_anchor: None,
            mask: None,
            mask_scale: 1.0,
            mask_tex: None,
            mask_dirty: false,
            brush_px: 40.0,
            last_paint: None,
            resize_w: 0,
            resize_h: 0,
            resize_lock: true,
            pixelate_px: 12,
            posterize_lv: 6,
            blur_sigma: 3.0,
            hover_img_pos: None,
            ai_prompt: String::new(),
            ai_preset: 0,
            ai_use_mask: true,
            ai_composite: true,
            ai_feather: 6.0,
            ai_keep_size: true,
            ai_refs: Vec::new(),
            ai_last_text: String::new(),
            video: None,
            video_t: 0.0,
            video_frame_tex: None,
            video_frame_size: (0, 0),
            frame_rx: None,
            frame_pending: None,
            frame_shown_t: -1.0,
            vedit: VideoEdit::default(),
            ai_video: AiVideoJob {
                prompt: String::new(),
                start: 0.0,
                end: 0.0,
                ai_fps: 2.0,
                use_style_reference: true,
                keep_audio: true,
                crf: 20,
            },
            ai_video_preset: 0,
            job: None,
            toasts: Vec::new(),
            confirm: None,
            allow_close: false,
            settings_open: false,
            settings_key_input: String::new(),
            settings_msg: String::new(),
            custom_model,
            about_open: false,
            font_loaded,
            resize_open: false,
            cfg,
        };
        if app.cfg.api_key().is_none() {
            app.settings_open = true;
            app.settings_msg =
                "第一次使用：請輸入 Gemini API Key 以啟用 AI 功能（照片/影片的一般編輯不需要金鑰）"
                    .into();
        }
        if let Some(p) = initial {
            app.open_path(&cc.egui_ctx, p);
        }
        app
    }

    // -----------------------------------------------------------------------
    // 通知與工作管理
    // -----------------------------------------------------------------------

    fn toast(&mut self, msg: impl Into<String>, kind: ToastKind) {
        let msg = msg.into();
        match kind {
            ToastKind::Error => log::error!("{msg}"),
            ToastKind::Info => log::info!("{msg}"),
        }
        self.toasts.push((msg, Instant::now(), kind));
        if self.toasts.len() > 6 {
            self.toasts.remove(0);
        }
    }

    fn busy(&self) -> bool {
        self.job.is_some()
    }

    fn spawn_job<F>(&mut self, ctx: &egui::Context, label: impl Into<String>, f: F)
    where
        F: FnOnce(&SharedProgress, &AtomicBool) -> JobOutput + Send + 'static,
    {
        if self.busy() {
            self.toast("目前有工作正在執行，請等待完成或取消", ToastKind::Error);
            return;
        }
        let label = label.into();
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress: SharedProgress = Arc::new(Mutex::new(video::Progress {
            fraction: 0.0,
            message: label.clone(),
        }));
        let (c2, p2, ctx2) = (cancel.clone(), progress.clone(), ctx.clone());
        let builder = std::thread::Builder::new().name(format!("job:{label}"));
        let spawn = builder.spawn(move || {
            // 攔截背景執行緒的 panic，轉成錯誤訊息而不是讓 UI 永久等待
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&p2, &c2)))
                .unwrap_or_else(|_| {
                    JobOutput::Error("背景工作發生未預期錯誤，詳情請見日誌".into())
                });
            let _ = tx.send(out);
            ctx2.request_repaint();
        });
        if let Err(e) = spawn {
            self.toast(format!("無法建立背景執行緒：{e}"), ToastKind::Error);
            return;
        }
        log::info!("開始工作：{label}");
        self.job = Some(RunningJob {
            label,
            cancel,
            progress,
            rx,
            started: Instant::now(),
        });
    }

    fn poll_job(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.job else { return };
        let out = match job.rx.try_recv() {
            Ok(o) => o,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                JobOutput::Error("背景工作意外中止".into())
            }
        };
        let cancelled = job.cancel.load(Ordering::Relaxed);
        let label = job.label.clone();
        let secs = job.started.elapsed().as_secs_f32();
        self.job = None;
        log::info!("工作結束：{label}（{secs:.1}s）");
        match out {
            JobOutput::Image { label, image } => {
                if !cancelled {
                    self.commit_image(label, image);
                }
            }
            JobOutput::Ai {
                label,
                image,
                text,
                secs,
            } => {
                if cancelled {
                    self.toast("AI 結果已捨棄（已取消）", ToastKind::Info);
                } else {
                    self.ai_last_text = text;
                    self.commit_image(label, image);
                    self.toast(format!("AI 完成（{secs:.1} 秒）"), ToastKind::Info);
                }
            }
            JobOutput::NewDocument { path, label, image } => self.set_document(path, label, image),
            JobOutput::Saved { path } => {
                self.file_path = Some(path.clone());
                self.dirty = false;
                self.toast(format!("已儲存：{}", path.display()), ToastKind::Info);
            }
            JobOutput::VideoLoaded(info) => {
                self.vedit = VideoEdit {
                    end: info.duration,
                    ..VideoEdit::default()
                };
                self.ai_video.start = 0.0;
                self.ai_video.end = info.duration.min(5.0);
                self.video_t = 0.0;
                self.frame_shown_t = -1.0;
                self.video_frame_tex = None;
                self.video = Some(info);
                self.mode = Mode::Video;
                self.request_frame(ctx, 0.0);
            }
            JobOutput::Message(m) => self.toast(m, ToastKind::Info),
            JobOutput::ConnTest(r) => match r {
                Ok(m) => self.settings_msg = format!("成功：{m}"),
                Err(e) => self.settings_msg = format!("失敗：{e}"),
            },
            JobOutput::Error(e) => {
                if cancelled || e.contains("已取消") {
                    self.toast(format!("{label}：已取消"), ToastKind::Info);
                } else {
                    self.toast(format!("{label} 失敗：{e}"), ToastKind::Error);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 文件 / 影像狀態
    // -----------------------------------------------------------------------

    fn current(&self) -> Option<Arc<RgbaImage>> {
        self.history.current().cloned()
    }

    fn set_document(&mut self, path: Option<PathBuf>, label: String, image: RgbaImage) {
        self.history.set_limits(
            self.cfg.history_limit_mb * 1024 * 1024,
            self.cfg.history_max_steps,
        );
        self.history.reset(label, image);
        self.file_path = path;
        self.dirty = false;
        self.adj = Adjustments::default();
        self.crop_sel = None;
        self.fit_requested = true;
        self.mode = Mode::Photo;
        self.ai_last_text.clear();
        self.on_image_changed();
    }

    fn commit_image(&mut self, label: String, image: RgbaImage) {
        if self.history.is_empty() {
            self.set_document(None, label, image);
            return;
        }
        let old_dims = self.current().map(|c| c.dimensions());
        let new_dims = image.dimensions();
        self.history.push(label, image);
        self.dirty = true;
        if old_dims != Some(new_dims) {
            self.crop_sel = None;
            self.fit_requested = true;
        }
        self.on_image_changed();
    }

    /// 影像內容改變後：重建預覽代理圖；尺寸改變時重建遮罩。
    fn on_image_changed(&mut self) {
        self.shown_ptr = 0; // 強制重建顯示貼圖
        self.adj_dirty = true;
        if let Some(cur) = self.current() {
            let (p, s) = imageops::downscale_to_fit(&cur, PROXY_MAX_SIDE);
            self.proxy = Some(p);
            self.proxy_scale = s;
            let (w, h) = cur.dimensions();
            let ms = (MASK_MAX_SIDE as f32 / w.max(h) as f32).min(1.0);
            let mdims = (
                ((w as f32 * ms).round() as u32).max(1),
                ((h as f32 * ms).round() as u32).max(1),
            );
            let need_new = self
                .mask
                .as_ref()
                .map(|m| m.dimensions() != mdims)
                .unwrap_or(true);
            if need_new {
                self.mask = Some(imageops::new_mask(mdims.0, mdims.1));
                self.mask_scale = ms;
                self.mask_dirty = true;
            }
            self.resize_w = w;
            self.resize_h = h;
        } else {
            self.proxy = None;
        }
    }

    fn ensure_textures(&mut self, ctx: &egui::Context) {
        let Some(cur) = self.current() else {
            self.display_tex = None;
            return;
        };
        let ptr = Arc::as_ptr(&cur) as usize;
        if ptr != self.shown_ptr || self.display_tex.is_none() {
            let max_side = (ctx.input(|i| i.max_texture_side) as u32).min(DISPLAY_MAX_SIDE);
            let (d, _) = imageops::downscale_to_fit(&cur, max_side);
            self.display_tex =
                Some(ctx.load_texture("display", to_color_image(&d), TextureOptions::LINEAR));
            self.shown_ptr = ptr;
        }
        if let Some(orig) = self.history.original().cloned() {
            let optr = Arc::as_ptr(&orig) as usize;
            if self.compare_original && (optr != self.original_ptr || self.original_tex.is_none()) {
                let (d, _) = imageops::downscale_to_fit(&orig, DISPLAY_MAX_SIDE);
                self.original_tex =
                    Some(ctx.load_texture("original", to_color_image(&d), TextureOptions::LINEAR));
                self.original_ptr = optr;
            }
        }
        if self.adj_dirty {
            self.adj_dirty = false;
            if self.adj.is_identity() {
                self.adj_preview_tex = None;
            } else if let Some(p) = &self.proxy {
                let prev = imageops::apply_adjustments(p, &self.adj, self.proxy_scale);
                self.adj_preview_tex = Some(ctx.load_texture(
                    "adj_preview",
                    to_color_image(&prev),
                    TextureOptions::LINEAR,
                ));
            }
        }
        if self.mask_dirty {
            self.mask_dirty = false;
            if let Some(m) = &self.mask {
                let ov = imageops::mask_overlay_rgba(m);
                self.mask_tex =
                    Some(ctx.load_texture("mask", to_color_image(&ov), TextureOptions::LINEAR));
            }
        }
    }

    fn mask_has_content(&self) -> bool {
        self.mask
            .as_ref()
            .map(|m| !imageops::mask_is_empty(m))
            .unwrap_or(false)
    }

    fn clear_mask(&mut self) {
        if let Some(m) = &mut self.mask {
            for v in m.iter_mut() {
                *v = 0;
            }
            self.mask_dirty = true;
        }
    }

    // -----------------------------------------------------------------------
    // 檔案操作
    // -----------------------------------------------------------------------

    fn open_dialog(&mut self, ctx: &egui::Context) {
        let mut all: Vec<&str> = IMAGE_EXTS.to_vec();
        all.extend_from_slice(VIDEO_EXTS);
        let picked = rfd::FileDialog::new()
            .set_title("開啟圖片或影片")
            .add_filter("圖片與影片", &all)
            .add_filter("圖片", IMAGE_EXTS)
            .add_filter("影片", VIDEO_EXTS)
            .pick_file();
        if let Some(p) = picked {
            self.request_open(ctx, p);
        }
    }

    fn request_open(&mut self, ctx: &egui::Context, p: PathBuf) {
        if self.dirty && !is_video(&p) {
            self.confirm = Some(Confirm::DiscardAndOpen(p));
        } else {
            self.open_path(ctx, p);
        }
    }

    fn open_path(&mut self, ctx: &egui::Context, p: PathBuf) {
        if is_video(&p) {
            let cfg = self.cfg.clone();
            self.spawn_job(ctx, "讀取影片", move |_, _| {
                match video::probe(&cfg, &p) {
                    Ok(i) => JobOutput::VideoLoaded(i),
                    Err(e) => JobOutput::Error(e.to_string()),
                }
            });
        } else {
            self.spawn_job(ctx, "開啟圖片", move |_, _| match load_image_file(&p) {
                Ok(img) => {
                    let name = p
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    JobOutput::NewDocument {
                        path: Some(p),
                        label: format!("開啟 {name}"),
                        image: img,
                    }
                }
                Err(e) => JobOutput::Error(format!("{e:#}")),
            });
        }
    }

    fn save(&mut self, ctx: &egui::Context, save_as: bool) {
        let Some(cur) = self.current() else {
            self.toast("沒有可儲存的影像", ToastKind::Error);
            return;
        };
        if !self.adj.is_identity() {
            self.toast(
                "提醒：尚未套用的色彩調整不會被儲存，請先按「套用調整」",
                ToastKind::Info,
            );
        }
        let path = match (&self.file_path, save_as) {
            (Some(p), false)
                if image::ImageFormat::from_extension(ext_of(p)).is_some()
                    && ext_of(p) != "gif" =>
            {
                p.clone()
            }
            _ => {
                let default_name = self
                    .file_path
                    .as_ref()
                    .and_then(|p| p.file_stem())
                    .map(|s| format!("{}_edited.png", s.to_string_lossy()))
                    .unwrap_or_else(|| "untitled.png".into());
                let Some(p) = rfd::FileDialog::new()
                    .set_title("另存新檔")
                    .set_file_name(default_name)
                    .add_filter("PNG（無損，保留透明）", &["png"])
                    .add_filter("JPEG", &["jpg", "jpeg"])
                    .add_filter("WebP（無損）", &["webp"])
                    .add_filter("TIFF", &["tif", "tiff"])
                    .add_filter("BMP", &["bmp"])
                    .save_file()
                else {
                    return;
                };
                if p.extension().is_none() {
                    p.with_extension("png")
                } else {
                    p
                }
            }
        };
        self.spawn_job(ctx, "儲存", move |_, _| {
            match save_image_file(&cur, &path) {
                Ok(()) => JobOutput::Saved { path },
                Err(e) => JobOutput::Error(format!("{e:#}")),
            }
        });
    }

    fn paste_clipboard(&mut self) {
        let res = arboard::Clipboard::new().and_then(|mut c| c.get_image());
        match res {
            Ok(img) => {
                let (w, h) = (img.width as u32, img.height as u32);
                match RgbaImage::from_raw(w, h, img.bytes.into_owned()) {
                    Some(rgba) => {
                        if self.history.is_empty() || self.dirty {
                            // 有未儲存內容時，貼上作為新的歷史步驟，可復原
                            self.commit_image("從剪貼簿貼上".into(), rgba);
                        } else {
                            self.set_document(None, "從剪貼簿貼上".into(), rgba);
                        }
                    }
                    None => self.toast("剪貼簿影像格式不正確", ToastKind::Error),
                }
            }
            Err(e) => self.toast(format!("剪貼簿中沒有影像（{e}）"), ToastKind::Error),
        }
    }

    fn copy_clipboard(&mut self) {
        let Some(cur) = self.current() else { return };
        let data = arboard::ImageData {
            width: cur.width() as usize,
            height: cur.height() as usize,
            bytes: std::borrow::Cow::Owned(cur.as_raw().clone()),
        };
        match arboard::Clipboard::new().and_then(|mut c| c.set_image(data)) {
            Ok(()) => self.toast("已複製影像到剪貼簿", ToastKind::Info),
            Err(e) => self.toast(format!("複製失敗：{e}"), ToastKind::Error),
        }
    }

    // -----------------------------------------------------------------------
    // 影像運算（背景）
    // -----------------------------------------------------------------------

    fn run_filter(&mut self, ctx: &egui::Context, f: Filter) {
        let Some(cur) = self.current() else { return };
        self.spawn_job(ctx, f.label(), move |_, _| JobOutput::Image {
            label: f.label(),
            image: imageops::apply_filter(&cur, f),
        });
    }

    fn run_transform(&mut self, ctx: &egui::Context, t: Transform) {
        let Some(cur) = self.current() else { return };
        self.spawn_job(
            ctx,
            t.label(),
            move |_, _| match imageops::apply_transform(&cur, t) {
                Ok(image) => JobOutput::Image {
                    label: t.label(),
                    image,
                },
                Err(e) => JobOutput::Error(e),
            },
        );
    }

    fn apply_adjustments(&mut self, ctx: &egui::Context) {
        let Some(cur) = self.current() else { return };
        if self.adj.is_identity() {
            return;
        }
        let adj = self.adj;
        self.adj = Adjustments::default();
        self.adj_dirty = true;
        self.spawn_job(ctx, "色彩調整", move |_, _| JobOutput::Image {
            label: "色彩調整".into(),
            image: imageops::apply_adjustments(&cur, &adj, 1.0),
        });
    }

    fn crop_to_selection(&mut self, ctx: &egui::Context) {
        let Some([x0, y0, x1, y1]) = self.crop_sel else {
            self.toast("請先用「裁切框選」工具在畫面上拖曳出範圍", ToastKind::Error);
            return;
        };
        let (x, y) = (x0.min(x1).max(0.0) as u32, y0.min(y1).max(0.0) as u32);
        let (w, h) = (
            (x1 - x0).abs().round() as u32,
            (y1 - y0).abs().round() as u32,
        );
        if w < 2 || h < 2 {
            self.toast("裁切範圍太小", ToastKind::Error);
            return;
        }
        self.crop_sel = None;
        self.run_transform(ctx, Transform::Crop(x, y, w, h));
    }

    // -----------------------------------------------------------------------
    // AI
    // -----------------------------------------------------------------------

    fn run_ai_edit(&mut self, ctx: &egui::Context, generate_new: bool) {
        let prompt = self.ai_prompt.trim().to_string();
        if prompt.is_empty() {
            self.toast("請輸入提示詞（或選擇預設範本）", ToastKind::Error);
            return;
        }
        let client = match GeminiClient::from_config(&self.cfg) {
            Ok(c) => c,
            Err(e) => {
                self.toast(e.to_string(), ToastKind::Error);
                self.settings_open = true;
                return;
            }
        };
        let cur = if generate_new { None } else { self.current() };
        if !generate_new && cur.is_none() {
            self.toast(
                "請先開啟一張圖片，或改用「AI 生成新影像」",
                ToastKind::Error,
            );
            return;
        }
        let refs: Vec<RgbaImage> = self.ai_refs.iter().map(|r| r.image.clone()).collect();
        let use_mask = !generate_new && self.ai_use_mask && self.mask_has_content();
        let mask = if use_mask { self.mask.clone() } else { None };
        let composite = self.ai_composite;
        let feather = self.ai_feather;
        let keep_size = self.ai_keep_size;
        let model = client.model().to_string();
        let label = if generate_new {
            format!("AI 生成（{model}）")
        } else if use_mask {
            format!("AI 區域修改（{model}）")
        } else {
            format!("AI 修改（{model}）")
        };
        self.spawn_job(ctx, label.clone(), move |progress, cancel| {
            if let Ok(mut p) = progress.lock() {
                p.message = format!("等待 {model} 回應中…（通常 10~90 秒）");
            }
            let mut images = Vec::new();
            let mut full_prompt = prompt;
            if let Some(c) = &cur {
                images.push((**c).clone());
                if let Some(m) = &mask {
                    let (small, _) = imageops::downscale_to_fit(c, 2048);
                    images.push(imageops::mask_highlight(&small, m));
                    full_prompt.push_str(
                        "\n\nIMPORTANT: The second image is the same photo with the region to edit highlighted in translucent red. \
                         Apply the requested change ONLY inside that highlighted region of the FIRST image, and keep everything outside it unchanged. \
                         Do not draw any red highlight in the output. Return the complete edited photo.",
                    );
                }
                if !refs.is_empty() {
                    full_prompt.push_str("\n\nThe remaining images are reference images provided by the user.");
                }
            }
            images.extend(refs);
            let res = match client.run(&EditRequest { prompt: full_prompt, images }, cancel) {
                Ok(r) => r,
                Err(GeminiError::Cancelled) => return JobOutput::Error("已取消".into()),
                Err(e) => return JobOutput::Error(e.to_string()),
            };
            let secs = res.elapsed.as_secs_f32();
            let mut out = res.image;
            let mut note = String::new();
            if let Some(orig) = &cur {
                if let (Some(m), true) = (&mask, composite) {
                    // 只把遮罩區域合成回原圖：保證遮罩外像素 100% 不變、且維持原解析度
                    out = imageops::composite_with_mask(orig, &out, m, feather);
                } else if keep_size && out.dimensions() != orig.dimensions() {
                    let (ow, oh) = orig.dimensions();
                    let (nw, nh) = out.dimensions();
                    let ar_o = ow as f32 / oh as f32;
                    let ar_n = nw as f32 / nh as f32;
                    if (ar_o / ar_n - 1.0).abs() < 0.03 {
                        out = image::imageops::resize(&out, ow, oh, image::imageops::FilterType::Lanczos3);
                    } else {
                        note = format!("（模型輸出比例 {nw}×{nh} 與原圖不同，已保留模型尺寸）");
                    }
                }
            }
            let mut text = res.text;
            if !note.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&note);
            }
            JobOutput::Ai { label, image: out, text, secs }
        });
    }

    fn add_reference_images(&mut self, ctx: &egui::Context) {
        let Some(paths) = rfd::FileDialog::new()
            .set_title("加入參考圖片（可多選）")
            .add_filter("圖片", IMAGE_EXTS)
            .pick_files()
        else {
            return;
        };
        for p in paths {
            if self.ai_refs.len() >= 8 {
                self.toast("參考圖片最多 8 張", ToastKind::Error);
                break;
            }
            match load_image_file(&p) {
                Ok(img) => {
                    let (small, _) = imageops::downscale_to_fit(&img, self.cfg.max_upload_side);
                    let (thumb, _) = imageops::downscale_to_fit(&small, 96);
                    let tex = ctx.load_texture(
                        format!("ref{}", self.ai_refs.len()),
                        to_color_image(&thumb),
                        TextureOptions::LINEAR,
                    );
                    self.ai_refs.push(RefImage {
                        name: p
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        image: small,
                        tex,
                    });
                }
                Err(e) => self.toast(format!("{e:#}"), ToastKind::Error),
            }
        }
    }

    // -----------------------------------------------------------------------
    // 影片
    // -----------------------------------------------------------------------

    /// 要求擷取預覽畫面；若前一張仍在擷取，只記住最新時間點（去抖動）。
    fn request_frame(&mut self, ctx: &egui::Context, t: f64) {
        if self.frame_rx.is_some() {
            self.frame_pending = Some(t);
            return;
        }
        let Some(info) = &self.video else { return };
        let (tx, rx) = channel();
        let cfg = self.cfg.clone();
        let path = info.path.clone();
        let ctx2 = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("frame".into())
            .spawn(move || {
                let r = video::extract_frame(&cfg, &path, t, 720)
                    .map(|img| (t, img))
                    .map_err(|e| e.to_string());
                let _ = tx.send(r);
                ctx2.request_repaint();
            });
        if spawned.is_ok() {
            self.frame_rx = Some(rx);
        }
    }

    fn poll_frame(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.frame_rx else { return };
        match rx.try_recv() {
            Ok(r) => {
                self.frame_rx = None;
                match r {
                    Ok((t, img)) => {
                        self.video_frame_size = img.dimensions();
                        self.video_frame_tex = Some(ctx.load_texture(
                            "vframe",
                            to_color_image(&img),
                            TextureOptions::LINEAR,
                        ));
                        self.frame_shown_t = t;
                    }
                    Err(e) => self.toast(format!("預覽失敗：{e}"), ToastKind::Error),
                }
                if let Some(t) = self.frame_pending.take() {
                    if (t - self.frame_shown_t).abs() > 1e-3 {
                        self.request_frame(ctx, t);
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            Err(_) => self.frame_rx = None,
        }
    }

    fn grab_frame_to_photo(&mut self, ctx: &egui::Context) {
        let Some(info) = &self.video else { return };
        let (cfg, path, t) = (self.cfg.clone(), info.path.clone(), self.video_t);
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.spawn_job(ctx, "擷取畫面", move |_, _| match video::extract_frame(
            &cfg, &path, t, 0,
        ) {
            Ok(img) => JobOutput::NewDocument {
                path: None,
                label: format!("影片畫面 {name} @ {}", fmt_time(t)),
                image: img,
            },
            Err(e) => JobOutput::Error(e.to_string()),
        });
    }

    fn export_video(&mut self, ctx: &egui::Context) {
        let Some(info) = self.video.clone() else {
            return;
        };
        let ext = self.vedit.format.ext();
        let stem = info
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(mut out) = rfd::FileDialog::new()
            .set_title("匯出影片")
            .set_file_name(format!("{stem}_edited.{ext}"))
            .add_filter(self.vedit.format.label(), &[ext])
            .save_file()
        else {
            return;
        };
        if ext_of(&out) != ext {
            out = out.with_extension(ext);
        }
        let cfg = self.cfg.clone();
        let edit = self.vedit.clone();
        self.spawn_job(
            ctx,
            "匯出影片",
            move |progress, cancel| match video::export(&cfg, &info, &edit, &out, progress, cancel)
            {
                Ok(()) => JobOutput::Message(format!("匯出完成：{}", out.display())),
                Err(e) => JobOutput::Error(format!("{e:#}")),
            },
        );
    }

    fn preview_with_ffplay(&mut self) {
        let Some(info) = &self.video else { return };
        let Some(ffplay) = video::find_tool(&self.cfg, "ffplay") else {
            self.toast(
                "找不到 ffplay（ffmpeg 完整版內含），無法即時預覽",
                ToastKind::Error,
            );
            return;
        };
        let mut cmd = std::process::Command::new(ffplay);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-autoexit",
            "-window_title",
            "預覽（關閉視窗結束）",
        ])
        .arg("-ss")
        .arg(format!("{:.3}", self.vedit.start))
        .arg("-t")
        .arg(format!(
            "{:.3}",
            (self.vedit.end - self.vedit.start).max(0.1)
        ));
        let vf = video::video_filter_chain(&self.vedit);
        if !vf.is_empty() {
            cmd.arg("-vf").arg(vf.join(","));
        }
        if (self.vedit.speed - 1.0).abs() > 1e-3 && !self.vedit.mute {
            // ffplay 的 -af 只接受單一字串
            let s = self.vedit.speed.clamp(0.5, 2.0);
            cmd.arg("-af").arg(format!("atempo={s:.3}"));
        }
        if self.vedit.mute {
            cmd.arg("-an");
        }
        cmd.arg(&info.path);
        if let Err(e) = cmd.spawn() {
            self.toast(format!("無法啟動 ffplay：{e}"), ToastKind::Error);
        }
    }

    fn prepare_ai_video(&mut self) {
        let Some(info) = &self.video else { return };
        if self.ai_video.prompt.trim().is_empty() {
            self.toast("請輸入 AI 影片提示詞", ToastKind::Error);
            return;
        }
        if self.cfg.api_key().is_none() {
            self.toast(GeminiError::NoApiKey.to_string(), ToastKind::Error);
            self.settings_open = true;
            return;
        }
        if video::find_tool(&self.cfg, "ffmpeg").is_none() {
            self.toast("找不到 ffmpeg", ToastKind::Error);
            return;
        }
        let stem = info
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(mut out) = rfd::FileDialog::new()
            .set_title("AI 影片輸出位置")
            .set_file_name(format!("{stem}_ai.mp4"))
            .add_filter("MP4", &["mp4"])
            .save_file()
        else {
            return;
        };
        if ext_of(&out) != "mp4" {
            out = out.with_extension("mp4");
        }
        let frames = video::estimate_ai_frames(&self.ai_video);
        self.confirm = Some(Confirm::RunAiVideo { frames, out });
    }

    fn run_ai_video(&mut self, ctx: &egui::Context, out: PathBuf) {
        let Some(info) = self.video.clone() else {
            return;
        };
        let cfg = self.cfg.clone();
        let job = self.ai_video.clone();
        self.spawn_job(
            ctx,
            "AI 影片風格化",
            move |progress, cancel| match video::run_ai_video(
                &cfg, &info, &job, &out, progress, cancel,
            ) {
                Ok(()) => JobOutput::Message(format!("AI 影片完成：{}", out.display())),
                Err(e) => JobOutput::Error(format!("{e:#}")),
            },
        );
    }

    // -----------------------------------------------------------------------
    // 輸入處理
    // -----------------------------------------------------------------------

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let typing = ctx.egui_wants_keyboard_input();
        let (undo, redo, open, save, save_as, fit, one, paste_evt, copy) = ctx.input_mut(|i| {
            use egui::{Key, Modifiers};
            let undo = !typing && i.consume_key(Modifiers::COMMAND, Key::Z);
            let redo = !typing
                && (i.consume_key(Modifiers::COMMAND, Key::Y)
                    || i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z));
            let open = i.consume_key(Modifiers::COMMAND, Key::O);
            let save_as = i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::S);
            let save = i.consume_key(Modifiers::COMMAND, Key::S);
            let fit = !typing && i.consume_key(Modifiers::COMMAND, Key::Num0);
            let one = !typing && i.consume_key(Modifiers::COMMAND, Key::Num1);
            let paste_evt = !typing && i.events.iter().any(|e| matches!(e, egui::Event::Paste(_)));
            let copy = !typing && i.events.iter().any(|e| matches!(e, egui::Event::Copy));
            (undo, redo, open, save, save_as, fit, one, paste_evt, copy)
        });
        if self.busy() {
            return;
        }
        if undo && self.history.undo() {
            self.dirty = true;
            self.on_image_changed();
        }
        if redo && self.history.redo() {
            self.dirty = true;
            self.on_image_changed();
        }
        if open {
            self.open_dialog(ctx);
        }
        if save_as {
            self.save(ctx, true);
        } else if save {
            self.save(ctx, false);
        }
        if fit {
            self.fit_requested = true;
        }
        if one {
            self.zoom = 1.0;
            self.pan = Vec2::ZERO;
        }
        if paste_evt && self.mode == Mode::Photo {
            self.paste_clipboard();
        }
        if copy && self.mode == Mode::Photo {
            self.copy_clipboard();
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if let Some(p) = dropped.into_iter().next() {
            if self.busy() {
                self.toast("目前有工作正在執行，請稍後再拖入檔案", ToastKind::Error);
            } else {
                self.request_open(ctx, p);
            }
        }
    }

    fn handle_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            if self.dirty || self.busy() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm = Some(Confirm::DiscardAndExit);
            } else {
                self.allow_close = true;
            }
        }
    }

    // -----------------------------------------------------------------------
    // UI：選單 / 狀態列
    // -----------------------------------------------------------------------

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let busy = self.busy();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("檔案", |ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new("開啟圖片/影片…  Ctrl+O"))
                    .clicked()
                {
                    self.open_dialog(&ctx);
                }
                let has = !self.history.is_empty();
                if ui
                    .add_enabled(!busy && has, egui::Button::new("儲存  Ctrl+S"))
                    .clicked()
                {
                    self.save(&ctx, false);
                }
                if ui
                    .add_enabled(!busy && has, egui::Button::new("另存新檔…  Ctrl+Shift+S"))
                    .clicked()
                {
                    self.save(&ctx, true);
                }
                ui.separator();
                if ui
                    .add_enabled(!busy, egui::Button::new("從剪貼簿貼上影像  Ctrl+V"))
                    .clicked()
                {
                    self.paste_clipboard();
                }
                if ui
                    .add_enabled(has, egui::Button::new("複製影像到剪貼簿  Ctrl+C"))
                    .clicked()
                {
                    self.copy_clipboard();
                }
                ui.separator();
                if ui.button("結束").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("編輯", |ui| {
                if ui
                    .add_enabled(
                        !busy && self.history.can_undo(),
                        egui::Button::new("復原  Ctrl+Z"),
                    )
                    .clicked()
                    && self.history.undo()
                {
                    self.dirty = true;
                    self.on_image_changed();
                }
                if ui
                    .add_enabled(
                        !busy && self.history.can_redo(),
                        egui::Button::new("重做  Ctrl+Y"),
                    )
                    .clicked()
                    && self.history.redo()
                {
                    self.dirty = true;
                    self.on_image_changed();
                }
                if ui.button("重設色彩調整").clicked() {
                    self.adj = Adjustments::default();
                    self.adj_dirty = true;
                }
                if ui.button("清除遮罩").clicked() {
                    self.clear_mask();
                }
            });
            ui.menu_button("檢視", |ui| {
                if ui.button("符合視窗  Ctrl+0").clicked() {
                    self.fit_requested = true;
                }
                if ui.button("實際大小 100%  Ctrl+1").clicked() {
                    self.zoom = 1.0;
                    self.pan = Vec2::ZERO;
                }
                ui.checkbox(&mut self.compare_original, "對照原圖");
                ui.separator();
                if ui.checkbox(&mut self.cfg.dark_mode, "深色主題").changed() {
                    ctx.set_visuals(if self.cfg.dark_mode {
                        egui::Visuals::dark()
                    } else {
                        egui::Visuals::light()
                    });
                    let _ = self.cfg.save();
                }
            });
            if ui.button("設定").clicked() {
                self.settings_open = true;
            }
            ui.menu_button("說明", |ui| {
                if ui.button("關於").clicked() {
                    self.about_open = true;
                }
                if ui.button("開啟日誌資料夾").clicked() {
                    open_folder(&config::log_dir());
                }
                if ui.button("開啟資料夾（設定檔）").clicked() {
                    open_folder(&config::data_dir());
                }
            });
            ui.separator();
            ui.selectable_value(&mut self.mode, Mode::Photo, "照片");
            ui.selectable_value(&mut self.mode, Mode::Video, "影片");
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(job) = &self.job {
                let (f, msg) = job
                    .progress
                    .lock()
                    .map(|p| (p.fraction, p.message.clone()))
                    .unwrap_or((0.0, String::new()));
                ui.spinner();
                ui.label(format!(
                    "{}（{:.0}s）",
                    job.label,
                    job.started.elapsed().as_secs_f32()
                ));
                ui.add(egui::ProgressBar::new(f).desired_width(260.0).text(msg));
                if ui.button("取消").clicked() {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            } else {
                ui.label("就緒");
            }
            ui.separator();
            match self.mode {
                Mode::Photo => {
                    if let Some(c) = self.current() {
                        ui.label(format!("{}×{}", c.width(), c.height()));
                        ui.label(format!("縮放 {:.0}%", self.zoom * 100.0));
                        if let Some((x, y)) = self.hover_img_pos {
                            ui.label(format!("游標 ({x}, {y})"));
                        }
                        ui.label(format!(
                            "歷史 {} MB",
                            self.history.total_bytes() / 1024 / 1024
                        ));
                        if self.dirty {
                            ui.colored_label(Color32::from_rgb(230, 180, 60), "● 未儲存");
                        }
                    } else {
                        ui.label("拖曳圖片/影片到視窗，或使用「檔案 → 開啟」");
                    }
                }
                Mode::Video => {
                    if let Some(v) = &self.video {
                        ui.label(format!(
                            "{}×{}  {:.2} fps  {}  {}",
                            v.width,
                            v.height,
                            v.fps,
                            fmt_time(v.duration),
                            fmt_bytes(v.size_bytes)
                        ));
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let key_ok = self.cfg.api_key().is_some();
                ui.label(format!("模型：{}", self.cfg.model));
                if key_ok {
                    ui.colored_label(Color32::from_rgb(90, 200, 120), "AI 已就緒");
                } else {
                    ui.colored_label(Color32::from_rgb(230, 120, 90), "未設定 API Key");
                }
            });
        });
    }

    // -----------------------------------------------------------------------
    // UI：照片模式
    // -----------------------------------------------------------------------

    fn photo_left_panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let has = !self.history.is_empty();
        let busy = self.busy();
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("工具");
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.tool, Tool::Pan, "平移");
                ui.selectable_value(&mut self.tool, Tool::Crop, "裁切框選");
                ui.selectable_value(&mut self.tool, Tool::MaskBrush, "遮罩筆刷");
                ui.selectable_value(&mut self.tool, Tool::MaskErase, "遮罩橡皮擦");
            });
            if matches!(self.tool, Tool::MaskBrush | Tool::MaskErase) {
                ui.add(
                    egui::Slider::new(&mut self.brush_px, 2.0..=400.0)
                        .logarithmic(true)
                        .text("筆刷（原圖像素）"),
                );
                if ui.button("清除遮罩").clicked() {
                    self.clear_mask();
                }
                ui.small("在畫面上塗抹要讓 AI 修改的區域（紅色）。");
            }
            if self.tool == Tool::Crop {
                if let Some([x0, y0, x1, y1]) = self.crop_sel {
                    ui.label(format!(
                        "選取：{:.0}×{:.0}",
                        (x1 - x0).abs(),
                        (y1 - y0).abs()
                    ));
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            has && !busy && self.crop_sel.is_some(),
                            egui::Button::new("裁切"),
                        )
                        .clicked()
                    {
                        self.crop_to_selection(&ctx);
                    }
                    if ui.button("取消選取").clicked() {
                        self.crop_sel = None;
                    }
                });
            }
            ui.separator();

            ui.add_enabled_ui(has && !busy, |ui| {
                egui::CollapsingHeader::new("色彩調整（即時預覽）")
                    .default_open(true)
                    .show(ui, |ui| {
                        let mut changed = false;
                        let a = &mut self.adj;
                        changed |= ui
                            .add(egui::Slider::new(&mut a.exposure, -3.0..=3.0).text("曝光 EV"))
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut a.brightness, -100.0..=100.0).text("亮度"))
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut a.contrast, -100.0..=100.0).text("對比"))
                            .changed();
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut a.saturation, -100.0..=100.0).text("飽和度"),
                            )
                            .changed();
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut a.vibrance, -100.0..=100.0)
                                    .text("自然飽和度"),
                            )
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut a.hue, -180.0..=180.0).text("色相"))
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut a.temperature, -100.0..=100.0).text("色溫"))
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut a.tint, -100.0..=100.0).text("色調"))
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut a.gamma, 0.2..=3.0).text("Gamma"))
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut a.vignette, 0.0..=100.0).text("暗角"))
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut a.sharpen, 0.0..=100.0).text("銳利化"))
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut a.blur, 0.0..=50.0).text("模糊"))
                            .changed();
                        if changed {
                            self.adj_dirty = true;
                        }
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!self.adj.is_identity(), egui::Button::new("套用調整"))
                                .clicked()
                            {
                                self.apply_adjustments(&ctx);
                            }
                            if ui
                                .add_enabled(!self.adj.is_identity(), egui::Button::new("重設"))
                                .clicked()
                            {
                                self.adj = Adjustments::default();
                                self.adj_dirty = true;
                            }
                        });
                    });

                egui::CollapsingHeader::new("濾鏡")
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for f in [
                                Filter::AutoLevels,
                                Filter::Grayscale,
                                Filter::Sepia,
                                Filter::Invert,
                                Filter::Sharpen,
                                Filter::Denoise,
                                Filter::EdgeDetect,
                                Filter::Emboss,
                            ] {
                                if ui.button(f.label()).clicked() {
                                    self.run_filter(&ctx, f);
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut self.pixelate_px)
                                    .range(2..=256)
                                    .suffix(" px"),
                            );
                            if ui.button("馬賽克").clicked() {
                                self.run_filter(&ctx, Filter::Pixelate(self.pixelate_px));
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut self.posterize_lv)
                                    .range(2..=64)
                                    .suffix(" 階"),
                            );
                            if ui.button("色調分離").clicked() {
                                self.run_filter(&ctx, Filter::Posterize(self.posterize_lv));
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut self.blur_sigma)
                                    .range(0.1..=100.0)
                                    .speed(0.1)
                                    .prefix("σ "),
                            );
                            if ui.button("高斯模糊").clicked() {
                                self.run_filter(&ctx, Filter::GaussianBlur(self.blur_sigma));
                            }
                        });
                    });

                egui::CollapsingHeader::new("變換")
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("順轉 90°").clicked() {
                                self.run_transform(&ctx, Transform::Rotate90);
                            }
                            if ui.button("逆轉 90°").clicked() {
                                self.run_transform(&ctx, Transform::Rotate270);
                            }
                            if ui.button("180°").clicked() {
                                self.run_transform(&ctx, Transform::Rotate180);
                            }
                            if ui.button("水平翻轉").clicked() {
                                self.run_transform(&ctx, Transform::FlipH);
                            }
                            if ui.button("垂直翻轉").clicked() {
                                self.run_transform(&ctx, Transform::FlipV);
                            }
                        });
                        if ui.button("縮放尺寸…").clicked() {
                            if let Some(c) = self.current() {
                                self.resize_w = c.width();
                                self.resize_h = c.height();
                            }
                            self.resize_open = true;
                        }
                    });
            });

            ui.separator();
            egui::CollapsingHeader::new("歷史紀錄")
                .default_open(true)
                .show(ui, |ui| {
                    let cursor = self.history.cursor();
                    let labels: Vec<String> = self.history.labels().map(str::to_string).collect();
                    let mut jump = None;
                    for (i, l) in labels.iter().enumerate().rev() {
                        if ui
                            .selectable_label(i == cursor, format!("{}. {}", i + 1, l))
                            .clicked()
                        {
                            jump = Some(i);
                        }
                    }
                    if let Some(i) = jump {
                        if !busy && self.history.jump_to(i) {
                            self.dirty = true;
                            self.on_image_changed();
                        }
                    }
                });
        });
    }

    fn ai_panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let busy = self.busy();
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("AI 修圖（Gemini Nano Banana）");
            self.model_quick_select(ui);
            ui.horizontal(|ui| {
                ui.label("範本");
                let prev = self.ai_preset;
                egui::ComboBox::from_id_salt("photo_preset")
                    .selected_text(PHOTO_PRESETS[self.ai_preset].0)
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        for (i, (name, _)) in PHOTO_PRESETS.iter().enumerate() {
                            ui.selectable_value(&mut self.ai_preset, i, *name);
                        }
                    });
                if prev != self.ai_preset && self.ai_preset > 0 {
                    self.ai_prompt = PHOTO_PRESETS[self.ai_preset].1.to_string();
                    if PHOTO_PRESETS[self.ai_preset].0.contains("遮罩") {
                        self.ai_use_mask = true;
                        self.tool = Tool::MaskBrush;
                    }
                }
            });
            ui.label("提示詞（中文或英文皆可）：");
            ui.add(
                egui::TextEdit::multiline(&mut self.ai_prompt)
                    .desired_rows(6)
                    .desired_width(f32::INFINITY)
                    .hint_text("例如：把背景換成海邊夕陽，人物保持不變"),
            );
            ui.horizontal(|ui| {
                ui.label("長寬比");
                egui::ComboBox::from_id_salt("aspect")
                    .selected_text(self.cfg.aspect_ratio.clone())
                    .show_ui(ui, |ui| {
                        for a in ASPECT_RATIOS {
                            ui.selectable_value(&mut self.cfg.aspect_ratio, a.to_string(), *a);
                        }
                    });
                ui.label("解析度");
                egui::ComboBox::from_id_salt("isize")
                    .selected_text(self.cfg.image_size.clone())
                    .show_ui(ui, |ui| {
                        for s in IMAGE_SIZES {
                            ui.selectable_value(&mut self.cfg.image_size, s.to_string(), *s);
                        }
                    });
            });

            ui.separator();
            let mask_ok = self.mask_has_content();
            ui.checkbox(&mut self.ai_use_mask, "使用遮罩（只修改塗紅的區域）");
            if self.ai_use_mask {
                if !mask_ok {
                    ui.small("尚未塗抹遮罩：選左側「遮罩筆刷」在圖上塗抹；未塗抹時會修改整張圖。");
                }
                ui.checkbox(
                    &mut self.ai_composite,
                    "僅將遮罩區域合成回原圖（保證其他區域不變）",
                );
                if self.ai_composite {
                    ui.add(egui::Slider::new(&mut self.ai_feather, 0.0..=60.0).text("邊緣羽化 px"));
                }
            }
            ui.checkbox(&mut self.ai_keep_size, "結果縮放回原圖尺寸（比例相同時）");

            ui.separator();
            ui.horizontal(|ui| {
                ui.label(format!("參考圖片（{}/8）", self.ai_refs.len()));
                if ui.button("＋ 加入").clicked() {
                    self.add_reference_images(&ctx);
                }
                if !self.ai_refs.is_empty() && ui.button("全部移除").clicked() {
                    self.ai_refs.clear();
                }
            });
            let mut remove = None;
            ui.horizontal_wrapped(|ui| {
                for (i, r) in self.ai_refs.iter().enumerate() {
                    ui.vertical(|ui| {
                        let sz = r.tex.resolution_vec2();
                        let scale = 64.0 / sz.x.max(sz.y).max(1.0);
                        ui.image((r.tex.id(), sz * scale)).on_hover_text(&r.name);
                        if ui.small_button("移除").clicked() {
                            remove = Some(i);
                        }
                    });
                }
            });
            if let Some(i) = remove {
                self.ai_refs.remove(i);
            }

            ui.separator();
            let has = !self.history.is_empty();
            ui.add_enabled_ui(!busy, |ui| {
                let edit_btn = egui::Button::new(egui::RichText::new("AI 修改目前影像").size(16.0))
                    .min_size(egui::vec2(ui.available_width(), 34.0));
                if ui.add_enabled(has, edit_btn).clicked() {
                    self.run_ai_edit(&ctx, false);
                }
                let gen_btn = egui::Button::new("AI 生成新影像（只用提示詞＋參考圖）")
                    .min_size(egui::vec2(ui.available_width(), 28.0));
                if ui.add(gen_btn).clicked() {
                    self.run_ai_edit(&ctx, true);
                }
            });
            if !self.ai_last_text.is_empty() {
                ui.separator();
                ui.label("模型回覆：");
                egui::ScrollArea::vertical()
                    .id_salt("ai_text")
                    .max_height(140.0)
                    .show(ui, |ui| {
                        ui.label(&self.ai_last_text);
                    });
            }
            ui.separator();
            ui.small(
                "AI 生成的影像含 Google SynthID 隱形浮水印。每次呼叫會依 Google 計價產生費用。",
            );
        });
    }

    fn model_quick_select(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("模型");
            let current = self.cfg.model.clone();
            let shown = KNOWN_MODELS
                .iter()
                .find(|(id, _)| *id == current)
                .map(|(_, n)| n.to_string())
                .unwrap_or_else(|| current.clone());
            egui::ComboBox::from_id_salt("model_quick")
                .selected_text(shown)
                .width(220.0)
                .show_ui(ui, |ui| {
                    for (id, name) in KNOWN_MODELS {
                        if ui
                            .selectable_label(current == *id, format!("{name}  [{id}]"))
                            .clicked()
                        {
                            self.cfg.model = id.to_string();
                            self.custom_model = id.to_string();
                            let _ = self.cfg.save();
                        }
                    }
                });
        });
    }

    fn photo_canvas(&mut self, ui: &mut egui::Ui) {
        let avail = ui.available_rect_before_wrap();
        let resp = ui.allocate_rect(avail, Sense::click_and_drag());
        let painter = ui.painter_at(avail);
        painter.rect_filled(avail, 0.0, ui.visuals().extreme_bg_color);

        let Some(cur) = self.current() else {
            painter.text(
                avail.center(),
                egui::Align2::CENTER_CENTER,
                "拖曳圖片或影片到這裡\n或按 Ctrl+O 開啟、Ctrl+V 貼上\n\n也可以直接在右側用 AI 生成新影像",
                egui::FontId::proportional(20.0),
                ui.visuals().weak_text_color(),
            );
            return;
        };
        let (iw, ih) = (cur.width() as f32, cur.height() as f32);
        if self.fit_requested {
            self.zoom = ((avail.width() - 20.0) / iw)
                .min((avail.height() - 20.0) / ih)
                .clamp(0.01, 32.0);
            self.pan = Vec2::ZERO;
            self.fit_requested = false;
        }

        // 滾輪縮放（以游標為中心）
        if resp.hovered() {
            let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            let factor = if (pinch - 1.0).abs() > 1e-4 {
                pinch
            } else {
                (scroll * 0.0015).exp()
            };
            if (factor - 1.0).abs() > 1e-4 {
                if let Some(mp) = ui.input(|i| i.pointer.hover_pos()) {
                    let old = self.zoom;
                    let new = (old * factor).clamp(0.01, 32.0);
                    let center = avail.center() + self.pan;
                    let rel = mp - center;
                    self.pan += rel - rel * (new / old);
                    self.zoom = new;
                }
            }
        }
        let img_rect = Rect::from_center_size(
            avail.center() + self.pan,
            egui::vec2(iw * self.zoom, ih * self.zoom),
        );
        let to_img = |p: Pos2| -> (f32, f32) {
            (
                (p.x - img_rect.min.x) / self.zoom,
                (p.y - img_rect.min.y) / self.zoom,
            )
        };
        let to_screen = |x: f32, y: f32| -> Pos2 {
            Pos2::new(
                img_rect.min.x + x * self.zoom,
                img_rect.min.y + y * self.zoom,
            )
        };

        // 透明背景棋盤格
        let check = 12.0;
        let clip = img_rect.intersect(avail);
        if clip.is_positive() {
            painter.rect_filled(clip, 0.0, Color32::from_gray(200));
            let mut y = img_rect.min.y.max(avail.min.y - check);
            let start_y = img_rect.min.y + ((y - img_rect.min.y) / check).floor() * check;
            y = start_y;
            let mut row = ((start_y - img_rect.min.y) / check) as i32;
            while y < clip.max.y {
                let start_x =
                    img_rect.min.x + ((clip.min.x - img_rect.min.x) / check).floor() * check;
                let mut x = start_x;
                let mut col = ((start_x - img_rect.min.x) / check) as i32;
                while x < clip.max.x {
                    if (row + col) % 2 == 0 {
                        let r = Rect::from_min_size(Pos2::new(x, y), egui::vec2(check, check))
                            .intersect(clip);
                        painter.rect_filled(r, 0.0, Color32::from_gray(160));
                    }
                    x += check;
                    col += 1;
                }
                y += check;
                row += 1;
            }
        }

        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        let tex = if self.compare_original {
            self.original_tex.as_ref().or(self.display_tex.as_ref())
        } else {
            self.adj_preview_tex.as_ref().or(self.display_tex.as_ref())
        };
        if let Some(t) = tex {
            if self.compare_original {
                // 原圖尺寸可能與目前不同：依原圖比例置中顯示
                let ts = t.resolution_vec2();
                let s = (img_rect.width() / ts.x).min(img_rect.height() / ts.y);
                let r = Rect::from_center_size(img_rect.center(), ts * s);
                painter.image(t.id(), r, uv, Color32::WHITE);
            } else {
                painter.image(t.id(), img_rect, uv, Color32::WHITE);
            }
        }
        if !self.compare_original {
            if let Some(m) = &self.mask_tex {
                painter.image(m.id(), img_rect, uv, Color32::WHITE);
            }
        }
        if self.compare_original {
            painter.text(
                avail.min + egui::vec2(10.0, 10.0),
                egui::Align2::LEFT_TOP,
                "對照：原圖",
                egui::FontId::proportional(16.0),
                Color32::YELLOW,
            );
        }

        // 游標位置
        self.hover_img_pos = resp.hover_pos().and_then(|p| {
            let (x, y) = to_img(p);
            (x >= 0.0 && y >= 0.0 && x < iw && y < ih).then_some((x as u32, y as u32))
        });

        // 互動
        let middle_drag = ui.input(|i| i.pointer.middle_down());
        if resp.dragged() && (self.tool == Tool::Pan || middle_drag) {
            self.pan += resp.drag_delta();
        } else if self.tool == Tool::Crop && !self.compare_original {
            if resp.drag_started() {
                if let Some(p) = resp.interact_pointer_pos() {
                    self.drag_anchor = Some(p);
                }
            }
            if resp.dragged() {
                if let (Some(a), Some(p)) = (self.drag_anchor, resp.interact_pointer_pos()) {
                    let (ax, ay) = to_img(a);
                    let (bx, by) = to_img(p);
                    let cl = |v: f32, m: f32| v.clamp(0.0, m);
                    self.crop_sel = Some([
                        cl(ax.min(bx), iw),
                        cl(ay.min(by), ih),
                        cl(ax.max(bx), iw),
                        cl(ay.max(by), ih),
                    ]);
                }
            }
            if resp.drag_stopped() {
                self.drag_anchor = None;
            }
        } else if matches!(self.tool, Tool::MaskBrush | Tool::MaskErase) && !self.compare_original {
            let value = if self.tool == Tool::MaskBrush { 255 } else { 0 };
            if resp.dragged() || resp.clicked() {
                if let Some(p) = resp.interact_pointer_pos() {
                    let (x, y) = to_img(p);
                    let ms = self.mask_scale;
                    let cur_pt = (x * ms, y * ms);
                    let from = if resp.drag_started() || resp.clicked() {
                        cur_pt
                    } else {
                        self.last_paint.unwrap_or(cur_pt)
                    };
                    if let Some(m) = &mut self.mask {
                        imageops::paint_mask_line(m, from, cur_pt, self.brush_px * ms / 2.0, value);
                        self.mask_dirty = true;
                    }
                    self.last_paint = Some(cur_pt);
                }
            } else {
                self.last_paint = None;
            }
            if let Some(hp) = resp.hover_pos() {
                painter.circle_stroke(
                    hp,
                    self.brush_px * self.zoom / 2.0,
                    Stroke::new(1.5, Color32::WHITE),
                );
                painter.circle_stroke(
                    hp,
                    self.brush_px * self.zoom / 2.0 + 1.5,
                    Stroke::new(1.0, Color32::BLACK),
                );
            }
        }

        // 裁切框
        if let Some([x0, y0, x1, y1]) = self.crop_sel {
            let r = Rect::from_two_pos(to_screen(x0, y0), to_screen(x1, y1));
            let shade = Color32::from_black_alpha(140);
            painter.rect_filled(
                Rect::from_min_max(img_rect.min, Pos2::new(img_rect.max.x, r.min.y)),
                0.0,
                shade,
            );
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(img_rect.min.x, r.max.y), img_rect.max),
                0.0,
                shade,
            );
            painter.rect_filled(
                Rect::from_min_max(
                    Pos2::new(img_rect.min.x, r.min.y),
                    Pos2::new(r.min.x, r.max.y),
                ),
                0.0,
                shade,
            );
            painter.rect_filled(
                Rect::from_min_max(
                    Pos2::new(r.max.x, r.min.y),
                    Pos2::new(img_rect.max.x, r.max.y),
                ),
                0.0,
                shade,
            );
            painter.rect_stroke(
                r,
                0.0,
                Stroke::new(1.5, Color32::WHITE),
                StrokeKind::Outside,
            );
            for i in 1..3 {
                let fx = r.min.x + r.width() * i as f32 / 3.0;
                let fy = r.min.y + r.height() * i as f32 / 3.0;
                painter.line_segment(
                    [Pos2::new(fx, r.min.y), Pos2::new(fx, r.max.y)],
                    Stroke::new(0.5, Color32::from_white_alpha(120)),
                );
                painter.line_segment(
                    [Pos2::new(r.min.x, fy), Pos2::new(r.max.x, fy)],
                    Stroke::new(0.5, Color32::from_white_alpha(120)),
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // UI：影片模式
    // -----------------------------------------------------------------------

    fn video_left_panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let busy = self.busy();
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("影片剪輯");
            if ui.add_enabled(!busy, egui::Button::new("開啟影片…")).clicked() {
                self.open_dialog(&ctx);
            }
            let Some(info) = self.video.clone() else {
                ui.label("尚未開啟影片。");
                ui.separator();
                match video::find_tool(&self.cfg, "ffmpeg") {
                    Some(p) => ui.small(format!("ffmpeg：{}", p.display())),
                    None => ui.colored_label(Color32::from_rgb(230, 120, 90), "找不到 ffmpeg：請把 ffmpeg.exe / ffprobe.exe 放在程式同資料夾，或在設定中指定。"),
                };
                return;
            };
            ui.small(info.path.display().to_string());
            ui.label(format!("視訊 {}  {}×{}  {:.2}fps", info.vcodec, info.width, info.height, info.fps));
            ui.label(if info.has_audio { format!("音訊 {}", info.acodec) } else { "無音軌".into() });
            ui.separator();
            let e = &mut self.vedit;
            ui.label(format!("區間：{} → {}（{:.2} 秒）", fmt_time(e.start), fmt_time(e.end), (e.end - e.start).max(0.0)));
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut e.start).range(0.0..=info.duration).speed(0.05).prefix("起 ").suffix(" s"));
                ui.add(egui::DragValue::new(&mut e.end).range(0.0..=info.duration).speed(0.05).prefix("終 ").suffix(" s"));
            });
            ui.checkbox(&mut e.stream_copy, "不重新編碼（最快、無損；僅能剪輯，切點對齊關鍵影格）");
            ui.add_enabled_ui(!e.stream_copy, |ui| {
                egui::CollapsingHeader::new("畫面").default_open(true).show(ui, |ui| {
                    ui.add(egui::Slider::new(&mut e.brightness, -1.0..=1.0).text("亮度"));
                    ui.add(egui::Slider::new(&mut e.contrast, 0.0..=2.0).text("對比"));
                    ui.add(egui::Slider::new(&mut e.saturation, 0.0..=3.0).text("飽和度"));
                    ui.add(egui::Slider::new(&mut e.gamma, 0.1..=3.0).text("Gamma"));
                    ui.horizontal(|ui| {
                        ui.label("旋轉");
                        for r in [0u32, 90, 180, 270] {
                            ui.selectable_value(&mut e.rotate, r, format!("{r}°"));
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut e.flip_h, "水平翻轉");
                        ui.checkbox(&mut e.flip_v, "垂直翻轉");
                    });
                    ui.horizontal(|ui| {
                        ui.label("輸出高度");
                        egui::ComboBox::from_id_salt("vscale")
                            .selected_text(if e.scale_height == 0 { "原始".to_string() } else { format!("{}p", e.scale_height) })
                            .show_ui(ui, |ui| {
                                for h in [0u32, 2160, 1440, 1080, 720, 540, 480, 360] {
                                    ui.selectable_value(&mut e.scale_height, h, if h == 0 { "原始".to_string() } else { format!("{h}p") });
                                }
                            });
                    });
                    ui.add(egui::Slider::new(&mut e.speed, 0.25..=4.0).logarithmic(true).text("速度 ×"));
                });
                egui::CollapsingHeader::new("輸出").default_open(true).show(ui, |ui| {
                    egui::ComboBox::from_id_salt("vfmt").selected_text(e.format.label()).show_ui(ui, |ui| {
                        for f in OutputFormat::ALL {
                            ui.selectable_value(&mut e.format, f, f.label());
                        }
                    });
                    if matches!(e.format, OutputFormat::Mp4 | OutputFormat::WebM) {
                        ui.add(egui::Slider::new(&mut e.crf, 14..=40).text("CRF（越小越清晰）"));
                    }
                    if e.format == OutputFormat::Gif {
                        ui.add(egui::Slider::new(&mut e.gif_fps, 1..=30).text("GIF fps"));
                    }
                });
            });
            ui.checkbox(&mut e.mute, "移除音訊");
            if e.stream_copy && e.has_filters() {
                ui.colored_label(Color32::from_rgb(230, 180, 60), "「不重新編碼」模式會忽略畫面調整，匯出時將提示錯誤。");
            }
            ui.separator();
            ui.add_enabled_ui(!busy, |ui| {
                if ui.button("以 ffplay 預覽區間（含調整）").clicked() {
                    self.preview_with_ffplay();
                }
                if ui.add(egui::Button::new(egui::RichText::new("匯出").size(16.0)).min_size(egui::vec2(ui.available_width(), 32.0))).clicked() {
                    self.export_video(&ctx);
                }
                if ui.button("擷取目前畫面到照片編輯（原解析度）").clicked() {
                    self.grab_frame_to_photo(&ctx);
                }
            });
        });
    }

    fn video_ai_panel(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy();
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("AI 影片風格化");
            ui.small("流程：依「AI fps」抽影格 → 逐張送 Gemini → 合成影片並保留原音軌。適合 3~15 秒短片段。");
            self.model_quick_select(ui);
            let Some(info) = self.video.clone() else {
                ui.label("請先開啟影片。");
                return;
            };
            ui.horizontal(|ui| {
                ui.label("範本");
                let prev = self.ai_video_preset;
                egui::ComboBox::from_id_salt("video_preset")
                    .selected_text(VIDEO_PRESETS[self.ai_video_preset].0)
                    .show_ui(ui, |ui| {
                        for (i, (n, _)) in VIDEO_PRESETS.iter().enumerate() {
                            ui.selectable_value(&mut self.ai_video_preset, i, *n);
                        }
                    });
                if prev != self.ai_video_preset && self.ai_video_preset > 0 {
                    self.ai_video.prompt = VIDEO_PRESETS[self.ai_video_preset].1.to_string();
                }
            });
            ui.add(egui::TextEdit::multiline(&mut self.ai_video.prompt).desired_rows(5).desired_width(f32::INFINITY).hint_text("例如：把畫面改成手繪動畫風格"));
            let j = &mut self.ai_video;
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut j.start).range(0.0..=info.duration).speed(0.05).prefix("起 ").suffix(" s"));
                ui.add(egui::DragValue::new(&mut j.end).range(0.0..=info.duration).speed(0.05).prefix("終 ").suffix(" s"));
            });
            ui.horizontal(|ui| {
                if ui.small_button("用剪輯區間").clicked() {
                    j.start = self.vedit.start;
                    j.end = self.vedit.end;
                }
            });
            ui.add(egui::Slider::new(&mut j.ai_fps, 0.5..=12.0).text("AI fps（每秒處理張數）"));
            ui.checkbox(&mut j.use_style_reference, "以第一張結果作為風格參考（提升一致性）");
            ui.checkbox(&mut j.keep_audio, "保留原音軌");
            ui.add(egui::Slider::new(&mut j.crf, 14..=35).text("CRF"));
            let n = video::estimate_ai_frames(j);
            let over = n > self.cfg.ai_video_max_frames;
            ui.label(format!("預估 API 呼叫：{n} 次（上限 {}）", self.cfg.ai_video_max_frames));
            if over {
                ui.colored_label(Color32::from_rgb(230, 120, 90), "超過上限：請縮短區間或降低 AI fps，或在設定中提高上限。");
            }
            ui.small("注意：逐格生成的畫面可能有閃爍；低 fps（2~6）會呈現「定格動畫」效果。");
            if ui
                .add_enabled(!busy && !over, egui::Button::new(egui::RichText::new("開始 AI 影片處理").size(16.0)).min_size(egui::vec2(ui.available_width(), 32.0)))
                .clicked()
            {
                self.prepare_ai_video();
            }
        });
    }

    fn video_canvas(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(info) = self.video.clone() else {
            let r = ui.available_rect_before_wrap();
            ui.painter().text(
                r.center(),
                egui::Align2::CENTER_CENTER,
                "拖曳影片到這裡，或按「開啟影片…」",
                egui::FontId::proportional(20.0),
                ui.visuals().weak_text_color(),
            );
            return;
        };
        let controls_h = 90.0;
        let avail = ui.available_rect_before_wrap();
        let view = Rect::from_min_max(avail.min, Pos2::new(avail.max.x, avail.max.y - controls_h));
        ui.painter().rect_filled(view, 0.0, Color32::BLACK);
        if let Some(t) = &self.video_frame_tex {
            let s = t.resolution_vec2();
            let k = (view.width() / s.x).min(view.height() / s.y);
            let r = Rect::from_center_size(view.center(), s * k);
            ui.painter().image(
                t.id(),
                r,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        if self.frame_rx.is_some() {
            ui.painter().text(
                view.right_top() + egui::vec2(-10.0, 10.0),
                egui::Align2::RIGHT_TOP,
                "載入畫面…",
                egui::FontId::proportional(14.0),
                Color32::LIGHT_GRAY,
            );
        }
        // 時間軸上標示剪輯區間
        ui.allocate_rect(view, Sense::hover());
        ui.add_space(6.0);
        let dur = info.duration.max(0.001);
        let mut t = self.video_t;
        ui.spacing_mut().slider_width = (ui.available_width() - 140.0).max(100.0);
        let slider = ui.add(
            egui::Slider::new(&mut t, 0.0..=dur)
                .show_value(false)
                .trailing_fill(true),
        );
        {
            let r = slider.rect;
            let x0 = r.min.x + (self.vedit.start / dur) as f32 * r.width();
            let x1 = r.min.x + (self.vedit.end / dur) as f32 * r.width();
            ui.painter().rect_filled(
                Rect::from_min_max(
                    Pos2::new(x0, r.max.y + 1.0),
                    Pos2::new(x1.max(x0 + 1.0), r.max.y + 5.0),
                ),
                0.0,
                Color32::from_rgb(250, 200, 60),
            );
        }
        let step = 1.0 / info.fps.max(1.0);
        ui.horizontal(|ui| {
            if ui.button("-1 秒").clicked() {
                t -= 1.0;
            }
            if ui.button("-1 格").clicked() {
                t -= step;
            }
            if ui.button("+1 格").clicked() {
                t += step;
            }
            if ui.button("+1 秒").clicked() {
                t += 1.0;
            }
            ui.label(format!(
                "{} / {}",
                fmt_time(t.clamp(0.0, dur)),
                fmt_time(dur)
            ));
            ui.separator();
            if ui.button("設為起點").clicked() {
                self.vedit.start = t.clamp(0.0, dur);
                if self.vedit.end <= self.vedit.start {
                    self.vedit.end = dur;
                }
            }
            if ui.button("設為終點").clicked() {
                self.vedit.end = t.clamp(0.0, dur);
                if self.vedit.start >= self.vedit.end {
                    self.vedit.start = 0.0;
                }
            }
        });
        let t = t.clamp(0.0, dur);
        if (t - self.video_t).abs() > 1e-6 {
            self.video_t = t;
            self.request_frame(&ctx, t);
        }
    }

    // -----------------------------------------------------------------------
    // 對話框
    // -----------------------------------------------------------------------

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let mut open = true;
        let busy = self.busy();
        egui::Window::new("設定").open(&mut open).resizable(true).default_width(560.0).show(ctx, |ui| {
            egui::ScrollArea::vertical().max_height(620.0).show(ui, |ui| {
                ui.heading("Gemini API");
                match self.cfg.api_key() {
                    Some((_, src)) => ui.colored_label(Color32::from_rgb(90, 200, 120), format!("目前金鑰來源：{src}")),
                    None => ui.colored_label(Color32::from_rgb(230, 120, 90), "尚未設定金鑰"),
                };
                ui.horizontal(|ui| {
                    ui.label("API Key");
                    ui.add(egui::TextEdit::singleline(&mut self.settings_key_input).password(true).desired_width(300.0).hint_text("AIza…（貼上後按儲存）"));
                });
                ui.horizontal(|ui| {
                    if ui.button("儲存金鑰").clicked() {
                        match self.cfg.set_api_key(&self.settings_key_input) {
                            Ok(()) => match self.cfg.save() {
                                Ok(()) => {
                                    self.settings_key_input.clear();
                                    self.settings_msg = if config::key_storage_is_encrypted() {
                                        "已以 Windows DPAPI 加密儲存（僅目前 Windows 帳號可解密）".into()
                                    } else {
                                        "已儲存（此平台未加密，檔案權限 600）".into()
                                    };
                                }
                                Err(e) => self.settings_msg = format!("儲存失敗：{e:#}"),
                            },
                            Err(e) => self.settings_msg = e.to_string(),
                        }
                    }
                    if ui.add_enabled(self.cfg.has_stored_key(), egui::Button::new("清除已存金鑰")).clicked() {
                        self.cfg.api_key_protected.clear();
                        let _ = self.cfg.save();
                        self.settings_msg = "已清除".into();
                    }
                    if ui.add_enabled(!busy, egui::Button::new("測試連線")).clicked() {
                        match GeminiClient::from_config(&self.cfg) {
                            Ok(c) => {
                                self.settings_msg = "測試中…".into();
                                self.spawn_job(ctx, "測試連線", move |_, _| JobOutput::ConnTest(c.test_connection().map_err(|e| e.to_string())));
                            }
                            Err(e) => self.settings_msg = format!("失敗：{e}"),
                        }
                    }
                });
                ui.hyperlink_to("取得 API Key（Google AI Studio）", "https://aistudio.google.com/apikey");
                if !self.settings_msg.is_empty() {
                    ui.label(&self.settings_msg);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("模型 ID");
                    ui.add(egui::TextEdit::singleline(&mut self.custom_model).desired_width(260.0));
                    if ui.button("套用").clicked() && !self.custom_model.trim().is_empty() {
                        self.cfg.model = self.custom_model.trim().to_string();
                    }
                });
                ui.small("可直接輸入未來新模型 ID（例如 Google 發布新版 Nano Banana 時），不需更新程式。");
                ui.horizontal_wrapped(|ui| {
                    for (id, name) in KNOWN_MODELS {
                        if ui.selectable_label(self.cfg.model == *id, *name).on_hover_text(*id).clicked() {
                            self.cfg.model = id.to_string();
                            self.custom_model = id.to_string();
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("呼叫方式");
                    for b in [ApiBackend::Interactions, ApiBackend::GenerateContent] {
                        ui.selectable_value(&mut self.cfg.backend, b, b.label());
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("API 位址");
                    ui.add(egui::TextEdit::singleline(&mut self.cfg.api_base).desired_width(320.0));
                });
                ui.horizontal(|ui| {
                    ui.label("Api-Revision");
                    ui.add(egui::TextEdit::singleline(&mut self.cfg.api_revision).desired_width(140.0));
                });
                ui.add(egui::Slider::new(&mut self.cfg.max_upload_side, 512..=4096).text("上傳長邊上限 px"));
                ui.add(egui::Slider::new(&mut self.cfg.request_timeout_secs, 30..=900).text("逾時（秒）"));
                ui.add(egui::Slider::new(&mut self.cfg.max_retries, 0..=6).text("自動重試次數"));
                ui.horizontal(|ui| {
                    ui.label("HTTPS Proxy");
                    ui.add(egui::TextEdit::singleline(&mut self.cfg.https_proxy).desired_width(300.0).hint_text("留空＝使用環境變數；例 http://proxy.company:8080"));
                });

                ui.separator();
                ui.heading("影片 / ffmpeg");
                ui.horizontal(|ui| {
                    ui.label("ffmpeg 路徑");
                    ui.add(egui::TextEdit::singleline(&mut self.cfg.ffmpeg_path).desired_width(300.0).hint_text("留空＝自動尋找"));
                    if ui.button("瀏覽…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().set_title("選擇 ffmpeg 執行檔").pick_file() {
                            self.cfg.ffmpeg_path = p.display().to_string();
                        }
                    }
                });
                match video::ffmpeg_version(&self.cfg) {
                    Ok(v) => ui.small(format!("已找到：{v}")),
                    Err(_) => ui.colored_label(Color32::from_rgb(230, 120, 90), "找不到 ffmpeg（影片功能無法使用，照片功能不受影響）"),
                };
                ui.add(egui::Slider::new(&mut self.cfg.ai_video_max_frames, 1..=2000).logarithmic(true).text("AI 影片影格上限（費用保護）"));

                ui.separator();
                ui.heading("一般");
                ui.add(egui::Slider::new(&mut self.cfg.history_limit_mb, 256..=16384).logarithmic(true).text("歷史紀錄記憶體上限 MB"));
                ui.add(egui::Slider::new(&mut self.cfg.history_max_steps, 5..=300).text("歷史紀錄步數上限"));
                ui.horizontal(|ui| {
                    ui.label("介面字型");
                    ui.add(egui::TextEdit::singleline(&mut self.cfg.ui_font_path).desired_width(300.0).hint_text("留空＝自動（微軟正黑體）"));
                });
                ui.small(match &self.font_loaded {
                    Some(p) => format!("目前字型：{}（變更字型需重新啟動）", p.display()),
                    None => "未載入中文字型".into(),
                });
                ui.small(format!("設定檔：{}{}", config::config_path().display(), if config::is_portable() { "（可攜模式）" } else { "" }));
            });
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("儲存設定").clicked() {
                    self.history.set_limits(self.cfg.history_limit_mb * 1024 * 1024, self.cfg.history_max_steps);
                    match self.cfg.save() {
                        Ok(()) => self.settings_msg = "設定已儲存".into(),
                        Err(e) => self.settings_msg = format!("儲存失敗：{e:#}"),
                    }
                }
                if ui.button("還原預設值（保留金鑰）").clicked() {
                    let key = std::mem::take(&mut self.cfg.api_key_protected);
                    self.cfg = AppConfig { api_key_protected: key, ..AppConfig::default() };
                    self.custom_model = self.cfg.model.clone();
                    self.settings_msg = "已還原預設值，按「儲存設定」生效".into();
                }
            });
        });
        if !open {
            self.settings_open = false;
            let _ = self.cfg.save();
        }
    }

    fn resize_window(&mut self, ctx: &egui::Context) {
        if !self.resize_open {
            return;
        }
        let Some(cur) = self.current() else {
            self.resize_open = false;
            return;
        };
        let (ow, oh) = cur.dimensions();
        let mut open = true;
        let mut apply = false;
        egui::Window::new("縮放尺寸")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(format!("目前：{ow}×{oh}"));
                let max = imageops::MAX_DIMENSION;
                let w_changed = ui
                    .horizontal(|ui| {
                        ui.label("寬");
                        ui.add(egui::DragValue::new(&mut self.resize_w).range(1..=max))
                            .changed()
                    })
                    .inner;
                let h_changed = ui
                    .horizontal(|ui| {
                        ui.label("高");
                        ui.add(egui::DragValue::new(&mut self.resize_h).range(1..=max))
                            .changed()
                    })
                    .inner;
                ui.checkbox(&mut self.resize_lock, "鎖定長寬比");
                if self.resize_lock {
                    if w_changed {
                        self.resize_h = ((self.resize_w as f64 * oh as f64 / ow as f64).round()
                            as u32)
                            .clamp(1, max);
                    } else if h_changed {
                        self.resize_w = ((self.resize_h as f64 * ow as f64 / oh as f64).round()
                            as u32)
                            .clamp(1, max);
                    }
                }
                ui.horizontal(|ui| {
                    for pct in [25u32, 50, 75, 150, 200] {
                        if ui.small_button(format!("{pct}%")).clicked() {
                            self.resize_w = (ow * pct / 100).clamp(1, max);
                            self.resize_h = (oh * pct / 100).clamp(1, max);
                        }
                    }
                });
                let mb = self.resize_w as u64 * self.resize_h as u64 * 4 / 1024 / 1024;
                ui.small(format!("結果約佔記憶體 {mb} MB"));
                if ui.button("套用（Lanczos3）").clicked() {
                    apply = true;
                }
            });
        if apply {
            self.resize_open = false;
            let (w, h) = (self.resize_w, self.resize_h);
            if (w, h) != (ow, oh) {
                self.run_transform(ctx, Transform::Resize(w, h));
            }
        }
        if !open {
            self.resize_open = false;
        }
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        if !self.about_open {
            return;
        }
        egui::Window::new("關於")
            .open(&mut self.about_open)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.heading(format!("AI Media Studio {}", env!("CARGO_PKG_VERSION")));
                ui.label("以 Rust + egui 開發的 AI 影音照片編輯器。");
                ui.label("AI 由 Google Gemini Nano Banana 系列圖像模型提供。");
                ui.label("影片處理使用外部 ffmpeg（需自行放置，LGPL/GPL 授權）。");
                ui.separator();
                ui.small(format!("資料夾：{}", config::data_dir().display()));
                ui.small(format!("日誌：{}", config::log_dir().display()));
            });
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(c) = &self.confirm else { return };
        let (title, body) = match c {
            Confirm::DiscardAndOpen(p) => ("尚未儲存", format!("目前影像有未儲存的變更。\n確定要放棄並開啟「{}」？", p.display())),
            Confirm::DiscardAndExit => (
                "確定結束？",
                if self.busy() { "有工作正在執行中，結束會中斷工作。".to_string() } else { "目前影像有未儲存的變更，結束後將遺失。".to_string() },
            ),
            Confirm::RunAiVideo { frames, out } => (
                "確認 AI 影片處理",
                format!("將呼叫 Gemini（{}）共 {frames} 次。\n費用依 Google 計價，可能需要數分鐘。\n輸出：{}\n\n確定開始？", self.cfg.model, out.display()),
            ),
        };
        let mut decision: Option<bool> = None;
        egui::Modal::new(egui::Id::unique("confirm_modal")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(title);
            ui.label(body);
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("確定").clicked() {
                    decision = Some(true);
                }
                if ui.button("取消").clicked() {
                    decision = Some(false);
                }
            });
        });
        if let Some(yes) = decision {
            let c = self.confirm.take().expect("checked");
            if yes {
                match c {
                    Confirm::DiscardAndOpen(p) => {
                        self.dirty = false;
                        self.open_path(ctx, p);
                    }
                    Confirm::DiscardAndExit => {
                        if let Some(j) = &self.job {
                            j.cancel.store(true, Ordering::Relaxed);
                        }
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Confirm::RunAiVideo { out, .. } => self.run_ai_video(ctx, out),
                }
            }
        }
    }

    fn toasts_ui(&mut self, ctx: &egui::Context) {
        self.toasts.retain(|(_, t, k)| {
            t.elapsed() < Duration::from_secs(if *k == ToastKind::Error { 10 } else { 4 })
        });
        if self.toasts.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -40.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let mut close = None;
                for (i, (msg, _, kind)) in self.toasts.iter().enumerate() {
                    let fill = match kind {
                        ToastKind::Info => Color32::from_rgb(40, 70, 110),
                        ToastKind::Error => Color32::from_rgb(130, 40, 40),
                    };
                    egui::Frame::new()
                        .fill(fill)
                        .corner_radius(6.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.set_max_width(420.0);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(msg).color(Color32::WHITE));
                                if ui.small_button("x").clicked() {
                                    close = Some(i);
                                }
                            });
                        });
                    ui.add_space(4.0);
                }
                if let Some(i) = close {
                    self.toasts.remove(i);
                }
            });
    }
}

fn open_folder(p: &Path) {
    let _ = std::fs::create_dir_all(p);
    #[cfg(windows)]
    let r = std::process::Command::new("explorer").arg(p).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(p).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(p).spawn();
    if let Err(e) = r {
        log::warn!("無法開啟資料夾 {}：{e}", p.display());
    }
}

impl eframe::App for MediaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_job(&ctx);
        self.poll_frame(&ctx);
        self.handle_close(&ctx);
        self.handle_dropped_files(&ctx);
        self.handle_shortcuts(&ctx);
        if self.mode == Mode::Photo {
            self.ensure_textures(&ctx);
        }

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        match self.mode {
            Mode::Photo => {
                egui::Panel::left("photo_tools")
                    .resizable(true)
                    .default_size(300.0)
                    .show(ui, |ui| self.photo_left_panel(ui));
                egui::Panel::right("photo_ai")
                    .resizable(true)
                    .default_size(360.0)
                    .show(ui, |ui| self.ai_panel(ui));
                egui::CentralPanel::no_frame().show(ui, |ui| self.photo_canvas(ui));
            }
            Mode::Video => {
                egui::Panel::left("video_tools")
                    .resizable(true)
                    .default_size(320.0)
                    .show(ui, |ui| self.video_left_panel(ui));
                egui::Panel::right("video_ai")
                    .resizable(true)
                    .default_size(340.0)
                    .show(ui, |ui| self.video_ai_panel(ui));
                egui::CentralPanel::default().show(ui, |ui| self.video_canvas(ui));
            }
        }

        self.settings_window(&ctx);
        self.resize_window(&ctx);
        self.about_window(&ctx);
        self.confirm_dialog(&ctx);
        self.toasts_ui(&ctx);
    }

    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        if let Err(e) = self.cfg.save() {
            log::warn!("自動儲存設定失敗：{e:#}");
        }
    }
}
