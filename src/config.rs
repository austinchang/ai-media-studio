//! 設定檔與 API 金鑰保護。
//!
//! - 設定檔：`<資料夾>/config.json`
//!   - 一般模式：Windows `%APPDATA%\AiMediaStudio\AiMediaStudio\config`
//!   - 可攜模式：EXE 同目錄存在 `portable.flag` 時，改用 `<EXE目錄>\data`
//! - API 金鑰優先順序：環境變數 `GEMINI_API_KEY` → 設定檔中加密儲存的金鑰。
//! - Windows 上以 DPAPI（CryptProtectData，綁定目前使用者）加密；
//!   其他平台以 base64 儲存並將檔案權限設為 0600（並於 UI 顯示警告）。

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "AiMediaStudio";

/// Gemini API 呼叫方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApiBackend {
    /// 新版 Interactions API（`/v1beta/interactions`），Google 目前文件主推。
    Interactions,
    /// 傳統 `models/{model}:generateContent`。
    GenerateContent,
}

impl ApiBackend {
    pub fn label(&self) -> &'static str {
        match self {
            ApiBackend::Interactions => "Interactions API（建議）",
            ApiBackend::GenerateContent => "generateContent（傳統）",
        }
    }
}

/// 已知的 Nano Banana 系列模型（可在 UI 自行輸入其他模型 ID）。
pub const KNOWN_MODELS: &[(&str, &str)] = &[
    ("gemini-nano-banana-2.1", "Nano Banana 2.1（最新主力）"),
    ("gemini-3-pro-image", "Nano Banana Pro（最高品質）"),
    ("gemini-3.1-flash-image", "Nano Banana 2"),
    (
        "gemini-3.1-flash-lite-image",
        "Nano Banana 2 Lite（最快最省）",
    ),
    ("gemini-2.5-flash-image", "Nano Banana（舊版）"),
];

pub const ASPECT_RATIOS: &[&str] = &[
    "自動", "1:1", "2:3", "3:2", "3:4", "4:3", "4:5", "5:4", "9:16", "16:9", "21:9",
];
pub const IMAGE_SIZES: &[&str] = &["自動", "1K", "2K", "4K"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub model: String,
    pub backend: ApiBackend,
    pub api_base: String,
    /// Interactions API 的 `Api-Revision` 標頭。
    pub api_revision: String,
    pub aspect_ratio: String,
    pub image_size: String,
    /// 上傳前影像長邊上限（像素），降低流量與費用。
    pub max_upload_side: u32,
    /// 單次請求逾時（秒）。
    pub request_timeout_secs: u64,
    /// 429/5xx 自動重試次數。
    pub max_retries: u32,
    /// 手動 HTTPS Proxy（空字串 = 使用系統環境變數 HTTPS_PROXY / 不使用）。
    pub https_proxy: String,
    /// ffmpeg 執行檔路徑（空字串 = 自動尋找：EXE 同目錄 → PATH）。
    pub ffmpeg_path: String,
    /// 歷史紀錄記憶體上限（MB）。
    pub history_limit_mb: usize,
    pub history_max_steps: usize,
    /// AI 影片處理單次最多送出的影格數（費用保護）。
    pub ai_video_max_frames: u32,
    /// 自訂 UI 字型（空字串 = 自動尋找系統中文字型）。
    pub ui_font_path: String,
    pub dark_mode: bool,
    /// DPAPI 加密後（Windows）或 base64（其他平台）的 API 金鑰。
    pub api_key_protected: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            model: KNOWN_MODELS[0].0.to_string(),
            backend: ApiBackend::Interactions,
            api_base: "https://generativelanguage.googleapis.com".into(),
            api_revision: "2026-05-20".into(),
            aspect_ratio: "自動".into(),
            image_size: "自動".into(),
            max_upload_side: 2048,
            request_timeout_secs: 300,
            max_retries: 3,
            https_proxy: String::new(),
            ffmpeg_path: String::new(),
            history_limit_mb: 1536,
            history_max_steps: 60,
            ai_video_max_frames: 120,
            ui_font_path: String::new(),
            dark_mode: true,
            api_key_protected: String::new(),
        }
    }
}

impl AppConfig {
    /// 讀取設定；檔案不存在時回傳預設值；格式損毀時備份舊檔並回傳預設值。
    pub fn load() -> Self {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str::<AppConfig>(&s) {
                Ok(mut c) => {
                    c.sanitize();
                    c
                }
                Err(e) => {
                    log::error!("設定檔格式錯誤，改用預設值：{e}");
                    let bak = path.with_extension("json.corrupt");
                    let _ = std::fs::rename(&path, &bak);
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    fn sanitize(&mut self) {
        let d = Self::default();
        if self.model.trim().is_empty() {
            self.model = d.model;
        }
        if !self.api_base.starts_with("https://") && !self.api_base.starts_with("http://") {
            self.api_base = d.api_base;
        }
        self.max_upload_side = self.max_upload_side.clamp(256, 8192);
        self.request_timeout_secs = self.request_timeout_secs.clamp(10, 1800);
        self.max_retries = self.max_retries.min(10);
        self.history_limit_mb = self.history_limit_mb.clamp(128, 64 * 1024);
        self.history_max_steps = self.history_max_steps.clamp(2, 1000);
        self.ai_video_max_frames = self.ai_video_max_frames.clamp(1, 10_000);
    }

    /// 以「先寫暫存檔再改名」的方式原子寫入，避免當機時留下半截檔案。
    pub fn save(&self) -> Result<()> {
        let path = config_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("無法建立 {}", dir.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(self)?;
        std::fs::write(&tmp, data).with_context(|| format!("無法寫入 {}", tmp.display()))?;
        restrict_permissions(&tmp);
        std::fs::rename(&tmp, &path).with_context(|| format!("無法更新 {}", path.display()))?;
        Ok(())
    }

    /// 取得有效的 API 金鑰與來源說明。
    pub fn api_key(&self) -> Option<(String, &'static str)> {
        if let Ok(k) = std::env::var("GEMINI_API_KEY") {
            let k = k.trim().to_string();
            if !k.is_empty() {
                return Some((k, "環境變數 GEMINI_API_KEY"));
            }
        }
        if self.api_key_protected.is_empty() {
            return None;
        }
        match unprotect(&self.api_key_protected) {
            Ok(k) if !k.is_empty() => Some((k, "設定檔（已加密）")),
            Ok(_) => None,
            Err(e) => {
                log::error!("API 金鑰解密失敗（可能是不同 Windows 帳號建立的設定）：{e}");
                None
            }
        }
    }

    pub fn set_api_key(&mut self, key: &str) -> Result<()> {
        let key = key.trim();
        if key.is_empty() {
            self.api_key_protected.clear();
            return Ok(());
        }
        if key.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(anyhow!("API 金鑰包含空白或控制字元，請確認是否複製正確"));
        }
        self.api_key_protected = protect(key)?;
        Ok(())
    }

    pub fn has_stored_key(&self) -> bool {
        !self.api_key_protected.is_empty()
    }
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn is_portable() -> bool {
    exe_dir().join("portable.flag").exists()
}

/// 資料夾（設定、日誌、AI 影片暫存）。
pub fn data_dir() -> PathBuf {
    if is_portable() {
        return exe_dir().join("data");
    }
    directories::ProjectDirs::from("com", APP_NAME, APP_NAME)
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| exe_dir().join("data"))
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn log_dir() -> PathBuf {
    data_dir().join("logs")
}

pub fn work_dir() -> PathBuf {
    data_dir().join("work")
}

#[cfg(unix)]
fn restrict_permissions(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
}
#[cfg(not(unix))]
fn restrict_permissions(_p: &Path) {}

pub fn key_storage_is_encrypted() -> bool {
    cfg!(windows)
}

// ---------------------------------------------------------------------------
// 金鑰加解密
// ---------------------------------------------------------------------------

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

#[cfg(windows)]
fn protect(plain: &str) -> Result<String> {
    let enc = dpapi::protect(plain.as_bytes())?;
    Ok(format!("dpapi:{}", B64.encode(enc)))
}

#[cfg(windows)]
fn unprotect(s: &str) -> Result<String> {
    if let Some(rest) = s.strip_prefix("dpapi:") {
        let raw = B64.decode(rest)?;
        let plain = dpapi::unprotect(&raw)?;
        return Ok(String::from_utf8(plain)?);
    }
    if let Some(rest) = s.strip_prefix("b64:") {
        return Ok(String::from_utf8(B64.decode(rest)?)?);
    }
    Err(anyhow!("未知的金鑰格式"))
}

#[cfg(not(windows))]
fn protect(plain: &str) -> Result<String> {
    Ok(format!("b64:{}", B64.encode(plain.as_bytes())))
}

#[cfg(not(windows))]
fn unprotect(s: &str) -> Result<String> {
    if let Some(rest) = s.strip_prefix("b64:") {
        return Ok(String::from_utf8(B64.decode(rest)?)?);
    }
    Err(anyhow!(
        "此金鑰是在 Windows 以 DPAPI 加密，無法在此平台解密"
    ))
}

#[cfg(windows)]
mod dpapi {
    use anyhow::{anyhow, Result};
    use windows_sys::Win32::Foundation::{LocalFree, HLOCAL};
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    /// 固定的額外熵值，避免其他程式直接以 DPAPI 解出本程式的金鑰。
    const ENTROPY: &[u8] = b"AiMediaStudio/GeminiKey/v1";

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        }
    }

    unsafe fn take(out: &CRYPT_INTEGER_BLOB) -> Vec<u8> {
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData as HLOCAL);
        v
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: 所有指標在呼叫期間有效；輸出緩衝由系統配置，於 take() 內以 LocalFree 釋放。
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 || out.pbData.is_null() {
            return Err(anyhow!(
                "CryptProtectData 失敗：{}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(unsafe { take(&out) })
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: 同上。
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 || out.pbData.is_null() {
            return Err(anyhow!(
                "CryptUnprotectData 失敗：{}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(unsafe { take(&out) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_roundtrip_and_validation() {
        let mut c = AppConfig::default();
        c.set_api_key("  AIzaTestKey123  ").unwrap();
        assert!(c.has_stored_key());
        assert_eq!(unprotect(&c.api_key_protected).unwrap(), "AIzaTestKey123");
        assert!(c.set_api_key("abc def").is_err());
        c.set_api_key("").unwrap();
        assert!(!c.has_stored_key());
    }

    #[test]
    fn sanitize_clamps() {
        let mut c = AppConfig {
            max_upload_side: 1,
            api_base: "ftp://x".into(),
            model: " ".into(),
            ..Default::default()
        };
        c.sanitize();
        assert_eq!(c.max_upload_side, 256);
        assert!(c.api_base.starts_with("https://"));
        assert_eq!(c.model, KNOWN_MODELS[0].0);
    }

    #[test]
    fn config_json_roundtrip_with_missing_fields() {
        let c: AppConfig = serde_json::from_str(r#"{"model":"x"}"#).unwrap();
        assert_eq!(c.model, "x");
        assert_eq!(c.max_upload_side, 2048);
    }
}
