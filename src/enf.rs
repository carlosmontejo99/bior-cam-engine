//! Análisis ENF (Electric Network Frequency) — implementación ligera en Rust
//! sin dependencias externas (FFT radix-2 propia). CLI:
//!   enf analyze <archivo> [--out sidecar.json] [--video mp4] [opciones]
//!   enf compare <a.enf.json> <b.enf.json> [--out cmp.json]

use serde_json::{json, Map, Value};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

const FS_ANALYSIS: f64 = 1000.0;
const WINDOW_S: f64 = 10.0;
const HOP_S: f64 = 1.0;
const BAND_HZ: f64 = 0.5;
const SNR_MIN_DB: f64 = 10.0;
const MIN_COVERAGE: f64 = 0.5;
const JUMP_MIN_HZ: f64 = 0.005;
const PHASE_JUMP_MIN_RAD: f64 = 1.0;
const ROBUST_Z: f64 = 6.0;
const NOMINAL_HZ: f64 = 60.0;

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a String> {
    args.windows(2).find(|w| w[0] == name).map(|w| &w[1])
}
fn fopt(args: &[String], name: &str, default: f64) -> f64 {
    opt(args, name).and_then(|s| s.parse().ok()).unwrap_or(default)
}
fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn sh(cmd: &str, args: &[&str]) -> Option<String> {
    Command::new(cmd).args(args).output().ok().and_then(|o| {
        if o.status.success() { String::from_utf8(o.stdout).ok() } else { None }
    })
}

fn sha256(path: &str) -> Option<String> {
    sh("sha256sum", &[path]).and_then(|s| s.split_whitespace().next().map(|x| x.to_string()))
}
fn now_utc() -> String {
    sh("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"]).unwrap_or_default().trim().to_string()
}

fn r6(v: f64) -> Value {
    if v.is_finite() { json!((v * 1e6).round() / 1e6) } else { Value::Null }
}
fn r3(v: f64) -> Value {
    if v.is_finite() { json!((v * 1e3).round() / 1e3) } else { Value::Null }
}

fn probe(path: &str) -> Result<(bool, Option<String>, Option<u32>, Option<u32>, Option<f64>, Value), String> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams", path])
        .output()
        .map_err(|e| format!("ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let streams = v.get("streams").and_then(|s| s.as_array()).cloned().unwrap_or_default();
    let audio = streams.iter().find(|s| s.get("codec_type").and_then(|x| x.as_str()) == Some("audio"));
    let has_video = streams.iter().any(|s| s.get("codec_type").and_then(|x| x.as_str()) == Some("video"));
    let duration = v.pointer("/format/duration").and_then(|d| d.as_str()).and_then(|s| s.parse::<f64>().ok());
    let codec = audio.and_then(|a| a.get("codec_name")).and_then(|x| x.as_str()).map(|s| s.to_string());
    let sr = audio.and_then(|a| a.get("sample_rate")).and_then(|x| x.as_str()).and_then(|s| s.parse::<u32>().ok());
    let ch = audio.and_then(|a| a.get("channels")).and_then(|x| x.as_u64()).map(|x| x as u32);
    Ok((has_video || audio.is_some(), codec, sr, ch, duration, Value::Null))
}

fn decode_mono(path: &str, fs: f64) -> Result<Vec<f64>, String> {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i", path, "-vn", "-map", "0:a:0",
               "-ac", "1", "-ar", &(fs.round() as i64).to_string(), "-f", "f32le", "pipe:1"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).output()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().chars().take(300).collect());
    }
    let mut samples = Vec::with_capacity(out.stdout.len() / 4);
    for chunk in out.stdout.chunks_exact(4) {
        samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64);
    }
    Ok(samples)
}

fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 { j ^= bit; bit >>= 1; }
        j ^= bit;
        if i < j { re.swap(i, j); im.swap(i, j); }
    }
    let mut len = 2usize;
    while len <= n {
        let ang = -2.0 * std::f64::consts::PI / len as f64;
        let (wr, wi) = (ang.cos(), ang.sin());
        let mut i = 0;
        while i < n {
            let (mut cr, mut ci) = (1.0, 0.0);
            for k in 0..len / 2 {
                let (ur, ui) = (re[i + k], im[i + k]);
                let (vr, vi) = (re[i + k + len / 2] * cr - im[i + k + len / 2] * ci,
                                re[i + k + len / 2] * ci + im[i + k + len / 2] * cr);
                re[i + k] = ur + vr; im[i + k] = ui + vi;
                re[i + k + len / 2] = ur - vr; im[i + k + len / 2] = ui - vi;
                let ncr = cr * wr - ci * wi; ci = cr * wi + ci * wr; cr = ncr;
            }
            i += len;
        }
        len <<= 1;
    }
}

fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() { return f64::NAN; }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { 0.5 * (v[n / 2 - 1] + v[n / 2]) }
}

struct Est {
    h: f64, freq: f64, snr: f64, phase: f64, valid: bool, edge: bool, reason: Option<String>,
}

fn estimate(seg: &[f64], w: &[f64], power: &[f64], fs: f64, nfft: usize, h: f64,
            band: f64, window_s: f64, snr_min: f64) -> Est {
    let df = fs / nfft as f64;
    let lo = ((h - band) / df).ceil().max(1.0) as usize;
    let hi = (((h + band) / df).floor() as usize).min(nfft / 2);
    if hi <= lo + 6 || lo == 0 {
        return Est { h, freq: f64::NAN, snr: f64::NAN, phase: 0.0, valid: false, edge: true,
                     reason: Some("banda_insuficiente".into()) };
    }
    let mut k = lo;
    for i in lo..=hi { if power[i] > power[k] { k = i; } }
    let edge = k <= lo + 2 || k + 2 >= hi;
    let f0 = k as f64 * df;
    let mut f_peak = f0;
    if k > 0 && k < nfft / 2 {
        let eps = 1e-20;
        let y0 = (power[k - 1] + eps).ln(); let y1 = (power[k] + eps).ln(); let y2 = (power[k + 1] + eps).ln();
        let den = y0 - 2.0 * y1 + y2;
        let mut delta = if den.abs() < 1e-12 { 0.0 } else { 0.5 * (y0 - y2) / den };
        delta = delta.max(-0.5).min(0.5);
        f_peak += delta * df;
    }
    let exclude = (band * 0.8).min((2.5 / window_s).max(4.0 * df));
    let mut noise_sum = 0.0; let mut n_noise = 0usize;
    for i in lo..=hi {
        let f = i as f64 * df;
        if (f - f_peak).abs() > exclude { noise_sum += power[i]; n_noise += 1; }
    }
    if n_noise < 4 || noise_sum <= 0.0 {
        return Est { h, freq: f_peak, snr: f64::NAN, phase: 0.0, valid: false, edge, reason: Some("ruido_invalido".into()) };
    }
    let noise_mean = noise_sum / n_noise as f64;
    let int_hw = (2.0 / window_s).max(2.0 * df);
    let ilo = (((f_peak - int_hw) / df).ceil() as usize).max(lo);
    let ihi = (((f_peak + int_hw) / df).floor() as usize).min(hi).max(ilo);
    let mut line_power = 0.0;
    for i in ilo..=ihi { line_power += power[i]; }
    let n_int = (ihi - ilo + 1) as f64;
    let ratio = (line_power / (noise_mean * n_int).max(1e-30)).max(1e-12);
    let snr = 10.0 * ratio.log10();
    let mut c = 0.0; let mut s = 0.0;
    let omega = 2.0 * std::f64::consts::PI * f_peak;
    for i in 0..seg.len() {
        let x = seg[i] * w[i];
        let t = i as f64 / fs;
        c += x * (omega * t).cos();
        s -= x * (omega * t).sin();
    }
    let phase = s.atan2(c);
    let valid = !edge && snr >= snr_min;
    let reason = if edge { Some("pico_en_borde_de_banda".into()) }
                 else if snr < snr_min { Some("snr_bajo_umbral".into()) } else { None };
    Est { h, freq: f_peak, snr, phase, valid, edge, reason }
}

fn bootstrap_ci(vals: &[f64]) -> (Option<f64>, Option<f64>) {
    let n = vals.len();
    if n < 5 { return (None, None); }
    let bl = 3.min(n);
    let blocks: Vec<&[f64]> = (0..=n - bl).map(|i| &vals[i..i + bl]).collect();
    if blocks.is_empty() { return (None, None); }
    let mut state: u64 = 12345;
    let mut meds = Vec::with_capacity(1000);
    for _ in 0..1000 {
        let mut sample = Vec::with_capacity(n + bl);
        while sample.len() < n {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let idx = ((state >> 33) as usize) % blocks.len();
            sample.extend_from_slice(blocks[idx]);
        }
        sample.truncate(n);
        meds.push(median(&mut sample));
    }
    meds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p = |q: f64| meds[((meds.len() - 1) as f64 * q).round() as usize];
    (Some((p(0.025) * 1e6).round() / 1e6), Some((p(0.975) * 1e6).round() / 1e6))
}

fn detect_discontinuities(windows: &[Value], harmonics: &[f64], nominal: f64,
                          hop_s: f64, jump_min: f64, phase_min: f64, robust_z: f64,
                          window_s: f64) -> Vec<Value> {
    let mut raw: Vec<(String, Value, f64, f64)> = Vec::new(); // kind, entry, t, h
    for &h in harmonics {
        let hk = format!("{}", h.round() as i64);
        let mut pts: Vec<(usize, f64, f64, f64, f64, f64)> = Vec::new();
        for (i, w) in windows.iter().enumerate() {
            let est = w.pointer(&format!("/harmonic_estimates/{hk}"));
            let Some(e) = est else { continue };
            if e.get("valid").and_then(|v| v.as_bool()) != Some(true) { continue; }
            let Some(fh) = e.get("freq_hz").and_then(|v| v.as_f64()) else { continue };
            let Some(snr) = e.get("snr_db").and_then(|v| v.as_f64()) else { continue };
            if fh <= 0.0 { continue; }
            pts.push((i, w.get("t_seg").and_then(|v| v.as_f64()).unwrap_or(0.0), fh,
                      fh / (h / nominal), snr, e.get("phase_rad").and_then(|v| v.as_f64()).unwrap_or(0.0)));
        }
        if pts.len() < 3 { continue; }
        let pairs: Vec<(&(usize, f64, f64, f64, f64, f64), &(usize, f64, f64, f64, f64, f64))> =
            pts.windows(2).filter(|p| p[1].0 == p[0].0 + 1).map(|p| (&p[0], &p[1])).collect();
        if pairs.len() < 2 { continue; }
        let dfs: Vec<f64> = pairs.iter().map(|(a, b)| b.3 - a.3).collect();
        let mut tmp = dfs.clone();
        let med = median(&mut tmp);
        let mut ad: Vec<f64> = dfs.iter().map(|d| (d - med).abs()).collect();
        let mad = median(&mut ad);
        let sigma = 1.4826 * mad;
        let thr = jump_min.max(robust_z * sigma);
        for ((a, b), dfv) in pairs.iter().zip(dfs.iter()) {
            if dfv.abs() > thr && dfv.abs() >= jump_min {
                let t = 0.5 * (a.1 + b.1);
                let e = json!({"kind":"frequency_jump","t_seg":t,"t_prev":a.1,"t_next":b.1,
                    "harmonic_hz":h,"jump_hz":dfv,"threshold_hz":thr,"robust_sigma_hz":sigma,
                    "from_hz":a.3,"to_hz":b.3,"snr_prev_db":a.4,"snr_next_db":b.4});
                raw.push(("frequency_jump".into(), e, t, h));
            }
        }
        let mut pres = Vec::new();
        for (a, b) in &pairs {
            let dt = b.1 - a.1;
            if dt <= 0.0 { continue; }
            let expected = 2.0 * std::f64::consts::PI * 0.5 * (a.2 + b.2) * dt;
            let dphi = (b.5 - a.5).sin().atan2((b.5 - a.5).cos());
            let res = (dphi - expected).sin().atan2((dphi - expected).cos());
            pres.push((*a, *b, res));
        }
        if pres.len() >= 2 {
            let vals: Vec<f64> = pres.iter().map(|x| x.2).collect();
            let mut tmp = vals.clone();
            let med = median(&mut tmp);
            let mut ad: Vec<f64> = vals.iter().map(|r| (r - med).abs()).collect();
            let mad = median(&mut ad);
            let sigma = 1.4826 * mad;
            let thr = phase_min.max(robust_z * sigma);
            for (a, b, res) in &pres {
                if res.abs() > thr && res.abs() >= phase_min {
                    let t = 0.5 * (a.1 + b.1);
                    let e = json!({"kind":"phase_jump","t_seg":t,"t_prev":a.1,"t_next":b.1,
                        "harmonic_hz":h,"phase_residual_rad":res,"threshold_rad":thr,
                        "robust_sigma_rad":sigma,"snr_prev_db":a.4,"snr_next_db":b.4});
                    raw.push(("phase_jump".into(), e, t, h));
                }
            }
        }
    }
    raw.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal)));
    let tol = (hop_s * 1.5).max(window_s * 0.5).max(0.25);
    let mut groups: Vec<(String, Vec<Value>, Vec<f64>, f64, f64, f64)> = Vec::new();
    for (kind, e, t, h) in raw {
        if let Some(g) = groups.last_mut() {
            if g.0 == kind && (t - g.5).abs() <= tol {
                g.1.push(e); g.2.push(h); g.3 = g.3.min(t); g.4 = g.4.max(t);
                let sum: f64 = g.1.iter().filter_map(|x| x.get("t_seg").and_then(|v| v.as_f64())).sum();
                g.5 = sum / g.1.len() as f64;
                continue;
            }
        }
        groups.push((kind, vec![e], vec![h], t, t, t));
    }
    groups.into_iter().map(|(kind, entries, hs, tmin, tmax, tc)| {
        let mut uniq: Vec<f64> = hs.clone();
        uniq.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        uniq.dedup();
        let maxjump = entries.iter().filter_map(|e| e.get("jump_hz").and_then(|v| v.as_f64()).map(|f| f.abs())).fold(0.0, f64::max);
        let maxphase = entries.iter().filter_map(|e| e.get("phase_residual_rad").and_then(|v| v.as_f64()).map(|f| f.abs())).fold(0.0, f64::max);
        json!({
            "kind": kind, "t_seg_center": (tc*1e4).round()/1e4,
            "t_seg_min": (tmin*1e4).round()/1e4, "t_seg_max": (tmax*1e4).round()/1e4,
            "harmonics_hz": uniq, "support_harmonics": uniq.len(),
            "review_only": true,
            "note": "Posible discontinuidad para revisar; no es prueba definitiva de edición.",
            "jump_hz_max_abs": if kind == "frequency_jump" { r6(maxjump) } else { Value::Null },
            "phase_residual_rad_max_abs": if kind == "phase_jump" { r6(maxphase) } else { Value::Null },
            "entries": entries
        })
    }).collect()
}

fn analyze(args: &[String]) -> i32 {
    let input = args.get(0).cloned().unwrap_or_default();
    let nominal = fopt(args, "--nominal-hz", NOMINAL_HZ);
    let harmonics: Vec<f64> = opt(args, "--harmonics").map(|s| {
        s.split(',').filter_map(|x| x.trim().parse().ok()).collect()
    }).unwrap_or_else(|| vec![nominal, 2.0 * nominal, 3.0 * nominal, 4.0 * nominal]);
    let fs = fopt(args, "--fs-analysis", FS_ANALYSIS);
    let window_s = fopt(args, "--window-s", WINDOW_S);
    let hop_s = fopt(args, "--hop-s", HOP_S);
    let band = fopt(args, "--band-hz", BAND_HZ);
    let snr_min = fopt(args, "--snr-min-db", SNR_MIN_DB);
    let min_cov = fopt(args, "--min-coverage", MIN_COVERAGE);
    let jump_min = fopt(args, "--jump-min-hz", JUMP_MIN_HZ);
    let phase_min = fopt(args, "--phase-jump-min-rad", PHASE_JUMP_MIN_RAD);
    let robust_z = fopt(args, "--robust-z", ROBUST_Z);
    let out_path = opt(args, "--out").cloned().unwrap_or_else(|| format!("{input}.enf.json"));
    let video_path = opt(args, "--video").cloned();
    let quiet = has(args, "--quiet");
    let abs = fs::canonicalize(&input).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| input.clone());
    let stage = if abs.to_lowercase().ends_with(".wav") { "pre_aac_wav" } else { "encoded_media" };
    let mut doc = Map::new();
    doc.insert("schema_version".into(), json!("1.0"));
    doc.insert("tool".into(), json!({"name":"bior-cam-engine-enf","version":env!("CARGO_PKG_VERSION")}));
    doc.insert("generated_at".into(), json!(now_utc()));
    let mut inp = Map::new();
    inp.insert("path".into(), json!(abs));
    inp.insert("size_bytes".into(), json!(fs::metadata(&input).ok().map(|m| m.len())));
    inp.insert("sha256".into(), json!(sha256(&input)));
    if let Some(v) = &video_path { inp.insert("video_path".into(), json!(v)); }
    doc.insert("input".into(), Value::Object(inp));
    doc.insert("source_stage".into(), json!(stage));
    doc.insert("status".into(), json!("error"));
    doc.insert("nominal_hz".into(), json!(nominal));
    doc.insert("harmonics_hz".into(), json!(harmonics));
    doc.insert("harmonic_used".into(), Value::Null);
    doc.insert("snr_db".into(), Value::Null);
    doc.insert("coverage_ratio".into(), json!(0.0));
    doc.insert("discontinuities".into(), json!([]));
    doc.insert("series".into(), json!([]));
    doc.insert("series_harmonic_hz".into(), json!([]));
    doc.insert("per_harmonic".into(), json!({}));
    doc.insert("windows".into(), json!([]));
    doc.insert("analysis_params".into(), json!({
        "fs_analysis_hz":fs,"window_s":window_s,"hop_s":hop_s,"band_hz":band,
        "snr_min_db":snr_min,"min_coverage":min_cov,"jump_min_hz":jump_min,
        "phase_jump_min_rad":phase_min,"robust_z":robust_z,"window_function":"hann",
        "frequency_refinement":"parabolic_log_power",
        "snr_db_definition":"10*log10(P_line_window/(noise_psd_per_bin*n_bins_in_line_window)); Hann; +-max(2/T,2*df)",
        "freq_normalization":"freq_hz(serie)=f_peak(harmonic)/(harmonic/nominal_hz)",
        "time_reference":"window_center"}));
    doc.insert("limitations".into(), json!([
        "Sin una base histórica local de la frecuencia de la red mexicana no se estima fecha ni autenticidad.",
        "Las discontinuidades son anomalías candidatas para revisión manual y no prueban edición.",
        "ENF visual (parpadeo de luz a 120 Hz) no está implementado en esta fase.",
        "Audio comprimido (AAC/MP3), micrófonos con HPF/AGC o equipos en batería lejos de la red pueden dar SNR bajo o insufficient_signal.",
        "La medición de frecuencia puede verse afectada por la deriva del reloj de muestreo del dispositivo."]));

    let write_and_report = |doc: &Map<String, Value>, code: i32| -> i32 {
        let text = serde_json::to_string_pretty(&Value::Object(doc.clone())).unwrap_or_default();
        if out_path == "-" {
            println!("{text}");
        } else {
            let _ = fs::write(&out_path, format!("{text}\n"));
            if !quiet {
                println!("ENF {}: status={} coverage={} harmonic_used={} snr_db={} discontinuities={}",
                    Path::new(&input).file_name().and_then(|s| s.to_str()).unwrap_or(&input),
                    doc.get("status").and_then(|v| v.as_str()).unwrap_or("?"),
                    doc.get("coverage_ratio").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    doc.get("harmonic_used").and_then(|v| v.as_f64()).map(|v| format!("{v}")).unwrap_or("null".into()),
                    doc.get("snr_db").and_then(|v| v.as_f64()).map(|v| format!("{v}")).unwrap_or("null".into()),
                    doc.get("discontinuities").and_then(|v| v.as_array()).map(|v| v.len()).unwrap_or(0));
                println!("sidecar: {}", out_path);
            }
        }
        code
    };

    if !Path::new(&input).exists() {
        doc.insert("error".into(), json!("archivo no existe"));
        return write_and_report(&doc, 2);
    }
    match probe(&input) {
        Err(e) => { doc.insert("error".into(), json!(e)); return write_and_report(&doc, 2); }
        Ok((_, codec, sr, ch, dur, _)) => {
            let inp = doc.get_mut("input").unwrap().as_object_mut().unwrap();
            inp.insert("audio_codec".into(), json!(codec));
            inp.insert("audio_sample_rate".into(), json!(sr));
            inp.insert("audio_channels".into(), json!(ch));
            inp.insert("duration_s".into(), json!(dur));
        }
    }
    // ¿hay audio?
    let out = Command::new("ffprobe").args(["-v","error","-select_streams","a","-show_entries","stream=codec_type","-of","csv=p=0",&input]).output().ok();
    let has_audio = out.map(|o| String::from_utf8_lossy(&o.stdout).contains("audio")).unwrap_or(false);
    if !has_audio {
        doc.insert("status".into(), json!("no_audio"));
        doc.insert("reason".into(), json!("el archivo no contiene pista de audio"));
        return write_and_report(&doc, 0);
    }
    let max_h = harmonics.iter().cloned().fold(0.0_f64, f64::max);
    if max_h + band >= fs / 2.0 {
        doc.insert("error".into(), json!(format!("fs_analysis={fs} insuficiente para armónico {max_h} Hz")));
        return write_and_report(&doc, 2);
    }
    let samples = match decode_mono(&input, fs) {
        Ok(s) => s,
        Err(e) => { doc.insert("error".into(), json!(e)); return write_and_report(&doc, 2); }
    };
    let duration = samples.len() as f64 / fs;
    doc.get_mut("input").unwrap().as_object_mut().unwrap()
        .insert("decoded_duration_s".into(), json!((duration * 1e4).round() / 1e4));
    let w_n = (window_s * fs).round() as usize;
    let hop = ((hop_s * fs).round() as usize).max(1);
    if w_n == 0 || samples.len() < w_n {
        doc.insert("status".into(), json!("insufficient_signal"));
        doc.insert("reason".into(), json!("too_short"));
        return write_and_report(&doc, 0);
    }
    let starts: Vec<usize> = (0..=samples.len() - w_n).step_by(hop).collect();
    let total_windows = starts.len();
    doc.insert("total_windows".into(), json!(total_windows));
    let mut w = vec![0.0_f64; w_n];
    if w_n > 1 {
        for i in 0..w_n { w[i] = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (w_n - 1) as f64).cos(); }
    } else { w[0] = 1.0; }
    let want_fft = (32768usize).max(8 * w_n);
    let nfft = want_fft.next_power_of_two();
    let df = fs / nfft as f64;
    let mut windows: Vec<Value> = Vec::new();
    for &start in &starts {
        let seg_raw = &samples[start..start + w_n];
        let mean = seg_raw.iter().sum::<f64>() / w_n as f64;
        let seg: Vec<f64> = seg_raw.iter().map(|x| x - mean).collect();
        let mut re = vec![0.0_f64; nfft];
        let mut im = vec![0.0_f64; nfft];
        for i in 0..w_n { re[i] = seg[i] * w[i]; }
        fft(&mut re, &mut im);
        let mut power = vec![0.0_f64; nfft / 2 + 1];
        for k in 0..nfft / 2 + 1 { power[k] = re[k] * re[k] + im[k] * im[k]; }
        let t_center = (start as f64 + (w_n - 1) as f64 / 2.0) / fs;
        let mut ests = Map::new();
        let mut best: Option<(f64, f64, Est)> = None;
        for &h in &harmonics {
            let e = estimate(&seg, &w, &power, fs, nfft, h, band, window_s, snr_min);
            let hk = format!("{}", h.round() as i64);
            ests.insert(hk, json!({
                "harmonic_hz": h,
                "freq_hz": if e.freq.is_finite() { r6(e.freq) } else { Value::Null },
                "snr_db": if e.snr.is_finite() { r3(e.snr) } else { Value::Null },
                "phase_rad": if e.freq.is_finite() { r6(e.phase) } else { Value::Null },
                "valid": e.valid, "edge": e.edge, "reason": e.reason }));
            if e.valid && e.snr.is_finite() {
                if best.as_ref().map(|(s, _, _)| e.snr > *s).unwrap_or(true) {
                    best = Some((e.snr, h, e));
                }
            }
        }
        let w_center = (t_center * 1e4).round() / 1e4;
        if let Some((snr, h, e)) = best {
            let mult = if nominal > 0.0 { h / nominal } else { 1.0 };
            let fnorm = if mult > 0.0 { e.freq / mult } else { f64::NAN };
            windows.push(json!({
                "t_seg": r6_4(w_center), "valid": true, "reason": Value::Null,
                "best_harmonic_hz": h, "freq_hz": if fnorm.is_finite() { r6(fnorm) } else { Value::Null },
                "snr_db": r3(snr), "harmonic_estimates": Value::Object(ests) }));
        } else {
            windows.push(json!({
                "t_seg": r6_4(w_center), "valid": false, "reason": "sin_armonico_sobre_umbral",
                "best_harmonic_hz": Value::Null, "freq_hz": Value::Null, "snr_db": Value::Null,
                "harmonic_estimates": Value::Object(ests) }));
        }
    }
    let valid_windows: Vec<&Value> = windows.iter().filter(|w| w.get("valid").and_then(|v| v.as_bool()) == Some(true)).collect();
    let coverage = valid_windows.len() as f64 / total_windows as f64;
    doc.insert("coverage_ratio".into(), json!((coverage * 1e4).round() / 1e4));
    doc.insert("valid_windows".into(), json!(valid_windows.len()));
    let mut series = Vec::new(); let mut series_h = Vec::new();
    for wv in &windows {
        if wv.get("valid").and_then(|v| v.as_bool()) == Some(true) {
            series.push(json!([wv["t_seg"], wv["freq_hz"], wv["snr_db"]]));
            series_h.push(wv["best_harmonic_hz"].clone());
        } else {
            series.push(json!([wv["t_seg"], Value::Null, Value::Null]));
            series_h.push(Value::Null);
        }
    }
    doc.insert("series".into(), json!(series));
    doc.insert("series_harmonic_hz".into(), json!(series_h));
    let mut per = Map::new();
    for &h in &harmonics {
        let hk = format!("{}", h.round() as i64);
        let mult = if nominal > 0.0 { h / nominal } else { 1.0 };
        let mut rows = Vec::new(); let mut snrs = Vec::new(); let mut fnorms = Vec::new(); let mut fhs = Vec::new();
        for wv in &windows {
            if let Some(e) = wv.pointer(&format!("/harmonic_estimates/{hk}")) {
                if e.get("valid").and_then(|v| v.as_bool()) == Some(true) {
                    if let (Some(fh), Some(sn)) = (e.get("freq_hz").and_then(|v| v.as_f64()), e.get("snr_db").and_then(|v| v.as_f64())) {
                        fhs.push(fh); snrs.push(sn); fnorms.push(fh / mult);
                        rows.push(json!([wv["t_seg"], r6(fh / mult), r3(sn)]));
                    }
                }
            }
        }
        let med_s = if snrs.is_empty() { Value::Null } else { let mut t = snrs.clone(); r3(median(&mut t)) };
        let med_f = if fnorms.is_empty() { Value::Null } else { let mut t = fnorms.clone(); r6(median(&mut t)) };
        let med_h = if fhs.is_empty() { Value::Null } else { let mut t = fhs.clone(); r6(median(&mut t)) };
        per.insert(hk, json!({"harmonic_hz":h,"valid_windows":rows.len(),
            "median_snr_db":med_s,"median_freq_hz":med_f,
            "median_freq_harmonic_scale_hz":med_h,"series":rows}));
    }
    doc.insert("per_harmonic".into(), Value::Object(per));
    // armónico usado y resumen
    let mut counts: Vec<(f64, usize)> = Vec::new();
    for wv in &valid_windows {
        let h = wv.get("best_harmonic_hz").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if let Some(c) = counts.iter_mut().find(|(x, _)| (*x - h).abs() < 1e-9) { c.1 += 1; } else { counts.push((h, 1)); }
    }
    if let Some((h, _)) = counts.iter().max_by_key(|(h, c)| (*c, (h * 1e6) as i64)) {
        doc.insert("harmonic_used".into(), json!(h));
    }
    if !valid_windows.is_empty() {
        let mut snrs: Vec<f64> = valid_windows.iter().filter_map(|w| w.get("snr_db").and_then(|v| v.as_f64())).collect();
        doc.insert("snr_db".into(), r3(median(&mut snrs)));
        let mut freqs: Vec<f64> = valid_windows.iter().filter_map(|w| w.get("freq_hz").and_then(|v| v.as_f64())).collect();
        let mut tmp = freqs.clone(); let med = median(&mut tmp);
        let mut ad: Vec<f64> = freqs.iter().map(|f| (f - med).abs()).collect(); let mad = median(&mut ad);
        let fmin = freqs.iter().cloned().fold(f64::INFINITY, f64::min);
        let fmax = freqs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let (ci_lo, ci_hi) = bootstrap_ci(&freqs);
        doc.insert("summary".into(), json!({
            "valid_windows": valid_windows.len(), "total_windows": total_windows,
            "median_freq_hz": r6(med), "freq_mad_hz": r6(mad),
            "freq_min_hz": r6(fmin), "freq_max_hz": r6(fmax), "freq_range_hz": r6(fmax - fmin),
            "block_bootstrap_ci95_hz":[ci_lo, ci_hi],
            "bootstrap_note":"IC 95% exploratorio por bootstrap de bloques móviles (bloque=3 ventanas, 1000 réplicas); no es una fecha ni prueba de autenticidad."}));
        freqs.clear();
    } else {
        doc.insert("summary".into(), json!({"valid_windows":0,"total_windows":total_windows,
            "median_freq_hz":null,"freq_mad_hz":null,"freq_min_hz":null,"freq_max_hz":null,
            "freq_range_hz":null,"block_bootstrap_ci95_hz":[null,null],"bootstrap_note":null}));
    }
    if !valid_windows.is_empty() && coverage >= min_cov {
        doc.insert("status".into(), json!("ok"));
        doc.insert("reason".into(), Value::Null);
        let d = detect_discontinuities(&windows, &harmonics, nominal, hop_s, jump_min, phase_min, robust_z, window_s);
        doc.insert("discontinuities".into(), json!(d));
    } else {
        doc.insert("status".into(), json!("insufficient_signal"));
        doc.insert("reason".into(), json!(if valid_windows.is_empty() { "sin_ventanas_validas" } else { "low_snr_or_coverage" }));
        doc.insert("discontinuities".into(), json!([]));
    }
    doc.insert("windows".into(), json!(windows));
    write_and_report(&doc, 0)
}

fn r6_4(v: f64) -> f64 { (v * 1e4).round() / 1e4 }

fn compare(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("uso: bior-cam-engine enf compare <a.enf.json> <b.enf.json> [--out cmp.json]");
        return 2;
    }
    let read = |p: &str| fs::read_to_string(p).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let (Some(da), Some(db)) = (read(&args[0]), read(&args[1])) else {
        println!("{}", json!({"status":"error","error":"no se pudieron leer los sidecars"}));
        return 2;
    };
    let extract = |d: &Value| -> Vec<(f64, f64)> {
        d.get("series").and_then(|s| s.as_array()).map(|arr| arr.iter().filter_map(|r| {
            let a = r.as_array()?;
            Some((a.get(0)?.as_f64()?, a.get(1)?.as_f64()?))
        }).collect()).unwrap_or_default()
    };
    let (sa, sb) = (extract(&da), extract(&db));
    let max_lag = fopt(args, "--max-lag-s", 30.0);
    let min_samples = fopt(args, "--min-samples", 5.0).max(3.0) as usize;
    let mut out = Map::new();
    out.insert("schema_version".into(), json!("1.0"));
    out.insert("tool".into(), json!({"name":"bior-cam-engine-enf-compare","version":env!("CARGO_PKG_VERSION")}));
    out.insert("generated_at".into(), json!(now_utc()));
    out.insert("inputs".into(), json!({"a":args[0],"b":args[1]}));
    out.insert("status".into(), json!("insufficient_overlap"));
    out.insert("max_correlation".into(), Value::Null);
    out.insert("lag_s".into(), Value::Null);
    out.insert("lag_convention".into(), json!("lag_s > 0: B retrasada respecto a A; r(lag)=corr(A(t), B(t+lag))"));
    out.insert("notes".into(), json!(["Correlación cruzada de trazas de frecuencia normalizadas; no es una prueba de autenticidad ni de sincronía absoluta."]));
    let finish = |mut out: Map<String, Value>, code: i32| -> i32 {
        let text = serde_json::to_string_pretty(&Value::Object(out.clone())).unwrap_or_default();
        if let Some(p) = opt(args, "--out") { if p != "-" { let _ = fs::write(p, format!("{text}\n")); println!("out: {p}"); return code; } }
        println!("{text}");
        code
    };
    if sa.len() < min_samples || sb.len() < min_samples {
        out.insert("reason".into(), json!("una o ambas trazas no tienen suficientes ventanas válidas"));
        return finish(out, 0);
    }
    if da.get("nominal_hz").and_then(|v| v.as_f64()) != db.get("nominal_hz").and_then(|v| v.as_f64()) {
        out.insert("status".into(), json!("error"));
        out.insert("reason".into(), json!("nominal_hz distinto entre sidecars"));
        return finish(out, 2);
    }
    let (ta_min, ta_max) = (sa.iter().map(|x| x.0).fold(f64::INFINITY, f64::min), sa.iter().map(|x| x.0).fold(f64::NEG_INFINITY, f64::max));
    let (tb_min, tb_max) = (sb.iter().map(|x| x.0).fold(f64::INFINITY, f64::min), sb.iter().map(|x| x.0).fold(f64::NEG_INFINITY, f64::max));
    let start = ta_min.max(tb_min); let end = ta_max.min(tb_max);
    if end <= start { out.insert("reason".into(), json!("sin solapamiento temporal entre las series")); return finish(out, 0); }
    let med_dt = |s: &Vec<(f64, f64)>| { let mut d: Vec<f64> = s.windows(2).map(|w| w[1].0 - w[0].0).collect(); if d.is_empty() { 1.0 } else { median(&mut d) } };
    let dt = med_dt(&sa).min(med_dt(&sb)).max(0.1);
    let n = ((end - start) / dt).floor() as usize + 1;
    if n < min_samples { out.insert("reason".into(), json!("solapamiento demasiado corto para muestrear")); return finish(out, 0); }
    let interp = |s: &Vec<(f64, f64)>, t: f64| -> f64 {
        if t <= s[0].0 { return s[0].1; }
        if t >= s[s.len() - 1].0 { return s[s.len() - 1].1; }
        for w in s.windows(2) {
            if t >= w[0].0 && t <= w[1].0 {
                let den = w[1].0 - w[0].0;
                if den.abs() < 1e-12 { return w[0].1; }
                return w[0].1 + (w[1].1 - w[0].1) * (t - w[0].0) / den;
            }
        }
        s[s.len() - 1].1
    };
    let mut ga = Vec::with_capacity(n); let mut gb = Vec::with_capacity(n);
    for i in 0..n { let t = start + i as f64 * dt; ga.push(interp(&sa, t)); gb.push(interp(&sb, t)); }
    let detrend = |t: &[f64], y: &[f64]| -> Vec<f64> {
        let m = y.len() as f64;
        let mt = t.iter().sum::<f64>() / m; let my = y.iter().sum::<f64>() / m;
        let mut num = 0.0; let mut den = 0.0;
        for i in 0..y.len() { num += (t[i] - mt) * (y[i] - my); den += (t[i] - mt) * (t[i] - mt); }
        let a = if den.abs() > 1e-15 { num / den } else { 0.0 };
        let b = my - a * mt;
        y.iter().enumerate().map(|(i, v)| v - (a * t[i] + b)).collect()
    };
    let grid: Vec<f64> = (0..n).map(|i| start + i as f64 * dt).collect();
    let da_d = detrend(&grid, &ga); let db_d = detrend(&grid, &gb);
    let pearson = |a: &[f64], b: &[f64]| -> Option<f64> {
        if a.len() < 3 { return None; }
        let m = a.len() as f64;
        let ma = a.iter().sum::<f64>() / m; let mb = b.iter().sum::<f64>() / m;
        let (mut num, mut va, mut vb) = (0.0, 0.0, 0.0);
        for i in 0..a.len() { let x = a[i] - ma; let y = b[i] - mb; num += x * y; va += x * x; vb += y * y; }
        if va <= 1e-18 || vb <= 1e-18 { None } else { Some((num / (va * vb).sqrt()).max(-1.0).min(1.0)) }
    };
    let max_k = ((max_lag / dt).round() as isize).max(1).min(n as isize - min_samples as isize);
    let mut lags = Vec::new(); let mut corrs = Vec::new(); let mut rawc = Vec::new();
    for k in -max_k..=max_k {
        let (aa, bb, ra, rb): (&[f64], &[f64], &[f64], &[f64]) = if k >= 0 {
            if (n as isize - k) < min_samples as isize { continue; }
            (&da_d[..n - k as usize], &db_d[k as usize..], &ga[..n - k as usize], &gb[k as usize..])
        } else {
            let kk = (-k) as usize;
            if (n - kk) < min_samples { continue; }
            (&da_d[kk..], &db_d[..n - kk], &ga[kk..], &gb[..n - kk])
        };
        if let Some(r) = pearson(aa, bb) {
            lags.push(k as f64 * dt); corrs.push(r); rawc.push(pearson(ra, rb).unwrap_or(0.0));
        }
    }
    if corrs.is_empty() { out.insert("reason".into(), json!("no se pudo calcular correlación")); return finish(out, 0); }
    let mut bi = 0usize;
    for i in 1..corrs.len() { if corrs[i] > corrs[bi] { bi = i; } }
    let best_lag = lags[bi]; let best_corr = corrs[bi];
    let second = lags.iter().zip(corrs.iter()).filter(|(l, _)| (**l - best_lag).abs() > 2.0)
        .map(|(_, c)| *c).fold(f64::NEG_INFINITY, f64::max);
    out.insert("status".into(), json!("ok")); out.insert("reason".into(), Value::Null);
    out.insert("max_correlation".into(), r6(best_corr));
    out.insert("lag_s".into(), json!((best_lag * 1e4).round() / 1e4));
    out.insert("overlap_s".into(), json!(((end - start) * 1e4).round() / 1e4));
    out.insert("dt_s".into(), json!((dt * 1e4).round() / 1e4));
    out.insert("n_samples_overlap".into(), json!(n));
    out.insert("raw_correlation_at_best_lag".into(), r6(rawc[bi]));
    out.insert("peak_prominence_outside_2s".into(), if second.is_finite() { r6(best_corr - second) } else { Value::Null });
    finish(out, 0)
}

pub fn cmd_enf(args: &[String]) -> i32 {
    match args.get(0).map(|s| s.as_str()) {
        Some("analyze") => analyze(&args[1..]),
        Some("compare") => compare(&args[1..]),
        _ => {
            eprintln!("uso: bior-cam-engine enf analyze <archivo> [--out sidecar.json] [--video mp4] [--nominal-hz 60] [--harmonics 60,120,180,240] [--window-s 10] [--hop-s 1] [--band-hz 0.5] [--snr-min-db 10] [--min-coverage 0.5] [--quiet]");
            eprintln!("     bior-cam-engine enf compare <a.enf.json> <b.enf.json> [--out cmp.json]");
            2
        }
    }
}
