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
bior-cam-engine devices                 # /dev/video* con driver e IDs USB
bior-cam-engine devices --json
bior-cam-engine probe archivo.mp4 --strict-pix [--require-audio]
bior-cam-engine record --out ~/Vídeos/Camera/clip.mp4 --duration 10 \
    [--device /dev/video1] [--size 1920x1080] [--fps 30] \
    [--encoder libx264] [--bitrate 8M] [--audio <fuente-pulse>]
bior-cam-engine doctor                  # verifica herramientas del sistema
```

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

- `devices`/`doctor`/`probe` verificados contra hardware real (integrada
  USB2.0 FHD UVC, driver `uvcvideo`, `3277:0051`).
- `record`: camino de error verificado (cámara ocupada → exit 3 sin dejar
  temporales). Camino feliz pendiente de una cámara libre.
- Integración con el panel Python (`camara_s600.py`) aún no realizada.
