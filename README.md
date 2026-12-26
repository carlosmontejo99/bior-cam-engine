# bior-cam-engine

Núcleo de procesos de **B.I.O.R. Cam** (Fase 1 Rust): enumeración V4L2 por
sysfs, sonda de medios con ffprobe y grabación atómica validada. Binario
único sin dependencias de sistema salvo `ffmpeg`/`ffprobe`/`v4l2-ctl`/`pactl`;
pensado para x86_64 (ASUS G16/Bazzite) y ARM64 (Orange Pi 5 Max/RK3588).

La GUI (PySide6 + mpv embebido) permanece en Python por diseño: este binario
sustituye solo la orquestación de procesos, siguiendo la política
`6. KNOWLEDGE/RUST-MIGRACION-BIO.md` del vault B.I.O.R.

## Uso

```bash
bior-cam-engine devices                 # /dev/video* con driver, IDs USB, captura y ruta estable
bior-cam-engine devices --json
bior-cam-engine modes /dev/video1 [--json]          # resoluciones/fps reales (MJPG>YUYV>GREY)
bior-cam-engine controls /dev/video1 [--json]       # rangos V4L2 min/max/step/default/value
bior-cam-engine get /dev/video1 brightness
bior-cam-engine set /dev/video1 brightness=0,contrast=50
bior-cam-engine mics [--json]                       # fuentes PulseAudio/PipeWire (sin monitores)
bior-cam-engine probe archivo.mp4 --strict-pix [--require-audio] [--json]   # incluye video_width/video_height
bior-cam-engine validate archivo.mp4 [--require-audio]   # JSON, semántica _media_is_valid
bior-cam-engine convert --in rec.mkv --out rec.procesando.mp4 --encoder h264_rkmpp \
    [--audio rec.wav] [--audio-offset 0.25] [--bitrate 6] [--fps 60] [--vf <cadena>] [--preset veryfast]
bior-cam-engine record --out ~/Vídeos/Camera/clip.mp4 --duration 10 \
    [--device /dev/video1] [--size 1920x1080] [--fps 30] \
    [--encoder libx264] [--bitrate 8M] [--audio <fuente-pulse>] [--format mjpeg|yuyv422|gray]
bior-cam-engine photo --out foto.jpg [--device /dev/video1] [--size 640x480] [--fps 15] [--quality 2] [--format mjpeg|yuyv422|gray]
bior-cam-engine doctor                  # verifica herramientas del sistema
```

### Control de la app abierta (`ctl` / alias `bior-cam-ctl`)

`bior-cam-engine ctl <comando> [args]` (o el symlink `bior-cam-ctl`) envía
JSON por el socket `$XDG_RUNTIME_DIR/bior-cam-ctl-<uid>.sock` al panel
B.I.O.R. Cam y expone el 100% de sus funciones: `status`, `devices`, `modes`,
`controls`, `get`/`set`, `device`, `resolution`, `photo`, `record`, `zoom`,
`effect`, `mirror`, `grid`, `timestamp`, `bitrate`, `mic`, `photo_quality`,
`timer`, `codec`, `duration`, `preset`, `fullscreen`, `open`, `settings`,
`scan <qr|doc> start|stop|capture|save|discard|copy|open-url|save-qr|result`,
`security on|off|status|sens|cooldown`, `kinect status|on|off|tilt|up|down|
led|view|tracking|snapshot`, `quit`. Respuesta JSON por stdout; exit 0 si `ok=true`.
`kinect up [deg]` / `kinect down [deg]` mueven el motor ±5° por defecto (rango ±27°).

Salida: `0` ok · `1` error · `2` sonda inválida · `3` grabación fallida.
`record` graba a un MKV temporal, lo valida con ffprobe (vídeo, duración,
audio si se pidió, `yuv420p`), remuxa a `*.procesando.mp4`, valida de nuevo
y publica con rename atómico. Ante cualquier fallo borra los temporales.

## Compilación (regla Bazzite: entorno limpio, sin rpath de miniforge)

```bash
env -i HOME="$HOME" PATH="$HOME/.cargo/bin:/usr/bin:/bin" \
  CARGO_HOME="$HOME/.cargo" RUSTUP_HOME="$HOME/.rustup" LANG=C.UTF-8 \
  cargo build --release --locked
readelf -d target/release/bior-cam-engine | grep -i rpath   # debe salir vacío
ldd target/release/bior-cam-engine | grep miniforge         # debe salir vacío
cp target/release/bior-cam-engine ~/.local/bin/
```

## Estado (2026-12-25)

- `devices`/`doctor`/`probe`/`record` verificados contra hardware real
  (integrada USB2.0 FHD UVC, driver `uvcvideo`, `3277:0051`): grabación
  feliz de 2 s validada (h264 `yuv420p`) y copia de seguridad sin temporales.
- `modes`/`controls`/`get`/`set`/`mics`/`validate`/`convert` portados desde
  el panel Python con la misma semántica; equivalencia verificada función a
  función importando `camara_s600.py` (engine vs fallback). 9 tests unitarios.
- Integración en el panel: el panel localiza el engine
  (`$BIOR_CAM_ENGINE` → PATH → `usr/bin` empaquetado) y cae a Python si falta.
  `build_appimage.sh` bundlea el binario cuando está disponible; sin él, la
  AppImage sigue funcionando solo-Python (caso CI).
- Build ARM64 (Orange Pi): pendiente (nativo en la Pi o cross).

## Análisis ENF (`enf`)

`bior-cam-engine enf analyze <archivo> [--out <sidecar.json>] [--video <mp4>] [--nominal-hz 60] [--harmonics 60,120,180,240] [--quiet]`
`bior-cam-engine enf compare <a.enf.json> <b.enf.json> [--out cmp.json]`

Analizador ENF en Rust puro (sin dependencias nuevas): FFT radix-2 propia,
TRaz de red 60 Hz México y armónicos 60/120/180/240 Hz (banda ±0.5 Hz),
estados `ok`/`insufficient_signal`/`no_audio`/`error`, discontinuidades
`review_only`, bootstrap de bloques móviles y comparación cruzada con lag.
No estima fecha ni autenticidad sin base histórica local.
