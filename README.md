<div align="center">

# AI Media Studio

**用一句話修圖，用一支 EXE 剪片。**

Rust 打造的 Windows 影音照片編輯器，內建 Google Gemini「Nano Banana」AI 修圖與 ffmpeg 影片剪輯。
免安裝、單一執行檔、離線也能做一般編輯。

![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D6)
![Rust](https://img.shields.io/badge/Rust-egui%200.38-B7410E)
![AI](https://img.shields.io/badge/AI-Gemini%20Nano%20Banana%202.1-4285F4)
![License](https://img.shields.io/badge/license-MIT-green)

[![build-windows](https://github.com/austinchang/ai-media-studio/actions/workflows/build.yml/badge.svg)](https://github.com/austinchang/ai-media-studio/actions/workflows/build.yml)

</div>

![照片編輯主畫面](docs/screenshots/01-photo-editor.png)

---

## 它能幫你做什麼

| | |
|---|---|
| 🪄 **一句話修圖** | 「把背景換成海邊夕陽」「修復這張老照片並上色」「做成電商白底產品照」：輸入中文或英文，AI 直接改好 |
| 🎯 **只改你圈的地方** | 用筆刷把要修改的區域塗紅，AI 只動那一塊。其餘像素**保證原封不動**，解析度也維持原圖 |
| 🎨 **專業級調色，即時預覽** | 曝光、對比、色溫、色相、暗角等 12 項調整，拖動滑桿立刻看到結果，滿意再套用 |
| 🎬 **剪片不必開大軟體** | 逐格找切點、一鍵輸出 MP4 / WebM / GIF / MP3，支援調色、旋轉、變速、靜音 |
| 🤖 **AI 影片風格化** | 把一段影片逐格轉成動畫、賽博龐克、黏土動畫等風格，並保留原音軌 |
| 🔐 **金鑰安全、費用可控** | API Key 以 Windows DPAPI 加密；AI 影片執行前顯示呼叫次數，並有上限保護 |
| ↩️ **不怕改壞** | 每一步都可復原/重做，可隨時「對照原圖」，存檔採原子寫入，不會留下半截壞檔 |

## 介面一覽

### AI 遮罩區域重繪：只改塗紅的地方

把要修改的區域塗紅、選「移除遮罩區域物件」等範本或自己寫提示詞，按一下「AI 修改目前影像」。結果會依遮罩羽化後合成回原圖，右側同時顯示模型回覆，左側歷史紀錄多一筆可復原的步驟。

![AI 遮罩區域重繪](docs/screenshots/02-ai-mask-edit.png)

### 色彩調整：縮圖即時預覽，原解析度套用

滑桿調整在預覽縮圖上即時計算。按下「套用調整」後，才在背景以全解析度處理，大圖也不會卡住介面。

![色彩調整即時預覽](docs/screenshots/03-color-adjust.png)

### 影片剪輯：逐格定位、設定區間、一鍵匯出

拖動時間軸逐格預覽，「設為起點 / 設為終點」標出剪輯區間（黃色條）。左側設定調色、旋轉、縮放、變速與輸出格式；「以 ffplay 預覽」可連同調整效果即時播放。

![影片剪輯](docs/screenshots/04-video-editor.png)

### 設定：一次搞定金鑰、模型與公司網路

貼上 API Key 按「測試連線」立即驗證。模型可一鍵切換，也可輸入未來新模型 ID；公司 Proxy、ffmpeg 路徑、費用上限都在這裡。

![設定](docs/screenshots/05-settings.png)

## 三步驟開始使用

```text
1. 下載 Releases / Actions 產出的 AiMediaStudio-win64.zip 並解壓縮
2. （要剪影片才需要）在資料夾內執行：
   powershell -ExecutionPolicy Bypass -File .\get-ffmpeg.ps1
3. 開啟 AiMediaStudio.exe → 貼上 Gemini API Key → 測試連線 → 開始修圖
```

> 取得 API Key：[Google AI Studio](https://aistudio.google.com/apikey)。不設定金鑰也能使用所有非 AI 功能。

> **關於「Nano Banana 3」**：截至 2026-12，Gemini API 官方模型清單中**沒有** Nano Banana 3。目前最新的是 **Nano Banana 2.1（`gemini-nano-banana-2.1`）**，本程式預設使用它。模型 ID 可在「設定」中自由輸入，日後 Google 推出新版時**直接填入新 ID 即可，不需改程式**。

---

## 1. 完整功能清單

| 類別 | 功能 |
|---|---|
| **照片：色彩調整** | 曝光、亮度、對比、飽和度、自然飽和度、色相、色溫、色調、Gamma、暗角、銳利化、模糊（縮圖即時預覽 → 套用到原解析度） |
| **照片：濾鏡** | 自動色階、黑白、懷舊褐色、負片、銳利化、降噪（中值）、邊緣偵測、浮雕、馬賽克、色調分離、高斯模糊 |
| **照片：變換** | 旋轉 90/180/270、水平/垂直翻轉、框選裁切（三分線輔助）、縮放尺寸（Lanczos3、鎖定比例） |
| **AI 修圖** | 整張修改、**遮罩區域重繪**（只改塗紅處，其他像素保證不變）、純文字生成新圖、最多 8 張參考圖融合、12 種預設範本、長寬比/解析度（1K/2K/4K） |
| **影片：剪輯** | 時間軸逐格瀏覽、設定起訖點、不重新編碼快速剪輯、亮度/對比/飽和度/Gamma、旋轉翻轉、縮放（360p–4K）、變速 0.25–4×（音訊同步、音高不變）、靜音 |
| **影片：輸出** | MP4（H.264+AAC）、WebM（VP9+Opus）、GIF（調色盤最佳化）、MP3 |
| **AI 影片** | 依指定 fps 抽影格 → 逐張 AI 風格化 → 以第一張結果做風格參考提高一致性 → 合成影片並保留原音軌 |
| **其他** | 復原/重做（記憶體上限控管）、歷史紀錄跳轉、對照原圖、剪貼簿貼上/複製、拖放開檔、深淺色主題、可攜模式 |

## 2. 系統架構

```mermaid
flowchart LR
    subgraph UI["UI 執行緒（egui）"]
        A[照片畫布<br/>縮放/平移/遮罩/裁切] --- B[左側：調整/濾鏡/變換/歷史]
        A --- C[右側：AI 面板]
        D[影片預覽 + 時間軸]
    end
    subgraph BG["背景執行緒（一次一個主要工作，可取消）"]
        E[imageops<br/>rayon 平行運算]
        F[gemini 客戶端<br/>重試/逾時/解析]
        G[video<br/>ffmpeg / ffprobe 子程序]
    end
    UI -- spawn_job --> BG
    BG -- mpsc JobOutput --> UI
    F -- HTTPS x-goog-api-key --> H[(Gemini API<br/>Interactions /<br/>generateContent)]
    G -- 子程序 --> I[(ffmpeg.exe<br/>ffprobe.exe<br/>ffplay.exe)]
    J[(config.json<br/>DPAPI 加密金鑰)] --- UI
```

### AI 遮罩區域重繪流程

```mermaid
sequenceDiagram
    participant U as 使用者
    participant App as AiMediaStudio
    participant G as Gemini
    U->>App: 用遮罩筆刷塗紅要修改的區域
    U->>App: 輸入提示詞 → 「AI 修改目前影像」
    App->>App: 原圖（縮至上傳上限）＋紅色標示圖
    App->>G: 提示詞 + 2 張圖（+參考圖）
    G-->>App: 編輯後影像
    App->>App: 依遮罩（羽化）合成回「原解析度原圖」
    App->>U: 新增一筆歷史紀錄（可復原）
```

### 模組說明

| 檔案 | 職責 |
|---|---|
| `src/main.rs` | 進入點、日誌、panic 攔截、`--selftest` / `--version`、視窗設定 |
| `src/app.rs` | 所有 UI、背景工作排程、存檔/開檔、剪貼簿 |
| `src/imageops.rs` | 色彩調整、濾鏡、變換、遮罩繪製與合成（純函式、可單元測試） |
| `src/history.rs` | 復原/重做，以位元組＋步數雙上限控管記憶體 |
| `src/gemini.rs` | Gemini 客戶端（兩種 API、重試、輪詢、遞迴解析、略過 thought 草稿圖） |
| `src/video.rs` | ffprobe 解析、擷取畫面、匯出、AI 影片管線、進度與取消 |
| `src/config.rs` | 設定檔（原子寫入、損毀自動備份）、API 金鑰 DPAPI 加密 |
| `src/fonts.rs` | 載入系統中文字型（微軟正黑體優先） |
| `src/selftest.rs` | 部署後煙霧測試 |

## 3. 部署（使用者）

| 步驟 | 動作 | 說明 |
|---|---|---|
| 1 | 解壓縮 `AiMediaStudio-win64.zip` 到任一資料夾，例如 `D:\Tools\AiMediaStudio\` | 免安裝 |
| 2 | （影片功能需要）在該資料夾執行：`powershell -ExecutionPolicy Bypass -File .\get-ffmpeg.ps1` | 下載 ffmpeg/ffprobe/ffplay 到 EXE 旁。也可自行放置或於設定中指定路徑 |
| 3 | 雙擊 `AiMediaStudio.exe` | 第一次啟動會自動開啟「設定」 |
| 4 | 到 [Google AI Studio](https://aistudio.google.com/apikey) 建立 API Key，貼到設定 →「儲存金鑰」→「測試連線」 | 金鑰以 Windows DPAPI 加密，只有目前 Windows 帳號能解密 |
| 5 | （選用）可攜模式：在 EXE 旁建立空檔案 `portable.flag` | 設定/日誌改存在 `EXE目錄\data\`，適合隨身碟或產線電腦 |

### 驗證是否部署成功

```bat
AiMediaStudio.exe --selftest
AiMediaStudio.exe --selftest --selftest-ai   :: 會真的呼叫一次 Gemini（少量費用）
```

預期輸出（全部 PASS，Gemini 未設定金鑰時為 SKIP）：

```
[PASS] 資料夾可寫入
[PASS] 影像處理（調整/濾鏡/變換/存檔）  PNG/JPG/WebP/BMP/TIFF 讀寫正常
[PASS] ffmpeg 版本 / 產生測試影片 / ffprobe / 擷取畫面
[PASS] 匯出 MP4 / WebM / GIF / MP3 / 不重新編碼
[PASS] Gemini 連線/金鑰/模型  連線成功：金鑰有效，模型「…」可用
結果：12 通過，0 失敗（加上 --selftest-ai 為 13 項）
```

結束代碼 `0` = 全部通過，`1` = 有項目失敗（可用於自動化部署檢查）。

### 還原 / 移除

| 情境 | 作法 |
|---|---|
| 退回舊版 | 以舊版 `AiMediaStudio.exe` 覆蓋即可；設定檔格式向下相容（未知欄位忽略、缺少欄位用預設值） |
| 設定錯亂 | 刪除或改名 `%APPDATA%\AiMediaStudio\AiMediaStudio\config\config.json`（可攜模式為 `data\config.json`），重新啟動即恢復預設；或在設定視窗按「還原預設值」 |
| 設定檔損毀 | 程式會自動改名為 `config.json.corrupt` 並以預設值啟動 |
| 完全移除 | 刪除程式資料夾 + 上述設定資料夾 |
| 換電腦/換帳號 | DPAPI 金鑰無法跨帳號解密 → 重新輸入金鑰，或改用環境變數 `GEMINI_API_KEY` |

## 4. 設定項目

| 項目 | 預設值 | 說明 |
|---|---|---|
| 模型 ID | `gemini-nano-banana-2.1` | 可選 Nano Banana Pro（`gemini-3-pro-image`）、2（`gemini-3.1-flash-image`）、2 Lite（`gemini-3.1-flash-lite-image`）或自行輸入 |
| 呼叫方式 | Interactions API | 若遇到 400/404，可切換為 generateContent（傳統） |
| API 位址 | `https://generativelanguage.googleapis.com` | 可改為公司代理閘道 |
| Api-Revision | `2026-05-20` | Interactions API 版本標頭 |
| 上傳長邊上限 | 2048 px | 超過會等比縮小再上傳，降低流量與費用 |
| 逾時 / 重試 | 300 秒 / 3 次 | 429、5xx、網路錯誤自動指數退避重試，遵守 `Retry-After` |
| HTTPS Proxy | （空） | 空白＝讀環境變數 `HTTPS_PROXY`。TLS 使用 Windows SChannel，**信任系統憑證庫**，公司 SSL 檢查環境可直接使用 |
| AI 影片影格上限 | 120 | 費用保護：超過即拒絕執行 |
| 歷史紀錄上限 | 1536 MB / 60 步 | 超過時自動丟棄最舊紀錄 |

**環境變數**：`GEMINI_API_KEY`（優先於設定檔）、`HTTPS_PROXY`。

**資料位置**：設定 `config.json`、日誌 `logs\app.log`（超過 5 MB 輪替）、AI 影片暫存 `work\`（成功後自動清除，失敗時保留以便除錯）。

## 5. 快捷鍵

| 按鍵 | 功能 | 按鍵 | 功能 |
|---|---|---|---|
| Ctrl+O | 開啟 | Ctrl+Z | 復原 |
| Ctrl+S | 儲存 | Ctrl+Y / Ctrl+Shift+Z | 重做 |
| Ctrl+Shift+S | 另存新檔 | Ctrl+0 | 符合視窗 |
| Ctrl+V / Ctrl+C | 貼上/複製影像 | Ctrl+1 | 100% |
| 滾輪 | 以游標為中心縮放 | 中鍵拖曳 | 任何工具下平移 |

## 6. 自行建置

### A. Windows 原生（建議）

需求：[Rust](https://rustup.rs)（MSVC 工具鏈）＋ Visual Studio Build Tools（勾選「使用 C++ 的桌面開發」）。

```bat
build-windows.bat
```

會依序執行單元測試 → Release 建置 → 輸出 `dist\AiMediaStudio.exe`。

### B. Linux 交叉編譯

```bash
sudo apt-get install -y mingw-w64
rustup target add x86_64-pc-windows-gnu
./scripts/build-windows-cross.sh          # 無法用 rustup 下載 target 時加 BUILD_STD=1
```

### C. GitHub Actions

推送到 GitHub 後，`.github/workflows/build.yml` 會在 **windows-latest** 上執行 clippy、單元測試、建置、下載 ffmpeg 並跑 `--selftest`，產出 `AiMediaStudio-win64.zip`。推送 `v*` 標籤會自動建立 Release。

### 測試

```bash
cargo test                                   # 28 項單元測試
# AI 影片端對端（使用本機模擬 Gemini 伺服器，不花費用；需 Python + Pillow + ffmpeg）
python3 tools/mock_gemini.py 18080 &
MOCK_GEMINI_BASE=http://127.0.0.1:18080 GEMINI_API_KEY=test-key cargo test -- --ignored ai_video_end_to_end
```

## 7. 已知限制與注意事項

| 項目 | 說明 |
|---|---|
| 影片預覽 | 主視窗為逐格擷取預覽（拖曳時間軸），連續播放請用「以 ffplay 預覽區間」 |
| AI 影片一致性 | 逐格生成會有閃爍；「風格參考」可改善但無法完全消除。低 AI fps（2–6）呈現定格動畫效果 |
| 去背 | Gemini 不輸出透明背景，「移除背景」範本輸出白底 |
| 遮罩 | 旋轉/裁切/縮放後遮罩會清空（尺寸改變） |
| 費用 | 每次 AI 呼叫依 Google 計價；AI 影片會呼叫「影格數」次，執行前會顯示次數並要求確認 |
| 浮水印 | Gemini 生成/編輯的影像含 SynthID 隱形浮水印 |
| ffmpeg 授權 | `get-ffmpeg.ps1` 下載 GPL 版 ffmpeg，屬獨立執行檔、以子程序呼叫，不與本程式連結 |
| 顯示需求 | OpenGL 2.0+；遠端桌面或無 GPU 虛擬機若無法啟動，請更新顯示驅動 |
