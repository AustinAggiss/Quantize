<p align="center">
  <img src="assets/logo.png" alt="Quantize Logo" width="140" />
</p>

<h1 align="center">Quantize</h1>

Native Linux game clipper and instant replay recorder (v0.3.0) for **Arch Linux / CachyOS with KDE Plasma 6 (Wayland + X11 fallback)** — a single lightweight Rust binary with multi-process RAM isolation, zero-copy GPU capture/convert/encode, multi-track PipeWire audio, crash-resilient continuous recording, adaptive UI scaling for ultrawide/4K monitors (`3440×1440`, `4K`, `Auto / 100%–200%` + `Ctrl+/Ctrl-/Ctrl+0`), and a lossless Smart-Cut clip editor.

## Download & Run (AppImage)
Grab the latest `Quantize-0.3.0-x86_64.AppImage` from **Releases**:
```bash
chmod +x Quantize-0.3.0-x86_64.AppImage
./Quantize-0.3.0-x86_64.AppImage         # Start background replay daemon & tray icon
./Quantize-0.3.0-x86_64.AppImage --ui    # Open Library, Viewer, Editor & Settings
```

## Architecture Highlights
- **Single-binary multi-process isolation**:
  - `quantize` — headless background daemon (capture, encoder, audio, replay ring, hotkeys, tray, watchdog, Discord RPC, Unix socket IPC at `$XDG_RUNTIME_DIR/quantize.sock`)
  - `quantize --ui [--updated]` — native UI process (Library, Viewer, Editor, Settings, Values); closing frees 100% of UI RAM
  - `quantize --toast <kind> [clip]` — click-through Wayland `zwlr_layer_surface_v1` overlay toast + PipeWire chime (`org.freedesktop.Notifications` fallback)
  - `quantize --tidy` — async storage-limit eviction to FreeDesktop Trash
  - `quantize --cover <game> <out>` — Discord game cover fetcher
  - `quantize --save` — trigger instant replay clip save on the running daemon
  - `quantize --test <sec> [flags]` — headless benchmark & verification CLI
  - `quantize --shots <out> <clips>` — headless PNG renderer of all UI views (`QUANTIZE_SHOTS=3440x1440@1.5` for another window size)
- **Zero-copy GPU pipeline**:
  - **Capture**: `org.freedesktop.portal.ScreenCast` (persistent `restore_token`, embedded GPU cursor) + PipeWire `SPA_DATA_DmaBuf` (`MemFd` & X11 `XShm` fallback).
  - **NVIDIA**: PipeWire DMA-BUF → Vulkan Compute (`convert.comp`, BGRA/RGBA→BT.709 NV12 + 4-tap area downscale, supports >4096px) → CUDA external memory (`OPAQUE_FD`) → `h264_nvenc`.
  - **AMD / Intel**: PipeWire DMA-BUF → VA-API (`AV_PIX_FMT_DRM_PRIME` → `scale_vaapi` → `h264_vaapi`).
  - **Fallback**: `libx264` ultrafast/zerolatency.
  - **Idle-frame efficiency**: Event-driven compositor frames + H.264 P-skip repeat-frame injection for near-zero idle GPU/CPU usage while preserving CFR.
- **Multi-track PipeWire audio**: 48 kHz stereo 160 kbps AAC with timestamp-anchored sync, `SILENT_FRAME` elision, and automatic `Quantize` (full mix) + `Game` / `Voice` / `Microphone` track separation (voice chat gets its own track automatically while Sound device is set to **Same as system**).
- **Interface**: sidebar that collapses to icons (`Ctrl+B`), or tabs in the top bar (**Settings → General → Navigation**). Settings are split into sections, and each preset has a field next to it for any other value.
- **KDE Plasma 6 integration**: `org.kde.StatusNotifierItem` + `DBusMenu` tray, `org.freedesktop.portal.GlobalShortcuts` hotkeys, optional `evdev` Mouse 3/4/5 capture, KWin/Steam/Proton/Wine game detection + `user.quantize.game` xattr, FreeDesktop Trash + `Ctrl+Z` Undo, and XDG autostart (`~/.config/autostart/quantize.desktop`).
- **Lossless Smart-Cut Editor & Copy for Discord**: Byte-for-byte H.264 stream copy with partial leading-GOP re-encode + multi-track AAC remix + faststart `moov`, plus GPU hardware transcode targeting 10 / 20 / 50 / 500 MB copied directly to clipboard.

## Build from Source (Arch / CachyOS)

### Prerequisites
```bash
sudo pacman -S --needed rust cargo pkgconf shaderc ffmpeg pipewire libva libdrm vulkan-icd-loader systemd-libs libx11 libxext curl wl-clipboard kdialog
```

### Build & Test
```bash
cargo build --release
cargo test --release
```

### Build the AppImage
```bash
./packaging/build-appimage.sh          # Self-contained AppImage (bundles FFmpeg + codecs, uses host GPU/PipeWire)
./packaging/build-appimage.sh --slim   # Slim ~3 MB AppImage (uses host FFmpeg)
```

### Install via Arch PKGBUILD
```bash
cd packaging
makepkg -si
```

### Optional: Global Mouse 3/4/5 Hotkeys on Wayland
Wayland compositors do not expose raw mouse side buttons through `GlobalShortcuts`. To bind Middle/Side mouse buttons globally via `evdev`, add your user to the `input` group and re-login:
```bash
sudo usermod -aG input "$USER"
```

## Verification Commands
```bash
# Headless 10s capture + continuous film + disk replay buffer benchmark
QUANTIZE_TEST_SYNTHETIC=1 ./dist/Quantize-0.3.0-x86_64.AppImage --test 10 --film --disk --height 1080 --fps 60 --folder /tmp/quantize-bench

# Headless UI screenshot verification (renders library, viewer, editor, settings, values, toast PNGs)
./dist/Quantize-0.3.0-x86_64.AppImage --shots /tmp/quantize-shots /tmp/quantize-bench
```
