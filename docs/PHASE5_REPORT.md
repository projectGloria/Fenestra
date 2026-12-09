# Phase 5 — Native Viewer & Frameless Desktop UI

Date: 2026-12-09. Branch `dev`. Scope: SPEC §Phase 5 (`core-rtc` viewer + `core-media` decoder/playback + `app-session` Watch renderer/UI + `README.md`).

## What was built

| Component | Where | Notes |
|---|---|---|
| Viewer WebRTC | `crates/core-rtc/src/viewer.rs` | `RtcViewer` (`str0m` 0.26.0 `wincrypto`): accepts H.264 (CB/High/Main) + Opus (`PT 111`) offers, sends answers + ICE, emits `Video` / `Audio` / `Control` events, sends PLI on `!contiguous` or decode error. |
| WMF D3D11 H.264 decoder | `crates/core-media/src/decoder.rs` | `H264Decoder` (`CLSID_CMSH264DecoderMFT`, `MF_LOW_LATENCY=1`, DXGI device manager with CPU-NV12 upload fallback), handles `MF_E_TRANSFORM_STREAM_CHANGE` and reads `MF_MT_MINIMUM_DISPLAY_APERTURE` for exact cropped dimensions. |
| WASAPI Opus playback | `crates/core-media/src/playback.rs` | `AudioPlayback` (`fenestra-playback` thread): `opus1::OpusDecoder` 48 kHz stereo → shared-mode WASAPI render (`AUTOCONVERTPCM`), bounded packet queue, atomic mute/volume. |
| Waitable DXGI swapchain | `crates/app-session/src/render.rs` | `VideoRenderer`: `IDXGISwapChain2` (`FLIP_DISCARD`, `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`, `SetMaximumFrameLatency(1)`) + `ID3D11VideoProcessor` NV12 (BT.709 studio) → BGRA8 (sRGB) with letterboxing. |
| Watch mode UI & engine | `crates/app-session/src/{ui.rs,engine.rs,main.rs}` | Resizable frameless Watch window with child video `HWND`, `"Mute"` / `"Unmute"` button, `fenestra-decode` thread (`FENESTRA_HEADLESS_VIEWER=1` for automated tests), control DataChannel banners (`kicked`, `paused`, `resumed`). |
| Documentation | `README.md` | Project architecture, build/test commands, E2E harnesses, and Cloudflare deployment guide. |

## Verification results

### 1. Simultaneous `.exe → .exe` + `.exe → Browser` (`tools/session-verify/native_e2e.mjs`)

One Host `fenestra-session.exe` (`--source monitor`) fanning out simultaneously to one Native Viewer `fenestra-session.exe` (`mode: "watch"`, `FENESTRA_HEADLESS_VIEWER=1`) and one headless Edge browser tab:

| Peer | Video | Audio | Child PrivateUsage | Result |
|---|---|---|---|---|
| Host (`fenestra-session.exe`) | `1920x1080` H.264 | Opus `96 kbps` | **155.43 MB** (`< 200 MB` Intel ceiling) | PASS |
| Native Viewer (`fenestra-session.exe`) | **416 frames** (`1920x1080`) | **352 packets** | **76.94 MB** (`< 200 MB` ceiling) | PASS |
| Edge Browser | `1920x1080` (`Live`, `H264`) | Opus (verified in Phase 4) | — | PASS |

### 2. Unit Tests & Lint

- `cargo test --workspace`: **45/45 passed**:
  - `app-desktop`: 1
  - `core-capture`: 11
  - `core-media`: 27 (including `decoder::tests::decodes_real_h264_stream`)
  - `core-rtc`: 4 (including `viewer::tests::host_to_viewer_roundtrip`)
  - `fenestra-ipc`: 2
- `cargo clippy --workspace --exclude spike-phase0 -- -D warnings`: **0 warnings**.

## Limitations & Notes

- **Headless swapchain presentation:** In this isolated `exebox` runner, `native_e2e.mjs` ran the native viewer with `FENESTRA_HEADLESS_VIEWER=1` (exercising full `RtcViewer` + `H264Decoder` + `AudioPlayback`); live on-screen `VideoRenderer` swapchain presentation should be visually verified on the interactive `Default` desktop.
- **Interactive-only checks deferred to user:** `< 50 ms` LAN barcode latency (`clock.html`), `clumsy` 1–5 % packet-loss impairment, and 30-minute stability soak.
