//! Image analyzer: port of `src/lib/serverAnalyzer.ts`.
//!
//! The signal math is a line-by-line port (including JS semantics such as `Math.round`
//! and `undefined -> NaN` for out-of-range array reads). Decoding and down-scaling use
//! the `image` crate instead of node-canvas, so pixel values can differ slightly from the
//! Node implementation after resizing (images <= 1024px are not resized).

use std::io::Cursor;

use image::{imageops::FilterType, DynamicImage, ImageDecoder, ImageReader, Limits};
use serde::Serialize;

use crate::util::js_round;

const MAX_DIM: u32 = 1024;
/// Hard cap on source dimensions, independent of memory budget.
const MAX_SOURCE_DIM: u32 = 16_384;

const AI_SIGS: &[&str] = &[
    "midjourney", "dall-e", "dalle", "stable diffusion", "comfyui", "automatic1111", "novelai", "civitai",
    "adobe firefly", "firefly", "bing image creator", "leonardo ai", "flux", "sora", "runway", "pika",
    "ideogram", "recraft", "grok", "gemini", "imagen", "copilot designer", "meta ai", "stability ai", "sdxl", "sd3",
];
const CAM_SIGS: &[&str] = &[
    "canon", "nikon", "sony", "fujifilm", "olympus", "panasonic", "leica", "hasselblad", "pentax", "samsung", "apple",
    "google pixel", "huawei", "xiaomi",
];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Signal {
    pub name: &'static str,
    pub score: i32,
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    pub format: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisResult {
    pub verdict: &'static str,
    pub confidence: i32,
    pub ai_score: i32,
    pub signals: Vec<Signal>,
    pub processing_time_ms: u64,
    pub image_info: ImageInfo,
}

#[derive(Debug)]
pub enum AnalyzeError {
    /// Not a decodable image in a supported format.
    Unsupported(String),
    /// Image would exceed dimension / memory limits.
    TooLarge(String),
}

impl std::fmt::Display for AnalyzeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(m) | Self::TooLarge(m) => f.write_str(m),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Signals. `px` is RGBA8, row-major, `w * h * 4` bytes.
// ---------------------------------------------------------------------------------------

#[inline]
fn lum(px: &[u8], i: usize) -> f64 {
    px[i] as f64 * 0.299 + px[i + 1] as f64 * 0.587 + px[i + 2] as f64 * 0.114
}

/// JS-style array read: out of range yields NaN (`undefined` coerced in arithmetic).
fn at(v: &[f64], i: i64) -> f64 {
    if i < 0 {
        f64::NAN
    } else {
        v.get(i as usize).copied().unwrap_or(f64::NAN)
    }
}

fn clamp(score: i32, lo: i32, hi: i32) -> i32 {
    score.max(lo).min(hi)
}

pub fn analyze_metadata(file_name: &str) -> Signal {
    let mut score = 50;
    let fname = file_name.to_lowercase();
    if AI_SIGS.iter().any(|s| fname.contains(s)) {
        score = 95;
    } else if CAM_SIGS.iter().any(|s| fname.contains(s)) {
        score = 10;
    }
    Signal { name: "Metadata Analysis", score, weight: 0.1 }
}

pub fn analyze_noise_residual(px: &[u8], w: usize, h: usize) -> Signal {
    let bs = 32usize;
    let (bx, by) = (w / bs, h / bs);
    let mut devs: Vec<f64> = Vec::new();
    let mut brights: Vec<f64> = Vec::new();
    let step = 1usize.max(bx * by / 300);
    let mut iy = 0;
    while iy < by {
        let mut ix = 0;
        while ix < bx {
            let (mut sr, mut sr2, mut sb, mut c) = (0.0f64, 0.0f64, 0.0f64, 0u32);
            for y in (iy * bs + 1)..((iy + 1) * bs - 1) {
                for x in (ix * bs + 1)..((ix + 1) * bs - 1) {
                    let g = |py: usize, pxx: usize| lum(px, (py * w + pxx) * 4);
                    let center = g(y, x);
                    let lap = 4.0 * center - g(y, x - 1) - g(y, x + 1) - g(y - 1, x) - g(y + 1, x);
                    sr += lap;
                    sr2 += lap * lap;
                    sb += center;
                    c += 1;
                }
            }
            if c > 0 {
                let cf = c as f64;
                let m = sr / cf;
                let v = sr2 / cf - m * m;
                devs.push(v.max(0.0).sqrt());
                brights.push(sb / cf);
            }
            ix += step;
        }
        iy += step;
    }
    if devs.len() < 4 {
        return Signal { name: "Noise Residual", score: 50, weight: 3.5 };
    }
    let n = devs.len() as f64;
    let mean = devs.iter().sum::<f64>() / n;
    let variance = devs.iter().map(|d| (d - mean) * (d - mean)).sum::<f64>() / n;
    let cv = if mean > 0.0 { variance.sqrt() / mean } else { 0.0 };
    let mb = brights.iter().sum::<f64>() / brights.len() as f64;
    let (mut cov_bn, mut var_b, mut var_n) = (0.0, 0.0, 0.0);
    for i in 0..devs.len() {
        let db = brights[i] - mb;
        let dn = devs[i] - mean;
        cov_bn += db * dn;
        var_b += db * db;
        var_n += dn * dn;
    }
    let shot = if var_b > 0.0 && var_n > 0.0 { cov_bn / (var_b * var_n).sqrt() } else { 0.0 };
    let mut score = 50;
    if shot > 0.45 {
        score -= 18
    } else if shot > 0.3 {
        score -= 12
    } else if shot > 0.15 {
        score -= 6
    } else if shot < -0.15 {
        score += 15
    } else if shot < 0.0 {
        score += 8
    } else {
        score += 5
    }
    if cv < 0.2 {
        score += 22
    } else if cv < 0.4 {
        score += 12
    } else if cv < 0.6 {
        score += 4
    } else if cv > 1.0 {
        score -= 18
    } else if cv > 0.8 {
        score -= 10
    }
    if mean < 3.0 {
        score += 12
    } else if mean < 6.0 {
        score += 5
    } else if mean > 15.0 {
        score -= 18
    } else if mean > 10.0 {
        score -= 10
    } else if mean > 8.0 {
        score -= 3
    }
    Signal { name: "Noise Residual", score: clamp(score, 5, 95), weight: 3.5 }
}

pub fn analyze_edge_coherence(px: &[u8], w: usize, h: usize) -> Signal {
    let mut mags: Vec<f64> = Vec::new();
    let step = 1usize.max(w.min(h) / 300);
    let mut y = 1;
    while y + 1 < h {
        let mut x = 1;
        while x + 1 < w {
            let g = |gx: usize, gy: usize| lum(px, (gy * w + gx) * 4);
            let gx = -g(x - 1, y - 1) - 2.0 * g(x - 1, y) - g(x - 1, y + 1)
                + g(x + 1, y - 1)
                + 2.0 * g(x + 1, y)
                + g(x + 1, y + 1);
            let gy = -g(x - 1, y - 1) - 2.0 * g(x, y - 1) - g(x + 1, y - 1)
                + g(x - 1, y + 1)
                + 2.0 * g(x, y + 1)
                + g(x + 1, y + 1);
            mags.push((gx * gx + gy * gy).sqrt());
            x += step;
        }
        y += step;
    }
    mags.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let q = |f: f64| at(&mags, (mags.len() as f64 * f).floor() as i64);
    let (p50, p90, p10) = (q(0.5), q(0.9), q(0.1));
    let edge_range = p90 - p10;
    let sharp_r = if p50 > 0.0 { p90 / p50 } else { 1.0 };
    let mut score = 50;
    if p50 < 4.0 && edge_range < 25.0 {
        score += 28
    } else if p50 < 6.0 {
        score += 18
    } else if p50 < 10.0 {
        score += 8
    } else if p50 > 25.0 {
        score -= 20
    } else if p50 > 18.0 {
        score -= 10
    }
    if sharp_r < 2.5 {
        score += 12
    } else if sharp_r < 4.0 {
        score += 5
    } else if sharp_r > 10.0 {
        score -= 12
    } else if sharp_r > 7.0 {
        score -= 5
    }
    Signal { name: "Edge Coherence", score: clamp(score, 5, 95), weight: 0.5 }
}

pub fn analyze_spectral_nyquist(px: &[u8], w: usize, h: usize) -> Signal {
    let size = 64usize.min(w.min(h));
    let (ox, oy) = ((w - size) / 2, (h - size) / 2);
    let mut gray = vec![0.0f64; size * size];
    for y in 0..size {
        for x in 0..size {
            gray[y * size + x] = lum(px, ((oy + y) * w + (ox + x)) * 4);
        }
    }
    let hs = size / 2;
    let mut fp = vec![0.0f64; hs + 1];
    let mut rc = 0.0f64;
    for y in 0..size {
        for (k, slot) in fp.iter_mut().enumerate() {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for n in 0..size {
                let a = -2.0 * std::f64::consts::PI * k as f64 * n as f64 / size as f64;
                re += gray[y * size + n] * a.cos();
                im += gray[y * size + n] * a.sin();
            }
            *slot += re * re + im * im;
        }
        rc += 1.0;
    }
    for v in fp.iter_mut() {
        *v /= rc;
    }
    let lp: Vec<f64> = fp.iter().map(|v| (v + 1.0).log10()).collect();
    let hsi = hs as i64;
    let nyq = at(&lp, hsi);
    let n1 = if hs > 1 { at(&lp, hsi - 1) } else { nyq };
    let n2 = if hs > 2 { at(&lp, hsi - 2) } else { n1 };
    let n3 = if hs > 3 { at(&lp, hsi - 3) } else { n2 };
    let n_avg = (n1 + n2 + n3) / 3.0;
    let pr = if n_avg > 0.0 { nyq / n_avg } else { 1.0 };
    let lf = (at(&lp, 1) + at(&lp, 2) + at(&lp, 3)) / 3.0;
    let hf = (at(&lp, hsi - 3) + at(&lp, hsi - 2) + at(&lp, hsi - 1)) / 3.0;
    let rr = if lf > 0.0 { hf / lf } else { 0.0 };
    let mut score = 50;
    if pr > 1.5 {
        score += 8
    } else if pr > 1.2 {
        score += 4
    } else if pr < 0.9 {
        score -= 6
    }
    if rr > 0.5 {
        score += 6
    } else if rr > 0.3 {
        score += 2
    } else if rr < 0.15 {
        score -= 6
    } else if rr < 0.2 {
        score -= 2
    }
    Signal { name: "Spectral Nyquist", score: clamp(score, 10, 90), weight: 0.6 }
}

pub fn analyze_gradient_micro_texture(px: &[u8], w: usize, h: usize) -> Signal {
    let bs = 32usize;
    let (bx, by) = (w / bs, h / bs);
    let (mut smooth, mut total, mut micro_sum) = (0u32, 0u32, 0.0f64);
    let step = 1usize.max(bx * by / 200);
    let mut iy = 0;
    while iy < by {
        let mut ix = 0;
        while ix < bx {
            let (mut gs, mut mn, mut c) = (0.0f64, 0.0f64, 0u32);
            for y in (iy * bs)..((iy + 1) * bs - 1) {
                for x in (ix * bs)..((ix + 1) * bs - 2) {
                    let g0 = lum(px, (y * w + x) * 4);
                    let g1 = lum(px, (y * w + x + 1) * 4);
                    let g2 = lum(px, (y * w + x + 2) * 4);
                    gs += (g1 - g0).abs();
                    mn += (2.0 * g1 - g0 - g2).abs();
                    c += 1;
                }
            }
            total += 1;
            let cf = c as f64;
            let ag = if c > 0 { gs / cf } else { 0.0 };
            let am = if c > 0 { mn / cf } else { 0.0 };
            if ag < 5.0 && c > 0 {
                smooth += 1;
                micro_sum += if ag > 0.5 { am / ag } else { am };
            }
            ix += step;
        }
        iy += step;
    }
    let sf = if total > 0 { smooth as f64 / total as f64 } else { 0.0 };
    let amr = if smooth > 0 { micro_sum / smooth as f64 } else { 0.0 };
    let mut score = 50;
    if sf > 0.6 {
        score += 20
    } else if sf > 0.45 {
        score += 12
    } else if sf > 0.3 {
        score += 5
    } else if sf < 0.08 {
        score -= 15
    } else if sf < 0.15 {
        score -= 8
    }
    if amr < 0.3 {
        score += 20
    } else if amr < 0.6 {
        score += 12
    } else if amr < 1.0 {
        score += 3
    } else if amr > 2.5 {
        score -= 18
    } else if amr > 1.8 {
        score -= 10
    }
    Signal { name: "Gradient Micro-Texture", score: clamp(score, 5, 95), weight: 1.5 }
}

pub fn analyze_color_correlation(px: &[u8], w: usize, h: usize) -> Signal {
    let tp = w * h;
    let ss = 1usize.max(tp / 50_000);
    let (mut s_r, mut s_g, mut s_b) = (0.0f64, 0.0f64, 0.0f64);
    let (mut s_rr, mut s_gg, mut s_bb) = (0.0f64, 0.0f64, 0.0f64);
    let (mut s_rg, mut s_gb, mut s_rb) = (0.0f64, 0.0f64, 0.0f64);
    let mut c = 0u32;
    let mut i = 0usize;
    while i < tp * 4 {
        let (r, g, b) = (px[i] as f64, px[i + 1] as f64, px[i + 2] as f64);
        s_r += r;
        s_g += g;
        s_b += b;
        s_rr += r * r;
        s_gg += g * g;
        s_bb += b * b;
        s_rg += r * g;
        s_gb += g * b;
        s_rb += r * b;
        c += 1;
        i += ss * 4;
    }
    if c < 100 {
        return Signal { name: "Color Correlation", score: 50, weight: 2.0 };
    }
    let cf = c as f64;
    let (m_r, m_g, m_b) = (s_r / cf, s_g / cf, s_b / cf);
    let (v_r, v_g, v_b) = (s_rr / cf - m_r * m_r, s_gg / cf - m_g * m_g, s_bb / cf - m_b * m_b);
    let c_rg = if v_r > 0.0 && v_g > 0.0 { (s_rg / cf - m_r * m_g) / (v_r * v_g).sqrt() } else { 0.0 };
    let c_gb = if v_g > 0.0 && v_b > 0.0 { (s_gb / cf - m_g * m_b) / (v_g * v_b).sqrt() } else { 0.0 };
    let c_rb = if v_r > 0.0 && v_b > 0.0 { (s_rb / cf - m_r * m_b) / (v_r * v_b).sqrt() } else { 0.0 };
    let avg_c = (c_rg + c_gb + c_rb) / 3.0;
    let spread = c_rg.max(c_gb).max(c_rb) - c_rg.min(c_gb).min(c_rb);
    let mut score = 50;
    if avg_c > 0.995 {
        score += 10
    } else if avg_c > 0.92 && avg_c < 0.99 {
        score -= 12
    } else if avg_c < 0.75 {
        score += 15
    } else if avg_c < 0.85 {
        score += 8
    }
    if spread > 0.15 {
        score -= 5
    } else if spread < 0.03 {
        score += 8
    }
    Signal { name: "Color Correlation", score: clamp(score, 10, 90), weight: 0.25 }
}

pub fn analyze_compression_density(width: u32, height: u32, file_size: usize) -> Signal {
    let total = width as f64 * height as f64;
    if total <= 0.0 || file_size == 0 {
        return Signal { name: "Compression Density", score: 50, weight: 0.0 };
    }
    let bpp = (file_size as f64 * 8.0) / total;
    let score = if bpp >= 4.2 {
        96
    } else if bpp >= 3.5 {
        92
    } else if bpp >= 3.0 {
        85
    } else if bpp >= 2.5 {
        48
    } else if bpp >= 2.0 {
        40
    } else if bpp >= 1.4 {
        22
    } else if bpp >= 1.0 {
        14
    } else if bpp >= 0.7 {
        10
    } else {
        6
    };
    Signal { name: "Compression Density", score, weight: 6.0 }
}

pub fn calculate_verdict(signals: &[Signal]) -> (i32, &'static str, i32) {
    let find = |n: &str| signals.iter().find(|s| s.name == n);
    let compression = find("Compression Density");
    let noise = find("Noise Residual");
    let spectral = find("Spectral Nyquist");
    let gradient = find("Gradient Micro-Texture");

    let primary: Vec<&Signal> = [compression, noise].into_iter().flatten().filter(|s| s.weight > 0.0).collect();
    let primary_weight: f64 = primary.iter().map(|s| s.weight).sum();
    let mut ai_score: i32 = if primary_weight > 0.0 {
        js_round(primary.iter().map(|s| s.score as f64 * s.weight).sum::<f64>() / primary_weight) as i32
    } else {
        50
    };

    let soft: Vec<f64> = [spectral, gradient].into_iter().flatten().map(|s| (s.score - 50) as f64).collect();
    if !soft.is_empty() {
        let avg = soft.iter().sum::<f64>() / soft.len() as f64;
        ai_score += js_round(avg * 0.18) as i32;
    }

    if let Some(c) = compression.filter(|c| c.weight > 0.0) {
        if c.score >= 80 {
            ai_score += 10;
        } else if c.score <= 20 {
            ai_score -= 10;
        } else if c.score <= 42 {
            ai_score -= 3;
        }
    }

    if let Some(n) = noise {
        ai_score += if n.score >= 65 {
            4
        } else if n.score <= 25 {
            -5
        } else if n.score <= 35 {
            -3
        } else {
            0
        };
    }

    if let Some(c) = compression {
        if c.score < 70 && noise.is_none_or(|n| n.score < 80) {
            ai_score = ai_score.min(51);
        }
    }

    ai_score = clamp(ai_score, 5, 95);

    let comp_low = compression.is_some_and(|c| c.score < 70);
    if ai_score >= 52 {
        let conf = (55 + js_round((ai_score - 52) as f64 * 1.7) as i32).min(100);
        (ai_score, "ai", conf)
    } else if ai_score <= 48 || (comp_low && ai_score <= 51) {
        let conf = (55 + js_round((48 - ai_score) as f64 * 1.7) as i32).min(100);
        (ai_score, "real", conf)
    } else {
        let conf = 50.max(js_round(82.0 - ((ai_score - 50).abs() as f64) * 4.0) as i32);
        (ai_score, "uncertain", conf)
    }
}

/// Run all signals over RGBA pixels (already downscaled to <= 1024px).
pub fn run_signals(file_name: &str, orig_w: u32, orig_h: u32, file_size: usize, px: &[u8], w: usize, h: usize) -> Vec<Signal> {
    vec![
        analyze_metadata(file_name),
        analyze_compression_density(orig_w, orig_h, file_size),
        analyze_spectral_nyquist(px, w, h),
        analyze_noise_residual(px, w, h),
        analyze_edge_coherence(px, w, h),
        analyze_gradient_micro_texture(px, w, h),
        analyze_color_correlation(px, w, h),
    ]
}

fn format_name(f: image::ImageFormat) -> &'static str {
    match f {
        image::ImageFormat::Png => "PNG",
        image::ImageFormat::Jpeg => "JPEG",
        image::ImageFormat::Gif => "GIF",
        image::ImageFormat::WebP => "WEBP",
        _ => "UNKNOWN",
    }
}

/// Decode and analyze an image. CPU-bound: call from a blocking thread.
pub fn analyze_image_bytes(buf: &[u8], file_name: &str, max_decode_bytes: usize) -> Result<AnalysisResult, AnalyzeError> {
    let start = std::time::Instant::now();
    let reader = ImageReader::new(Cursor::new(buf))
        .with_guessed_format()
        .map_err(|e| AnalyzeError::Unsupported(format!("unreadable image: {e}")))?;
    let format = reader
        .format()
        .ok_or_else(|| AnalyzeError::Unsupported("unrecognized image format".into()))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| AnalyzeError::Unsupported(format!("cannot decode {} image: {e}", format_name(format))))?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(AnalyzeError::Unsupported("image has zero size".into()));
    }
    if width > MAX_SOURCE_DIM || height > MAX_SOURCE_DIM {
        return Err(AnalyzeError::TooLarge(format!("image dimensions exceed {MAX_SOURCE_DIM}px")));
    }
    if decoder.total_bytes() > max_decode_bytes as u64 {
        return Err(AnalyzeError::TooLarge("decoded image would exceed the memory limit".into()));
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIM);
    limits.max_image_height = Some(MAX_SOURCE_DIM);
    limits.max_alloc = Some(max_decode_bytes as u64);
    decoder
        .set_limits(limits)
        .map_err(|e| AnalyzeError::TooLarge(e.to_string()))?;
    let img = DynamicImage::from_decoder(decoder)
        .map_err(|e| AnalyzeError::Unsupported(format!("corrupt {} image: {e}", format_name(format))))?;

    let (mut w, mut h) = (width, height);
    if w > MAX_DIM || h > MAX_DIM {
        let scale = MAX_DIM as f64 / w.max(h) as f64;
        w = (js_round(w as f64 * scale) as u32).max(1);
        h = (js_round(h as f64 * scale) as u32).max(1);
    }
    let rgba = img.to_rgba8();
    drop(img);
    let rgba = if (w, h) != (width, height) {
        image::imageops::resize(&rgba, w, h, FilterType::Triangle)
    } else {
        rgba
    };
    let signals = run_signals(file_name, width, height, buf.len(), rgba.as_raw(), w as usize, h as usize);
    let (ai_score, verdict, confidence) = calculate_verdict(&signals);
    Ok(AnalysisResult {
        verdict,
        confidence,
        ai_score,
        signals,
        processing_time_ms: start.elapsed().as_millis() as u64,
        image_info: ImageInfo { width, height, format: format_name(format) },
    })
}
