# Phase 4 — Per-App Audio (WASAPI Process Tree + Resampler + Opus)

Date: 2026-12-09. Branch `dev`. Scope: SPEC §Phase 4 (`core-media` + `core-rtc` + `app-session`).

## What was built

| Component | Where | Notes |
|---|---|---|
| Audio normalizer | `crates/core-media/src/audio_norm.rs` | ITU channel downmix (mono → stereo, 5.1 → stereo, 7.1 → stereo, generic N-ch fallback), linear resampler to 48 kHz, and 20 ms (`960`-sample) Opus frame accumulator. |
| Pure-Rust Opus encoder | `crates/core-media/src/opus.rs` | `OpusAudioEncoder` (`opus1 = "0.3.0"`, no C/CMake toolchain required): 48 kHz stereo, 96 kbps, `InbandFec::On`, `DTX = false`, 5 % expected packet loss. |
| WASAPI audio pipeline | `crates/core-media/src/audio.rs` | `AudioPipeline` on dedicated `fenestra-audio` thread: `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK` for `ProcessTree(pid)` (window share) and `SystemExcludeSelf` (monitor share / browser fallback), automatic `IMMDeviceEnumerator` default-render fallback (Win10), continuous 20 ms silence cadence when idle, and `AUDCLNT_E_DEVICE_INVALIDATED` recovery. |
| str0m Opus RTP track | `crates/core-rtc/src/host.rs` | Registers Opus (`PT 111`, 48 kHz/2) with `useinbandfec=1`, `usedtx=0`, `stereo=1`, `sprop-stereo=1`, `minptime=20`; adds `MediaKind::Audio SendOnly` m-line alongside video (str0m emits RTCP Sender Reports mapping both streams to NTP wallclock); fans out `HostCmd::Audio` packets per connected peer. |
| Session engine & UI toggle | `crates/app-session/src/{target.rs,ui.rs,engine.rs}` | Resolves target window PID via `GetWindowThreadProcessId`, starts `AudioPipeline` automatically (`ProcessTree(pid)` for window share, `SystemExcludeSelf` for monitor share), and exposes an `"App audio"` / `"System audio"` toggle button in the session window. |

## Verification results

### 1. WASAPI Isolation & Opus Encode/Decode (`phase2-verify audio`)

Spawns a 440 Hz stereo tone player via WMI (`Win32_Process Create`, outside Fenestra's process tree), captures 1.5 s through `AudioPipeline`, and decodes the emitted Opus packets with `opus1::OpusDecoder`:

| Mode | Packets | Decoded samples | Peak | RMS | Result |
|---|---|---|---|---|---|
| `ProcessTree(tone_pid)` | 74 | 142,080 | 0.0575 | 0.0388 | PASS |
| `ProcessTree(self_pid)` | 74 | 142,080 | 0.0002 | 0.0000 | PASS (isolated) |
| `SystemExcludeSelf` | 75 | 144,000 | 0.3436 | 0.0440 | PASS |

### 2. Browser WebRTC E2E (`tools/session-verify/rtc.mjs --source monitor --gpu intel`)

| Viewer | Video | Audio (Opus) | Result |
|---|---|---|---|
| Edge (CDP) | `1920x1080`, `60 fps`, `6.04 Mbps`, `0` lost, connect→frame `25.1 ms` | `500` packets (10 s), `96.4 kbps`, `audio/opus minptime=10;useinbandfec=1`, jitter buffer `32.2 ms` | PASS |
| Firefox (BiDi) | `1920x1080`, `60 fps`, `6.24 Mbps`, connect→frame `57.7 ms` | `501` packets (10 s), `96.7 kbps`, `audio/opus maxplaybackrate=48000;stereo=1;useinbandfec=1`, jitter buffer `33 ms` | PASS |

### 3. Memory with Audio Active (`cycles.py --n 1`, Intel `primary`)

- **Launcher:** `1.51 MB` startup baseline, `4.74 MB` after session teardown (`< 15 MB`).
- **Session child (`fenestra-session.exe`):** `161.02 MB` while sharing video + Opus audio (`+2 MB` vs Phase 3, well under `< 200 MB` Intel ceiling).

### 4. Unit Tests & Lint

- `cargo test --workspace`: **43/43 passed** (`app-desktop` 1, `core-capture` 11, `core-media` 26 including `downmix_mono_51_71`, `resamples_44100_to_48000_and_frames_20ms`, `encodes_and_decodes_440hz_stereo`, `core-rtc` 3 including Opus SDP fmtp assertions, `fenestra-ipc` 2).
- `cargo clippy --workspace --exclude spike-phase0 -- -D warnings`: **0 warnings**.

## Limitations & Notes

1. **Pure-Rust `opus1` 0.3.0:** Used instead of C `libopus` bindings so Windows MSVC builds require no CMake or external C toolchain.
2. **Interactive & multi-device coverage:** Surround (5.1/7.1) and 44.1 kHz resampling are verified by unit tests (`audio_norm.rs`); physical surround hardware and multi-process browser audio-service edge cases (Chrome/Edge/Firefox) require interactive-desktop testing (mitigated by the `"App audio"` / `"System audio"` UI toggle).
3. **A/V sync:** Host-side RTCP Sender Reports are emitted by `str0m` mapping both 90 kHz video and 48 kHz audio RTP timestamps to NTP wallclock.
