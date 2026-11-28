//! Parity of the Rust signal math with the original TypeScript analyzer.
//! Golden values come from `tests/fixtures/gen_golden.mjs`, which runs the real
//! `src/lib/serverAnalyzer.ts` functions on deterministic synthetic pixels.

use serde_json::Value;
use sourceverify_server::analyzer as a;

fn pixels(w: usize, h: usize, seed: i32, amp: u32) -> Vec<u8> {
    let mut v = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let hs = ((x as i32).wrapping_mul(73856093) ^ (y as i32).wrapping_mul(19349663) ^ seed.wrapping_mul(83492791)) as u32;
            let i = (y * w + x) * 4;
            for c in 0..3u32 {
                v[i + c as usize] = ((x as u32 * 3 + y as u32 * 2 + c * 40 + ((hs >> (c * 5)) & 31) * amp) % 256) as u8;
            }
            v[i + 3] = 255;
        }
    }
    v
}

#[test]
fn signals_and_verdict_match_original_typescript() {
    let golden: Value = serde_json::from_str(include_str!("fixtures/golden_signals.json")).unwrap();
    let cases = golden.as_array().unwrap();
    assert!(cases.len() >= 10);
    for case in cases {
        let w = case["w"].as_u64().unwrap() as usize;
        let h = case["h"].as_u64().unwrap() as usize;
        let seed = case["seed"].as_i64().unwrap() as i32;
        let amp = case["amp"].as_u64().unwrap() as u32;
        let f = case["f"].as_f64().unwrap();
        let px = pixels(w, h, seed, amp);
        let file_size = (w as f64 * h as f64 * f).floor() as usize + 1;
        let signals = vec![
            a::analyze_spectral_nyquist(&px, w, h),
            a::analyze_noise_residual(&px, w, h),
            a::analyze_edge_coherence(&px, w, h),
            a::analyze_gradient_micro_texture(&px, w, h),
            a::analyze_color_correlation(&px, w, h),
            a::analyze_compression_density(w as u32, h as u32, file_size),
            a::analyze_metadata("sony_midjourney.jpg"),
        ];
        let want = case["scores"].as_array().unwrap();
        for (s, g) in signals.iter().zip(want) {
            assert_eq!(s.name, g[0].as_str().unwrap(), "case {w}x{h}");
            assert_eq!(s.score as i64, g[1].as_i64().unwrap(), "{} score for {w}x{h}", s.name);
            assert!((s.weight - g[2].as_f64().unwrap()).abs() < 1e-12, "{} weight for {w}x{h}", s.name);
        }
        let (ai, verdict, conf) = a::calculate_verdict(&signals);
        let v = &case["verdict"];
        assert_eq!(ai as i64, v["aiScore"].as_i64().unwrap(), "aiScore {w}x{h}");
        assert_eq!(verdict, v["verdict"].as_str().unwrap(), "verdict {w}x{h}");
        assert_eq!(conf as i64, v["confidence"].as_i64().unwrap(), "confidence {w}x{h}");
    }
}
