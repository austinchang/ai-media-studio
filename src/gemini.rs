//! Google Gemini「Nano Banana」圖像模型客戶端。
//!
//! 支援兩種 API：
//! - Interactions API：`POST {base}/v1beta/interactions`（Google 目前文件主推）
//! - generateContent：`POST {base}/v1beta/models/{model}:generateContent`（傳統）
//!
//! 安全與穩定性：
//! - API 金鑰只放在 `x-goog-api-key` 標頭，絕不放入 URL、也不寫入日誌。
//! - 429 / 5xx / 網路錯誤自動指數退避重試，並遵守 `Retry-After`。
//! - 回應解析採「遞迴搜尋影像欄位」，同時相容 `inlineData`、`inline_data`、
//!   `{type:"image", data}` 等格式，並略過思考過程（thought）中的中間影像。
//! - 可隨時取消（取消後丟棄結果，不再重試）。

use crate::config::{ApiBackend, AppConfig};
use base64::Engine;
use image::{DynamicImage, RgbaImage};
use serde_json::{json, Value};
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const MAX_RESPONSE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum GeminiError {
    #[error("尚未設定 API 金鑰：請到「設定」輸入 Gemini API Key，或設定環境變數 GEMINI_API_KEY")]
    NoApiKey,
    #[error("API 回應錯誤（HTTP {status}）：{message}")]
    Http { status: u16, message: String },
    #[error("網路錯誤：{0}")]
    Network(String),
    #[error("模型沒有回傳影像：{0}")]
    NoImage(String),
    #[error("無法解析回應：{0}")]
    Decode(String),
    #[error("已取消")]
    Cancelled,
    #[error("{0}")]
    Other(String),
}

impl GeminiError {
    fn retryable(&self) -> bool {
        match self {
            GeminiError::Http { status, .. } => matches!(status, 408 | 429 | 500 | 502 | 503 | 504),
            GeminiError::Network(_) => true,
            _ => false,
        }
    }
}

/// 一次 AI 請求。`images` 第一張為主圖，其餘為參考圖 / 遮罩標示圖。
pub struct EditRequest {
    pub prompt: String,
    pub images: Vec<RgbaImage>,
}

pub struct EditResult {
    pub image: RgbaImage,
    pub text: String,
    pub elapsed: Duration,
}

#[derive(Clone)]
pub struct GeminiClient {
    agent: ureq::Agent,
    api_key: String,
    base: String,
    model: String,
    backend: ApiBackend,
    revision: String,
    max_retries: u32,
    max_upload_side: u32,
    aspect_ratio: Option<String>,
    image_size: Option<String>,
    timeout: Duration,
}

fn opt_setting(v: &str) -> Option<String> {
    let v = v.trim();
    if v.is_empty() || v == "自動" {
        None
    } else {
        Some(v.to_string())
    }
}

impl GeminiClient {
    pub fn from_config(cfg: &AppConfig) -> Result<Self, GeminiError> {
        let (api_key, _) = cfg.api_key().ok_or(GeminiError::NoApiKey)?;
        let proxy = if cfg.https_proxy.trim().is_empty() {
            ureq::Proxy::try_from_env()
        } else {
            Some(
                ureq::Proxy::new(cfg.https_proxy.trim())
                    .map_err(|e| GeminiError::Other(format!("Proxy 設定錯誤：{e}")))?,
            )
        };
        let timeout = Duration::from_secs(cfg.request_timeout_secs);
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .proxy(proxy)
            .user_agent(concat!("AiMediaStudio/", env!("CARGO_PKG_VERSION")))
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .build(),
            )
            .build()
            .into();
        Ok(Self {
            agent,
            api_key,
            base: cfg.api_base.trim_end_matches('/').to_string(),
            model: cfg.model.trim().to_string(),
            backend: cfg.backend,
            revision: cfg.api_revision.trim().to_string(),
            max_retries: cfg.max_retries,
            max_upload_side: cfg.max_upload_side,
            aspect_ratio: opt_setting(&cfg.aspect_ratio),
            image_size: opt_setting(&cfg.image_size),
            timeout,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// 確認金鑰有效、模型存在。
    pub fn test_connection(&self) -> Result<String, GeminiError> {
        let url = format!("{}/v1beta/models/{}", self.base, self.model);
        let mut resp = self
            .agent
            .get(&url)
            .header("x-goog-api-key", &self.api_key)
            .call()
            .map_err(|e| GeminiError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .with_config()
            .limit(4 * 1024 * 1024)
            .read_to_string()
            .unwrap_or_default();
        if status == 200 {
            let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let name = v
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or(&self.model);
            Ok(format!("連線成功：金鑰有效，模型「{name}」可用"))
        } else {
            Err(http_error(status, &body))
        }
    }

    /// 執行影像編輯 / 生成（同步、會阻塞，請在背景執行緒呼叫）。
    pub fn run(&self, req: &EditRequest, cancel: &AtomicBool) -> Result<EditResult, GeminiError> {
        if req.prompt.trim().is_empty() {
            return Err(GeminiError::Other("提示詞不可為空".into()));
        }
        let started = Instant::now();
        let mut encoded = Vec::with_capacity(req.images.len());
        for img in &req.images {
            encoded.push(encode_for_upload(img, self.max_upload_side)?);
        }
        let body = match self.backend {
            ApiBackend::Interactions => self.interactions_body(&req.prompt, &encoded),
            ApiBackend::GenerateContent => self.generate_content_body(&req.prompt, &encoded),
        };
        let url = match self.backend {
            ApiBackend::Interactions => format!("{}/v1beta/interactions", self.base),
            ApiBackend::GenerateContent => {
                format!("{}/v1beta/models/{}:generateContent", self.base, self.model)
            }
        };

        let mut attempt = 0u32;
        let value = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(GeminiError::Cancelled);
            }
            match self.post_json(&url, &body) {
                Ok(v) => break v,
                Err((e, retry_after)) => {
                    if attempt >= self.max_retries || !e.retryable() {
                        return Err(e);
                    }
                    let wait = retry_after
                        .unwrap_or_else(|| Duration::from_millis(1500 * 2u64.pow(attempt)))
                        .min(Duration::from_secs(60));
                    log::warn!(
                        "Gemini 請求失敗（第 {} 次）：{e}，{wait:?} 後重試",
                        attempt + 1
                    );
                    sleep_cancellable(wait, cancel)?;
                    attempt += 1;
                }
            }
        };

        let value = if self.backend == ApiBackend::Interactions {
            self.poll_if_pending(value, started, cancel)?
        } else {
            value
        };

        if cancel.load(Ordering::Relaxed) {
            return Err(GeminiError::Cancelled);
        }
        let parsed = extract_output(&value);
        let Some(bytes) = parsed.images.last() else {
            return Err(GeminiError::NoImage(describe_no_image(
                &value,
                &parsed.text,
            )));
        };
        let image = image::load_from_memory(bytes)
            .map_err(|e| GeminiError::Decode(format!("影像解碼失敗：{e}")))?
            .to_rgba8();
        Ok(EditResult {
            image,
            text: parsed.text,
            elapsed: started.elapsed(),
        })
    }

    fn interactions_body(&self, prompt: &str, imgs: &[(String, &'static str)]) -> Value {
        let mut input = vec![json!({"type": "text", "text": prompt})];
        for (data, mime) in imgs {
            input.push(json!({"type": "image", "mime_type": mime, "data": data}));
        }
        let mut body = json!({ "model": self.model, "input": input });
        if self.aspect_ratio.is_some() || self.image_size.is_some() {
            let mut rf = json!({"type": "image"});
            if let Some(a) = &self.aspect_ratio {
                rf["aspect_ratio"] = json!(a);
            }
            if let Some(s) = &self.image_size {
                rf["image_size"] = json!(s);
            }
            body["response_format"] = rf;
        }
        body
    }

    fn generate_content_body(&self, prompt: &str, imgs: &[(String, &'static str)]) -> Value {
        let mut parts = vec![json!({"text": prompt})];
        for (data, mime) in imgs {
            parts.push(json!({"inline_data": {"mime_type": mime, "data": data}}));
        }
        let mut gen = json!({"responseModalities": ["TEXT", "IMAGE"]});
        let mut ic = serde_json::Map::new();
        if let Some(a) = &self.aspect_ratio {
            ic.insert("aspectRatio".into(), json!(a));
        }
        if let Some(s) = &self.image_size {
            ic.insert("imageSize".into(), json!(s));
        }
        if !ic.is_empty() {
            gen["imageConfig"] = Value::Object(ic);
        }
        json!({
            "contents": [{"role": "user", "parts": parts}],
            "generationConfig": gen
        })
    }

    fn post_json(&self, url: &str, body: &Value) -> Result<Value, (GeminiError, Option<Duration>)> {
        let mut rb = self
            .agent
            .post(url)
            .header("x-goog-api-key", &self.api_key)
            .header("Content-Type", "application/json");
        if self.backend == ApiBackend::Interactions && !self.revision.is_empty() {
            rb = rb.header("Api-Revision", &self.revision);
        }
        let mut resp = rb
            .send_json(body)
            .map_err(|e| (GeminiError::Network(e.to_string()), None))?;
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = resp
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_string()
            .map_err(|e| (GeminiError::Network(format!("讀取回應失敗：{e}")), None))?;
        if !(200..300).contains(&status) {
            return Err((http_error(status, &text), retry_after));
        }
        serde_json::from_str(&text)
            .map_err(|e| (GeminiError::Decode(format!("JSON 格式錯誤：{e}")), None))
    }

    /// Interactions API 若回傳尚未完成的狀態，輪詢直到完成或逾時。
    fn poll_if_pending(
        &self,
        mut v: Value,
        started: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value, GeminiError> {
        loop {
            let status = v.get("status").and_then(Value::as_str).unwrap_or("");
            let pending = matches!(
                status.to_ascii_lowercase().as_str(),
                "in_progress" | "queued" | "pending" | "running" | "processing"
            );
            if !pending || !extract_output(&v).images.is_empty() {
                return Ok(v);
            }
            let Some(id) = v.get("id").and_then(Value::as_str).map(str::to_string) else {
                return Ok(v);
            };
            if started.elapsed() > self.timeout {
                return Err(GeminiError::Network("等待模型完成逾時".into()));
            }
            sleep_cancellable(Duration::from_secs(2), cancel)?;
            let url = format!("{}/v1beta/interactions/{}", self.base, id);
            let mut rb = self.agent.get(&url).header("x-goog-api-key", &self.api_key);
            if !self.revision.is_empty() {
                rb = rb.header("Api-Revision", &self.revision);
            }
            let mut resp = rb.call().map_err(|e| GeminiError::Network(e.to_string()))?;
            let code = resp.status().as_u16();
            let text = resp
                .body_mut()
                .with_config()
                .limit(MAX_RESPONSE_BYTES)
                .read_to_string()
                .map_err(|e| GeminiError::Network(e.to_string()))?;
            if !(200..300).contains(&code) {
                return Err(http_error(code, &text));
            }
            v = serde_json::from_str(&text).map_err(|e| GeminiError::Decode(e.to_string()))?;
        }
    }
}

fn sleep_cancellable(d: Duration, cancel: &AtomicBool) -> Result<(), GeminiError> {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if cancel.load(Ordering::Relaxed) {
            return Err(GeminiError::Cancelled);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn http_error(status: u16, body: &str) -> GeminiError {
    let msg = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.chars().take(400).collect());
    let hint = match status {
        400 => "（請檢查模型 ID、長寬比/解析度設定是否被此模型支援）",
        401 | 403 => "（API 金鑰無效、未啟用 Gemini API，或此金鑰無權使用該模型）",
        404 => "（找不到模型或端點，請確認模型 ID 與 API 呼叫方式）",
        429 => "（已達速率或配額上限，請稍後再試或檢查帳單設定）",
        _ => "",
    };
    GeminiError::Http {
        status,
        message: format!("{msg}{hint}"),
    }
}

/// 將影像縮到上傳上限並編碼。含透明度 → PNG；否則 → JPEG（品質 92）。
pub fn encode_for_upload(
    img: &RgbaImage,
    max_side: u32,
) -> Result<(String, &'static str), GeminiError> {
    let (small, _) = crate::imageops::downscale_to_fit(img, max_side);
    let has_alpha = small.pixels().any(|p| p[3] < 255);
    let mut buf = Cursor::new(Vec::new());
    let mime = if has_alpha {
        DynamicImage::ImageRgba8(small)
            .write_to(&mut buf, image::ImageFormat::Png)
            .map_err(|e| GeminiError::Other(format!("PNG 編碼失敗：{e}")))?;
        "image/png"
    } else {
        let rgb = DynamicImage::ImageRgba8(small).to_rgb8();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 92);
        enc.encode_image(&rgb)
            .map_err(|e| GeminiError::Other(format!("JPEG 編碼失敗：{e}")))?;
        "image/jpeg"
    };
    Ok((B64.encode(buf.into_inner()), mime))
}

#[derive(Default, Debug)]
pub struct ParsedOutput {
    pub images: Vec<Vec<u8>>,
    pub text: String,
}

/// 遞迴擷取回應中的影像與文字（略過 thought 區塊）。
pub fn extract_output(v: &Value) -> ParsedOutput {
    let mut out = ParsedOutput::default();
    walk(v, &mut out, false);
    out.text = out.text.trim().to_string();
    out
}

fn decode_b64(s: &str) -> Option<Vec<u8>> {
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    B64.decode(cleaned.as_bytes())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(cleaned.as_bytes()))
        .ok()
        .filter(|b| !b.is_empty())
}

fn walk(v: &Value, out: &mut ParsedOutput, in_skip: bool) {
    match v {
        Value::Array(a) => {
            for x in a {
                walk(x, out, in_skip);
            }
        }
        Value::Object(o) => {
            let ty = o.get("type").and_then(Value::as_str).unwrap_or("");
            let is_thought = o.get("thought").and_then(Value::as_bool).unwrap_or(false)
                || ty == "thought"
                || ty == "thought_summary";
            let skip = in_skip || is_thought;
            if skip {
                return; // thought 區塊整個略過（包含中間草稿影像）
            }
            // generateContent：inlineData / inline_data
            for k in ["inlineData", "inline_data"] {
                if let Some(d) = o.get(k).and_then(|x| x.get("data")).and_then(Value::as_str) {
                    let mime = o
                        .get(k)
                        .and_then(|x| x.get("mimeType").or_else(|| x.get("mime_type")))
                        .and_then(Value::as_str)
                        .unwrap_or("image/");
                    if mime.starts_with("image/") {
                        if let Some(b) = decode_b64(d) {
                            out.images.push(b);
                        }
                    }
                }
            }
            // Interactions：{type:"image", data:"..."}
            if ty == "image" {
                if let Some(d) = o.get("data").and_then(Value::as_str) {
                    if let Some(b) = decode_b64(d) {
                        out.images.push(b);
                    }
                }
            }
            if let Some(t) = o.get("text").and_then(Value::as_str) {
                if ty.is_empty() || ty == "text" {
                    if !out.text.is_empty() {
                        out.text.push('\n');
                    }
                    out.text.push_str(t);
                }
            }
            for (k, x) in o {
                if matches!(k.as_str(), "inlineData" | "inline_data" | "data" | "text") {
                    continue;
                }
                walk(x, out, skip);
            }
        }
        _ => {}
    }
}

fn describe_no_image(v: &Value, text: &str) -> String {
    let mut reasons = Vec::new();
    if let Some(r) = v
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
    {
        reasons.push(format!("提示詞被封鎖（{r}）"));
    }
    if let Some(r) = v
        .pointer("/candidates/0/finishReason")
        .and_then(Value::as_str)
    {
        if r != "STOP" {
            reasons.push(format!("結束原因：{r}"));
        }
    }
    if let Some(s) = v.get("status").and_then(Value::as_str) {
        if !s.eq_ignore_ascii_case("completed") {
            reasons.push(format!("狀態：{s}"));
        }
    }
    if let Some(m) = v.pointer("/error/message").and_then(Value::as_str) {
        reasons.push(m.to_string());
    }
    if !text.is_empty() {
        reasons.push(format!(
            "模型文字回覆：{}",
            text.chars().take(500).collect::<String>()
        ));
    }
    if reasons.is_empty() {
        "回應中沒有影像資料（可能因安全政策被過濾，請調整提示詞後重試）".into()
    } else {
        reasons.join("；")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_b64() -> String {
        let img = RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 255]));
        let mut buf = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        B64.encode(buf.into_inner())
    }

    #[test]
    fn parse_generate_content_skips_thoughts() {
        let d = png_b64();
        let v = json!({
            "candidates": [{
                "content": {"parts": [
                    {"text": "thinking...", "thought": true},
                    {"inlineData": {"mimeType": "image/png", "data": "AAAA"}, "thought": true},
                    {"text": "這是結果"},
                    {"inlineData": {"mimeType": "image/png", "data": d}}
                ]},
                "finishReason": "STOP"
            }]
        });
        let p = extract_output(&v);
        assert_eq!(p.images.len(), 1);
        assert_eq!(p.text, "這是結果");
        assert!(image::load_from_memory(&p.images[0]).is_ok());
    }

    #[test]
    fn parse_interactions_format() {
        let d = png_b64();
        let v = json!({
            "id": "abc",
            "status": "completed",
            "steps": [
                {"type": "thought", "summary": [{"type": "image", "data": d}]},
                {"type": "model_output", "content": [
                    {"type": "text", "text": "完成"},
                    {"type": "image", "data": d}
                ]}
            ]
        });
        let p = extract_output(&v);
        assert_eq!(p.images.len(), 1, "thought 內的影像要略過");
        assert_eq!(p.text, "完成");
    }

    #[test]
    fn parse_snake_case_inline_data() {
        let d = png_b64();
        let v = json!({"candidates":[{"content":{"parts":[{"inline_data":{"mime_type":"image/png","data":d}}]}}]});
        assert_eq!(extract_output(&v).images.len(), 1);
    }

    #[test]
    fn no_image_reason() {
        let v = json!({"promptFeedback": {"blockReason": "SAFETY"}});
        let p = extract_output(&v);
        assert!(p.images.is_empty());
        assert!(describe_no_image(&v, &p.text).contains("SAFETY"));
    }

    #[test]
    fn http_error_message_extracted() {
        let e = http_error(429, r#"{"error":{"code":429,"message":"Quota exceeded"}}"#);
        let s = e.to_string();
        assert!(s.contains("Quota exceeded") && s.contains("429"));
        assert!(e.retryable());
        assert!(!http_error(400, "bad").retryable());
    }

    #[test]
    fn encode_picks_format() {
        let opaque = RgbaImage::from_pixel(5000, 10, image::Rgba([1, 2, 3, 255]));
        let (d, m) = encode_for_upload(&opaque, 1000).unwrap();
        assert_eq!(m, "image/jpeg");
        let dec = image::load_from_memory(&B64.decode(d).unwrap()).unwrap();
        assert_eq!(dec.width(), 1000);
        let transparent = RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 10]));
        assert_eq!(
            encode_for_upload(&transparent, 1000).unwrap().1,
            "image/png"
        );
    }

    #[test]
    fn request_bodies() {
        let mut cfg = AppConfig::default();
        cfg.aspect_ratio = "16:9".into();
        cfg.image_size = "2K".into();
        cfg.api_key_protected = String::new();
        std::env::set_var("GEMINI_API_KEY", "test-key");
        let c = GeminiClient::from_config(&cfg).unwrap();
        let imgs = vec![("QUJD".to_string(), "image/png")];
        let b = c.interactions_body("hi", &imgs);
        assert_eq!(b["model"], cfg.model);
        assert_eq!(b["input"][1]["type"], "image");
        assert_eq!(b["response_format"]["aspect_ratio"], "16:9");
        let g = c.generate_content_body("hi", &imgs);
        assert_eq!(g["generationConfig"]["imageConfig"]["imageSize"], "2K");
        assert_eq!(
            g["contents"][0]["parts"][1]["inline_data"]["mime_type"],
            "image/png"
        );
    }
}
