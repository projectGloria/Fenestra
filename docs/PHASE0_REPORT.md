# Phase 0 — Feasibility Spike Report

Date: 2026-12-09 · Spike: `spikes/phase0` (`cargo run -p spike-phase0 --release -- all`)
and `spikes/phase0/sdp-check` (`node run.mjs`).

## Reference hardware

| Component | Value |
|---|---|
| OS | Windows 11 Enterprise LTSC 2024, build 26100 |
| CPU | Intel Core i7-11800H (8C/16T) |
| dGPU | NVIDIA GeForce RTX 3060 Laptop, driver 32.0.16.2124 |
| iGPU | Intel UHD Graphics (Tiger Lake), driver 30.0.101.2079 |
| Audio | Realtek HD Audio, default mix 48 kHz / 2 ch / float32 |

## Results

### 1. Hardware H.264 MFT — profile chain, proven from emitted bitstream

All results come from parsing the emitted SPS/PPS/slice headers (`core_media::h264`), 120 frames 1080p60, CBR 6 Mbps, forced IDR at frame 60.

| Adapter / MFT | CB 4.2 (42e02a) | High 4.2 (64002a) | Main 4.2 (4d002a) | Encode latency p50 |
|---|---|---|---|---|
| NVIDIA H.264 Encoder MFT | **PASS**: emits `42c02a`, CAVLC, 0 B | PASS: `64002a`, CABAC, 0 B | PASS: `4d402a`, CABAC, 0 B | ~3.1 ms |
| Intel Quick Sync H.264 MFT | **PASS**: emits `42402a`, CAVLC, 0 B | PASS: `64002a`, CABAC, 0 B | PASS: `4d002a`, CABAC, 0 B | ~14.9 ms |

- Inline SPS+PPS precede every IDR on both vendors (`idr_without_sps_pps = 0`), and on-demand IDR via `CODECAPI_AVEncVideoForceKeyFrame` is honoured on both.
- **NVIDIA rejects `CODECAPI_AVEncMPVDefaultBPictureCount`** with E_INVALIDARG, but still emits zero B-slices because `AVLowLatencyMode` disables them. We treat that rejection as non-fatal and rely on bitstream verification, which is why Phase 0 checks the emitted stream instead of trusting the attributes.
- Constrained Baseline is requested as `eAVEncH264VProfile_ConstrainedBase` (256), and both vendors accept it. The emitted constraint flags differ (`c0` and `40`), but both set constraint_set1, which makes the stream Constrained Baseline.

### 2. Zero-copy GPU path (live WGC → VideoProcessorBlt → MFT)

NVIDIA, Constrained Baseline, 600 frames at 60 fps paced, primary 1920×1080 monitor:

- Encode latency p50 **5.3 ms** / p95 12 ms
- Process CPU for capture, convert and encode: **0.17–0.45 %** normalised over 16 threads (target < 3 %)
- Raw-frame CPU copies: **0**. No `Map` or staging textures; encoder input is `MFCreateDXGISurfaceBuffer` on a ring of NV12 textures
- Annex-B dump: `out/phase0_NVIDIA_GeForce_RTX_3060_Laptop_GPU.h264`

Intel UHD on the same path: p50 12.7 ms and 0.73 % CPU.

### 3. Windows Graphics Capture

- `GraphicsCaptureSession.IsSupported` = true; the `IsBorderRequired` property is present.
- `GraphicsCaptureAccess.RequestAccessAsync(Borderless)` returns **Allowed** for this unpackaged exe, and `SetIsBorderRequired(false)` returns OK for both monitor and HWND items.
- `CreateForWindow(HWND)` from our own `EnumWindows` picker works (example: a 1920×1013 window delivered frames).
- Surfaces arrive as `B8G8R8A8_UNORM`. The HDR rejection path (`R16G16B16A16_FLOAT` / `R10G10B10A2`) is implemented but wasn't triggered because this display is SDR.

### 4. WASAPI process-tree loopback

A 440 Hz tone at amplitude 0.05 was played by a process spawned through WMI, so it sits outside the host's process tree.

| Mode | Peak | Expectation |
|---|---|---|
| INCLUDE tree of tone process | **0.0500** | signal ✔ (exact source amplitude) |
| INCLUDE tree of host (silent) | **0.0000** | silence ✔ (isolation proven) |
| EXCLUDE host tree (system loopback minus host) | 0.27 | signal ✔ (other system audio) |

Process loopback rejects `GetMixFormat`, so a fixed 48 kHz s16 stereo format with `AUTOCONVERTPCM` is used. That gives us normalised 48 kHz directly from the OS resampler, but the Phase 4 downmix and normalisation stage still applies to the system-loopback fallback.

### 5. Browser SDP acceptance (H.264-only answer, packetization-mode=1)

| Browser | 42e02a (CB 4.2) | 64002a (High 4.2) | 4d002a (Main 4.2) |
|---|---|---|---|
| Edge 158 (Chromium) | ✔ accepted | ✔ accepted | ✔ accepted |
| Firefox 162 | ✔ accepted | ✘ not offered | ✘ not offered |

**Firefox only offers Constrained Baseline and Baseline.** Constrained Baseline must stay the primary profile. If the MFT only supports High or Main, the host must tell the user that Firefox viewers cannot connect; it must not negotiate with Firefox anyway. Chrome isn't installed on this machine. Edge uses the same Chromium WebRTC stack.

## Deviations and risks raised for decision

1. **RAM target vs. GPU driver overhead.** Measured with `GetProcessMemoryInfo`:

   | Stage | PrivateUsage |
   |---|---|
   | Startup (lazy, nothing allocated) | **1.5 MB** ✔ idle target |
   | + D3D11 device (NVIDIA) | ~50 MB |
   | + Hardware MFT | ~83 MB |
   | Steady-state encoding | ~108 MB (working set ~65 MB) |
   | Intel iGPU equivalent | ~158 MB during encode |

   About 80 MB is committed by the GPU vendor's user-mode driver and Media Foundation as soon as a device and encoder exist. This is outside application control. **The < 30 MB active target, measured as PrivateUsage, is not achievable with a hardware D3D11/MFT pipeline on these drivers.** The < 15 MB idle target is easily met because of lazy initialisation. Recommendation: keep the idle target, and redefine the active target as app-attributable memory (total PrivateUsage minus the post-device-creation baseline) under 30 MB, or raise the active target to about 120 MB.

2. **`AVEncMPVDefaultBPictureCount` is advisory.** Encoder policy is enforced by bitstream verification at session start: parse the first IDR's SPS and PPS and watch slice types. A violation triggers the next profile in the fallback chain.

3. **Firefox is CB-only** (see §5). This affects the order of the fallback chain and the UI messaging.

### Resolution of deviation 1 (decided 2026-12-09)

The single "< 30 MB active" target is replaced with a two-tier metric (`docs/SPEC.md` §2.A):

1. **Idle:** total PrivateUsage < 15 MB at clean startup and after teardown. Measured 1.5 MB; this stays a hard gate.
2. **Active, app-attributable:** < 30 MB, defined as steady-state PrivateUsage after 30 s of 1080p60 encode, minus the warm baseline. The warm baseline is measured after the device, the MFT and the WGC frame pool exist but before frames flow. This is the regression gate.
3. **Active, total ceiling:** < 120 MB on the NVIDIA RTX 3060 Laptop reference configuration and < 170 MB on Intel UHD. Each configuration is checked only against its own ceiling. VRAM is reported separately and excluded from PrivateUsage.

## Verdict

Phase 0 passes on all functional checks: hardware MFT and profile chain, zero B-frames, CAVLC on CB, zero-copy NV12 input, borderless WGC, HWND capture, process-tree audio isolation, and SDP acceptance. The only open item is the RAM target definition in deviation 1, which needs a decision before Phase 5 verification.

---

# Phase 1 — Signaling Server & Web Viewer Skeleton

Status: **PASS** (2026-12-09). `cd signaling-worker && npm test` runs 38 tests against the real Worker and Durable Objects in local workerd, through `wrangler dev`.

- `tests/signaling.test.mjs` (33 tests):
  - create / room-created, host_token bootstrap, host reconnect with room-state, host replacement.
  - Each error code: `unauthorized` ×4, `host_not_present` ×2, `room_full`, `bad_schema` ×11.
  - Relay of offer, answer, renegotiate and ice in both directions.
  - Kick, heartbeat, and Origin policy (allowed, refused, absent).
- `tests/limits.test.mjs` (4 tests):
  - `rate_limited` for message floods and for connections per IP.
  - 24 h TTL semantics, run with a 2 s TTL.
- `tests/e2e-browser.test.mjs` (1 test):
  - A Node mock host plus the real `web-viewer/` in headless Edge, driven by the DevTools protocol.
  - The tab clicks **Join Stream**; the host receives room-state, sends an H.264 CB 4.2 and control-DataChannel offer, and receives an H.264-only answer.
  - ICE is exchanged both ways; then kick, and the tab returns to the lobby without reconnecting.

The web viewer is 15.6 KB of source (index.html + app.js + style.css) with zero build. The protocol, including small documented extensions (`joined`, `kick`/`kicked`, `from`, close codes), is in `docs/PROTOCOL.md`.
