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
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

const SYSFS_VIDEO: &str = "/sys/class/video4linux";
const ALLOWED_ENCODERS: &[&str] = &["libx264", "libx265", "h264_rkmpp", "hevc_rkmpp"];

// ------------------------------------------------------------------ devices

#[derive(Debug, Clone, Serialize)]
struct Device {
    index: u32,
    path: String,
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
}

#[derive(Debug, Deserialize)]
struct FfFormat {
    duration: Option<String>,
}

#[derive(Debug, Clone)]
struct ProbeReport {
    has_video: bool,
    has_audio: bool,
    video_codec: Option<String>,
    video_pix_fmt: Option<String>,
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
            println!(
                "duración={:.3}s vídeo={} {} pix_fmt={} audio={}",
                rep.duration,
                rep.has_video,
                rep.video_codec.as_deref().unwrap_or("?"),
                rep.video_pix_fmt.as_deref().unwrap_or("?"),
                if rep.has_audio { "sí" } else { "no" }
            );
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
    let mut ff = Command::new("ffmpeg");
    ff.args(["-y", "-v", "error", "-f", "v4l2", "-video_size", &o.size, "-framerate", &o.fps.to_string(), "-i", &o.device]);
    if let Some(src) = &o.audio {
        ff.args(["-f", "pulse", "-i", src]);
    }
    ff.args(["-t", &o.duration.to_string(), "-c:v", &o.encoder, "-pix_fmt", "yuv420p"]);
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
    ff2.args(["-y", "-v", "error", "-i"]).arg(&tmp_mkv)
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
        eprintln!("uso: bior-cam-engine record --out <mp4> --duration <seg> [--device /dev/video0] [--size 1920x1080] [--fps 30] [--encoder libx264] [--bitrate 8M] [--audio <fuente-pulse>]");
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
         \x20 probe <archivo> [--require-audio] [--strict-pix]\n\
         \x20 record --out <mp4> --duration <seg> [--device /dev/video0] [--size 1920x1080] [--fps 30] [--encoder libx264|libx265|h264_rkmpp|hevc_rkmpp] [--bitrate 8M] [--audio <fuente-pulse>]\n\
         \x20 doctor\n\
         \n\
         Salida: 0 ok · 1 error · 2 sonda inválida · 3 grabación fallida"
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = match args.first().map(|s| s.as_str()) {
        Some("devices") => cmd_devices(&args[1..]),
        Some("probe") => cmd_probe(&args[1..]),
        Some("record") => cmd_record(&args[1..]),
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
        let json = r#"{"streams":[{"codec_type":"video","codec_name":"h264","pix_fmt":"yuv420p"},{"codec_type":"audio","codec_name":"aac"}],"format":{"duration":"12.500000"}}"#;
        let rep = parse_probe_json(json).unwrap();
        assert!(rep.has_video && rep.has_audio);
        assert_eq!(rep.duration, 12.5);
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
}
