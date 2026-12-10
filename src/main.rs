//! AI Media Studio — Rust 影音照片編輯器（整合 Google Gemini Nano Banana）。
//!
//! 執行方式：
//!   AiMediaStudio.exe                 啟動 GUI
//!   AiMediaStudio.exe <檔案>          直接開啟圖片或影片
//!   AiMediaStudio.exe --selftest      執行環境自我檢測（輸出到主控台與日誌）

// Release 版在 Windows 不顯示主控台視窗
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod config;
mod fonts;
mod gemini;
mod history;
mod imageops;
mod selftest;
mod video;

use std::path::PathBuf;

fn init_logging() {
    let dir = config::log_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("app.log");
    // 簡易輪替：超過 5 MB 就改名為 app.log.1
    if std::fs::metadata(&path)
        .map(|m| m.len() > 5 * 1024 * 1024)
        .unwrap_or(false)
    {
        let _ = std::fs::rename(&path, dir.join("app.log.1"));
    }
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let cfg = simplelog::ConfigBuilder::new()
            .add_filter_ignore_str("egui")
            .add_filter_ignore_str("eframe")
            .add_filter_ignore_str("winit")
            .add_filter_ignore_str("ureq")
            .add_filter_ignore_str("rustls")
            .build();
        let _ = simplelog::WriteLogger::init(log::LevelFilter::Info, cfg, f);
    }
    std::panic::set_hook(Box::new(|info| {
        let bt = std::backtrace::Backtrace::force_capture();
        log::error!("程式發生未預期錯誤（panic）：{info}\n{bt}");
        eprintln!("panic: {info}");
    }));
}

#[cfg(windows)]
fn attach_console() {
    // GUI 子系統的 EXE 預設沒有主控台；從 cmd 執行 --selftest 時接回父主控台
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(pid: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}
#[cfg(not(windows))]
fn attach_console() {}

fn app_icon() -> egui::IconData {
    // 以程式產生 64×64 圖示（漸層圓角方塊 + 香蕉色弧線），免外部資源檔
    let n = 64u32;
    let mut rgba = vec![0u8; (n * n * 4) as usize];
    for y in 0..n {
        for x in 0..n {
            let i = ((y * n + x) * 4) as usize;
            let fx = x as f32 / n as f32;
            let fy = y as f32 / n as f32;
            let corner = {
                let r = 12.0;
                let cx = (x as f32).clamp(r, n as f32 - r);
                let cy = (y as f32).clamp(r, n as f32 - r);
                ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt() <= r
            };
            if !corner {
                continue;
            }
            let (mut r, mut g, mut b) = (
                (30.0 + 60.0 * fx) as u8,
                (40.0 + 40.0 * fy) as u8,
                (110.0 + 100.0 * (1.0 - fx)) as u8,
            );
            let dx = fx - 0.5;
            let dy = fy - 0.15;
            let d = (dx * dx + dy * dy).sqrt();
            if (0.42..0.55).contains(&d) && fy > 0.35 {
                r = 250;
                g = 210;
                b = 50;
            }
            rgba[i] = r;
            rgba[i + 1] = g;
            rgba[i + 2] = b;
            rgba[i + 3] = 255;
        }
    }
    egui::IconData {
        rgba,
        width: n,
        height: n,
    }
}

fn main() {
    init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--selftest") {
        attach_console();
        let ok = selftest::run();
        std::process::exit(if ok { 0 } else { 1 });
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        attach_console();
        println!("AiMediaStudio {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    log::info!(
        "AiMediaStudio {} 啟動；資料夾：{}",
        env!("CARGO_PKG_VERSION"),
        config::data_dir().display()
    );
    let initial = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .map(PathBuf::from);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("AI Media Studio — AI 影音照片編輯器")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([960.0, 600.0])
            .with_icon(app_icon())
            .with_drag_and_drop(true),
        ..Default::default()
    };
    let result = eframe::run_native(
        "AiMediaStudio",
        options,
        Box::new(move |cc| Ok(Box::new(app::MediaApp::new(cc, initial)))),
    );
    if let Err(e) = result {
        log::error!("無法啟動視窗：{e}");
        show_fatal(&format!(
            "無法啟動視窗（{e}）。\n\n可能原因：顯示卡驅動不支援 OpenGL 2.0+，或在遠端桌面/虛擬機中執行。\n請更新顯示驅動後再試。日誌位置：{}",
            config::log_dir().display()
        ));
        std::process::exit(2);
    }
}

#[cfg(windows)]
fn show_fatal(msg: &str) {
    let _ = rfd::MessageDialog::new()
        .set_title("AI Media Studio")
        .set_description(msg)
        .set_level(rfd::MessageLevel::Error)
        .show();
}
#[cfg(not(windows))]
fn show_fatal(msg: &str) {
    eprintln!("{msg}");
}
