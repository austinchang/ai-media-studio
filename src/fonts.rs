//! 載入系統中文字型（egui 內建字型不含 CJK）。
//! 不把字型打包進 EXE，以避免字型授權問題並縮小檔案。

use egui::{FontData, FontDefinitions, FontFamily};
use std::path::PathBuf;
use std::sync::Arc;

/// (路徑, TTC 索引)；依優先順序嘗試。
fn candidates() -> Vec<(PathBuf, u32)> {
    let mut v = Vec::new();
    if cfg!(windows) {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        let f = PathBuf::from(windir).join("Fonts");
        v.push((f.join("msjh.ttc"), 0)); // 微軟正黑體
        v.push((f.join("msjh.ttf"), 0));
        v.push((f.join("mingliu.ttc"), 0)); // 細明體
        v.push((f.join("msyh.ttc"), 0)); // 微軟雅黑（簡中系統備援）
        v.push((f.join("simsun.ttc"), 0));
        v.push((f.join("YuGothM.ttc"), 0));
        v.push((f.join("malgun.ttf"), 0));
    } else if cfg!(target_os = "macos") {
        v.push(("/System/Library/Fonts/PingFang.ttc".into(), 0));
        v.push(("/System/Library/Fonts/STHeiti Medium.ttc".into(), 0));
    } else {
        // Noto Sans CJK TTC 順序：JP, KR, SC, TC, HK → TC = 3
        v.push((
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc".into(),
            3,
        ));
        v.push((
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc".into(),
            3,
        ));
        v.push(("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc".into(), 0));
        v.push((
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf".into(),
            0,
        ));
    }
    v
}

/// 套用字型；回傳實際載入的字型路徑（找不到時回傳 None，介面中文將顯示為方塊）。
pub fn install(ctx: &egui::Context, custom: &str) -> Option<PathBuf> {
    let mut list = Vec::new();
    if !custom.trim().is_empty() {
        list.push((PathBuf::from(custom.trim()), 0));
    }
    list.extend(candidates());
    for (path, index) in list {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let mut fd = FontData::from_owned(bytes);
        fd.index = index;
        let mut defs = FontDefinitions::default();
        defs.font_data.insert("cjk".into(), Arc::new(fd));
        for fam in [FontFamily::Proportional, FontFamily::Monospace] {
            // 放在最後：拉丁字元仍用 egui 預設字型，中文字自動退回 CJK 字型
            defs.families.entry(fam).or_default().push("cjk".into());
        }
        ctx.set_fonts(defs);
        log::info!("已載入字型 {} (index {index})", path.display());
        return Some(path);
    }
    log::warn!("找不到任何中文字型，請於設定中指定字型檔");
    None
}
