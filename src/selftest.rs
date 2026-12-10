//! `--selftest`：部署後的煙霧測試。逐項檢查並輸出 PASS / FAIL / SKIP。
//! 加上 `--selftest-ai` 會真的呼叫一次 Gemini 修圖（會產生少量費用）。

use crate::config::{self, AppConfig};
use crate::gemini::{EditRequest, GeminiClient};
use crate::imageops::{self, Adjustments, Filter, Transform};
use crate::video::{self, OutputFormat, VideoEdit};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

struct Report {
    pass: u32,
    fail: u32,
}

impl Report {
    fn check(&mut self, name: &str, r: Result<String, String>) {
        match r {
            Ok(msg) => {
                self.pass += 1;
                println!("[PASS] {name}  {msg}");
                log::info!("[selftest PASS] {name} {msg}");
            }
            Err(msg) => {
                self.fail += 1;
                println!("[FAIL] {name}  {msg}");
                log::error!("[selftest FAIL] {name} {msg}");
            }
        }
    }
    fn skip(&self, name: &str, why: &str) {
        println!("[SKIP] {name}  {why}");
    }
}

fn nonempty(p: &Path) -> Result<u64, String> {
    let n = std::fs::metadata(p).map_err(|e| e.to_string())?.len();
    if n == 0 {
        Err("檔案大小為 0".into())
    } else {
        Ok(n)
    }
}

pub fn run() -> bool {
    println!("AI Media Studio {} 自我檢測", env!("CARGO_PKG_VERSION"));
    println!(
        "資料夾：{}（可攜模式：{}）",
        config::data_dir().display(),
        config::is_portable()
    );
    let cfg = AppConfig::load();
    let mut r = Report { pass: 0, fail: 0 };

    // 1. 資料夾可寫入
    r.check(
        "資料夾可寫入",
        (|| {
            let d = config::work_dir().join("selftest");
            std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
            let f = d.join("w.tmp");
            std::fs::write(&f, b"ok").map_err(|e| e.to_string())?;
            std::fs::remove_file(&f).map_err(|e| e.to_string())?;
            Ok(d.display().to_string())
        })(),
    );

    // 2. 影像處理
    let work = config::work_dir().join("selftest");
    r.check(
        "影像處理（調整/濾鏡/變換/存檔）",
        (|| {
            let mut img = image::RgbaImage::new(320, 200);
            for (x, y, p) in img.enumerate_pixels_mut() {
                *p = image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
            }
            let adj = Adjustments {
                exposure: 0.5,
                contrast: 20.0,
                saturation: 30.0,
                hue: 40.0,
                vignette: 50.0,
                sharpen: 70.0,
                blur: 1.0,
                ..Default::default()
            };
            let a = imageops::apply_adjustments(&img, &adj, 1.0);
            for f in [
                Filter::Grayscale,
                Filter::AutoLevels,
                Filter::Denoise,
                Filter::Pixelate(10),
            ] {
                imageops::apply_filter(&a, f);
            }
            let t = imageops::apply_transform(&a, Transform::Rotate90)?;
            let t = imageops::apply_transform(&t, Transform::Crop(10, 10, 100, 100))?;
            for ext in ["png", "jpg", "webp", "bmp", "tiff"] {
                let p = work.join(format!("img.{ext}"));
                crate::app::save_image_file(&t, &p).map_err(|e| format!("{ext}: {e}"))?;
                let back = image::open(&p).map_err(|e| format!("{ext} 讀回失敗: {e}"))?;
                if back.width() != 100 {
                    return Err(format!("{ext} 尺寸錯誤"));
                }
                let _ = std::fs::remove_file(&p);
            }
            Ok("PNG/JPG/WebP/BMP/TIFF 讀寫正常".into())
        })(),
    );

    // 3. ffmpeg
    let ff = video::find_tool(&cfg, "ffmpeg");
    let fp = video::find_tool(&cfg, "ffprobe");
    match (&ff, &fp) {
        (Some(_), Some(_)) => {
            r.check(
                "ffmpeg 版本",
                video::ffmpeg_version(&cfg).map_err(|e| e.to_string()),
            );
            let src = work.join("src.mp4");
            r.check(
                "產生測試影片",
                (|| {
                    let out = std::process::Command::new(ff.as_ref().unwrap())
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
                        .output()
                        .map_err(|e| e.to_string())?;
                    if !out.status.success() {
                        return Err(String::from_utf8_lossy(&out.stderr).to_string());
                    }
                    Ok(format!("{} bytes", nonempty(&src)?))
                })(),
            );
            let info = video::probe(&cfg, &src);
            r.check(
                "ffprobe 讀取資訊",
                info.as_ref()
                    .map(|i| {
                        format!(
                            "{}x{} {:.2}fps {:.2}s 音訊={}",
                            i.width, i.height, i.fps, i.duration, i.has_audio
                        )
                    })
                    .map_err(|e| e.to_string()),
            );
            if let Ok(info) = info {
                r.check(
                    "擷取畫面",
                    video::extract_frame(&cfg, &src, 1.0, 0)
                        .map(|f| format!("{}x{}", f.width(), f.height()))
                        .map_err(|e| e.to_string()),
                );
                let progress = Arc::new(Mutex::new(video::Progress::default()));
                let cancel = AtomicBool::new(false);
                for (fmt, edit) in [
                    (
                        OutputFormat::Mp4,
                        VideoEdit {
                            start: 0.5,
                            end: 2.5,
                            rotate: 90,
                            brightness: 0.1,
                            saturation: 1.5,
                            speed: 1.5,
                            ..Default::default()
                        },
                    ),
                    (
                        OutputFormat::WebM,
                        VideoEdit {
                            end: 1.0,
                            scale_height: 120,
                            ..Default::default()
                        },
                    ),
                    (
                        OutputFormat::Gif,
                        VideoEdit {
                            end: 1.0,
                            ..Default::default()
                        },
                    ),
                    (
                        OutputFormat::Mp3,
                        VideoEdit {
                            speed: 0.5,
                            ..Default::default()
                        },
                    ),
                ] {
                    let out = work.join(format!("out.{}", fmt.ext()));
                    let e = VideoEdit {
                        format: fmt,
                        ..edit
                    };
                    r.check(
                        &format!("匯出 {}", fmt.label()),
                        video::export(&cfg, &info, &e, &out, &progress, &cancel)
                            .map_err(|e| e.to_string())
                            .and_then(|_| nonempty(&out).map(|n| format!("{n} bytes"))),
                    );
                    let _ = std::fs::remove_file(&out);
                }
                let out = work.join("copy.mp4");
                let e = VideoEdit {
                    start: 1.0,
                    end: 2.0,
                    stream_copy: true,
                    ..Default::default()
                };
                r.check(
                    "匯出（不重新編碼）",
                    video::export(&cfg, &info, &e, &out, &progress, &cancel)
                        .map_err(|e| e.to_string())
                        .and_then(|_| nonempty(&out).map(|n| format!("{n} bytes"))),
                );
                let _ = std::fs::remove_file(&out);
            }
            let _ = std::fs::remove_file(&src);
        }
        _ => r.skip("影片功能", "找不到 ffmpeg/ffprobe（照片功能不受影響）"),
    }

    // 4. Gemini
    match GeminiClient::from_config(&cfg) {
        Ok(client) => {
            r.check(
                "Gemini 連線/金鑰/模型",
                client.test_connection().map_err(|e| e.to_string()),
            );
            if std::env::args().any(|a| a == "--selftest-ai") {
                let mut img =
                    image::RgbaImage::from_pixel(256, 256, image::Rgba([200, 200, 200, 255]));
                for y in 96..160 {
                    for x in 96..160 {
                        img.put_pixel(x, y, image::Rgba([220, 30, 30, 255]));
                    }
                }
                let cancel = AtomicBool::new(false);
                r.check(
                    "Gemini 實際修圖",
                    client
                        .run(&EditRequest { prompt: "Change the red square into a blue circle. Keep the gray background.".into(), images: vec![img] }, &cancel)
                        .map(|res| format!("{}x{}，耗時 {:.1}s", res.image.width(), res.image.height(), res.elapsed.as_secs_f32()))
                        .map_err(|e| e.to_string()),
                );
            } else {
                r.skip(
                    "Gemini 實際修圖",
                    "加上 --selftest-ai 才會執行（會產生少量費用）",
                );
            }
        }
        Err(e) => r.skip("Gemini", &e.to_string()),
    }

    let _ = std::fs::remove_dir_all(&work);
    println!("\n結果：{} 通過，{} 失敗", r.pass, r.fail);
    r.fail == 0
}
