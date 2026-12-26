//! bior-cam-engine — núcleo de procesos de B.I.O.R. Cam (Fase 1 Rust).
//!
//! Sustituye a futuro las rutinas de orquestación del panel Python
//! (enumeración de cámaras, grabación atómica validada con ffprobe,
//! supervisión de herramientas) por un binario único compilable para
//! x86_64 y ARM64 (Orange Pi RK3588), sin depender de PySide6/cv2.
//!
//! Subcomandos:
//!   devices [--json]                                  enumera /dev/video* vía sysfs
//!   probe <archivo> [--require-audio] [--strict-pix]  valida con ffprobe
//!   record --out <mp4> --duration <seg> [opciones]    graba y publica atómico
//!   doctor                                            verifica ffmpeg/ffprobe/v4l2-ctl/pactl
//!
//! Códigos de salida: 0 ok · 1 error · 2 sonda inválida · 3 grabación fallida

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

mod enf;

const SYSFS_VIDEO: &str = "/sys/class/video4linux";
const ALLOWED_ENCODERS: &[&str] = &["libx264", "libx265", "h264_rkmpp", "hevc_rkmpp"];

// ------------------------------------------------------------------ devices

#[derive(Debug, Clone, Serialize)]
struct Device {
    index: u32,
    path: String,
    stable_path: Option<String>,
    capture: bool,
    name: String,
    driver: Option<String>,
    vendor: Option<String>,
    vendor_id: Option<String>,
    model: Option<String>,
    model_id: Option<String>,
}

/// Driver vía symlink device/driver -> ../../bus/usb/drivers/uvcvideo
/// (el uevent de video4linux en muchos kernels solo trae MAJOR/MINOR/DEVNAME).
fn driver_via_sysfs(dir: &Path) -> Option<String> {
    fs::read_link(dir.join("device/driver"))
        .ok()?
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
}

/// Identidad USB (idVendor/idProduct/manufacturer/product) del dispositivo
/// padre del interfaz, cuando el uevent no trae ID_* de udev.
fn usb_identity(dir: &Path) -> (Option<String>, Option<String>, Option<String>, Option<String>) {
    let Ok(dev) = fs::canonicalize(dir.join("device")) else {
        return (None, None, None, None);
    };
    let Some(usb) = dev.parent() else {
        return (None, None, None, None);
    };
    let read = |n: &str| {
        fs::read_to_string(usb.join(n))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    (read("idVendor"), read("idProduct"), read("manufacturer"), read("product"))
}

/// ¿El nodo figura como Video Capture en sus Device Caps? (misma regla que
/// el parser Python: sección tras "Device Caps" cortada en Media Driver Info).
fn has_video_capture(index: u32) -> bool {
    let dev = format!("/dev/video{index}");
    let Ok(out) = Command::new("v4l2-ctl").args(["-d", &dev, "--all"]).output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(pos) = text.find("Device Caps") else {
        return false;
    };
    let after = &text[pos..];
    // Corte en el primer delimitador que aparezca en el texto (como el regex Python).
    let end = ["\nMedia Driver Info", "\nPriority", "\nVideo input", "\nFormat "]
        .iter()
        .filter_map(|c| after.find(c))
        .min()
        .unwrap_or(after.len());
    after[..end].contains("Video Capture")
}

/// Ruta estable /dev/v4l/by-{id,path}/*video-index0 que apunta a este nodo.
fn stable_path_for(index: u32) -> Option<String> {
    let real = format!("/dev/video{index}");
    let real_canon = fs::canonicalize(&real).ok()?;
    for dir in ["/dev/v4l/by-id", "/dev/v4l/by-path"] {
        let Ok(entries) = fs::read_dir(dir) else { continue };
        let mut names: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().contains("video-index0"))
                .unwrap_or(false)
        }).collect();
        names.sort();
        for link in names {
            if let Ok(canon) = fs::canonicalize(&link) {
                if canon == real_canon {
                    return Some(link.to_string_lossy().to_string());
                }
            }
        }
    }
    None
}

fn parse_uevent(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn list_devices(sysfs: &Path) -> Vec<Device> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(sysfs) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(index) = name
            .strip_prefix("video")
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        let cam_name = fs::read_to_string(dir.join("name"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let uevent = fs::read_to_string(dir.join("uevent")).unwrap_or_default();
        let ue = parse_uevent(&uevent);
        let get = |k: &str| ue.get(k).cloned().filter(|v| !v.is_empty());
        let (usb_vid, usb_pid, usb_manufacturer, usb_product) = usb_identity(&dir);
        out.push(Device {
            index,
            path: format!("/dev/video{index}"),
            stable_path: stable_path_for(index),
            capture: has_video_capture(index),
            name: cam_name,
            driver: get("DRIVER").or_else(|| driver_via_sysfs(&dir)),
            vendor: get("ID_VENDOR").or_else(|| usb_manufacturer),
            vendor_id: get("ID_VENDOR_ID").or_else(|| usb_vid),
            model: get("ID_MODEL").or_else(|| usb_product),
            model_id: get("ID_MODEL_ID").or_else(|| usb_pid),
        });
    }
    out.sort_by_key(|d| d.index);
    out
}

fn cmd_devices(args: &[String]) -> i32 {
    let devices = list_devices(Path::new(SYSFS_VIDEO));
    if args.iter().any(|a| a == "--json") {
        match serde_json::to_string_pretty(&devices) {
            Ok(j) => println!("{j}"),
            Err(e) => {
                eprintln!("error serializando JSON: {e}");
                return 1;
            }
        }
        return 0;
    }
    if devices.is_empty() {
        println!("Sin dispositivos /dev/video* en {SYSFS_VIDEO}");
        return 0;
    }
    for d in &devices {
        let mut line = format!("{}  {}  driver={}", d.path, d.name, d.driver.as_deref().unwrap_or("?"));
        if let (Some(v), Some(m)) = (&d.vendor_id, &d.model_id) {
            line.push_str(&format!("  id={v}:{m}"));
        }
        println!("{line}");
    }
    0
}

// -------------------------------------------------------------------- probe

#[derive(Debug, Deserialize)]
struct FfprobeOut {
    streams: Option<Vec<FfStream>>,
    format: Option<FfFormat>,
}

#[derive(Debug, Deserialize)]
struct FfStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    pix_fmt: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct FfFormat {
    duration: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ProbeReport {
    has_video: bool,
    has_audio: bool,
    video_codec: Option<String>,
    video_pix_fmt: Option<String>,
    video_width: Option<u32>,
    video_height: Option<u32>,
    duration: f64,
}

fn probe_file(path: &Path) -> Result<ProbeReport, String> {
    let output = Command::new("ffprobe")
        .args([
            "-v", "error", "-show_format", "-show_streams", "-of", "json",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("no se pudo ejecutar ffprobe: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "ffprobe falló ({}) sobre {}",
            output.status,
            path.display()
        ));
    }
    parse_probe_json(&String::from_utf8_lossy(&output.stdout))
}

fn parse_probe_json(text: &str) -> Result<ProbeReport, String> {
    let parsed: FfprobeOut =
        serde_json::from_str(text).map_err(|e| format!("JSON de ffprobe inválido: {e}"))?;
    let streams = parsed.streams.unwrap_or_default();
    let video = streams.iter().find(|s| s.codec_type.as_deref() == Some("video"));
    let has_audio = streams.iter().any(|s| s.codec_type.as_deref() == Some("audio"));
    let duration = parsed
        .format
        .and_then(|f| f.duration)
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or(0.0);
    Ok(ProbeReport {
        has_video: video.is_some(),
        has_audio,
        video_codec: video.and_then(|v| v.codec_name.clone()),
        video_pix_fmt: video.and_then(|v| v.pix_fmt.clone()),
        video_width: video.and_then(|v| v.width),
        video_height: video.and_then(|v| v.height),
        duration,
    })
}

fn validate(rep: &ProbeReport, require_audio: bool, strict_pix: bool) -> Result<(), String> {
    if !rep.has_video {
        return Err("sin stream de vídeo".into());
    }
    if rep.duration <= 0.0 {
        return Err("duración no válida (<= 0)".into());
    }
    if require_audio && !rep.has_audio {
        return Err("sin stream de audio (solicitado)".into());
    }
    if strict_pix && rep.video_pix_fmt.as_deref() != Some("yuv420p") {
        return Err(format!(
            "pix_fmt={:?}, se exige yuv420p para MP4 universal",
            rep.video_pix_fmt
        ));
    }
    Ok(())
}

fn cmd_probe(args: &[String]) -> i32 {
    let require_audio = args.iter().any(|a| a == "--require-audio");
    let strict_pix = args.iter().any(|a| a == "--strict-pix");
    let Some(file) = args.iter().find(|a| !a.starts_with("--")) else {
        eprintln!("uso: bior-cam-engine probe <archivo> [--require-audio] [--strict-pix]");
        return 1;
    };
    match probe_file(Path::new(file)) {
        Ok(rep) => {
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string(&rep).unwrap_or_default());
            } else {
                println!(
                    "duración={:.3}s vídeo={} {} pix_fmt={} audio={}",
                    rep.duration,
                    rep.has_video,
                    rep.video_codec.as_deref().unwrap_or("?"),
                    rep.video_pix_fmt.as_deref().unwrap_or("?"),
                    if rep.has_audio { "sí" } else { "no" }
                );
            }
            match validate(&rep, require_audio, strict_pix) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("INVÁLIDO: {e}");
                    2
                }
            }
        }
        Err(e) => {
            eprintln!("INVÁLIDO: {e}");
            2
        }
    }
}

/// Semántica exacta de `Panel._media_is_valid` del panel Python:
/// válido si hay vídeo y duración > 0.1 s; audio ausente con require_audio
/// sigue siendo válido pero con detalle "sin_audio".
fn media_ok(rep: &ProbeReport, require_audio: bool) -> (bool, String) {
    if !rep.has_video || rep.duration <= 0.1 {
        return (false, "MP4 sin vídeo reproducible".into());
    }
    if require_audio && !rep.has_audio {
        return (true, "sin_audio".into());
    }
    (true, String::new())
}

#[derive(Serialize)]
struct ValidateOut {
    ok: bool,
    detail: String,
    duration: f64,
    has_video: bool,
    has_audio: bool,
    video_codec: Option<String>,
    video_pix_fmt: Option<String>,
    video_width: Option<u32>,
    video_height: Option<u32>,
}

fn cmd_validate(args: &[String]) -> i32 {
    let require_audio = args.iter().any(|a| a == "--require-audio");
    let Some(file) = args.iter().find(|a| !a.starts_with("--")) else {
        eprintln!("uso: bior-cam-engine validate <archivo> [--require-audio]  (imprime JSON)");
        return 1;
    };
    let (ok, detail, rep) = match probe_file(Path::new(file)) {
        Ok(rep) => {
            let (ok, detail) = media_ok(&rep, require_audio);
            (ok, detail, Some(rep))
        }
        Err(_) => (false, "ffprobe no pudo leer el archivo".into(), None),
    };
    let out = ValidateOut {
        ok,
        detail: detail.clone(),
        duration: rep.as_ref().map(|r| r.duration).unwrap_or(0.0),
        has_video: rep.as_ref().map(|r| r.has_video).unwrap_or(false),
        has_audio: rep.as_ref().map(|r| r.has_audio).unwrap_or(false),
        video_codec: rep.as_ref().and_then(|r| r.video_codec.clone()),
        video_pix_fmt: rep.as_ref().and_then(|r| r.video_pix_fmt.clone()),
        video_width: rep.as_ref().and_then(|r| r.video_width),
        video_height: rep.as_ref().and_then(|r| r.video_height),
    };
    println!("{}", serde_json::to_string(&out).unwrap_or_default());
    if ok { 0 } else { 2 }
}

// ------------------------------------------------------------------- record

#[derive(Debug)]
struct RecordOpts {
    device: String,
    out: PathBuf,
    duration: u64,
    size: String,
    fps: u32,
    encoder: String,
    bitrate: Option<String>,
    audio: Option<String>,
    format: Option<String>,
}

fn runstatus(cmd: &mut Command, what: &str) -> Result<(), String> {
    let status = cmd
        .status()
        .map_err(|e| format!("no se pudo ejecutar {what}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{what} terminó con {status}"))
    }
}

fn sibling_with_suffix(out: &Path, suffix: &str) -> PathBuf {
    // ~/Vídeos/Camera/Foto.mp4 -> Foto.<suffix>.mp4 (mismo dir => rename atómico)
    let stem = out
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "grabacion".into());
    let ext = out
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "mp4".into());
    out.with_file_name(format!("{stem}.{suffix}.{ext}"))
}

fn run_record(o: &RecordOpts) -> Result<PathBuf, String> {
    if let Some(parent) = o.out.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("no se pudo crear {}: {e}", parent.display()))?;
    }
    let tmp_mkv = sibling_with_suffix(&o.out, "proc");
    let procesando = sibling_with_suffix(&o.out, "procesando");
    let cleanup = |paths: &[&Path]| {
        for p in paths {
            let _ = fs::remove_file(p);
        }
    };

    // 1) Grabar a MKV temporal (MJPEG de la cámara -> encoder elegido, yuv420p).
    // Sin -input_format, ffmpeg usa YUYV por defecto y en cámaras como la
    // EMEET S600 cae silenciosamente a 640x480; autodetectamos MJPG.
    let input_format = o.format.clone().or_else(|| auto_input_format(&o.device));
    let mut ff = Command::new("ffmpeg");
    ff.args(["-nostdin", "-y", "-v", "error", "-f", "v4l2"]);
    if let Some(fmt) = &input_format {
        ff.args(["-input_format", fmt]);
    }
    ff.args(["-video_size", &o.size, "-framerate", &o.fps.to_string(), "-i", &o.device]);
    if let Some(src) = &o.audio {
        ff.args(["-f", "pulse", "-i", src]);
    }
    // -color_range tv: MJPEG full-range (yuvj420p) quedaria como yuvj420p pese
    // a -pix_fmt; con tv, swscale convierte el rango y etiqueta yuv420p/tv.
    ff.args(["-t", &o.duration.to_string(), "-c:v", &o.encoder, "-pix_fmt", "yuv420p", "-color_range", "tv"]);
    if let Some(br) = &o.bitrate {
        ff.args(["-b:v", br]);
    }
    if o.audio.is_some() {
        ff.args(["-c:a", "aac", "-b:a", "160k", "-ar", "48000"]);
    }
    ff.arg(&tmp_mkv);
    if let Err(e) = runstatus(&mut ff, "ffmpeg (grabación)") {
        cleanup(&[&tmp_mkv]);
        return Err(e);
    }

    // 2) Validar el temporal antes de publicar nada.
    let rep = probe_file(&tmp_mkv)
        .and_then(|r| validate(&r, o.audio.is_some(), true).map(|()| r).map_err(|e| e));
    if let Err(e) = rep {
        cleanup(&[&tmp_mkv]);
        return Err(format!("temporal inválido: {e}"));
    }

    // 3) Remux a MP4 +faststart en *.procesando.mp4, validar y renombrar atómico.
    let mut ff2 = Command::new("ffmpeg");
    ff2.args(["-nostdin", "-y", "-v", "error", "-i"]).arg(&tmp_mkv)
        .args(["-map", "0", "-c", "copy", "-movflags", "+faststart"])
        .arg(&procesando);
    if let Err(e) = runstatus(&mut ff2, "ffmpeg (remux MP4)") {
        cleanup(&[&tmp_mkv, &procesando]);
        return Err(e);
    }
    if let Err(e) = probe_file(&procesando).and_then(|r| validate(&r, o.audio.is_some(), true)) {
        cleanup(&[&tmp_mkv, &procesando]);
        return Err(format!("MP4 final inválido: {e}"));
    }
    fs::rename(&procesando, &o.out)
        .map_err(|e| format!("rename atómico falló: {e}"))?;
    cleanup(&[&tmp_mkv]);
    Ok(o.out.clone())
}

fn opt_value<'a>(args: &'a [String], name: &str) -> Option<&'a String> {
    args.windows(2).find(|w| w[0] == name).map(|w| &w[1])
}

fn cmd_record(args: &[String]) -> i32 {
    let out = opt_value(args, "--out").map(PathBuf::from);
    let duration = opt_value(args, "--duration").and_then(|s| s.parse::<u64>().ok());
    let (Some(out), Some(duration)) = (out, duration) else {
        eprintln!("uso: bior-cam-engine record --out <mp4> --duration <seg> [--device /dev/video0] [--size 1920x1080] [--fps 30] [--encoder libx264] [--bitrate 8M] [--audio <fuente-pulse>] [--format mjpeg|yuyv422|gray]");
        return 1;
    };
    let encoder = opt_value(args, "--encoder").cloned().unwrap_or_else(|| "libx264".into());
    if !ALLOWED_ENCODERS.contains(&encoder.as_str()) {
        eprintln!("encoder no permitido: {encoder} (válidos: {})", ALLOWED_ENCODERS.join(", "));
        return 1;
    }
    let opts = RecordOpts {
        device: opt_value(args, "--device").cloned().unwrap_or_else(|| "/dev/video0".into()),
        out,
        duration,
        size: opt_value(args, "--size").cloned().unwrap_or_else(|| "1920x1080".into()),
        fps: opt_value(args, "--fps").and_then(|s| s.parse().ok()).unwrap_or(30),
        encoder,
        bitrate: opt_value(args, "--bitrate").cloned(),
        audio: opt_value(args, "--audio").cloned(),
        format: opt_value(args, "--format").cloned(),
    };
    match run_record(&opts) {
        Ok(p) => {
            println!("grabado y validado: {}", p.display());
            0
        }
        Err(e) => {
            eprintln!("ERROR grabación: {e}");
            3
        }
    }
}

// -------------------------------------------------------------------- modes

#[derive(Debug, Clone, Serialize)]
struct Mode {
    width: u32,
    height: u32,
    fps: u32,
    label: String,
}

#[derive(Debug, Serialize)]
struct ModesOut {
    input_format: String,
    modes: Vec<Mode>,
}

/// Réplica del parser Python de `camera_modes`: recorre los formatos de
/// `v4l2-ctl --list-formats-ext`, elige MJPG > YUYV > GREY (o el primero) y
/// produce modos (ancho, alto, fps máx., etiqueta) ordenados por píxeles.
fn parse_modes(text: &str) -> ModesOut {
    // (formato, [(tamaño, [fps...])]) preservando orden de aparición.
    let mut formats: Vec<(String, Vec<((u32, u32), Vec<u32>)>)> = Vec::new();
    let (mut current, mut current_size): (Option<usize>, Option<(u32, u32)>) = (None, None);
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            if let (Some(a), Some(b)) = (t.find('\''), t.rfind('\'')) {
                if b > a + 1 {
                    let name = &t[a + 1..b];
                    current = Some(match formats.iter().position(|(f, _)| f == name) {
                        Some(i) => i,
                        None => {
                            formats.push((name.to_string(), Vec::new()));
                            formats.len() - 1
                        }
                    });
                    current_size = None;
                    continue;
                }
            }
        }
        let Some(ci) = current else { continue };
        if let Some(pos) = line.find("Size: Discrete ") {
            let rest = &line[pos + "Size: Discrete ".len()..];
            if let Some((w, h)) = rest.split_once('x') {
                let wv = w.trim().parse::<u32>().unwrap_or(0);
                let hv_str: String = h.chars().take_while(|c| c.is_ascii_digit()).collect();
                let hv = hv_str.parse::<u32>().unwrap_or(0);
                if wv > 0 && hv > 0 {
                    current_size = Some((wv, hv));
                    if !formats[ci].1.iter().any(|(s, _)| *s == (wv, hv)) {
                        formats[ci].1.push(((wv, hv), Vec::new()));
                    }
                    continue;
                }
            }
        }
        if let Some(sz) = current_size {
            if let Some(lp) = line.find('(') {
                if let Some(rp) = line[lp..].find(" fps)") {
                    if let Ok(v) = line[lp + 1..lp + rp].trim().parse::<f64>() {
                        let fps = (v.round() as u32).max(1);
                        if let Some(entry) = formats[ci].1.iter_mut().find(|(s, _)| *s == sz) {
                            entry.1.push(fps);
                        }
                    }
                }
            }
        }
    }
    let sel_idx = ["MJPG", "YUYV", "GREY"]
        .iter()
        .find_map(|p| formats.iter().position(|(f, _)| f == p))
        .or_else(|| if formats.is_empty() { None } else { Some(0) });
    let (sel_name, sizes): (String, Vec<((u32, u32), Vec<u32>)>) = match sel_idx {
        Some(i) => (formats[i].0.clone(), formats[i].1.clone()),
        None => (String::new(), Vec::new()),
    };
    let input_format: String = match sel_name.as_str() {
        "MJPG" => "mjpeg".into(),
        "YUYV" => "yuyv422".into(),
        "GREY" => "gray".into(),
        "" => "mjpeg".into(),
        other => other.to_lowercase(),
    };
    ModesOut {
        input_format,
        modes: build_modes(&sizes),
    }
}

fn build_modes(sizes: &[((u32, u32), Vec<u32>)]) -> Vec<Mode> {
    let mut modes: Vec<Mode> = sizes
        .iter()
        .map(|((w, h), rates)| {
            let fps = rates.iter().max().copied().unwrap_or(30);
            let label = if (*w, *h) == (3840, 2160) {
                format!("4K · {fps}")
            } else {
                format!("{h}p · {fps}")
            };
            Mode { width: *w, height: *h, fps, label }
        })
        .collect();
    modes.sort_by(|a, b| (b.width * b.height, b.fps).cmp(&(a.width * a.height, a.fps)));
    modes
}

fn v4l2_ctl_output(device: &str, extra: &[&str]) -> Result<String, String> {
    let out = Command::new("v4l2-ctl")
        .args(["-d", device])
        .args(extra)
        .output()
        .map_err(|e| format!("no se pudo ejecutar v4l2-ctl: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn cmd_modes(args: &[String]) -> i32 {
    let Some(device) = args.iter().find(|a| !a.starts_with("--")) else {
        eprintln!("uso: bior-cam-engine modes <device> [--json]");
        return 1;
    };
    let text = match v4l2_ctl_output(device, &["--list-formats-ext"]) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let out = parse_modes(&text);
    if args.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string(&out).unwrap_or_default());
    } else {
        println!("input_format={}", out.input_format);
        for m in &out.modes {
            println!("{}x{}@{} {}", m.width, m.height, m.fps, m.label);
        }
    }
    0
}

// ---------------------------------------------------------------- controls

/// Réplica del regex Python de `v4l2_control_details`: solo controles con
/// min/max/step/default/value numéricos (los bool/menú sin rango quedan fuera).
fn parse_controls(text: &str) -> BTreeMap<String, [i64; 5]> {
    fn int_after(line: &str, key: &str) -> Option<i64> {
        let pos = line.find(key)?;
        let rest = &line[pos + key.len()..];
        let tok: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        tok.parse().ok()
    }
    let mut details = BTreeMap::new();
    for line in text.lines() {
        let mut toks = line.split_whitespace();
        let (Some(name), Some(id)) = (toks.next(), toks.next()) else { continue };
        if !id.starts_with("0x")
            || !name.chars().all(|c| c.is_alphanumeric() || c == '_')
        {
            continue;
        }
        let (Some(min), Some(max), Some(step), Some(def), Some(val)) = (
            int_after(line, "min="),
            int_after(line, "max="),
            int_after(line, "step="),
            int_after(line, "default="),
            int_after(line, "value="),
        ) else {
            continue;
        };
        details.insert(name.to_string(), [min, max, step, def, val]);
    }
    details
}

fn cmd_controls(args: &[String]) -> i32 {
    let Some(device) = args.iter().find(|a| !a.starts_with("--")) else {
        eprintln!("uso: bior-cam-engine controls <device> [--json]");
        return 1;
    };
    let text = match v4l2_ctl_output(device, &["--list-ctrls"]) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let details = parse_controls(&text);
    if args.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string(&details).unwrap_or_default());
    } else {
        for (name, v) in &details {
            println!("{name} min={} max={} step={} default={} value={}", v[0], v[1], v[2], v[3], v[4]);
        }
    }
    0
}

fn cmd_get(args: &[String]) -> i32 {
    let (Some(device), Some(ctrl)) = (
        args.first().filter(|a| !a.starts_with("--")),
        args.iter().nth(1).filter(|a| !a.starts_with("--")),
    ) else {
        eprintln!("uso: bior-cam-engine get <device> <control>");
        return 1;
    };
    let Ok(out) = Command::new("v4l2-ctl")
        .args(["-d", device, "-C", ctrl])
        .output()
    else {
        return 1;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    match text.trim().split_once(':').and_then(|(_, v)| v.trim().parse::<i64>().ok()) {
        Some(v) => {
            println!("{v}");
            0
        }
        None => 1,
    }
}

fn cmd_set(args: &[String]) -> i32 {
    let (Some(device), Some(assigns)) = (
        args.first().filter(|a| !a.starts_with("--")),
        args.iter().nth(1).filter(|a| !a.starts_with("--")),
    ) else {
        eprintln!("uso: bior-cam-engine set <device> <ctrl>=<valor>[,<ctrl>=<valor>...]");
        return 1;
    };
    match Command::new("v4l2-ctl").args(["-d", device, "-c", assigns]).status() {
        Ok(s) if s.success() => 0,
        _ => 1,
    }
}

// --------------------------------------------------------------------- mics

#[derive(Serialize)]
struct Mic {
    name: String,
    label: String,
}

fn mic_label(name: &str) -> String {
    let low = name.to_lowercase();
    if low.contains("emeet") {
        "🎥 Micro de la cámara".into()
    } else if low.contains("k66") {
        "🎧 K66 (USB)".into()
    } else if low.contains("es83") {
        "🔊 Entrada integrada (OPi)".into()
    } else {
        format!("🎙 {}", name.rsplit('.').next().unwrap_or(name))
    }
}

fn parse_mics(text: &str) -> Vec<Mic> {
    let mut mics = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 2 {
            continue;
        }
        let name = parts[1];
        if name.ends_with(".monitor") {
            continue;
        }
        mics.push(Mic { label: mic_label(name), name: name.to_string() });
    }
    mics
}

fn cmd_mics(args: &[String]) -> i32 {
    let Ok(out) = Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
    else {
        eprintln!("no se pudo ejecutar pactl");
        return 1;
    };
    let mics = parse_mics(&String::from_utf8_lossy(&out.stdout));
    if args.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string(&mics).unwrap_or_default());
    } else {
        for m in &mics {
            println!("{}\t{}", m.name, m.label);
        }
    }
    0
}

// ------------------------------------------------------------------ convert

#[derive(Debug, Clone)]
struct ConvertOpts {
    input: PathBuf,
    audio: Option<PathBuf>,
    audio_offset: f64,
    out: PathBuf,
    encoder: String,
    bitrate: Option<String>,
    fps: Option<u32>,
    vf: Option<String>,
    preset: Option<String>,
}

fn build_convert_args(o: &ConvertOpts) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-nostdin".into(), "-y".into(), "-v".into(), "error".into(),
        "-i".into(), o.input.to_string_lossy().into_owned(),
    ];
    if let Some(wav) = &o.audio {
        a.push("-itsoffset".into());
        a.push(format!("{:.3}", o.audio_offset));
        a.push("-i".into());
        a.push(wav.to_string_lossy().into_owned());
    }
    a.push("-map".into());
    a.push("0:v:0".into());
    if o.audio.is_some() {
        a.push("-map".into());
        a.push("1:a:0".into());
    }
    a.push("-c:v".into());
    a.push(o.encoder.clone());
    if let Some(br) = &o.bitrate {
        let normalized = if !br.is_empty() && br.chars().all(|c| c.is_ascii_digit()) {
            format!("{br}M")
        } else {
            br.clone()
        };
        a.push("-b:v".into());
        a.push(normalized);
    }
    if let Some(fps) = o.fps {
        a.push("-r".into());
        a.push(fps.to_string());
    }
    a.push("-pix_fmt".into());
    a.push("yuv420p".into());
    a.push("-color_range".into());
    a.push("tv".into());
    a.push("-tag:v".into());
    // H.265/HEVC (hevc_rkmpp, libx265) exige hvc1; libx264/avc usa avc1.
    // (libx265 no empieza por "hevc": el tag avc1 hacía fallar el MP4.)
    let is_hevc = o.encoder.starts_with("hevc") || o.encoder.contains("265");
    a.push(if is_hevc { "hvc1".into() } else { "avc1".into() });
    if let Some(p) = &o.preset {
        a.push("-preset".into());
        a.push(p.clone());
    }
    if let Some(vf) = &o.vf {
        a.push("-vf".into());
        a.push(vf.clone());
    }
    if o.audio.is_some() {
        a.push("-c:a".into());
        a.push("aac".into());
        a.push("-b:a".into());
        a.push("160k".into());
        a.push("-shortest".into());
    } else {
        a.push("-an".into());
    }
    a.push("-movflags".into());
    a.push("+faststart".into());
    a.push(o.out.to_string_lossy().into_owned());
    a
}

fn cmd_convert(args: &[String]) -> i32 {
    let (Some(input), Some(out)) = (
        opt_value(args, "--in").map(PathBuf::from),
        opt_value(args, "--out").map(PathBuf::from),
    ) else {
        eprintln!("uso: bior-cam-engine convert --in <mkv> --out <mp4> --encoder <enc> [--audio <wav>] [--audio-offset <seg>] [--bitrate <n|nM>] [--fps <n>] [--vf <cadena>] [--preset <p>]");
        return 1;
    };
    let encoder = opt_value(args, "--encoder").cloned().unwrap_or_else(|| "libx264".into());
    if !ALLOWED_ENCODERS.contains(&encoder.as_str()) {
        eprintln!("encoder no permitido: {encoder} (válidos: {})", ALLOWED_ENCODERS.join(", "));
        return 1;
    }
    if !input.exists() {
        eprintln!("entrada no existe: {}", input.display());
        return 1;
    }
    if let Some(parent) = out.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let opts = ConvertOpts {
        input,
        audio: opt_value(args, "--audio").map(PathBuf::from),
        audio_offset: opt_value(args, "--audio-offset").and_then(|s| s.parse().ok()).unwrap_or(0.0),
        out,
        encoder,
        bitrate: opt_value(args, "--bitrate").cloned(),
        fps: opt_value(args, "--fps").and_then(|s| s.parse().ok()),
        vf: opt_value(args, "--vf").cloned(),
        preset: opt_value(args, "--preset").cloned(),
    };
    let argv = build_convert_args(&opts);
    match Command::new("ffmpeg").args(&argv).status() {
        Ok(s) if s.success() => 0,
        Ok(s) => {
            eprintln!("ffmpeg (convert) terminó con {s}");
            1
        }
        Err(e) => {
            eprintln!("no se pudo ejecutar ffmpeg: {e}");
            1
        }
    }
}

// -------------------------------------------------------------------- photo

/// Formato de entrada preferido de la cámara (MJPG > YUYV > GREY), igual que
/// el panel: sin `-input_format mjpeg` cámaras como la EMEET S600 negocian
/// YUYV y ffmpeg cae a 640x480 aunque se pidan 4K/60 fps.
fn auto_input_format(device: &str) -> Option<String> {
    let text = v4l2_ctl_output(device, &["--list-formats-ext"]).ok()?;
    for (fourcc, ff_fmt) in [("'MJPG'", "mjpeg"), ("'YUYV'", "yuyv422"), ("'GREY'", "gray")] {
        if text.contains(fourcc) {
            return Some(ff_fmt.to_string());
        }
    }
    None
}

fn cmd_photo(args: &[String]) -> i32 {
    let Some(out) = opt_value(args, "--out") else {
        eprintln!("uso: bior-cam-engine photo --out <archivo.jpg> [--device /dev/video0] [--size 1920x1080] [--fps 30] [--quality 2] [--format mjpeg|yuyv422|gray]");
        return 1;
    };
    let device = opt_value(args, "--device").cloned().unwrap_or_else(|| "/dev/video0".into());
    let size = opt_value(args, "--size").cloned().unwrap_or_else(|| "1920x1080".into());
    let fps = opt_value(args, "--fps").cloned().unwrap_or_else(|| "30".into());
    let quality = opt_value(args, "--quality").cloned().unwrap_or_else(|| "2".into());
    let input_format = opt_value(args, "--format")
        .cloned()
        .or_else(|| auto_input_format(&device));
    if let Some(parent) = Path::new(out).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(out);
    let mut ff = Command::new("ffmpeg");
    ff.args(["-nostdin", "-y", "-v", "error", "-f", "v4l2"]);
    if let Some(fmt) = &input_format {
        ff.args(["-input_format", fmt]);
    }
    let status = ff
        .args([
            "-video_size", &size, "-framerate", &fps,
            "-i", &device, "-frames:v", "1", "-q:v", &quality, out,
        ])
        .status();
    match status {
        Ok(s) if s.success() && fs::metadata(out).map(|m| m.len() > 0).unwrap_or(false) => {
            println!("foto guardada: {out}");
            0
        }
        Ok(s) => {
            let _ = fs::remove_file(out);
            eprintln!("ffmpeg no generó la foto (estado {s})");
            1
        }
        Err(e) => {
            eprintln!("no se pudo ejecutar ffmpeg: {e}");
            1
        }
    }
}

// ---------------------------------------------------------------------- ctl

fn ctl_socket_path() -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let uid = fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0);
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR") {
        let cand = Path::new(&dir).join(format!("bior-cam-ctl-{uid}.sock"));
        if cand.exists() {
            return cand;
        }
    }
    Path::new("/tmp").join(format!("bior-cam-ctl-{uid}.sock"))
}

fn build_ctl_request(args: &[String]) -> Result<serde_json::Value, String> {
    use serde_json::Value;
    if args.is_empty() {
        return Err("uso: bior-cam-engine ctl <comando> [argumentos]  (o `bior-cam-ctl <comando> ...`)".into());
    }
    let cmd = args[0].to_lowercase();
    let a = &args[1..];
    let g = |i: usize| a.get(i).cloned().unwrap_or_default();
    let v: Value = match cmd.as_str() {
        "status" | "state" | "devices" | "modes" | "controls" | "photo" | "help" | "commands" | "quit" => {
            json!({"cmd": cmd})
        }
        "device" => json!({"cmd": "device", "device": g(0)}),
        "resolution" => json!({"cmd": "resolution", "resolution": g(0)}),
        "get" => json!({"cmd": "get", "control": g(0)}),
        "set" => json!({"cmd": "set", "controls": a.join(",")}),
        "record" => json!({"cmd": "record", "action": g(0)}),
        "zoom" => json!({"cmd": "zoom", "value": g(0)}),
        "effect" => json!({"cmd": "effect", "effect": a.join(" ")}),
        "mirror" => json!({"cmd": "mirror", "on": g(0)}),
        "grid" => json!({"cmd": "grid", "grid": a.join(" ")}),
        "timestamp" => json!({"cmd": "timestamp", "on": g(0)}),
        "bitrate" => json!({"cmd": "bitrate", "value": g(0)}),
        "mic" => json!({"cmd": "mic", "mic": a.join(" ")}),
        "photo_quality" => json!({"cmd": "photo_quality", "photo_quality": a.join(" ")}),
        "timer" => json!({"cmd": "timer", "timer": a.join(" ")}),
        "codec" => json!({"cmd": "codec", "codec": a.join(" ")}),
        "duration" => json!({"cmd": "duration", "duration": a.join(" ")}),
        "preset" => json!({"cmd": "preset", "name": g(0)}),
        "fullscreen" => json!({"cmd": "fullscreen", "on": g(0)}),
        "open" => json!({"cmd": "open", "target": g(0)}),
        "settings" => json!({"cmd": "settings", "action": g(0)}),
        "scan" => {
            if g(0).eq_ignore_ascii_case("style") {
                json!({"cmd": "scan", "action": "style", "style": g(1)})
            } else {
                json!({"cmd": "scan", "mode": g(0), "action": g(1)})
            }
        }
        "security" => {
            let act = g(0).to_lowercase();
            match act.as_str() {
                "sens" | "cooldown" => json!({"cmd": "security", "action": act, "value": g(1)}),
                _ => json!({"cmd": "security", "action": act}),
            }
        }
        "kinect" => {
            let act = g(0).to_lowercase();
            match act.as_str() {
                "tilt" | "led" | "view" | "mode" | "tracking" | "up" | "down" => {
                    json!({"cmd": "kinect", "action": act, "value": g(1)})
                }
                "snapshot" => json!({"cmd": "kinect", "action": "snapshot", "path": g(1)}),
                _ => json!({"cmd": "kinect", "action": act}),
            }
        }
        "enf" => json!({"cmd": "enf", "action": g(0)}),
        other => return Err(format!("comando ctl desconocido: {other}")),
    };
    Ok(v)
}

fn cmd_ctl(args: &[String]) -> i32 {
    let req = match build_ctl_request(args) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let path = ctl_socket_path();
    let mut stream = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "no se pudo conectar con B.I.O.R. Cam en {}: {e} (¿está abierta la app?)",
                path.display()
            );
            return 1;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let line = format!("{}\n", serde_json::to_string(&req).unwrap_or_default());
    if let Err(e) = stream.write_all(line.as_bytes()) {
        eprintln!("error enviando petición: {e}");
        return 1;
    }
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    if let Err(e) = reader.read_line(&mut resp) {
        eprintln!("error leyendo respuesta: {e}");
        return 1;
    }
    if resp.trim().is_empty() {
        eprintln!("sin respuesta del panel (¿se cerró la app?)");
        return 1;
    }
    let parsed: serde_json::Value = serde_json::from_str(resp.trim())
        .unwrap_or_else(|_| serde_json::Value::String(resp.trim().to_string()));
    println!(
        "{}",
        serde_json::to_string_pretty(&parsed).unwrap_or_else(|_| resp.clone())
    );
    match parsed.get("ok").and_then(|x| x.as_bool()) {
        Some(false) => 1,
        _ => 0,
    }
}

// ------------------------------------------------------------------- doctor

fn which(cmd: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let cand = dir.join(cmd);
        if let Ok(meta) = fs::metadata(&cand) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 != 0 {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn first_line(cmd: &str, arg: &str) -> Option<String> {
    let out = Command::new(cmd).arg(arg).output().ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.lines().next().map(|s| s.trim().to_string())
}

fn cmd_doctor() -> i32 {
    let mut ok = true;
    for (cmd, arg) in [("ffmpeg", "-version"), ("ffprobe", "-version"), ("v4l2-ctl", "--version"), ("pactl", "--version")] {
        match which(cmd) {
            Some(p) => println!("{cmd}: {} — {}", p.display(), first_line(cmd, arg).unwrap_or_default()),
            None => {
                eprintln!("{cmd}: NO ENCONTRADO en PATH");
                ok = false;
            }
        }
    }
    let devices = list_devices(Path::new(SYSFS_VIDEO));
    println!("dispositivos de vídeo: {}", devices.len());
    for d in &devices {
        println!("  {} {}", d.path, d.name);
    }
    if ok { 0 } else { 1 }
}

// --------------------------------------------------------------------- main

fn usage() {
    println!(
        "bior-cam-engine — núcleo de procesos de B.I.O.R. Cam\n\
         \n\
         USO:\n\
         \x20 devices [--json]\n\
         \x20 modes <device> [--json]\n\
         \x20 controls <device> [--json] | get <device> <control> | set <device> <ctrl>=<valor>[,...]\n\
         \x20 mics [--json]\n\
         \x20 probe <archivo> [--require-audio] [--strict-pix] [--json]\n\
         \x20 validate <archivo> [--require-audio]   (JSON, semántica _media_is_valid)\n\
         \x20 convert --in <mkv> --out <mp4> --encoder <enc> [--audio <wav>] [--audio-offset <seg>] [--bitrate <n>] [--fps <n>] [--vf <cadena>] [--preset <p>]\n\
         \x20 record --out <mp4> --duration <seg> [--device /dev/video0] [--size 1920x1080] [--fps 30] [--encoder libx264|libx265|h264_rkmpp|hevc_rkmpp] [--bitrate 8M] [--audio <fuente-pulse>] [--format mjpeg|yuyv422|gray]\n\
         \x20 photo --out <archivo.jpg> [--device /dev/video0] [--size 1920x1080] [--fps 30] [--quality 2] [--format mjpeg|yuyv422|gray]\n\
         \x20 ctl <comando> [args]      controla la app abierta al 100% (o como bior-cam-ctl ...)\n\
         \x20     status | devices | modes | controls | get <c> | set <c>=<v>[,..] | device <i|texto> | resolution <i|etiqueta>\n\
         \x20     photo | record start|stop|status | zoom <0..100> | effect <i|nombre> | mirror on|off | grid <i>\n\
         \x20     timestamp on|off | bitrate <mbps> | mic <i|nombre|none> | photo_quality|timer|codec|duration <i|texto>\n\
         \x20     preset lowlight|reset | fullscreen on|off|toggle | open photos|videos | settings save\n\
         \x20     scan <qr|doc> start|stop|capture|save|discard|copy|open-url|save-qr|result\n\
         \x20     security on|off|status|sens <n>|cooldown <s>\n\
         \x20     kinect status|on|off|tilt <deg>|up [deg]|down [deg]|led <i|nombre>|view <rgb|ir|depth|split|pip>|tracking on|off|snapshot [ruta]\n\
         \x20     quit\n\
         \x20 doctor\n\
         \n\
         Salida: 0 ok · 1 error · 2 sonda inválida · 3 grabación fallida"
    );
}

fn main() {
    let all: Vec<String> = env::args().collect();
    let invoked_as = Path::new(all.first().map(|s| s.as_str()).unwrap_or(""))
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let args: Vec<String> = if invoked_as.contains("bior-cam-ctl") {
        // Alias: `bior-cam-ctl <comando>` equivale a `bior-cam-engine ctl <comando>`.
        let mut v = vec!["ctl".to_string()];
        v.extend(all.iter().skip(1).cloned());
        v
    } else {
        all.iter().skip(1).cloned().collect()
    };
    let code = match args.first().map(|s| s.as_str()) {
        Some("devices") => cmd_devices(&args[1..]),
        Some("modes") => cmd_modes(&args[1..]),
        Some("controls") => cmd_controls(&args[1..]),
        Some("get") => cmd_get(&args[1..]),
        Some("set") => cmd_set(&args[1..]),
        Some("mics") => cmd_mics(&args[1..]),
        Some("probe") => cmd_probe(&args[1..]),
        Some("validate") => cmd_validate(&args[1..]),
        Some("convert") => cmd_convert(&args[1..]),
        Some("record") => cmd_record(&args[1..]),
        Some("photo") => cmd_photo(&args[1..]),
        Some("ctl") => cmd_ctl(&args[1..]),
        Some("enf") => enf::cmd_enf(&args[1..]),
        Some("doctor") => cmd_doctor(),
        Some("-h") | Some("--help") | Some("help") => {
            usage();
            0
        }
        _ => {
            usage();
            1
        }
    };
    std::process::exit(code);
}

// -------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_uevent() {
        let ue = parse_uevent("DRIVER=uvcvideo\nID_VENDOR_ID=328f\nID_MODEL_ID=00ad\nSIN_IGUAL\nID_MODEL=SmartCam_S600\n");
        assert_eq!(ue["DRIVER"], "uvcvideo");
        assert_eq!(ue["ID_VENDOR_ID"], "328f");
        assert_eq!(ue["ID_MODEL_ID"], "00ad");
        assert_eq!(ue["ID_MODEL"], "SmartCam_S600");
    }

    #[test]
    fn sufijo_hermano() {
        let p = sibling_with_suffix(Path::new("/home/x/Vídeos/Camera/clip.mp4"), "procesando");
        assert_eq!(p, Path::new("/home/x/Vídeos/Camera/clip.procesando.mp4"));
    }

    #[test]
    fn valida_probe_json() {
        let json = r#"{"streams":[{"codec_type":"video","codec_name":"h264","pix_fmt":"yuv420p","width":1920,"height":1080},{"codec_type":"audio","codec_name":"aac"}],"format":{"duration":"12.500000"}}"#;
        let rep = parse_probe_json(json).unwrap();
        assert!(rep.has_video && rep.has_audio);
        assert_eq!(rep.duration, 12.5);
        assert_eq!((rep.video_width, rep.video_height), (Some(1920), Some(1080)));
        assert!(validate(&rep, true, true).is_ok());

        let bad = r#"{"streams":[{"codec_type":"video","codec_name":"mjpeg","pix_fmt":"yuvj422p"}],"format":{"duration":"0"}}"#;
        let rep = parse_probe_json(bad).unwrap();
        assert!(validate(&rep, false, true).is_err());
    }

    #[test]
    fn enumera_sysfs_falso() {
        let base = env::temp_dir().join(format!("bior-cam-test-{}", std::process::id()));
        let v0 = base.join("video0");
        let v2 = base.join("video2");
        fs::create_dir_all(&v0).unwrap();
        fs::create_dir_all(&v2).unwrap();
        fs::write(v0.join("name"), "EMEET SmartCam S600\n").unwrap();
        fs::write(v0.join("uevent"), "DRIVER=uvcvideo\nID_VENDOR_ID=328f\nID_MODEL_ID=00ad\n").unwrap();
        fs::write(v2.join("name"), "Integrated Camera\n").unwrap();
        fs::write(v2.join("uevent"), "").unwrap();
        let devs = list_devices(&base);
        let _ = fs::remove_dir_all(&base);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].path, "/dev/video0");
        assert_eq!(devs[0].name, "EMEET SmartCam S600");
        assert_eq!(devs[0].model_id.as_deref(), Some("00ad"));
    }

    #[test]
    fn parsea_modes_real() {
        let text = "\
\t[0]: 'MJPG' (Motion-JPEG, compressed)\n\
\t\tSize: Discrete 1920x1080\n\
\t\t\tInterval: Discrete 0.033s (30.000 fps)\n\
\t\tSize: Discrete 640x480\n\
\t\t\tInterval: Discrete 0.033s (30.000 fps)\n\
\t\t\tInterval: Discrete 0.067s (15.000 fps)\n\
\t[1]: 'YUYV' (YUYV 4:2:2)\n\
\t\tSize: Discrete 1920x1080\n\
\t\t\tInterval: Discrete 0.200s (5.000 fps)\n";
        let out = parse_modes(text);
        assert_eq!(out.input_format, "mjpeg");
        assert_eq!(out.modes.len(), 2);
        assert_eq!((out.modes[0].width, out.modes[0].height, out.modes[0].fps), (1920, 1080, 30));
        assert_eq!(out.modes[0].label, "1080p · 30");
        assert_eq!(out.modes[1].fps, 30); // máx entre 30 y 15
    }

    #[test]
    fn parsea_controles_real() {
        let text = "\
                     brightness 0x00980900 (int)    : min=-64 max=64 step=1 default=0 value=0 flags=has-min-max\n\
                    white_balance_automatic 0x0098090c (bool)   : default=1 value=1\n\
                            gamma 0x00980910 (int)    : min=100 max=500 step=1 default=300 value=300 flags=has-min-max\n\
\t\t\t\t0: Disabled\n";
        let d = parse_controls(text);
        assert_eq!(d["brightness"], [-64, 64, 1, 0, 0]);
        assert_eq!(d["gamma"], [100, 500, 1, 300, 300]);
        assert!(!d.contains_key("white_balance_automatic"));
        assert_eq!(d.len(), 2);
    }

    #[test]
    fn parsea_mics_real() {
        let text = "58\talsa_output.pci.monitor\tPipeWire\ts32le 2ch 48000Hz\tRUNNING\n\
                    59\talsa_input.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED\n\
                    60\talsa_input.usb-EMEET_S600-02.analog-stereo\tPipeWire\ts16le 1ch 16000Hz\tIDLE\n";
        let mics = parse_mics(text);
        assert_eq!(mics.len(), 2); // el monitor queda fuera
        assert_eq!(mics[0].label, "🎙 analog-stereo");
        assert_eq!(mics[1].label, "🎥 Micro de la cámara");
    }

    #[test]
    fn media_ok_semantica_panel() {
        let mk = |has_video: bool, has_audio: bool, duration: f64| ProbeReport {
            has_video,
            has_audio,
            video_codec: Some("h264".into()),
            video_pix_fmt: Some("yuv420p".into()),
            video_width: Some(640),
            video_height: Some(480),
            duration,
        };
        assert_eq!(media_ok(&mk(true, true, 5.0), true), (true, String::new()));
        assert_eq!(media_ok(&mk(true, false, 5.0), true).1, "sin_audio");
        assert!(!media_ok(&mk(true, false, 0.05), false).0); // <= 0.1 s no vale
        assert!(!media_ok(&mk(false, false, 5.0), false).0);
    }

    #[test]
    fn peticiones_ctl() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let r = build_ctl_request(&a(&["scan", "qr", "start"])).unwrap();
        assert_eq!(r["cmd"], "scan");
        assert_eq!(r["mode"], "qr");
        assert_eq!(r["action"], "start");
        let r = build_ctl_request(&a(&["set", "brightness=10,contrast=50"])).unwrap();
        assert_eq!(r["controls"], "brightness=10,contrast=50");
        let r = build_ctl_request(&a(&["kinect", "tilt", "15"])).unwrap();
        assert_eq!(r["action"], "tilt");
        assert_eq!(r["value"], "15");
        let r = build_ctl_request(&a(&["security", "cooldown", "12"])).unwrap();
        assert_eq!(r["action"], "cooldown");
        assert_eq!(r["value"], "12");
        let r = build_ctl_request(&a(&["kinect", "up", "7"])).unwrap();
        assert_eq!(r["action"], "up");
        assert_eq!(r["value"], "7");
        let r = build_ctl_request(&a(&["kinect", "down"])).unwrap();
        assert_eq!(r["action"], "down");
        assert_eq!(r["value"], "");
        assert!(build_ctl_request(&a(&["inventado"])).is_err());
        assert!(build_ctl_request(&[]).is_err());
    }

    #[test]
    fn args_convert_mirror_python() {
        let o = ConvertOpts {
            input: PathBuf::from("/tmp/rec.mkv"),
            audio: Some(PathBuf::from("/tmp/rec.wav")),
            audio_offset: 0.25,
            out: PathBuf::from("/tmp/rec.procesando.mp4"),
            encoder: "h264_rkmpp".into(),
            bitrate: Some("6".into()),
            fps: Some(60),
            vf: Some("crop=iw/2:ih/2".into()),
            preset: None,
        };
        let a = build_convert_args(&o);
        let joined = a.join(" ");
        assert!(joined.contains("-c:v h264_rkmpp"), "{joined}");
        assert!(joined.contains("-b:v 6M"), "{joined}");
        assert!(joined.contains("-r 60"), "{joined}");
        assert!(joined.contains("-tag:v avc1"), "{joined}");
        assert!(joined.contains("-pix_fmt yuv420p"), "{joined}");
        assert!(joined.contains("-color_range tv"), "{joined}");
        assert!(joined.contains("-map 0:v:0") && joined.contains("-map 1:a:0"));
        assert!(joined.contains("-c:a aac") && joined.contains("-shortest"));
        assert!(joined.contains("-vf crop=iw/2:ih/2"));
        assert!(joined.contains("-itsoffset 0.250"));

        let mut o2 = o.clone();
        o2.audio = None;
        o2.encoder = "hevc_rkmpp".into();
        o2.bitrate = None;
        o2.fps = None;
        o2.vf = None;
        let a2 = build_convert_args(&o2).join(" ");
        assert!(a2.contains("-tag:v hvc1"), "{a2}");
        assert!(a2.contains("-an"), "{a2}");
        assert!(!a2.contains("-b:v"), "{a2}");
        // libx265 también es HEVC y necesita hvc1 (antes ponía avc1 y fallaba).
        o2.encoder = "libx265".into();
        let a3 = build_convert_args(&o2).join(" ");
        assert!(a3.contains("-tag:v hvc1"), "{a3}");
        let mut o4 = o.clone();
        o4.encoder = "libx264".into();
        o4.audio = None;
        let a4 = build_convert_args(&o4).join(" ");
        assert!(a4.contains("-tag:v avc1"), "{a4}");
    }
}
