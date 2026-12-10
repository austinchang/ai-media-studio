//! 影片處理：以外部 ffmpeg / ffprobe 執行（不內嵌編解碼器，避免授權與體積問題）。
//!
//! 功能：
//! - 讀取影片資訊（ffprobe JSON）
//! - 擷取任意時間點畫面（預覽 / 送進照片編輯器）
//! - 匯出：剪輯區間、縮放、旋轉/翻轉、亮度/對比/飽和度/Gamma、變速、靜音、
//!   輸出 MP4(H.264) / WebM(VP9) / GIF / MP3（僅音訊）
//! - AI 影片風格化：依指定 fps 抽影格 → 逐張送 Gemini → 重新合成並保留原音軌
//!
//! 所有子程序在 Windows 上以 CREATE_NO_WINDOW 執行，不會跳出黑色主控台視窗；
//! 可隨時取消（kill 子程序）。

use crate::config::{exe_dir, AppConfig};
use crate::gemini::{EditRequest, GeminiClient, GeminiError};
use anyhow::{anyhow, bail, Context, Result};
use image::RgbaImage;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct VideoInfo {
    pub path: PathBuf,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub vcodec: String,
    pub has_audio: bool,
    pub acodec: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Mp4,
    WebM,
    Gif,
    Mp3,
}

impl OutputFormat {
    pub const ALL: [OutputFormat; 4] = [Self::Mp4, Self::WebM, Self::Gif, Self::Mp3];
    pub fn label(&self) -> &'static str {
        match self {
            Self::Mp4 => "MP4（H.264 + AAC）",
            Self::WebM => "WebM（VP9 + Opus）",
            Self::Gif => "GIF 動畫",
            Self::Mp3 => "MP3（僅音訊）",
        }
    }
    pub fn ext(&self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::WebM => "webm",
            Self::Gif => "gif",
            Self::Mp3 => "mp3",
        }
    }
}

/// 影片編輯參數。
#[derive(Debug, Clone)]
pub struct VideoEdit {
    pub start: f64,
    pub end: f64,
    /// 不重新編碼（最快、無損，但僅能在關鍵影格切割，且不可套用任何濾鏡）
    pub stream_copy: bool,
    /// 0 = 原尺寸；否則為輸出高度（寬度等比例、自動取偶數）
    pub scale_height: u32,
    /// 0 / 90 / 180 / 270（順時針）
    pub rotate: u32,
    pub flip_h: bool,
    pub flip_v: bool,
    /// -1.0 ~ 1.0
    pub brightness: f32,
    /// 0.0 ~ 2.0（1 = 不變）
    pub contrast: f32,
    /// 0.0 ~ 3.0（1 = 不變）
    pub saturation: f32,
    /// 0.1 ~ 3.0（1 = 不變）
    pub gamma: f32,
    /// 0.25 ~ 4.0（1 = 不變）
    pub speed: f32,
    pub mute: bool,
    /// x264/VP9 CRF，數字越小畫質越好（18~28 常用）
    pub crf: u32,
    pub format: OutputFormat,
    /// GIF 專用 fps
    pub gif_fps: u32,
}

impl Default for VideoEdit {
    fn default() -> Self {
        Self {
            start: 0.0,
            end: 0.0,
            stream_copy: false,
            scale_height: 0,
            rotate: 0,
            flip_h: false,
            flip_v: false,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            speed: 1.0,
            mute: false,
            crf: 20,
            format: OutputFormat::Mp4,
            gif_fps: 12,
        }
    }
}

impl VideoEdit {
    pub fn has_filters(&self) -> bool {
        self.scale_height != 0
            || self.rotate != 0
            || self.flip_h
            || self.flip_v
            || self.brightness != 0.0
            || (self.contrast - 1.0).abs() > 1e-3
            || (self.saturation - 1.0).abs() > 1e-3
            || (self.gamma - 1.0).abs() > 1e-3
            || (self.speed - 1.0).abs() > 1e-3
    }
}

/// 背景工作進度（UI 輪詢）。
#[derive(Default)]
pub struct Progress {
    pub fraction: f32,
    pub message: String,
}

pub type SharedProgress = Arc<Mutex<Progress>>;

fn set_progress(p: &SharedProgress, f: f32, msg: impl Into<String>) {
    if let Ok(mut g) = p.lock() {
        g.fraction = f.clamp(0.0, 1.0);
        g.message = msg.into();
    }
}

// ---------------------------------------------------------------------------
// 執行檔尋找與子程序
// ---------------------------------------------------------------------------

fn exe_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

/// 尋找 ffmpeg / ffprobe：設定值 → EXE 同目錄 → EXE\ffmpeg\bin → PATH。
pub fn find_tool(cfg: &AppConfig, base: &str) -> Option<PathBuf> {
    let name = exe_name(base);
    let configured = cfg.ffmpeg_path.trim();
    if !configured.is_empty() {
        let p = PathBuf::from(configured);
        // 使用者可能填 ffmpeg.exe 或其所在資料夾
        let dir = if p.is_dir() {
            p
        } else {
            p.parent().map(Path::to_path_buf).unwrap_or_default()
        };
        let cand = dir.join(&name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    for cand in [
        exe_dir().join(&name),
        exe_dir().join("ffmpeg").join("bin").join(&name),
    ] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(&name))
        .find(|p| p.is_file())
}

fn command(exe: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

pub fn ffmpeg_version(cfg: &AppConfig) -> Result<String> {
    let exe = find_tool(cfg, "ffmpeg").ok_or_else(|| anyhow!("找不到 ffmpeg"))?;
    let out = command(&exe).arg("-version").output()?;
    let s = String::from_utf8_lossy(&out.stdout);
    Ok(s.lines().next().unwrap_or("").to_string())
}

// ---------------------------------------------------------------------------
// 讀取資訊與擷取畫面
// ---------------------------------------------------------------------------

fn parse_rate(s: &str) -> f64 {
    let mut it = s.split('/');
    let n: f64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    let d: f64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(1.0);
    if d == 0.0 {
        0.0
    } else {
        n / d
    }
}

pub fn parse_probe_json(path: &Path, v: &Value) -> Result<VideoInfo> {
    let streams = v
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("ffprobe 輸出沒有 streams"))?;
    let vs = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"))
        .ok_or_else(|| anyhow!("檔案中沒有視訊串流"))?;
    let audio = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"));
    let num = |x: Option<&Value>| -> f64 {
        x.and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0.0)
    };
    let mut duration = num(v.pointer("/format/duration"));
    if duration <= 0.0 {
        duration = num(vs.get("duration"));
    }
    let mut fps = parse_rate(
        vs.get("avg_frame_rate")
            .and_then(Value::as_str)
            .unwrap_or("0/1"),
    );
    if !(fps > 0.0 && fps < 1000.0) {
        fps = parse_rate(
            vs.get("r_frame_rate")
                .and_then(Value::as_str)
                .unwrap_or("0/1"),
        );
    }
    if !(fps > 0.0 && fps < 1000.0) {
        fps = 30.0;
    }
    // 手機影片常有 rotate 旁資訊（side_data / tags），顯示尺寸要對調
    let mut w = num(vs.get("width")) as u32;
    let mut h = num(vs.get("height")) as u32;
    let rot_tag = vs
        .pointer("/tags/rotate")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<i32>().ok());
    let rot_side = vs
        .get("side_data_list")
        .and_then(Value::as_array)
        .and_then(|a| {
            a.iter()
                .find_map(|sd| sd.get("rotation").and_then(Value::as_f64))
        })
        .map(|r| r as i32);
    if let Some(r) = rot_tag.or(rot_side) {
        if r.rem_euclid(180) == 90 {
            std::mem::swap(&mut w, &mut h);
        }
    }
    Ok(VideoInfo {
        path: path.to_path_buf(),
        duration: duration.max(0.0),
        width: w,
        height: h,
        fps,
        vcodec: vs
            .get("codec_name")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string(),
        has_audio: audio.is_some(),
        acodec: audio
            .and_then(|a| a.get("codec_name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        size_bytes: num(v.pointer("/format/size")) as u64,
    })
}

pub fn probe(cfg: &AppConfig, path: &Path) -> Result<VideoInfo> {
    let exe = find_tool(cfg, "ffprobe").ok_or_else(|| {
        anyhow!(
            "找不到 ffprobe：請將 ffmpeg.exe 與 ffprobe.exe 放在程式同資料夾，或於設定中指定路徑"
        )
    })?;
    let out = command(&exe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .context("無法執行 ffprobe")?;
    if !out.status.success() {
        bail!(
            "ffprobe 失敗：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let v: Value = serde_json::from_slice(&out.stdout).context("ffprobe 輸出格式錯誤")?;
    parse_probe_json(path, &v)
}

/// 擷取指定秒數的畫面（PNG 經由 stdout 傳回，不產生暫存檔）。
pub fn extract_frame(cfg: &AppConfig, path: &Path, t: f64, max_height: u32) -> Result<RgbaImage> {
    let exe = find_tool(cfg, "ffmpeg").ok_or_else(|| anyhow!("找不到 ffmpeg"))?;
    let mut cmd = command(&exe);
    cmd.args(["-hide_banner", "-loglevel", "error", "-ss"])
        .arg(format!("{:.3}", t.max(0.0)))
        .arg("-i")
        .arg(path)
        .args(["-frames:v", "1"]);
    if max_height > 0 {
        cmd.arg("-vf")
            .arg(format!("scale=-2:'min({max_height},ih)'"));
    }
    cmd.args(["-f", "image2pipe", "-vcodec", "png", "pipe:1"]);
    let out = cmd.output().context("無法執行 ffmpeg")?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!(
            "擷取畫面失敗：{}",
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .lines()
                .last()
                .unwrap_or("未知錯誤")
        );
    }
    Ok(image::load_from_memory(&out.stdout)
        .context("畫面解碼失敗")?
        .to_rgba8())
}

// ---------------------------------------------------------------------------
// 匯出
// ---------------------------------------------------------------------------

fn atempo_chain(speed: f32) -> String {
    // atempo 單級範圍 0.5~2.0，超出時串接多級
    let mut s = speed as f64;
    let mut parts = Vec::new();
    while s > 2.0 {
        parts.push("atempo=2.0".to_string());
        s /= 2.0;
    }
    while s < 0.5 {
        parts.push("atempo=0.5".to_string());
        s /= 0.5;
    }
    parts.push(format!("atempo={s:.6}"));
    parts.join(",")
}

/// 建立 ffmpeg 視訊濾鏡字串（不含 GIF 調色盤部分）。
pub fn video_filter_chain(e: &VideoEdit) -> Vec<String> {
    let mut vf = Vec::new();
    match e.rotate {
        90 => vf.push("transpose=1".to_string()),
        180 => vf.push("transpose=1,transpose=1".to_string()),
        270 => vf.push("transpose=2".to_string()),
        _ => {}
    }
    if e.flip_h {
        vf.push("hflip".into());
    }
    if e.flip_v {
        vf.push("vflip".into());
    }
    if e.brightness != 0.0
        || (e.contrast - 1.0).abs() > 1e-3
        || (e.saturation - 1.0).abs() > 1e-3
        || (e.gamma - 1.0).abs() > 1e-3
    {
        vf.push(format!(
            "eq=brightness={:.3}:contrast={:.3}:saturation={:.3}:gamma={:.3}",
            e.brightness.clamp(-1.0, 1.0),
            e.contrast.clamp(0.0, 2.0),
            e.saturation.clamp(0.0, 3.0),
            e.gamma.clamp(0.1, 3.0)
        ));
    }
    if e.scale_height > 0 {
        vf.push(format!("scale=-2:{}", e.scale_height & !1));
    }
    if (e.speed - 1.0).abs() > 1e-3 {
        vf.push(format!("setpts=PTS/{:.6}", e.speed.clamp(0.25, 4.0)));
    }
    vf
}

/// 產生完整 ffmpeg 參數（不含執行檔本身）。拆出來以便單元測試。
pub fn build_export_args(info: &VideoInfo, e: &VideoEdit, out: &Path) -> Result<Vec<String>> {
    let start = e.start.clamp(0.0, info.duration.max(0.0));
    let end = if e.end <= 0.0 || e.end > info.duration {
        info.duration
    } else {
        e.end
    };
    if end - start < 0.05 {
        bail!("剪輯區間太短（起點必須早於終點）");
    }
    if e.stream_copy && e.has_filters() {
        bail!("「不重新編碼」模式無法套用任何濾鏡/縮放/變速，請取消其中之一");
    }
    if e.format == OutputFormat::Mp3 && !info.has_audio {
        bail!("此影片沒有音軌，無法輸出 MP3");
    }
    let mut a: Vec<String> = vec!["-hide_banner".into(), "-y".into(), "-nostdin".into()];
    a.extend(["-ss".into(), format!("{start:.3}")]);
    a.extend(["-to".into(), format!("{end:.3}")]);
    a.push("-i".into());
    a.push(info.path.to_string_lossy().into_owned());

    let vf = video_filter_chain(e);
    let speed = e.speed.clamp(0.25, 4.0);
    match e.format {
        OutputFormat::Mp3 => {
            a.push("-vn".into());
            if (speed - 1.0).abs() > 1e-3 {
                a.extend(["-af".into(), atempo_chain(speed)]);
            }
            a.extend([
                "-c:a".into(),
                "libmp3lame".into(),
                "-q:a".into(),
                "2".into(),
            ]);
        }
        OutputFormat::Gif => {
            let mut chain = vf.clone();
            chain.push(format!("fps={}", e.gif_fps.clamp(1, 50)));
            if e.scale_height == 0 {
                chain.push("scale=-2:'min(480,ih)':flags=lanczos".into());
            }
            let base = chain.join(",");
            a.extend([
                "-filter_complex".into(),
                format!("[0:v]{base},split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a"),
                "-an".into(),
                "-loop".into(),
                "0".into(),
            ]);
        }
        OutputFormat::Mp4 | OutputFormat::WebM => {
            if e.stream_copy {
                a.extend(["-c".into(), "copy".into()]);
                if e.mute {
                    a.push("-an".into());
                }
                a.extend(["-avoid_negative_ts".into(), "make_zero".into()]);
            } else {
                // 確保寬高為偶數（yuv420p 要求）
                let mut chain = vf;
                chain.push("scale=trunc(iw/2)*2:trunc(ih/2)*2".into());
                a.extend(["-vf".into(), chain.join(",")]);
                let crf = e.crf.clamp(0, 51).to_string();
                if e.format == OutputFormat::Mp4 {
                    a.extend(
                        [
                            "-c:v",
                            "libx264",
                            "-preset",
                            "medium",
                            "-crf",
                            &crf,
                            "-pix_fmt",
                            "yuv420p",
                            "-movflags",
                            "+faststart",
                        ]
                        .map(String::from),
                    );
                } else {
                    a.extend(
                        [
                            "-c:v",
                            "libvpx-vp9",
                            "-b:v",
                            "0",
                            "-crf",
                            &crf,
                            "-row-mt",
                            "1",
                            "-pix_fmt",
                            "yuv420p",
                        ]
                        .map(String::from),
                    );
                }
                if e.mute || !info.has_audio {
                    a.push("-an".into());
                } else {
                    if (speed - 1.0).abs() > 1e-3 {
                        a.extend(["-af".into(), atempo_chain(speed)]);
                    }
                    if e.format == OutputFormat::Mp4 {
                        a.extend(["-c:a", "aac", "-b:a", "192k"].map(String::from));
                    } else {
                        a.extend(["-c:a", "libopus", "-b:a", "160k"].map(String::from));
                    }
                }
            }
        }
    }
    a.extend(["-progress".into(), "pipe:1".into(), "-nostats".into()]);
    a.push(out.to_string_lossy().into_owned());
    Ok(a)
}

/// 執行 ffmpeg 並解析 `-progress` 輸出。`total_secs` 用於計算百分比。
fn run_ffmpeg_with_progress(
    exe: &Path,
    args: &[String],
    total_secs: f64,
    progress: &SharedProgress,
    cancel: &AtomicBool,
    label: &str,
) -> Result<()> {
    log::info!("ffmpeg {}", args.join(" "));
    let mut child = command(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("無法啟動 ffmpeg")?;

    // stderr 另開執行緒收集，避免管線塞滿造成死結
    let mut stderr = child.stderr.take().expect("stderr piped");
    let err_handle = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    let stdout = child.stdout.take().expect("stdout piped");
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("已取消");
        }
        let Ok(line) = line else { break };
        if let Some(v) = line
            .strip_prefix("out_time_us=")
            .or_else(|| line.strip_prefix("out_time_ms="))
        {
            if let Ok(us) = v.trim().parse::<f64>() {
                let secs = us / 1_000_000.0;
                let f = if total_secs > 0.0 {
                    (secs / total_secs) as f32
                } else {
                    0.0
                };
                set_progress(
                    progress,
                    f,
                    format!("{label}：{:.1}/{:.1} 秒", secs, total_secs),
                );
            }
        }
    }
    // stdout 結束後仍需輪詢等待，以便回應取消
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("已取消");
        }
        if let Some(status) = child.try_wait()? {
            let err = err_handle.join().unwrap_or_default();
            if !status.success() {
                let tail: Vec<&str> = err.lines().rev().take(6).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                bail!("ffmpeg 失敗（{}）：\n{}", status, tail.join("\n"));
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn export(
    cfg: &AppConfig,
    info: &VideoInfo,
    e: &VideoEdit,
    out: &Path,
    progress: &SharedProgress,
    cancel: &AtomicBool,
) -> Result<()> {
    let exe = find_tool(cfg, "ffmpeg").ok_or_else(|| anyhow!("找不到 ffmpeg"))?;
    if same_file(&info.path, out) {
        bail!("輸出檔不可與來源檔相同");
    }
    let args = build_export_args(info, e, out)?;
    let end = if e.end <= 0.0 || e.end > info.duration {
        info.duration
    } else {
        e.end
    };
    let total = ((end - e.start.max(0.0)) / e.speed.clamp(0.25, 4.0) as f64).max(0.01);
    let tmp_out = partial_path(out);
    let mut args_tmp = args.clone();
    *args_tmp.last_mut().expect("has output") = tmp_out.to_string_lossy().into_owned();
    // 先輸出到暫存檔，成功才改名，避免失敗時覆蓋掉使用者原有檔案
    let r = run_ffmpeg_with_progress(&exe, &args_tmp, total, progress, cancel, "匯出中");
    if let Err(err) = r {
        let _ = std::fs::remove_file(&tmp_out);
        return Err(err);
    }
    replace_file(&tmp_out, out)?;
    set_progress(progress, 1.0, "匯出完成");
    Ok(())
}

/// 暫存檔名需保留原副檔名，ffmpeg 才能判斷輸出格式。
fn partial_path(out: &Path) -> PathBuf {
    let stem = out
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = out
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    out.with_file_name(format!("{stem}.partial.{ext}"))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn replace_file(tmp: &Path, out: &Path) -> Result<()> {
    if out.exists() {
        std::fs::remove_file(out)
            .with_context(|| format!("無法覆寫 {}（檔案是否被開啟中？）", out.display()))?;
    }
    std::fs::rename(tmp, out).with_context(|| format!("無法寫入 {}", out.display()))
}

// ---------------------------------------------------------------------------
// AI 影片風格化
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AiVideoJob {
    pub prompt: String,
    pub start: f64,
    pub end: f64,
    /// 每秒送 AI 處理的影格數
    pub ai_fps: f32,
    /// 以第一張 AI 結果作為後續影格的風格參考，提升一致性
    pub use_style_reference: bool,
    pub keep_audio: bool,
    pub crf: u32,
}

pub fn estimate_ai_frames(job: &AiVideoJob) -> u32 {
    let dur = (job.end - job.start).max(0.0);
    (dur * job.ai_fps.max(0.1) as f64).ceil().max(1.0) as u32
}

pub fn run_ai_video(
    cfg: &AppConfig,
    info: &VideoInfo,
    job: &AiVideoJob,
    out: &Path,
    progress: &SharedProgress,
    cancel: &AtomicBool,
) -> Result<()> {
    let ffmpeg = find_tool(cfg, "ffmpeg").ok_or_else(|| anyhow!("找不到 ffmpeg"))?;
    let end = if job.end <= 0.0 || job.end > info.duration {
        info.duration
    } else {
        job.end
    };
    let start = job.start.clamp(0.0, end);
    if end - start < 0.1 {
        bail!("處理區間太短");
    }
    let fps = job.ai_fps.clamp(0.1, 30.0);
    let n_est = estimate_ai_frames(&AiVideoJob {
        end,
        start,
        ..job.clone()
    });
    if n_est > cfg.ai_video_max_frames {
        bail!(
            "預估需送出 {n_est} 張影格，超過設定上限 {}。請縮短區間、降低 AI fps，或在設定中提高上限",
            cfg.ai_video_max_frames
        );
    }
    let client = GeminiClient::from_config(cfg).map_err(|e| anyhow!(e.to_string()))?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let work = crate::config::work_dir().join(format!("ai_video_{stamp}"));
    let src_dir = work.join("src");
    let ai_dir = work.join("ai");
    std::fs::create_dir_all(&src_dir)?;
    std::fs::create_dir_all(&ai_dir)?;
    log::info!("AI 影片工作資料夾：{}", work.display());

    // 1) 抽影格
    set_progress(progress, 0.0, "抽取影格中…");
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-nostdin".into(),
        "-ss".into(),
        format!("{start:.3}"),
        "-to".into(),
        format!("{end:.3}"),
        "-i".into(),
        info.path.to_string_lossy().into_owned(),
        "-vf".into(),
        format!("fps={fps}"),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        src_dir.join("f_%05d.png").to_string_lossy().into_owned(),
    ];
    run_ffmpeg_with_progress(&ffmpeg, &args, end - start, progress, cancel, "抽取影格")?;
    let mut frames: Vec<PathBuf> = std::fs::read_dir(&src_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|x| x == "png").unwrap_or(false))
        .collect();
    frames.sort();
    if frames.is_empty() {
        bail!("沒有抽到任何影格");
    }
    if frames.len() as u32 > cfg.ai_video_max_frames {
        frames.truncate(cfg.ai_video_max_frames as usize);
    }

    // 2) 逐張 AI 處理
    let total = frames.len();
    let mut style_ref: Option<RgbaImage> = None;
    let mut out_size: Option<(u32, u32)> = None;
    for (i, f) in frames.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            bail!("已取消（已完成的影格保留在 {}）", work.display());
        }
        set_progress(
            progress,
            i as f32 / total as f32,
            format!("AI 處理影格 {}/{}（模型 {}）", i + 1, total, client.model()),
        );
        let src = image::open(f)
            .with_context(|| format!("讀取影格失敗 {}", f.display()))?
            .to_rgba8();
        let mut images = vec![src.clone()];
        let mut prompt = job.prompt.clone();
        if let (true, Some(r)) = (job.use_style_reference, &style_ref) {
            images.push(r.clone());
            prompt.push_str(
                "\n\n第二張圖是先前已處理好的影格，請讓第一張圖的處理結果在風格、色調、角色外觀上與第二張圖保持一致；構圖與動作必須依照第一張圖。只輸出處理後的第一張圖。",
            );
        }
        let res = client
            .run(&EditRequest { prompt, images }, cancel)
            .map_err(|e| match e {
                GeminiError::Cancelled => {
                    anyhow!("已取消（已完成的影格保留在 {}）", work.display())
                }
                other => anyhow!("第 {} 張影格 AI 處理失敗：{other}", i + 1),
            })?;
        // 統一所有輸出影格尺寸（以第一張為準，並取偶數）
        let (tw, th) = *out_size.get_or_insert_with(|| {
            let (w, h) = res.image.dimensions();
            ((w & !1).max(2), (h & !1).max(2))
        });
        let img = if res.image.dimensions() != (tw, th) {
            image::imageops::resize(&res.image, tw, th, image::imageops::FilterType::Lanczos3)
        } else {
            res.image
        };
        if style_ref.is_none() {
            style_ref = Some(img.clone());
        }
        img.save(ai_dir.join(format!("a_{:05}.png", i + 1)))
            .context("寫入 AI 影格失敗")?;
    }

    // 3) 重新合成
    set_progress(progress, 0.97, "合成影片中…");
    if same_file(&info.path, out) {
        bail!("輸出檔不可與來源檔相同");
    }
    let tmp_out = partial_path(out);
    let mut a: Vec<String> = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-nostdin".into(),
        "-framerate".into(),
        format!("{fps}"),
        "-i".into(),
        ai_dir.join("a_%05d.png").to_string_lossy().into_owned(),
    ];
    let with_audio = job.keep_audio && info.has_audio;
    if with_audio {
        a.extend([
            "-ss".into(),
            format!("{start:.3}"),
            "-to".into(),
            format!("{end:.3}"),
            "-i".into(),
            info.path.to_string_lossy().into_owned(),
            "-map".into(),
            "0:v".into(),
            "-map".into(),
            "1:a?".into(),
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "192k".into(),
            "-shortest".into(),
        ]);
    }
    let out_fps = info.fps.clamp(1.0, 60.0);
    a.extend([
        "-vf".into(),
        format!("fps={out_fps:.3},scale=trunc(iw/2)*2:trunc(ih/2)*2"),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "medium".into(),
        "-crf".into(),
        job.crf.clamp(0, 51).to_string(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-movflags".into(),
        "+faststart".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        tmp_out.to_string_lossy().into_owned(),
    ]);
    if let Err(e) = run_ffmpeg_with_progress(&ffmpeg, &a, end - start, progress, cancel, "合成影片")
    {
        let _ = std::fs::remove_file(&tmp_out);
        return Err(e);
    }
    replace_file(&tmp_out, out)?;
    // 成功後清除暫存影格（失敗時保留以便除錯/重用）
    if let Err(e) = std::fs::remove_dir_all(&work) {
        log::warn!("清除暫存資料夾失敗：{e}");
    }
    set_progress(progress, 1.0, format!("AI 影片完成，共 {total} 張影格"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn info() -> VideoInfo {
        VideoInfo {
            path: PathBuf::from("in.mp4"),
            duration: 10.0,
            width: 1920,
            height: 1080,
            fps: 30.0,
            vcodec: "h264".into(),
            has_audio: true,
            acodec: "aac".into(),
            size_bytes: 0,
        }
    }

    #[test]
    fn probe_parsing_with_rotation() {
        let v = json!({
            "streams": [
                {"codec_type":"video","codec_name":"h264","width":1920,"height":1080,
                 "avg_frame_rate":"30000/1001","side_data_list":[{"rotation":-90}]},
                {"codec_type":"audio","codec_name":"aac"}
            ],
            "format": {"duration":"12.5","size":"12345"}
        });
        let i = parse_probe_json(Path::new("a.mp4"), &v).unwrap();
        assert_eq!((i.width, i.height), (1080, 1920));
        assert!((i.fps - 29.97).abs() < 0.01);
        assert!(i.has_audio);
        assert_eq!(i.duration, 12.5);
    }

    #[test]
    fn export_args_basic_and_validation() {
        let mut e = VideoEdit {
            start: 1.0,
            end: 5.0,
            ..Default::default()
        };
        let a = build_export_args(&info(), &e, Path::new("out.mp4")).unwrap();
        assert!(a.windows(2).any(|w| w[0] == "-c:v" && w[1] == "libx264"));
        assert!(a.windows(2).any(|w| w[0] == "-ss" && w[1] == "1.000"));
        e.stream_copy = true;
        e.rotate = 90;
        assert!(build_export_args(&info(), &e, Path::new("o.mp4")).is_err());
        e.rotate = 0;
        let a = build_export_args(&info(), &e, Path::new("o.mp4")).unwrap();
        assert!(a.windows(2).any(|w| w[0] == "-c" && w[1] == "copy"));
        let bad = VideoEdit {
            start: 5.0,
            end: 5.01,
            ..Default::default()
        };
        assert!(build_export_args(&info(), &bad, Path::new("o.mp4")).is_err());
    }

    #[test]
    fn gif_and_mp3_args() {
        let e = VideoEdit {
            format: OutputFormat::Gif,
            ..Default::default()
        };
        let a = build_export_args(&info(), &e, Path::new("o.gif")).unwrap();
        assert!(a.iter().any(|s| s.contains("palettegen")));
        let e = VideoEdit {
            format: OutputFormat::Mp3,
            speed: 3.0,
            ..Default::default()
        };
        let a = build_export_args(&info(), &e, Path::new("o.mp3")).unwrap();
        assert!(a.iter().any(|s| s.contains("atempo=2.0,atempo=1.5")));
        let mut no_audio = info();
        no_audio.has_audio = false;
        assert!(build_export_args(&no_audio, &e, Path::new("o.mp3")).is_err());
    }

    #[test]
    fn atempo_ranges() {
        assert_eq!(atempo_chain(1.0), "atempo=1.000000");
        assert_eq!(atempo_chain(0.25), "atempo=0.5,atempo=0.500000");
        assert_eq!(atempo_chain(4.0), "atempo=2.0,atempo=2.000000");
    }

    #[test]
    fn partial_keeps_extension() {
        assert_eq!(
            partial_path(Path::new("/x/a.mp4")),
            PathBuf::from("/x/a.partial.mp4")
        );
    }

    /// 端對端整合測試（需 ffmpeg 與模擬伺服器）：
    /// `MOCK_GEMINI_BASE=http://127.0.0.1:18080 GEMINI_API_KEY=test-key cargo test -- --ignored ai_video_end_to_end`
    #[test]
    #[ignore]
    fn ai_video_end_to_end() {
        let base = std::env::var("MOCK_GEMINI_BASE").expect("需設定 MOCK_GEMINI_BASE");
        let mut cfg = AppConfig::default();
        cfg.api_base = base;
        cfg.max_retries = 2;
        let ff = find_tool(&cfg, "ffmpeg").expect("需要 ffmpeg");
        let dir = std::env::temp_dir().join("ams_e2e");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.mp4");
        let st = std::process::Command::new(ff)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=25:duration=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st.success());
        let info = probe(&cfg, &src).unwrap();
        let out = dir.join("ai.mp4");
        let job = AiVideoJob {
            prompt: "invert".into(),
            start: 0.5,
            end: 2.5,
            ai_fps: 2.0,
            use_style_reference: true,
            keep_audio: true,
            crf: 23,
        };
        let progress = Arc::new(Mutex::new(Progress::default()));
        let cancel = AtomicBool::new(false);
        run_ai_video(&cfg, &info, &job, &out, &progress, &cancel).unwrap();
        let o = probe(&cfg, &out).unwrap();
        assert!(o.has_audio, "應保留音軌");
        assert!((o.duration - 2.0).abs() < 0.6, "長度 {}", o.duration);
        let f = extract_frame(&cfg, &out, 0.2, 0).unwrap();
        // 測試源畫面上方大多是亮色；反色後應偏暗 → 只檢查影格可讀與尺寸
        assert_eq!(f.dimensions(), (320, 240));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn frame_estimate() {
        let j = AiVideoJob {
            prompt: "x".into(),
            start: 0.0,
            end: 10.0,
            ai_fps: 2.0,
            use_style_reference: true,
            keep_audio: true,
            crf: 20,
        };
        assert_eq!(estimate_ai_frames(&j), 20);
    }
}
