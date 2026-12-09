# Phase 2 — Zero-Copy Capture, Frame Pacer & Hardware Encode

Date: 2026-12-09. Branch `dev`. Scope: SPEC §Phase 2 (core-capture + core-media).
Reference hardware: the same as Phase 0. Windows 11 24H2 (26100), hybrid laptop:

- **NVIDIA RTX 3060 Laptop** (LUID 0xf24a) drives DISPLAY5, the primary at (0,0).
- **Intel UHD** (LUID 0xef7a) drives DISPLAY1 at (-1920,0).
- Both outputs are 1920×1080 @ 144 Hz, SDR, 8 bpc.

Every number below was measured on the configuration it is reported for. NVIDIA was captured from DISPLAY5 and Intel from DISPLAY1, so each GPU encodes its own output.

## What was built

| Component | Where | Notes |
|---|---|---|
| WGC capture: monitor + `CreateForWindow` HWND | `core-capture/src/wgc.rs`, `picker.rs` | Free-threaded frame pool (2 buffers). Border off. Cursor on. Pool is recreated on source resize. `SetMinUpdateInterval` is set to ¾ of the frame interval (see D2). |
| Frame pacer + backpressure | `core-capture/src/pacer.rs`, `wgc.rs` | Admits ≤ target fps with a tolerance of half a frame. Single-slot mailbox: the newest frame overwrites an unconsumed one (counted as `overwritten`), and the consumer is only notified when the slot was empty. |
| HDR rejection | `wgc.rs` (`is_sdr_bgra`), `convert.rs` | Any surface that is not BGRA8/RGBA8 UNORM is dropped before the converter, with counters. The pipeline emits `PipelineEvent::NonSdrSource { format }` once, so the UI can show the "HDR not supported in v1" message. |
| BGRA → NV12 (VideoProcessorBlt), resize + letterbox | `core-capture/src/convert.rs` | Output colour space is set explicitly to BT.709 / studio range (16–235), and read back after setup (readback = 20 = `YCbCr_Studio_G22_Left_P709`). Aspect-preserving destination rect with black bars. Rebuilt only when the source size changes. |
| WMF HW H.264 encoder | `core-media/src/encoder.rs` | Async HW MFT on the capture adapter. Low-latency mode, CBR, GOP, CABAC off for CB, VUI colour signalled BT.709 limited. |
| SPS/PPS before every IDR | `core-media/src/verify.rs` (`ParamSets::fix`) | Learns SPS/PPS from the sequence header and the stream, and prepends them to any IDR that lacks them. Neither MFT needed this in any run (`prepended by us 0`, `IDR without SPS/PPS 0`), but the guard stays. |
| Periodic + on-demand IDR, coalescing | `core-media/src/keyframe.rs` | Periodic every 4 s. On-demand requests are coalesced to at most 1 forced IDR per 500 ms. |
| Profile verification + fallback chain | `core-media/src/pipeline.rs` (`preflight`) | At session start the encoder emits synthetic frames, and the SPS profile, B-frames and CAVLC are verified from the actual bitstream before any live frame. The chain is CB → Baseline → Main → High. The verified encoder is kept for the live stream (no second MFT, see D5), and the first live frame is a forced IDR. |
| Presets + live switch | `core-media/src/profile.rs`, `pipeline.rs` | LAN 1920×1080@60 6 Mbps CBR; WAN 1280×720@60 2.5 Mbps CBR. `set_preset` restarts the encoder at the new size, and the stream starts on an IDR with fresh SPS/PPS. |
| Verification harness | `tools/phase2-verify` | Subcommands `probe`, `run`, `colorbars`, `cycles`, `residue`, `rate`, `encbench`. The motion source is `web/motion.html`; the browser colour check is `web/colorcheck.{html,mjs}`. |

## Verification results

The motion content is `tools/phase2-verify/web/motion.html`: a full-frame canvas animation at 144 fps (gradient, 60 moving rectangles, counter). It runs as a full-screen Edge kiosk on the display being captured. Each run lasts 32 s. CPU is measured from t = 2 s to the end. Steady state is the value at 30 s.

### Gates

| Gate | NVIDIA LAN 1080p60 | NVIDIA WAN 720p60 | Intel LAN 1080p60 | Intel WAN 720p60 | Result |
|---|---|---|---|---|---|
| CPU, GetProcessTimes / 16 logical cores (< 3 %) | 0.32 % | 0.25 % | 0.93 % | 0.82 % | ✔ |
| Warm baseline, PrivateUsage (device + HW MFT + WGC pool, no frames) | 98.52 MB | 89.57 MB | 123.27 MB | 101.84 MB | — |
| Steady state @ 30 s, PrivateUsage | 113.30 MB | 96.94 MB | 152.81 MB | 129.12 MB | — |
| **App-attributable** = steady − warm (< 30 MB) | **14.78 MB** | **7.37 MB** | **29.54 MB** | **27.28 MB** | ✔ (Intel margin is thin, see D6) |
| **Total active** vs ceiling (NVIDIA < 120, Intel < 170 MB) | **113.30 MB** | **96.94 MB** | **152.81 MB** | **129.12 MB** | ✔ |
| VRAM, local / non-local (reported separately) | 43.3 / 11.2 MB | 32.1 / 11.2 MB | 65.3 / 0.0 MB | 61.8 / 0.0 MB | — |
| Idle at clean startup (< 15 MB) | 1.36 MB | 1.35 MB | 1.36 MB | 1.36 MB | ✔ |
| Idle after teardown (< 15 MB) | 70.55 MB | 55.99 MB | 86.12 MB | 66.39 MB | ✘ (D1, needs a decision) |
| Encoded fps / bitrate | 57.2 fps / 5.74 Mbps | 58.3 fps / 2.44 Mbps | 59.7 fps / 7.22 Mbps | 59.7 fps / 3.83 Mbps | Intel overshoots CBR (D4) |
| Encode latency, submit → output, p50 / p95 | 4.36 / 5.90 ms | 2.30 / 3.96 ms | 8.08 / 10.03 ms | 5.59 / 6.92 ms | — |
| SPS profile (bitstream) / SDP profile-level-id | CB 42c02a / 42e02a | CB 42c02a / 42e02a | CB 42402a / 42e02a | CB 42402a / 42e02a | ✔ |
| B-frames in bitstream | 0 | 0 | 0 | 0 | ✔ |

Memory trace for NVIDIA LAN (MB): idle 1.4, warm 98.5, after `start()` 107.4, then 108.3, 108.9, 110.1, 112.0, 112.0, 112.6 at t = 0.5, 1, 2, 5, 10 and 20 s. It plateaus within about 5 s, with no growth across the run.

### 5 s Annex-B dumps

Each run wrote its first 5 s to `out/p2_*.h264`. These dumps are not committed because they contain screen content. Every dump was checked:

- `ffmpeg -v error -f null`: zero decode errors.
- `ffplay -autoexit`: plays cleanly to the end (exit 0).

| Dump | Frames | Types | ffprobe |
|---|---|---|---|
| NVIDIA LAN | 294 | 2 I, 292 P | Constrained Baseline, level 4.2, 1920×1080, has_b_frames 0, tv / bt709 / bt709 / bt709 |
| NVIDIA WAN | 292 | 2 I, 290 P | Constrained Baseline, 4.2, 1280×720, tv / bt709 ×3 |
| Intel LAN | 296 | 2 I, 294 P | Constrained Baseline, 4.2, 1920×1080, tv / unspecified ×3 (D3) |
| Intel WAN | 301 | 2 I, 299 P | Constrained Baseline, 4.2, 1280×720, tv / unspecified ×3 (D3) |
| LAN→WAN switch (20 s) | 1140 | 6 IDR | 1080p segment, then 720p segment starting on an IDR; zero decode errors across the resolution change |

### HDR rejection checkpoint

- **Displays:** both outputs report HDR off (8 bpc, 270 nits) via `IDXGIOutput6::GetDesc1`, so a real HDR desktop could not be tested on this machine (limitation L1).
- **Method:** the rejection path was exercised by forcing the WGC pool to `R16G16B16A16_FLOAT`. This is exactly what WGC delivers for an HDR source.

| | NVIDIA (DISPLAY5) | Intel (DISPLAY1) |
|---|---|---|
| FP16 surfaces arrived / rejected | 349 / 340 (9 paced out) | 94 / 85 |
| Reached converter / encoder | 0 / 0 AUs | 0 / 0 AUs |
| Event | `NonSdrSource { format: 10 }` (DXGI_FORMAT_R16G16B16A16_FLOAT) | same |

This check found and fixed a bug. With every frame rejected, the encoder worker slept with no deadline, so stats never published and no signal reached the host. The worker now wakes at least every 250 ms, and emits `NonSdrSource` once.

### BT.709 studio colour check, through browser decode

- **Method:** `phase2-verify colorbars` pushes 10 sRGB bars through the production path (VideoProcessorBlt BGRA→NV12 + HW MFT, CB) on each GPU. `colorcheck.mjs` then decodes the result in headless Edge with WebCodecs `VideoDecoder`, draws the last frame to an sRGB 2D canvas, and samples the centre of each bar.
- **Conversion:** requests BT.709 studio explicitly, `VideoProcessorSetStreamColorSpace1` / `SetOutputColorSpace1`. The readback is 20, `DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709`.
- **Result, identical on both GPUs:**

| Bar | Expected | NVIDIA → Edge | Intel → Edge |
|---|---|---|---|
| black | 0,0,0 | 0,0,0 | 0,0,0 |
| near-black 16 | 16,16,16 | 16,16,16 | 16,16,16 |
| grey 128 | 128,128,128 | 128,128,128 | 128,128,128 |
| near-white 235 | 235,235,235 | 235,235,235 | 235,235,235 |
| white | 255,255,255 | 255,255,255 | 255,255,255 |
| red / green / blue | primaries | 255,1,0 / 0,255,1 / 1,0,255 | same |
| yellow 75 % | 191,191,0 | 191,191,0 | 191,191,0 |
| skin | 224,172,138 | 223,172,138 | 223,172,138 |

- **Levels:** maximum error is 1/255. Nothing is washed out (black is 0, not 16; white is 255, not 235). Nothing is crushed (16 stays 16).
- **Hue:** no 601/709 matrix hue shift.
- **Decoder colour space:** Edge reports `{matrix bt709, primaries bt709, transfer bt709, fullRange false}` for both streams.
- **Chrome:** not installed on this machine. Edge uses the same Chromium decode and colour path.

### Further checks

- **HWND capture + dynamic resize:**
  - Setup: an Edge app window running the motion page. It was resized at 3, 6 and 9 s, to 1280×900, then 700×1000, then 1600×900.
  - Results: `resizes 3`, converter rebuilds 6, encoder restarts 0.
  - The stream stays 1920×1080 throughout, at 59.6 fps, 6.06 Mbps, p50 3.92 ms.
  - Frames sampled after each resize show correct letterbox and pillarbox bars with the aspect ratio preserved.
- **Keyframe coalescing:** 20 requests within 200 ms gave 2 forced IDRs in 1.5 s, which is within the limit of 1 per 500 ms.
- **Periodic IDR:** 8–9 IDRs per 32 s, as expected for a 4 s period plus session start.
- **Preset switch LAN → WAN live:**
  - Stream resolutions go `[(1920,1080), (1280,720)]` with 1 encoder restart.
  - The 720p segment starts with an IDR carrying the new SPS/PPS, and the dump decodes without errors.
- **Leak / plateau, `cycles --n 12`:** 12 × 5 s sessions in one process, NVIDIA LAN.
  - Active: 107.9–114.4 MB.
  - After teardown: 65.9, 69.5, 69.5, 69.6, 72.3, 70.4, 71.5, 70.0, 71.2, 70.3, 71.5, 70.8 MB.
  - After teardown plateaus at about 70 ± 1.5 MB from the second session on, with no monotonic growth. This is driver residue (D1), not a leak.
- **Encoder throughput** (synthetic, paced at 60 fps):
  - NVIDIA: 60.0 fps at 6.01 Mbps for a 6 Mbps target.
  - Unpaced capacity: NVIDIA 305 fps at 1080p and 488 fps at 720p; Intel 113 fps at 1080p.
- **Unit tests:** `cargo test --workspace` passes (30 tests).
- **Lint:** `cargo clippy --workspace` reports no warnings in Phase 2 code.

## Deviations and findings raised for decision

**D1 — Idle-after-teardown < 15 MB is not achievable in-process (needs a decision).**

- **What happens:** after every D3D11 / MFT / WGC object is released, PrivateUsage settles at 52–86 MB. It plateaus and does not grow (see `cycles`).
- **What causes it** (`phase2-verify residue`, 3 rounds each):
  - A D3D11 device alone leaves about 18 MB on NVIDIA.
  - Device + HW MFT leaves about 42–47 MB on either GPU.
  - Neither `ClearState` / `Flush` nor `MFShutdown` / `CoUninitialize` returns it.
  - This is user-mode driver and Media Foundation state that stays loaded once initialised.
- **What does pass:** the clean-startup idle (1.35 MB).
- **Recommendation: run each capture+encode session in a short-lived child worker process.**
  - The UI process never touches D3D11 or MFT, so it returns to its ~1.4 MB idle when the worker exits.
  - The worker hands Annex-B access units to the parent over a pipe or shared memory. They are about 6 Mbps, which is trivial.
  - This also isolates driver crashes.
  - Cost (estimated, not measured): about 100–150 ms extra start latency (process spawn + device creation, against 0.8–0.9 s warm-up today), and an IPC hop on the AU path.
- **Alternative:** amend the gate to "idle at clean startup < 15 MB; after teardown, no growth across sessions".
- **Status:** I have not changed the target or the architecture. This needs your call before Phase 3 wires the session lifecycle.

**D2 — WGC caps delivery at ~48 fps on 144 Hz displays unless `MinUpdateInterval` is set.**

- **Cause:** the default interval on 24H2 is ~20.8 ms.
- **Fix in place:** `SetMinUpdateInterval` = ¾ of the target frame interval, which is 12.5 ms at 60 fps. WGC then delivers about 70/s and the pacer keeps 60.
- **Older builds:** before 24H2 the API is absent; the call is ignored there and frames arrive at the DWM rate.

**D3 — The Intel MFT does not write a VUI colour description.**

- **What the Intel SPS contains:** `video_signal_type_present=1`, `video_full_range_flag=0`, `colour_description_present_flag=0`. Limited range is signalled, but primaries, matrix and transfer are unspecified. Intel ignores the `MF_MT_*` colour attributes we set.
- **Effect today:** Chromium defaults unspecified HD streams to BT.709, so the browser colour check passes identically.
- **Effect on other decoders:** a decoder that defaults unspecified to BT.601 would show a slight hue shift.
- **Mitigation if needed:** rewrite the SPS VUI in `ParamSets::fix`. We already parse SPS there.
- **Firefox:** CB-only and refused in v1, so it is not affected.

**D4 — Intel QSV overshoots CBR under sustained full-motion 60 fps, and does not respond to bitrate knobs.**

- **Overshoot:** LAN reached 7.22 Mbps against a 6 Mbps target (+20 %). WAN reached 3.83 Mbps against 2.5 Mbps (+53 %).
- **Settings are accepted:** CBR mode and MeanBitRate read back correctly through `ICodecAPI::GetValue`.
- **What made no difference:**
  - `AVEncCommonMaxBitRate`.
  - `AVEncCommonBufferSize` at 200 or 500 ms.
  - Re-applying rate control after media-type negotiation.
  - Scaling MeanBitRate and `MF_MT_AVG_BITRATE` between 0.5× and 1.5×. The output stayed at about 3.8–3.9 Mbps.
- **When Intel does honour the target:** on simpler synthetic motion it lands within 7 % (6.44 Mbps for 6 Mbps).
- **NVIDIA:** within −4 % / +3 % on the same content.
- **Implication for Phase 4/5 congestion control:**
  - Treat the Intel encoder as an unreliable actuator.
  - Measure the bitrate actually emitted (we already count AU bytes).
  - When the emitted rate exceeds the budget, back off with frame rate or resolution, not only with MeanBitRate.

**D5 — The preflight encoder is reused for the live stream.**

- **Problem:** reopening a second MFT after bitstream verification pushed Intel's app-attributable memory to 30.39 MB, failing the gate.
- **What happens now:** the verified instance carries on. Its preflight output is discarded by pts, and the first live frame is a forced IDR.
- **Fixed alongside it:** NEED_INPUT credits banked before `start()` are now spent during preflight. Previously this caused a false "no SPS" verdict and an unwarranted fallback to High.

**D6 — Intel WGC pool surfaces count in PrivateUsage.**

- **What happens:** on the iGPU, the frame-pool surfaces are UMA system memory, materialised at `StartCapture`. They add about 22 MB that NVIDIA keeps in VRAM.
- **Effect:** this is why Intel app-attributable memory (27–29.5 MB) sits close to the 30 MB gate. The 2-buffer pool is already the minimum that keeps backpressure working.
- **Watch item:** new per-session allocations in Phase 3 (RTP packetizer buffers, str0m) must be budgeted against the ~0.5–3 MB that remains on Intel.

**D7 — 1 ms timer resolution is required while streaming.**

- **Problem:** Windows 11 timer resolution is per-process. At the default 15.6 ms, Intel QSV output polling quantised encode latency to about 15 ms and halved the frame rate (30 fps).
- **Fix in place:** the encoder worker calls `timeBeginPeriod(1)` on `start()` and `timeEndPeriod(1)` on exit, so the idle state is unaffected (zero-wakeup goal).
- **Result:** Intel LAN latency p50 dropped from 15 ms to 8 ms, at 59.7 fps.

**D8 — NVIDIA rejects `AVEncMPVDefaultBPictureCount = 0`** ("The parameter is incorrect"). This is harmless: the low-latency CB stream is verified to contain no B-frames, and the bitstream verifier would reject it otherwise.

**L1 — Limitation: HDR was not tested on a real HDR display.** Neither panel supports HDR. The rejection path is proven with forced FP16 pools on both GPUs. A real-HDR check (Windows HDR on, WGC delivering FP16 by default) is open for any HDR-capable machine.

**Note on test content.** Some interim NVIDIA runs encoded only 1.1–3.4 Mbps against the 6 Mbps target, with visible blockiness.

- **What it was not:**
  - Duplicate frames: ruled out with mpdecimate.
  - The 1 ms timer: A/B tested.
  - Encoder reuse vs reopen: A/B tested.
- **What it was not reproduced in:**
  - The paced synthetic bench, which hit 6.01 Mbps.
  - The final gate runs, which hit 5.74–6.17 Mbps.
- **Likely cause:** the test content. A second Edge kiosk, or a throttled page, reduces DISPLAY1 delivery to about 18–20 /s. This was observed repeatedly and cleared by restarting the kiosk.
- **Status:** not proven. Phase 3's live viewer will expose it again if it is real.

## Verdict

Phase 2 passes every required check on both GPUs:

- Clean 5 s Annex-B dumps.
- CPU < 1 %.
- App-attributable < 30 MB.
- Totals under the 120 / 170 MB ceilings.
- HDR rejection.
- BT.709 studio colour exact through browser decode.

It is blocked from a clean pass only by **D1** (idle after teardown), which needs a decision. D3 and D4 are recorded for later phases.

## Resolution of open items (decided 2026-12-09)

**D1 — resolved: sessions move into a child process; the idle gate is NOT amended.**

- The native app is split into a pure-Win32 **launcher** (tray, settings, `host_token`, preset; never touches D3D11, WMF, WASAPI or str0m) and a per-Share/Watch **session child** that owns the signaling WebSocket, capture, D3D11, the HW MFT, str0m and the session window, and exits when the session ends (SPEC §3.E).
- *Rationale:* the 52–86 MB left after teardown is driver and Media Foundation retention that cannot be reclaimed from inside the process; process exit does reclaim it. Chrome, Edge, Teams and Zoom use the same mitigation. The estimated 100–150 ms of extra start is dwarfed by ICE + DTLS setup. Side benefits: crash isolation for `DXGI_ERROR_DEVICE_REMOVED` and driver faults, a trivially provable zero-idle-wakeup launcher, and the winit-vs-Win32 question collapses (the launcher is pure Win32).
- The idle gate (< 15 MB at clean startup and after any session ends) now applies to the launcher, and is verified in Phase 3.

**Intel ceilings changed (SPEC §2.A):** per-session app-attributable < 50 MB on Intel (NVIDIA stays < 30 MB) and total < 200 MB on Intel (NVIDIA stays < 120 MB). Intel's higher number is structural: WGC capture buffers land in system RAM (~22 MB, D6) and count against PrivateUsage; on NVIDIA they live in VRAM. The Phase 2 Intel results (29.54 / 27.28 MB app-attributable, 152.81 / 129.12 MB total) pass with headroom under the new ceilings.

**Dispositions of the other deviations:**

| # | Disposition |
|---|---|
| D2 (48 fps WGC cap) | Fixed. Phase 3 verifies frame rate on a 144 Hz display with and without the minimum update interval. |
| D3 (Intel colour not tagged) | Phase 3 adds SPS VUI tagging (BT.709 primaries/transfer/matrix, `video_full_range_flag = 0`) in the SPS/PPS prepend path; NVIDIA's correctly tagged SPS passes through. Verified in Edge; Chrome untested. |
| D4 (Intel CBR overshoot) | Phase 3, not Phase 4: measure emitted bitrate over a 60 s full-motion clip on both GPUs. If Intel stays > 15 % over target for > 5 s, cut fps or resolution until the emitted rate is under target × 1.15. Intel treats bitrate as advisory. |
| D5 (shared preflight/live encoder) | Kept merged. With the child model it no longer touches the launcher gate, and it saves Intel headroom. |
| D6 (Intel headroom) | Resolved by the < 50 MB Intel app-attributable gate. |
| D7 (1 ms timer while streaming) | Kept. The launcher must never set it. |
| D8 (NVIDIA rejects BPictureCount) | Bitstream verification kept. |
| Interim low NVIDIA bitrate | Before Phase 3 closes: 60 s controlled full-motion clip on both GPUs with bitrate adherence recorded. If blockiness recurs on known-good content, escalate before closing Phase 3. |
