//! 影像處理核心：色彩調整、濾鏡、幾何變換、遮罩合成。
//!
//! 設計原則：
//! - 全部為純函式（輸入 `&RgbaImage`、輸出新影像），方便復原/重做與單元測試。
//! - 逐像素運算以 rayon 依「列」平行處理。
//! - Alpha 通道一律保留不變（除非該操作本身就是處理 alpha）。

use image::{imageops, GrayImage, ImageBuffer, Luma, Rgba, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// 非破壞性色彩調整參數；全部為 0（或 gamma=1）時代表「無調整」。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Adjustments {
    /// 曝光 EV，-3.0 ~ +3.0
    pub exposure: f32,
    /// 亮度，-100 ~ +100
    pub brightness: f32,
    /// 對比，-100 ~ +100
    pub contrast: f32,
    /// 飽和度，-100 ~ +100
    pub saturation: f32,
    /// 自然飽和度，-100 ~ +100（對低飽和像素影響較大）
    pub vibrance: f32,
    /// 色相旋轉角度，-180 ~ +180
    pub hue: f32,
    /// 色溫，-100（冷）~ +100（暖）
    pub temperature: f32,
    /// 色調，-100（綠）~ +100（洋紅）
    pub tint: f32,
    /// Gamma，0.2 ~ 3.0（1.0 = 不變）
    pub gamma: f32,
    /// 暗角強度，0 ~ 100
    pub vignette: f32,
    /// 銳利化強度，0 ~ 100
    pub sharpen: f32,
    /// 模糊半徑（像素），0 ~ 50
    pub blur: f32,
}

impl Default for Adjustments {
    fn default() -> Self {
        Self {
            exposure: 0.0,
            brightness: 0.0,
            contrast: 0.0,
            saturation: 0.0,
            vibrance: 0.0,
            hue: 0.0,
            temperature: 0.0,
            tint: 0.0,
            gamma: 1.0,
            vignette: 0.0,
            sharpen: 0.0,
            blur: 0.0,
        }
    }
}

impl Adjustments {
    pub fn is_identity(&self) -> bool {
        *self == Self::default()
    }

    fn has_pixel_ops(&self) -> bool {
        self.exposure != 0.0
            || self.brightness != 0.0
            || self.contrast != 0.0
            || self.saturation != 0.0
            || self.vibrance != 0.0
            || self.hue != 0.0
            || self.temperature != 0.0
            || self.tint != 0.0
            || (self.gamma - 1.0).abs() > f32::EPSILON
            || self.vignette != 0.0
    }

    /// 回傳經過範圍限制的副本，避免外部傳入異常值（NaN、超出範圍）。
    pub fn sanitized(&self) -> Self {
        fn c(v: f32, lo: f32, hi: f32, def: f32) -> f32 {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                def
            }
        }
        Self {
            exposure: c(self.exposure, -3.0, 3.0, 0.0),
            brightness: c(self.brightness, -100.0, 100.0, 0.0),
            contrast: c(self.contrast, -100.0, 100.0, 0.0),
            saturation: c(self.saturation, -100.0, 100.0, 0.0),
            vibrance: c(self.vibrance, -100.0, 100.0, 0.0),
            hue: c(self.hue, -180.0, 180.0, 0.0),
            temperature: c(self.temperature, -100.0, 100.0, 0.0),
            tint: c(self.tint, -100.0, 100.0, 0.0),
            gamma: c(self.gamma, 0.2, 3.0, 1.0),
            vignette: c(self.vignette, 0.0, 100.0, 0.0),
            sharpen: c(self.sharpen, 0.0, 100.0, 0.0),
            blur: c(self.blur, 0.0, 50.0, 0.0),
        }
    }
}

/// 套用色彩調整。`scale` 為「此影像相對於原始解析度的縮放比例」，
/// 用於讓預覽（縮小圖）上的模糊/銳利化半徑與原圖視覺一致。
pub fn apply_adjustments(src: &RgbaImage, adj: &Adjustments, scale: f32) -> RgbaImage {
    let adj = adj.sanitized();
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let mut out = if adj.has_pixel_ops() {
        pixel_adjust(src, &adj)
    } else {
        src.clone()
    };
    if adj.blur > 0.0 {
        let sigma = (adj.blur * scale).max(0.3);
        out = imageops::fast_blur(&out, sigma);
    }
    if adj.sharpen > 0.0 {
        let sigma = (1.0 + adj.sharpen / 50.0) * scale.max(0.25);
        let threshold = 2;
        // unsharpen 的強度與 sigma 有關；強度分兩段：0~100 映射到 1~2 次疊加。
        out = imageops::unsharpen(&out, sigma, threshold);
        if adj.sharpen > 60.0 {
            out = imageops::unsharpen(&out, sigma * 0.6, threshold);
        }
    }
    out
}

fn pixel_adjust(src: &RgbaImage, a: &Adjustments) -> RgbaImage {
    let (w, h) = src.dimensions();
    let mut out = src.clone();
    if w == 0 || h == 0 {
        return out;
    }
    let exposure_mul = 2f32.powf(a.exposure);
    let bright = a.brightness / 200.0;
    let contrast = if a.contrast >= 0.0 {
        1.0 + a.contrast / 100.0 * 2.0
    } else {
        1.0 + a.contrast / 100.0
    };
    let sat = 1.0 + a.saturation / 100.0;
    let vib = a.vibrance / 100.0;
    let temp = a.temperature / 100.0 * 0.12;
    let tint = a.tint / 100.0 * 0.10;
    let inv_gamma = 1.0 / a.gamma;
    let vignette = a.vignette / 100.0;
    let do_hue = a.hue != 0.0;
    // YIQ 空間的色相旋轉矩陣
    let (hs, hc) = (a.hue.to_radians().sin(), a.hue.to_radians().cos());
    let hue_m = {
        let (u, w2) = (hc, hs);
        [
            [
                0.299 + 0.701 * u + 0.168 * w2,
                0.587 - 0.587 * u + 0.330 * w2,
                0.114 - 0.114 * u - 0.497 * w2,
            ],
            [
                0.299 - 0.299 * u - 0.328 * w2,
                0.587 + 0.413 * u + 0.035 * w2,
                0.114 - 0.114 * u + 0.292 * w2,
            ],
            [
                0.299 - 0.300 * u + 1.250 * w2,
                0.587 - 0.588 * u - 1.050 * w2,
                0.114 + 0.886 * u - 0.203 * w2,
            ],
        ]
    };
    let cx = (w as f32 - 1.0) / 2.0;
    let cy = (h as f32 - 1.0) / 2.0;
    let max_d2 = (cx * cx + cy * cy).max(1.0);
    let do_gamma = (a.gamma - 1.0).abs() > f32::EPSILON;

    let row_len = w as usize * 4;
    out.par_chunks_mut(row_len)
        .enumerate()
        .for_each(|(y, row)| {
            let dy = y as f32 - cy;
            for x in 0..w as usize {
                let p = &mut row[x * 4..x * 4 + 4];
                let mut r = p[0] as f32 / 255.0;
                let mut g = p[1] as f32 / 255.0;
                let mut b = p[2] as f32 / 255.0;

                r *= exposure_mul;
                g *= exposure_mul;
                b *= exposure_mul;

                r += bright;
                g += bright;
                b += bright;

                r = (r - 0.5) * contrast + 0.5;
                g = (g - 0.5) * contrast + 0.5;
                b = (b - 0.5) * contrast + 0.5;

                r += temp;
                b -= temp;
                g -= tint;

                if do_hue {
                    let nr = hue_m[0][0] * r + hue_m[0][1] * g + hue_m[0][2] * b;
                    let ng = hue_m[1][0] * r + hue_m[1][1] * g + hue_m[1][2] * b;
                    let nb = hue_m[2][0] * r + hue_m[2][1] * g + hue_m[2][2] * b;
                    r = nr;
                    g = ng;
                    b = nb;
                }

                let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                let mut s_factor = sat;
                if vib != 0.0 {
                    let mx = r.max(g).max(b);
                    let mn = r.min(g).min(b);
                    let cur_sat = (mx - mn).clamp(0.0, 1.0);
                    s_factor *= 1.0 + vib * (1.0 - cur_sat);
                }
                r = l + (r - l) * s_factor;
                g = l + (g - l) * s_factor;
                b = l + (b - l) * s_factor;

                r = r.clamp(0.0, 1.0);
                g = g.clamp(0.0, 1.0);
                b = b.clamp(0.0, 1.0);

                if do_gamma {
                    r = r.powf(inv_gamma);
                    g = g.powf(inv_gamma);
                    b = b.powf(inv_gamma);
                }

                if vignette > 0.0 {
                    let dx = x as f32 - cx;
                    let d2 = (dx * dx + dy * dy) / max_d2;
                    let f = (1.0 - vignette * d2 * d2.sqrt()).clamp(0.0, 1.0);
                    r *= f;
                    g *= f;
                    b *= f;
                }

                p[0] = to_u8(r);
                p[1] = to_u8(g);
                p[2] = to_u8(b);
            }
        });
    out
}

#[inline]
fn to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// 一鍵濾鏡。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Filter {
    Grayscale,
    Sepia,
    Invert,
    AutoLevels,
    EdgeDetect,
    Emboss,
    Pixelate(u32),
    Posterize(u8),
    Denoise,
    GaussianBlur(f32),
    Sharpen,
}

impl Filter {
    pub fn label(&self) -> String {
        match self {
            Filter::Grayscale => "黑白".into(),
            Filter::Sepia => "懷舊褐色".into(),
            Filter::Invert => "負片".into(),
            Filter::AutoLevels => "自動色階".into(),
            Filter::EdgeDetect => "邊緣偵測".into(),
            Filter::Emboss => "浮雕".into(),
            Filter::Pixelate(n) => format!("馬賽克 {n}px"),
            Filter::Posterize(n) => format!("色調分離 {n} 階"),
            Filter::Denoise => "降噪（中值）".into(),
            Filter::GaussianBlur(s) => format!("高斯模糊 σ={s:.1}"),
            Filter::Sharpen => "銳利化".into(),
        }
    }
}

pub fn apply_filter(src: &RgbaImage, f: Filter) -> RgbaImage {
    match f {
        Filter::Grayscale => map_pixels(src, |r, g, b| {
            let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            (l, l, l)
        }),
        Filter::Sepia => map_pixels(src, |r, g, b| {
            (
                0.393 * r + 0.769 * g + 0.189 * b,
                0.349 * r + 0.686 * g + 0.168 * b,
                0.272 * r + 0.534 * g + 0.131 * b,
            )
        }),
        Filter::Invert => map_pixels(src, |r, g, b| (1.0 - r, 1.0 - g, 1.0 - b)),
        Filter::AutoLevels => auto_levels(src),
        Filter::EdgeDetect => {
            let k = [-1.0, -1.0, -1.0, -1.0, 8.0, -1.0, -1.0, -1.0, -1.0];
            keep_alpha(src, imageops::filter3x3(src, &k))
        }
        Filter::Emboss => {
            let k = [-2.0, -1.0, 0.0, -1.0, 1.0, 1.0, 0.0, 1.0, 2.0];
            keep_alpha(src, imageops::filter3x3(src, &k))
        }
        Filter::Pixelate(n) => pixelate(src, n.max(2)),
        Filter::Posterize(levels) => {
            let lv = levels.clamp(2, 64) as f32 - 1.0;
            map_pixels(src, move |r, g, b| {
                (
                    (r * lv).round() / lv,
                    (g * lv).round() / lv,
                    (b * lv).round() / lv,
                )
            })
        }
        Filter::Denoise => median3(src),
        Filter::GaussianBlur(s) => imageops::blur(src, s.clamp(0.1, 100.0)),
        Filter::Sharpen => imageops::unsharpen(src, 1.2, 1),
    }
}

fn map_pixels<F>(src: &RgbaImage, f: F) -> RgbaImage
where
    F: Fn(f32, f32, f32) -> (f32, f32, f32) + Sync,
{
    let mut out = src.clone();
    out.par_chunks_mut(4).for_each(|p| {
        let (r, g, b) = f(
            p[0] as f32 / 255.0,
            p[1] as f32 / 255.0,
            p[2] as f32 / 255.0,
        );
        p[0] = to_u8(r);
        p[1] = to_u8(g);
        p[2] = to_u8(b);
    });
    out
}

/// filter3x3 會一併處理 alpha，這裡把原本的 alpha 還原。
fn keep_alpha(src: &RgbaImage, mut out: RgbaImage) -> RgbaImage {
    for (o, s) in out.pixels_mut().zip(src.pixels()) {
        o[3] = s[3];
    }
    out
}

/// 依各通道 0.5% / 99.5% 百分位數做線性拉伸。
fn auto_levels(src: &RgbaImage) -> RgbaImage {
    let mut hist = [[0u64; 256]; 3];
    let mut total = 0u64;
    for p in src.pixels() {
        if p[3] == 0 {
            continue;
        }
        for c in 0..3 {
            hist[c][p[c] as usize] += 1;
        }
        total += 1;
    }
    if total == 0 {
        return src.clone();
    }
    let lo_cut = (total as f64 * 0.005) as u64;
    let hi_cut = (total as f64 * 0.995) as u64;
    let mut lut = [[0u8; 256]; 3];
    for c in 0..3 {
        let mut acc = 0u64;
        let mut lo = 0usize;
        let mut hi = 255usize;
        let mut lo_found = false;
        for (i, &n) in hist[c].iter().enumerate() {
            acc += n;
            if !lo_found && acc > lo_cut {
                lo = i;
                lo_found = true;
            }
            if acc >= hi_cut {
                hi = i;
                break;
            }
        }
        if hi <= lo {
            for (i, v) in lut[c].iter_mut().enumerate() {
                *v = i as u8;
            }
            continue;
        }
        let range = (hi - lo) as f32;
        for (i, v) in lut[c].iter_mut().enumerate() {
            let t = (i as f32 - lo as f32) / range;
            *v = to_u8(t);
        }
    }
    let mut out = src.clone();
    out.par_chunks_mut(4).for_each(|p| {
        p[0] = lut[0][p[0] as usize];
        p[1] = lut[1][p[1] as usize];
        p[2] = lut[2][p[2] as usize];
    });
    out
}

fn pixelate(src: &RgbaImage, block: u32) -> RgbaImage {
    let (w, h) = src.dimensions();
    let mut out = src.clone();
    let mut by = 0;
    while by < h {
        let mut bx = 0;
        while bx < w {
            let ex = (bx + block).min(w);
            let ey = (by + block).min(h);
            let mut acc = [0u64; 4];
            let mut n = 0u64;
            for y in by..ey {
                for x in bx..ex {
                    let p = src.get_pixel(x, y);
                    for c in 0..4 {
                        acc[c] += p[c] as u64;
                    }
                    n += 1;
                }
            }
            let avg = Rgba([
                (acc[0] / n) as u8,
                (acc[1] / n) as u8,
                (acc[2] / n) as u8,
                (acc[3] / n) as u8,
            ]);
            for y in by..ey {
                for x in bx..ex {
                    out.put_pixel(x, y, avg);
                }
            }
            bx += block;
        }
        by += block;
    }
    out
}

fn median3(src: &RgbaImage) -> RgbaImage {
    let (w, h) = src.dimensions();
    if w < 3 || h < 3 {
        return src.clone();
    }
    let mut out = src.clone();
    let row_len = w as usize * 4;
    out.par_chunks_mut(row_len)
        .enumerate()
        .for_each(|(y, row)| {
            let y = y as u32;
            if y == 0 || y == h - 1 {
                return;
            }
            for x in 1..w - 1 {
                for c in 0..3 {
                    let mut v = [0u8; 9];
                    let mut i = 0;
                    for dy in 0..3 {
                        for dx in 0..3 {
                            v[i] = src.get_pixel(x + dx - 1, y + dy - 1)[c];
                            i += 1;
                        }
                    }
                    v.sort_unstable();
                    row[x as usize * 4 + c] = v[4];
                }
            }
        });
    out
}

/// 幾何變換。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Transform {
    Rotate90,
    Rotate180,
    Rotate270,
    FlipH,
    FlipV,
    /// x, y, w, h（原圖像素座標）
    Crop(u32, u32, u32, u32),
    /// 新寬、新高
    Resize(u32, u32),
}

impl Transform {
    pub fn label(&self) -> String {
        match self {
            Transform::Rotate90 => "順時針旋轉 90°".into(),
            Transform::Rotate180 => "旋轉 180°".into(),
            Transform::Rotate270 => "逆時針旋轉 90°".into(),
            Transform::FlipH => "水平翻轉".into(),
            Transform::FlipV => "垂直翻轉".into(),
            Transform::Crop(_, _, w, h) => format!("裁切為 {w}×{h}"),
            Transform::Resize(w, h) => format!("縮放為 {w}×{h}"),
        }
    }
}

/// 單邊上限，避免使用者誤輸入導致配置數十 GB 記憶體。
pub const MAX_DIMENSION: u32 = 16384;

pub fn apply_transform(src: &RgbaImage, t: Transform) -> Result<RgbaImage, String> {
    let (w, h) = src.dimensions();
    Ok(match t {
        Transform::Rotate90 => imageops::rotate90(src),
        Transform::Rotate180 => imageops::rotate180(src),
        Transform::Rotate270 => imageops::rotate270(src),
        Transform::FlipH => imageops::flip_horizontal(src),
        Transform::FlipV => imageops::flip_vertical(src),
        Transform::Crop(x, y, cw, ch) => {
            if cw == 0 || ch == 0 {
                return Err("裁切範圍為空".into());
            }
            if x >= w || y >= h {
                return Err("裁切起點超出影像範圍".into());
            }
            let cw = cw.min(w - x);
            let ch = ch.min(h - y);
            imageops::crop_imm(src, x, y, cw, ch).to_image()
        }
        Transform::Resize(nw, nh) => {
            if nw == 0 || nh == 0 {
                return Err("尺寸不可為 0".into());
            }
            if nw > MAX_DIMENSION || nh > MAX_DIMENSION {
                return Err(format!("單邊不可超過 {MAX_DIMENSION} 像素"));
            }
            imageops::resize(src, nw, nh, imageops::FilterType::Lanczos3)
        }
    })
}

/// 等比例縮小到 `max_side` 以內（不放大）。回傳 (影像, 縮放比例)。
pub fn downscale_to_fit(src: &RgbaImage, max_side: u32) -> (RgbaImage, f32) {
    let (w, h) = src.dimensions();
    let m = w.max(h);
    if m <= max_side || m == 0 {
        return (src.clone(), 1.0);
    }
    let s = max_side as f32 / m as f32;
    let nw = ((w as f32 * s).round() as u32).max(1);
    let nh = ((h as f32 * s).round() as u32).max(1);
    (
        imageops::resize(src, nw, nh, imageops::FilterType::Triangle),
        s,
    )
}

/// 產生「把遮罩區域以半透明紅色標示」的參考圖，給 AI 理解要修改的位置。
/// `mask` 尺寸可與 `img` 不同，會自動縮放對齊。
pub fn mask_highlight(img: &RgbaImage, mask: &GrayImage) -> RgbaImage {
    let (w, h) = img.dimensions();
    let m = resize_mask(mask, w, h);
    let mut out = img.clone();
    out.par_chunks_mut(4)
        .zip(m.par_iter())
        .for_each(|(p, &mv)| {
            if mv > 0 {
                let a = mv as f32 / 255.0 * 0.55;
                p[0] = to_u8((p[0] as f32 / 255.0) * (1.0 - a) + a);
                p[1] = to_u8((p[1] as f32 / 255.0) * (1.0 - a));
                p[2] = to_u8((p[2] as f32 / 255.0) * (1.0 - a));
            }
        });
    out
}

pub fn resize_mask(mask: &GrayImage, w: u32, h: u32) -> GrayImage {
    if mask.dimensions() == (w, h) {
        return mask.clone();
    }
    imageops::resize(mask, w, h, imageops::FilterType::Triangle)
}

/// 依遮罩（含羽化）把 `edited` 合成回 `original`；遮罩外保持原圖像素。
/// `edited` 尺寸不同時會先縮放到原圖尺寸。
pub fn composite_with_mask(
    original: &RgbaImage,
    edited: &RgbaImage,
    mask: &GrayImage,
    feather_px: f32,
) -> RgbaImage {
    let (w, h) = original.dimensions();
    let edited = if edited.dimensions() != (w, h) {
        imageops::resize(edited, w, h, imageops::FilterType::Lanczos3)
    } else {
        edited.clone()
    };
    let mut m = resize_mask(mask, w, h);
    if feather_px > 0.0 {
        m = imageops::blur(&m, feather_px);
    }
    let mut out = original.clone();
    out.par_chunks_mut(4)
        .zip(edited.par_chunks(4))
        .zip(m.par_iter())
        .for_each(|((o, e), &mv)| {
            if mv == 0 {
                return;
            }
            let a = mv as f32 / 255.0;
            for c in 0..4 {
                o[c] = (o[c] as f32 * (1.0 - a) + e[c] as f32 * a + 0.5) as u8;
            }
        });
    out
}

/// 在遮罩上以圓形筆刷從 a 畫到 b（遮罩座標）。`value`=255 為繪製、0 為擦除。
pub fn paint_mask_line(mask: &mut GrayImage, a: (f32, f32), b: (f32, f32), radius: f32, value: u8) {
    let radius = radius.max(0.5);
    let dist = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
    let step = (radius * 0.35).max(0.5);
    let n = (dist / step).ceil().max(1.0) as usize;
    for i in 0..=n {
        let t = i as f32 / n as f32;
        let cx = a.0 + (b.0 - a.0) * t;
        let cy = a.1 + (b.1 - a.1) * t;
        stamp_circle(mask, cx, cy, radius, value);
    }
}

fn stamp_circle(mask: &mut GrayImage, cx: f32, cy: f32, r: f32, value: u8) {
    let (w, h) = mask.dimensions();
    if w == 0 || h == 0 {
        return;
    }
    let x0 = ((cx - r).floor().max(0.0)) as u32;
    let y0 = ((cy - r).floor().max(0.0)) as u32;
    let x1 = ((cx + r).ceil().min(w as f32 - 1.0)).max(0.0) as u32;
    let y1 = ((cy + r).ceil().min(h as f32 - 1.0)).max(0.0) as u32;
    if cx + r < 0.0 || cy + r < 0.0 || cx - r > w as f32 || cy - r > h as f32 {
        return;
    }
    let r2 = r * r;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r2 {
                mask.put_pixel(x, y, Luma([value]));
            }
        }
    }
}

pub fn mask_is_empty(mask: &GrayImage) -> bool {
    !mask.as_raw().iter().any(|&v| v > 0)
}

pub fn new_mask(w: u32, h: u32) -> GrayImage {
    ImageBuffer::from_pixel(w.max(1), h.max(1), Luma([0u8]))
}

/// 遮罩疊加層（紅色半透明）用於畫面顯示。
pub fn mask_overlay_rgba(mask: &GrayImage) -> RgbaImage {
    let (w, h) = mask.dimensions();
    let mut out = RgbaImage::new(w, h);
    out.par_chunks_mut(4)
        .zip(mask.par_iter())
        .for_each(|(p, &m)| {
            if m > 0 {
                p[0] = 255;
                p[1] = 40;
                p[2] = 40;
                p[3] = (m as u16 * 120 / 255) as u8;
            }
        });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, c: [u8; 4]) -> RgbaImage {
        ImageBuffer::from_pixel(w, h, Rgba(c))
    }

    #[test]
    fn identity_adjustment_is_lossless() {
        let mut img = RgbaImage::new(17, 9);
        for (i, p) in img.pixels_mut().enumerate() {
            *p = Rgba([(i * 7) as u8, (i * 13) as u8, (i * 29) as u8, 200]);
        }
        let out = apply_adjustments(&img, &Adjustments::default(), 1.0);
        assert_eq!(out, img);
    }

    #[test]
    fn brightness_and_alpha_preserved() {
        let img = solid(4, 4, [100, 100, 100, 77]);
        let adj = Adjustments {
            brightness: 100.0,
            ..Default::default()
        };
        let out = apply_adjustments(&img, &adj, 1.0);
        let p = out.get_pixel(0, 0);
        assert!(p[0] > 100);
        assert_eq!(p[3], 77);
    }

    #[test]
    fn saturation_minus_100_is_gray() {
        let img = solid(3, 3, [200, 50, 10, 255]);
        let adj = Adjustments {
            saturation: -100.0,
            ..Default::default()
        };
        let p = *apply_adjustments(&img, &adj, 1.0).get_pixel(1, 1);
        assert_eq!(p[0], p[1]);
        assert_eq!(p[1], p[2]);
    }

    #[test]
    fn nan_values_are_sanitized() {
        let img = solid(2, 2, [10, 20, 30, 255]);
        let adj = Adjustments {
            exposure: f32::NAN,
            gamma: f32::INFINITY,
            ..Default::default()
        };
        assert_eq!(apply_adjustments(&img, &adj, 1.0), img);
    }

    #[test]
    fn filters_keep_dimensions() {
        let img = solid(31, 17, [120, 60, 30, 255]);
        for f in [
            Filter::Grayscale,
            Filter::Sepia,
            Filter::Invert,
            Filter::AutoLevels,
            Filter::EdgeDetect,
            Filter::Emboss,
            Filter::Pixelate(8),
            Filter::Posterize(4),
            Filter::Denoise,
            Filter::GaussianBlur(2.0),
            Filter::Sharpen,
        ] {
            assert_eq!(apply_filter(&img, f).dimensions(), (31, 17), "{f:?}");
        }
    }

    #[test]
    fn invert_twice_is_identity() {
        let mut img = RgbaImage::new(5, 5);
        for (i, p) in img.pixels_mut().enumerate() {
            *p = Rgba([i as u8 * 9, 255 - i as u8, 33, 255]);
        }
        let back = apply_filter(&apply_filter(&img, Filter::Invert), Filter::Invert);
        assert_eq!(back, img);
    }

    #[test]
    fn transforms() {
        let img = solid(10, 4, [1, 2, 3, 255]);
        assert_eq!(
            apply_transform(&img, Transform::Rotate90)
                .unwrap()
                .dimensions(),
            (4, 10)
        );
        assert_eq!(
            apply_transform(&img, Transform::Crop(2, 1, 100, 100))
                .unwrap()
                .dimensions(),
            (8, 3)
        );
        assert!(apply_transform(&img, Transform::Crop(20, 0, 1, 1)).is_err());
        assert!(apply_transform(&img, Transform::Resize(0, 5)).is_err());
        assert!(apply_transform(&img, Transform::Resize(MAX_DIMENSION + 1, 5)).is_err());
        assert_eq!(
            apply_transform(&img, Transform::Resize(20, 8))
                .unwrap()
                .dimensions(),
            (20, 8)
        );
    }

    #[test]
    fn mask_composite_only_changes_masked_area() {
        let orig = solid(20, 20, [0, 0, 0, 255]);
        let edited = solid(10, 10, [255, 255, 255, 255]); // 不同尺寸也要能處理
        let mut mask = new_mask(20, 20);
        paint_mask_line(&mut mask, (5.0, 5.0), (5.0, 5.0), 2.0, 255);
        let out = composite_with_mask(&orig, &edited, &mask, 0.0);
        assert_eq!(out.get_pixel(5, 5)[0], 255);
        assert_eq!(out.get_pixel(15, 15)[0], 0);
        assert!(!mask_is_empty(&mask));
        assert!(mask_is_empty(&new_mask(3, 3)));
    }

    #[test]
    fn downscale() {
        let img = solid(4000, 1000, [0, 0, 0, 255]);
        let (s, f) = downscale_to_fit(&img, 2000);
        assert_eq!(s.dimensions(), (2000, 500));
        assert!((f - 0.5).abs() < 1e-6);
        let (s2, f2) = downscale_to_fit(&s, 4000);
        assert_eq!(s2.dimensions(), (2000, 500));
        assert_eq!(f2, 1.0);
    }
}
