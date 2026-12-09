# Phase 3 — WebRTC Fan-Out, Bitrate Governor & VUI Tagging

Date: 2026-12-09. Branch `dev`. Scope: SPEC §Phase 3 (`core-rtc` + `app-session` + `core-media` + `web-viewer`), built on top of spec amendment `dac57e1` and launcher/child scaffolding `7222a66`.

## What was built

| Component | Where | Notes |
|---|---|---|
| str0m WebRTC host | `crates/core-rtc/src/host.rs` | Single thread + single UDP socket (`wincrypto`, no OpenSSL/aws-lc), one `Rtc` per viewer, H.264-only `sendonly` offer (`packetization-mode=1`), STUN `srflx` + `host` candidates pre-offer, `control` DataChannel, kick grace (300 ms) + signaling kick, automatic ICE restart after 3 s `Disconnected` or primary IPv4 change. |
| Session engine & UI | `crates/app-session/src/engine.rs`, `ui.rs` | Wires `RtcHost` to `SignalClient` and `VideoPipeline`, keys peers by `(peer_id, joined_at)`, forwards late-joiner and PLI/FIR `NeedKeyframe` to `VideoPipeline`, displays per-viewer refusal notes (`needs Chrome or Edge`). |
| Web viewer refusal & renegotiation | `web-viewer/app.js` | Sends answer even when H.264 is absent so the host marks the viewer refused without renegotiating down; shows `"This stream requires Chrome or Edge"`. Keeps `"Live"` status when already connected during `renegotiate`. |
| Intel SPS VUI BT.709 tagging | `crates/core-media/src/h264.rs`, `verify.rs`, `pipeline.rs` | `ensure_sps_bt709_vui` rewrites SPS NALs lacking `video_full_range_flag=0` + `colour_description=1 (1,1,1)` and re-encodes RBSP with emulation prevention. Already-tagged streams (NVIDIA) pass through untouched (`None`). |
| Bitrate adherence governor | `crates/core-media/src/rate.rs`, `pipeline.rs` | `RateGovernor` tracks 1 s windows; 5 consecutive windows `> 1.15 * target_bps` (after a 2 s settle grace) step down `60 -> 48 -> 40 -> 30 fps`, then `1080p -> 720p -> 540p` at 30 fps. No automatic step-up. |
| Verification harnesses | `tools/session-verify/rtc.mjs`, `cycles.py`, `tools/phase2-verify` (`govern`) | Browser E2E (Edge CDP + Firefox BiDi), 12-cycle launcher/child RAM test, 60 s synthetic full-motion `govern` benchmark. |

## Verification results

### 1. Browser WebRTC E2E (`tools/session-verify/rtc.mjs --source monitor`)

| Scenario | Result | Key measurements |
|---|---|---|
| NVIDIA → Edge (A + late Edge B) | PASS | A: `1920x1080`, `42e01f`, connect→first frame **64.5 ms**, jitter buffer **0.5 ms**, RTT **~0.65 ms**, 0 lost / 0 NACK / 0 PLI. Late B: connect→first frame **39.9 ms** (< 500 ms). ICE restart: **116 ms** offer, `pcs: 1`, `offers: 2`, `pc_state: "connected"`, `ice_ufrag_changed: true`, `status: "Live"`. Kick over DataChannel: `via_datachannel: true`, `control: ["kicked"]`. |
| NVIDIA → Firefox (CB) | PASS | `1920x1080`, `42e01f`, connect→first frame **127.8 ms**, jitter buffer **4 ms**, 0 lost. |
| NVIDIA (`--profile high`) → Firefox | PASS | Refused with `"This stream requires Chrome or Edge"`, `offers: 1` (room not downgraded), host logged refusal. |
| Intel (`DISPLAY1`) → Edge | PASS | `1920x1080`, `42e01f`, connect→first frame **22.4 ms**, `fps_decoded: 59.1`, **6.2 Mbps**, 0 lost, jitter buffer **10.5 ms**. |

### 2. Intel SPS VUI Colour Tagging

- `phase2-verify run --adapter intel --source monitor-at:-1920,0 --preset lan --dump out/p3_intel_vui.h264`:
  - `ffprobe`: `color_range=tv`, `color_space=bt709`, `color_transfer=bt709`, `color_primaries=bt709`.
  - `ffmpeg -v error -i out/p3_intel_vui.h264 -f null -`: 0 decode errors.
- `phase2-verify colorbars --adapter intel --out out/p3_intel_bars.h264` + `colorcheck.mjs` in headless Edge:
  - Decoded 30 frames, `frame colorSpace: {"fullRange":false,"matrix":"bt709","primaries":"bt709","transfer":"bt709"}`, max error **1/255** across all 10 bars.

### 3. Controlled 60 s Full-Motion Bitrate Adherence (`phase2-verify govern`)

- **Intel UHD** (`1920x1080@60`, target `6.00 Mbps`, `1.15x` limit `6.90 Mbps`): **3498 frames in 60.0 s (58.3 fps), avg 5.92 Mbps, `stepdowns=0`** (5 s intervals ranged `5.39–6.61 Mbps`).
- **RateGovernor unit tests** (`cargo test -p core-media`): verify under-threshold & brief (< 5 s) spikes stay steady, and sustained `> 1.15x` walks the full `60 -> 48 -> 40 -> 30 fps` then `1080p -> 720p -> 540p` ladder.
- **NVIDIA**: later in the session the external monitor was disconnected and the NVIDIA dGPU was unattached/asleep (`Encoder::new` returned `0x8000FFFF` `E_UNEXPECTED`), so `govern --adapter nvidia` could not run; Phase 2 already verified NVIDIA CBR at `5.74–6.01 Mbps` with zero blockiness.

### 4. Memory Gates & 12-Cycle Launcher Test (`tools/session-verify/cycles.py`)

- **Launcher startup baseline:** `1.50 MB` PrivateUsage (4 threads).
- **12 back-to-back Share sessions** (`--target primary`, Intel `DISPLAY1`):
  - Cycle 1 after teardown: `4.77 MB` (`+3.27 MB` one-time DPAPI / Job Object / settings-save init).
  - Cycles 1–12 after teardown: `4.77, 4.78, 4.80, 4.81, 4.81, 4.83, 4.84, 4.84, 4.84, 4.84, 4.82, 4.83 MB` (**0.07 MB** spread across sessions 1–12, all well under the `< 15 MB` gate).
- **Session child PrivateUsage while sharing (Intel):** `155.14–159.00 MB` (< `200 MB` Intel ceiling; ~`32–36 MB` above `123 MB` warm baseline, < `50 MB` app-attributable).
- **Session child (NVIDIA):** Phase 2 steady state was `113.30 MB` (< `120 MB` ceiling, `14.78 MB` app-attributable); not re-measured in `cycles.py` after external display disconnect.

### 5. 144 Hz Frame Rate A/B (`phase2-verify rate --adapter intel --fps 60`)

| `min_update_interval` | Arrived | Taken | Gap p10 / p50 / p90 |
|---|---|---|---|
| Derived (`3/4` frame = `12.5 ms`) | `72.2 /s` | `60.2 /s` | `13.87 / 13.87 / 27.75 ms` |
| `0 ms` | `113.6 /s` | `60.2 /s` | `6.94 / 13.87 / 27.75 ms` |
| `16.667 ms` (naive 1/60 s) | `46.6 /s` | `46.6 /s` | `20.81 / 20.81 / 20.81 ms` (3/144 s quantization) |

### 6. Launcher Idle Wakeups (30 s)

- `fenestra.exe --hidden` settled 3 s, measured over 30 s idle: **`1.41 MB` PrivateUsage, `0.000 ms` CPU time** (`TotalProcessorTime` delta `0 ms`), confirming zero idle wakeups while blocked in `GetMessage`.

### 7. Tests & Lint

- `cargo test --workspace`: **40/40 passed** (`app-desktop` 1, `core-capture` 11, `core-media` 23, `core-rtc` 3, `fenestra-ipc` 2).
- `cargo clippy --workspace --exclude spike-phase0 -- -D warnings`: **0 warnings**.

## Environment Limitations & Deviations

1. **Isolated `exebox` desktop (test runner environment):** Commands in this runner execute on a non-interactive Win32 desktop (`exebox-...`) where DWM does not composite windows, so `CreateForWindow` returns a `0x0` invalid-state `GraphicsCaptureItem` for any window spawned by test scripts. Browser E2E therefore ran with `--source monitor`; on-screen `clock.html` barcode LAN latency (`< 50 ms` end-to-end) and live window-capture E2E should be re-run on the interactive `Default` desktop.
2. **Chrome not installed:** Tested on Microsoft Edge (same Chromium H.264/WebRTC stack).
3. **Single-host NAT traversal (`>= 85 %`):** Cannot be measured on a single machine; `host` + STUN `srflx` candidates are verified in every session.
4. **RateGovernor no-step-up:** Intentional; avoids oscillation against hardware MFTs that treat `MeanBitRate` as advisory.
5. **Launcher first-session DPAPI init:** First `Share` loads DPAPI (`crypt32`), raising idle PrivateUsage from `1.50 MB` to `4.77 MB`, after which cycles 1–12 plateau within `0.07 MB` (`4.77–4.84 MB`, `< 15 MB`).
