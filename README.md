# Fenestra

Featherweight, ultra-low-latency P2P screen, window, and per-app audio sharing for Windows and the Web.

## Architecture

- **Launcher (`fenestra.exe`, `crates/app-desktop`):** Pure Win32 (`GetMessage` loop, tray icon, DPAPI-protected `host_token`, preset & target selection). Never loads D3D11, Media Foundation, WASAPI, or WebRTC (`~1.5 MB` startup / `~4.8 MB` after sessions, `< 15 MB` gate, `0 ms` idle CPU).
- **Session Child (`fenestra-session.exe`, `crates/app-session`):** Spawned per Share or Watch session over anonymous JSON-lines pipes (`docs/IPC.md`), exiting cleanly on stop/crash so Windows reclaims 100% of GPU/WMF driver allocations.
  - **Capture & Convert (`crates/core-capture`):** WGC monitor/window capture (`SetMinUpdateInterval` tuned for 144 Hz+ panels), single-slot backpressure pacer, HDR/FP16 rejection, D3D11 `VideoProcessorBlt` BGRA → NV12 (BT.709 studio range) with aspect-preserving letterboxing.
  - **Media (`crates/core-media`):** Hardware H.264 MFT encoder (`Constrained Baseline` default, `High`/`Main` fallback proven from emitted SPS/slice headers), Intel SPS VUI BT.709 tagging, `RateGovernor` step-down, WASAPI process-tree loopback (`ProcessTree(pid)` / `SystemExcludeSelf`), ITU downmix + 48 kHz resampler, pure-Rust `opus1` encoder/decoder, WMF D3D11 H.264 decoder, and WASAPI audio playback.
  - **WebRTC & Signaling (`crates/core-rtc`):** `str0m` 0.26.0 (`wincrypto`, no OpenSSL) single-socket multi-peer fan-out, H.264-only + Opus (`PT 111`, FEC on, DTX off), `control` DataChannel (`kick`, `paused`, `resumed`), automatic & on-demand ICE restart, blocking TLS WebSocket signaling client.
  - **Native Viewer Renderer (`crates/app-session/src/render.rs`):** Waitable `IDXGISwapChain2` (`MaximumFrameLatency = 1`) + `ID3D11VideoProcessor` NV12 → BGRA presentation in a frameless Win32 window.
- **Signaling Server (`signaling-worker/`):** Cloudflare Worker + SQLite-backed Durable Object using WebSocket Hibernation, 24h post-host-disconnect TTL, 5-viewer cap, sliding-window IP rate limit, and Origin allowlist (`docs/PROTOCOL.md`).
- **Web Viewer (`web-viewer/`):** Zero-build static HTML/JS/CSS (`~16 KB`), native `RTCPeerConnection`, volume/fullscreen/stats overlay, and Firefox High-profile refusal UI.

## Build & Test

Requires **Rust** (stable MSVC), **Node.js 22+**, and **Windows 11** (Windows 10 supported with system-loopback audio fallback).

```powershell
# Build release binaries (fenestra.exe, fenestra-session.exe)
cargo build --release --workspace

# Run Rust unit tests (45 tests)
cargo test --workspace

# Run Clippy
cargo clippy --workspace --exclude spike-phase0 -- -D warnings

# Run signaling server tests (38 tests, starts local wrangler dev)
cd signaling-worker; npm test
```

## End-to-End Verification

```powershell
# Simultaneous .exe -> .exe (Native Viewer) + .exe -> Edge Browser
node tools/session-verify/native_e2e.mjs

# Browser E2E (Edge / Firefox, ICE restart, kick, Firefox High-profile refusal)
node tools/session-verify/rtc.mjs --source monitor --viewer edge --late edge --seconds 12

# WASAPI process-tree audio isolation + Opus decode check
.\target\release\phase2-verify.exe audio
```

## Deploying Signaling & Web Viewer

1. Set `ALLOWED_ORIGINS` in `signaling-worker/wrangler.toml` to your Pages domain and deploy:
   ```powershell
   cd signaling-worker; npx wrangler deploy
   ```
2. Set `<meta name="fenestra-signaling" content="wss://your-worker.workers.dev/room/">` in `web-viewer/index.html` and deploy `web-viewer/` to Cloudflare Pages (or any static HTTPS host).
3. Update the default `signaling_url` / `viewer_url` in `crates/app-desktop/src/settings.rs` (or pass `--signal` / `--viewer` on CLI).
