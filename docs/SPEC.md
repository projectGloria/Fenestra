# Project Specification (v4 — Implementation-Ready): Featherweight P2P Screen & App Sharing (Windows + Web)

> Transcribed verbatim from `FENESTRA_INITIAL_PLAN.docx` (v4). Amendments are made to this file.

## 1. Objective & Role

- Act as a Principal Systems Engineer specializing in Rust, Direct3D 11, Windows Media Foundation, and WebRTC. Architect and build a peer-to-peer (P2P) screen and per-application sharing system for Windows 10/11 that outperforms Electron-based tools (like Discord) in latency, RAM footprint, and CPU overhead.

**The system consists of three components:**

- **Native Windows App (.exe):** Acts as both the Host (Sender) and Native Viewer (Receiver) in a single lightweight binary.
- **Signaling Server:** A minimal, free-tier-friendly Cloudflare Worker + Durable Object WebSocket relay for WebRTC handshakes and room lifecycle only (zero media traffic).
- **Web Viewer:** A zero-build static HTML/JS/CSS page (hostable on GitHub Pages or Cloudflare Pages over HTTPS) that connects to the native Host via standard WebRTC.

## 2. Performance Targets, Measurement Methods & OS Requirements

### A. Zero-Copy & Resource Targets

- **Zero-Copy Video Pipeline:** Raw uncompressed frames MUST NEVER be copied to CPU/system RAM. Capture, color conversion (BGRA -> NV12), scaling/letterboxing, and H.264 encoding (plus decoding and NV12 -> BGRA on the native viewer) must execute entirely on the GPU via D3D11.

**Latency:**

- **Wired LAN:** under 50 ms glass-to-glass (median; p95 under 65 ms).
- **WAN:** under RTT + 50 ms (accounting for browser/native jitter buffers and decode/render delay).
- **Measurement Method:** Measure glass-to-glass via a 240 fps camera recording a QPC timestamp test pattern on both host and viewer displays simultaneously. Measure pipeline latency (excluding display scanout) via a QPC timestamp rendered into the captured window compared against viewer receive QPC. Record reference hardware (CPU, GPU, NIC) with all measurements.

**RAM (PrivateUsage Proxy):**

- **Process model:** RAM is gated per process. The native app is a long-lived **launcher** plus one short-lived **session child** per Share or Watch (§3.E). GPU-driver and Media Foundation state that stays committed after release (52–86 MB, Phase 2 deviation D1) is reclaimed only by process exit, so it is confined to the child.
- **Idle (launcher process, hard gate):** < 15 MB total PrivateUsage, at clean startup and after any session ends. The launcher never allocates GPU, media or WebRTC state.
- **Per-session process, app-attributable (regression gate):** app-attributable = steady-state PrivateUsage (after 30 s of 1080p60 encode) minus the *warm baseline* (PrivateUsage after the D3D11 device, the selected hardware H.264 MFT and the WGC frame pool exist, before any frame flows; the Phase 0 method). Gated at < 30 MB on the NVIDIA reference configuration and < 50 MB on Intel. Intel's higher number is structural: WGC delivers capture buffers into system RAM (~22 MB), which counts against PrivateUsage; on NVIDIA they live in VRAM.
- **Per-session process, total streaming ceiling (stated, not hidden):** < 120 MB on NVIDIA GeForce RTX 3060 Laptop; < 200 MB on Intel UHD (Tiger Lake iGPU). Roughly 80 MB of the total is committed by the GPU vendor's user-mode driver and Media Foundation the moment a device and hardware encoder exist (`docs/PHASE0_REPORT.md`), outside application control.
- **No-growth checks:** the launcher stays within 1 MB of its post-startup baseline across 12 back-to-back sessions; each session child shows no PrivateUsage growth across a 30-minute run.
- **VRAM:** GPU memory is budgeted and reported separately and is not counted in PrivateUsage.
- *Rationale:* this refines the original single "< 30 MB active" figure rather than retreating from it: ~110 MB total on the reference configuration still compares favourably with the 300–500 MB typical of Electron-based sharing tools, the app-attributable gate keeps a tight regression signal, and the idle gate is met literally by the process the user leaves running.
- **Strict Lazy Initialization:** D3D11 devices, WMF transforms, WASAPI clients, and WebRTC sessions must NOT be allocated until streaming or viewing begins, and must be released cleanly on stop.
- **Measurement Method:** Measure via GetProcessMemoryInfo (PrivateUsage as the working-set proxy). Measure the launcher at clean startup and after every session ends against the 15 MB gate. In the session child, measure the warm baseline, then steady state after 30 s of streaming; compare the app-attributable delta and the total only against the gates of the configuration they were measured on (NVIDIA numbers on NVIDIA hardware, Intel numbers on Intel hardware). Record VRAM per configuration alongside.

**CPU:**

- Under 3% total process CPU (normalized across cores) for 1 viewer at 1080p60 on hardware encode/decode. CPU scales sub-linearly for shared encoding and linearly per viewer for per-peer transport (SRTP encryption and RTP packetization).
- **Measurement Method:** Measure the Host encode process and Native Viewer decode process separately via GetProcessTimes delta / wallclock after 30 s warmup on active motion content (e.g., 60 fps video playback or scrolling high-contrast text).
- **Idle Wakeups:** Zero idle wakeups in the launcher when no session is running, verified via ETW / Windows Performance Analyzer (xperf Power provider). The launcher never raises the timer resolution; the session child raises it to 1 ms only while streaming.

### B. Windows OS Minimums & Fallbacks

| Feature | Minimum Windows Build | Fallback Behavior on Older Builds |
|---|---|---|
| Windows Graphics Capture (WGC) | Windows 10 1903 (build 18362+) | Unsupported (require Win10 1903+ for v1; DXGI Desktop Duplication is out of scope for per-window capture) |
| WASAPI Process-Tree Loopback (AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK) | Windows 11 (build 22000+) on client SKUs; Windows Server 2022 (build 20348+) | On Windows 10 client builds (18362–19045), fall back to system loopback (host PID excluded) or audio disabled |
| Borderless WGC (GraphicsCaptureSession.IsBorderRequired = false) | Windows 11 (build 22000+) | On Windows 10, fall back to default Windows capture border |

### C. Native UI & Privacy Constraints

- **Frameless Window:** No default Windows title bar and no default OS scrollbars. Implement custom minimal window controls (drag region, minimize, close).
- **Lightweight Native Stack:** The launcher is pure Win32 (blocking GetMessage loop). The session child's frameless window uses Win32 + minimal Direct2D/D3D11. Do NOT use Electron, Chromium, or heavy webview runtimes.
- **Custom Window Picker:** Enumerate windows via EnumWindows and create capture items directly with IGraphicsCaptureItemInterop::CreateForWindow(HWND) rather than the OS GraphicsCapturePicker, preserving the frameless UI.
- **Host Privacy Controls:** Display a live viewer list/count indicator (driven by host-side signaling and peer state) and provide a one-click Kick button for any connected viewer.

## 3. System Architecture & Tech Stack

### A. Native Host Pipeline (Rust Workspace)

**Capture & Frame Pacing (windows-capture / WGC):**

- Full monitor and individual window (HWND) capture with clean occlusion handling (target window compositor buffer only).
- IsBorderRequired = false (Windows 11+) and configurable cursor capture (IsCursorCaptureEnabled).
- **Frame Pacer:** Decouple capture refresh rate (e.g., 144 Hz or VRR displays) from encode FPS via a timestamp-based frame pacer that drops excess frames before GPU conversion/encoding to hit the target FPS cleanly (default 60 fps).
- **HDR Surface Policy (v1):** Request BGRA8 SDR surfaces. Explicitly detect HDR/10-bit surfaces (R16G16B16A16_FLOAT) and reject them with a clear UI message in v1 (HDR tone-mapping is deferred).

**GPU Processing (D3D11 VideoProcessor):**

- Convert BGRA -> NV12 directly in VRAM via ID3D11VideoContext::VideoProcessorBlt.
- Scale and letterbox dynamic window sizes into a fixed stream resolution (e.g., 1920x1080 LAN default, or 1280x720 WAN preset) so resizing a shared app window never resets the H.264 encoder or drops WebRTC peers.
- Transform captured cursor coordinates into the letterboxed viewport space when cursor capture is active.

**Hardware Video Encoder (Windows Media Foundation H.264 MFT):**

- Hardware MFT (MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS) backed by D3D11 Device Manager / DXGI.
- CODECAPI_AVLowLatencyMode = true.
- CODECAPI_AVEncMPVDefaultBPictureCount = 0 (strictly zero B-frames).
- **Rate control:** CBR or constrained VBR. Provide a UI preset toggle: LAN / High (1080p60 @ 6 Mbps) and WAN / Conservative (720p60 @ 2.5 Mbps).

**Browser H.264 Codec Policy & MFT Fallback Chain:**

- **Primary:** Constrained Baseline, Level 4.2 (profile-level-id=42e02a, packetization-mode=1, level-asymmetry-allowed=1), verified to have zero B-frames and no CABAC.
- **Secondary Fallback:** High Profile, Level 4.2 (profile-level-id=64002a) with strictly 0 B-frames.
- **Tertiary Fallback:** Main Profile, Level 4.2 (profile-level-id=4d002a) with strictly 0 B-frames (covers MFTs that expose Main but neither Baseline nor High).
- In Phase 0, parse actual emitted SPS and slice headers rather than blindly trusting MFT attributes.
- Enforce H.264 in SDP negotiation (prevent accidental fallback to VP8/VP9/AV1) and cleanly reject incompatible browsers.
- **Firefox profile constraint (Phase 0 finding):** Firefox offers only Constrained Baseline / Baseline H.264. Because the host uses single-encode fan-out, a Firefox viewer cannot join a room that is encoding High or Main. Correct behaviour: refuse that viewer with a clear message ("this stream requires Chrome or Edge"); do NOT renegotiate the whole room down to Constrained Baseline. Constrained Baseline remains the default preset, and the web viewer's error UI must show this message.
- Convert WMF Annex-B output into WebRTC H.264 RTP payloads (Single NAL / STAP-A / FU-A).
- Prepend SPS and PPS NAL units before every IDR keyframe.
- **Keyframe Recovery:** Combine (a) on-demand IDR triggered by WebRTC PLI/FIR or late-joining peers, (b) PLI/FIR coalescing (max 1 forced IDR per 500 ms), and (c) a periodic IDR safety net (configurable, default every 3–5 s) plus a per-peer keyframe-age watchdog so packet loss can never cause an indefinite freeze.

**Per-App Audio Capture & Normalization (WASAPI + Opus):**

- Use AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK with PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE tied to the shared window's PID (Windows 11+ / Server 2022+). Fall back to system loopback (excluding host PID) for full-screen capture or Windows 10 client builds.
- **Browser Audio Service Risk & Fallback:** Multi-process browsers (Chrome, Edge, Firefox) may route audio through a sibling audio-service process outside the target window's PID tree. Test all three browsers in Phase 4 and expose a quick UI toggle to fall back to system loopback (host PID excluded) if process-tree capture yields silence.
- **Format Normalization:** WASAPI loopback returns the device mix format (44.1/48 kHz, mono/stereo/5.1/7.1) and can change mid-stream. Pipe audio through a resampler (rubato or WMF Audio Resampler MFT) and ITU channel downmixer (5.1/7.1 -> stereo; keep mono sources mono) to produce normalized 48 kHz frames for Opus. Handle default audio device changes and DRM/protected audio gracefully.
- **Opus Config:** 20 ms frames, 48 kHz, 64–96 kbps, with SDP fmtp parameters useinbandfec=1, minptime=20, usedtx=0, stereo=1, and sprop-stereo=1 (when source is stereo), verified across Chrome and Firefox in Phase 4.

**WebRTC Engine (str0m — Sans-I/O Rust WebRTC):**

- Pin the str0m crate version explicitly in Cargo.toml (note partial TWCC/simulcast support).
- **Single-Encode, Per-Peer Fan-Out:** Encode H.264 and Opus once, then packetize and SRTP-encrypt per peer (each viewer's str0m::Rtc instance maintains its own SSRC, sequence numbers, SRTP keys, and RTCP state).
- **Explicit Scope Trade-Off:** Single-encode fan-out enforces a common resolution/profile/bitrate across all viewers and has no per-peer congestion adaptation (simulcast/SVC and TWCC sender rate control are deferred). Cap max viewers based on host upload (default 5 viewers).
- **A/V Synchronization:** Host emits standard RTCP Sender Reports (SR) mapping RTP media timestamps to NTP wallclock so both browser and native viewers synchronize audio and video accurately.

**Signaling Lifetime & P2P Control Channel:**

- **Signaling WebSocket Lifetime:** Keep the Host's signaling WebSocket open for the lifetime of the sharing session (it is owned by the session child process, §3.E) (leveraging Cloudflare Durable Object WebSocket Hibernation so idle rooms incur near-zero overhead). This guarantees support for late-joining viewers, live room-state updates, and ICE restart (renegotiate) on network changes. Viewers keep their signaling WebSocket hibernated or reconnect on network change for ICE restart.
- **P2P Control DataChannel:** Open a reliable WebRTC SCTP DataChannel ("control") alongside media for low-latency peer control events (kick notifications with reason, host paused/minimized banners). Kicking a viewer sends {"type": "kicked", "reason": "..."} over the control DataChannel, then closes that peer's RTCPeerConnection and notifies the room.
- **NAT Traversal Scope (v1):** Use public STUN servers (stun:stun.l.google.com:19302, stun:stun.cloudflare.com:3478). v1 is LAN and consumer-NAT P2P only (target >=85% connection success across standard consumer NAT test pairs); symmetric NAT / CGNAT users receive a clear connection-failed message. Provide a clean config hook to plug in self-hosted TURN credentials in a future version.

### B. Native Viewer Pipeline (Rust Workspace)

**Complete end-to-end native receive path:**

- **Network, RTP & Loss Recovery:** str0m receiver -> H.264 RTP depacketizer (Single NAL / STAP-A / FU-A) -> Access Unit (AU) assembly -> minimal low-latency jitter buffer. Actively send PLI/FIR to the host on AU-assembly sequence gaps, decode errors, or jitter-buffer underruns.
- **Hardware Decode & Present:** WMF H.264 Hardware Decoder (D3D11) -> D3D11 VideoProcessor (NV12 -> BGRA) -> DXGI swapchain configured with DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT and MaximumFrameLatency = 1 to eliminate multi-frame compositor queuing lag.
- **Audio & A/V Sync:** str0m audio track -> jitter buffer -> Opus decoder -> WASAPI audio output. Map both audio and video RTP timestamps to wallclock via incoming RTCP Sender Reports, targeting a tight A/V sync offset (resyncing if drift exceeds 40 ms).
- **Control Channel:** Listen on the "control" SCTP DataChannel for host status (paused/minimized) and explicit kick notifications.

### C. Signaling Server (Cloudflare Worker + Durable Object)

- **Language:** TypeScript, using the Durable Object WebSocket Hibernation API.

**Room Creation & Host-Token Bootstrap:**

- **Host connects and sends {"type":** "create", "v": 1, "peer_id": "..."}.
- Durable Object allocates a collision-free 6-char alphanumeric room code (e.g., x7k9p2) and generates a high-entropy host_token, replying with {"type": "room-created", "room_code": "x7k9p2", "host_token": "..."}.
- **Subsequent host reconnects authenticate via {"type":** "join", "v": 1, "role": "host", "peer_id": "...", "host_token": "..."}.
- **Viewers connect to the room and send {"type":** "join", "v": 1, "role": "viewer", "peer_id": "..."} (omitting host_token).

**Security & Lifecycle Hygiene:**

- Enforce a 24-hour inactivity TTL and configurable max peer cap (default 5 viewers). The TTL clock starts when the host disconnects (not at room creation), so a session longer than 24 h with the host connected is never cut off.
- Enforce strict JSON schema validation, basic per-IP rate limiting, and WebSocket heartbeats/hibernation.
- **Origin Policy:** Enforce an HTTPS Origin allowlist (e.g., configured GitHub Pages / Cloudflare Pages domain) for browser WebSockets, while explicitly permitting absent Origin headers for the native .exe client.
- Send room-state exclusively to the authenticated host on join/reconnect; viewers do not receive peer lists.

**JSON Protocol (v: 1):** `docs/PROTOCOL.md` is the normative protocol definition, including the documented extensions (`joined`, `kick` / `kicked`, `from` on relayed messages, and application close codes). The list below is the core subset.

```json
{"type": "create", "v": 1, "peer_id": "..."}
{"type": "room-created", "room_code": "x7k9p2", "host_token": "..."}
{"type": "join", "v": 1, "role": "host", "peer_id": "...", "host_token": "..."}
{"type": "join", "v": 1, "role": "viewer", "peer_id": "..."}
{"type": "room-state", "viewers": [{"peer_id": "...", "joined_at": 1700000000}]}
{"type": "offer", "target": "peer_id", "sdp": "..."}
{"type": "answer", "target": "peer_id", "sdp": "..."}
{"type": "renegotiate", "target": "peer_id", "sdp": "..."} (for ICE restart on network change)
{"type": "ice", "target": "peer_id", "candidate": {...}}
{"type": "peer-left", "peer_id": "..."}
{"type": "error", "code": "room_full" | "host_not_present" | "unauthorized" | "bad_schema" | "rate_limited", "message": "..."}
```

### D. Web Viewer (Static HTML/JS/CSS)

- Zero build step, zero npm frameworks. Target under 25 KB unminified source (single index.html or index.html + app.js + style.css).
- **Signaling URL Discovery:** Configure via a single meta tag or top-level constant in index.html pointing directly to the dedicated Cloudflare Worker WebSocket endpoint (e.g., wss://signal.example.com/room/) or a Worker route attached to a custom domain. Static Cloudflare Pages does not natively terminate /ws without a Worker route.
- Reads room code from URL hash (https://domain.tld/#x7k9p2) and displays a clean "Join Stream" button (satisfies browser autoplay-with-audio policies).
- Uses native RTCPeerConnection over HTTPS, verifies H.264 negotiation, handles the "control" DataChannel (for kick/pause banners), attaches MediaStream to a video element (autoplay, playsinline), and provides volume, fullscreen, connection status, and a live stats overlay (RTT, bitrate, FPS, packet loss via getStats()).

### E. Native Process Architecture (Launcher + Per-Session Child)

- **Launcher** (`fenestra.exe`, entry point): pure Win32 with a blocking GetMessage loop. Owns the tray icon, settings, preset selection and the `host_token` of the current room. NEVER loads D3D11, WMF, WASAPI or str0m. Spawns a session child on Share or Watch, hides its own UI while the child runs, and re-shows it when the child exits. On abnormal child exit it reports "session ended unexpectedly" and returns to idle. It displays the room code the child reports once, and stores the `host_token` so the next session re-authenticates as host of the same room.
- **Session child** (`fenestra-session.exe`, one per Share or Watch; exits on stop or error): owns everything session-scoped: the signaling WebSocket, WGC capture, the D3D11 device, the hardware MFT, str0m and all peers, the control DataChannel, and the frameless session window (host picker / viewer list / kick, or the viewer window). The signaling WebSocket lives exactly as long as the child: "open for the lifetime of the sharing session" is literally the child's lifetime. There is no persistent WebSocket across child restarts; a new session re-joins as host with the stored `host_token`.
- **Host session lifecycle:** Share → launcher spawns child with the share target, preset, `peer_id` and stored `host_token` (if any) → child connects signaling (`create`, or `join` as host) → reports `room` to the launcher → streams → Stop / window closed / error → child exits, reclaiming all driver and media memory.
- **Viewer session lifecycle:** Watch → launcher spawns child with the room code → child joins as viewer, receives, decodes and presents → exits on leave, kick or error.
- **IPC:** the launcher-to-child protocol is defined in `docs/IPC.md` (added with the process-split scaffolding).

## 4. Repository Structure

- /
- ├── Cargo.toml                  # Rust workspace (pinned str0m version)
- ├── README.md                   # Build, setup, and architecture overview
- ├── crates/
- │   ├── core-capture/           # WGC monitor/window capture, frame pacer, D3D11 VideoProcessor (BGRA->NV12, resize/letterbox)
- │   ├── core-media/             # WMF H.264 HW encode/decode (D3D11), RTP packetizer/depacketizer, WASAPI process-tree audio, resampler, Opus
- │   ├── core-rtc/               # str0m WebRTC session manager, multi-peer fan-out, PLI/FIR coalescing, RTCP SR, control DataChannel, signaling client
- │   └── app-desktop/            # fenestra.exe launcher (pure Win32: tray, settings, host_token) + fenestra-session.exe child (frameless Host/Viewer window, EnumWindows picker, viewer list/kick, waitable DXGI swapchain)
- ├── signaling-worker/           # Cloudflare Worker + Durable Object (wrangler.toml, src/index.ts, tests/)
- └── web-viewer/                 # Static HTML/JS/CSS viewer (HTTPS-ready)

## 5. Phased Execution Plan

- Build and verify one phase at a time. Do not advance until the current phase compiles cleanly and passes its verification check.

**Phase 0 — Feasibility Spike:**

- **Verify on target hardware:** WMF H.264 Hardware MFT availability (test Constrained Baseline 4.2 -> High 4.2 -> Main 4.2), parse emitted SPS and slice headers to prove 0 B-frames and CABAC status, verify D3D11 NV12 zero-copy input, check WGC IsBorderRequired behavior on the current Windows build, verify WASAPI process-tree loopback, and confirm Chrome/Firefox SDP acceptance.
- **Verify:** Spike binaries log confirmed hardware MFT profile/SPS flags, borderless capture status, and process-tree audio capture with zero CPU copies of frame data.

**Phase 1 — Signaling Server & Web Viewer Skeleton:**

- Implement signaling-worker/ (create/room-created host_token bootstrap, v: 1 protocol, room-state, error codes, 24h TTL, max peers, schema validation, Origin policy) and web-viewer/.
- **Verify:** An automated mock-host test client (Node/Rust) + one browser Web Viewer tab complete room creation, viewer join, room-state delivery, and offer/answer/ice relay; automated tests verify unauthorized, host_not_present, bad_schema, room_full, and rate_limited error responses.

**Phase 2 — Zero-Copy Capture, Frame Pacer & Hardware Encode (core-capture + core-media):**

- Implement WGC capture (monitor + CreateForWindow HWND), frame pacer, D3D11 BGRA -> NV12 conversion with dynamic resize letterboxing, HDR rejection, frame-drop backpressure, and WMF H.264 hardware encoding with SPS/PPS injection and periodic + on-demand IDR.
- **Verify:** Dump 5 seconds of raw H.264 Annex-B to a .h264 file; confirm clean playback in ffplay/mpv, and measure the capture+encode process CPU via GetProcessTimes (under 3% on 1080p60 motion content).

**Phase 3 — str0m Host -> Browser Web Viewer:**

- Wire H.264 RTP packetization into core-rtc (str0m), connect to the persistent hibernated signaling WS, enforce the H.264 SDP policy, open the "control" SCTP DataChannel, and implement PLI/FIR coalescing + periodic IDR.
- **Verify:** Native .exe streams a selected app window at 1080p60 to Chrome and Firefox tabs with under 50 ms LAN latency (measured via QPC overlay / 240 fps camera), clean late-joiner IDR recovery (< 500 ms), ICE restart over the live signaling WS, working kick notifications over the control DataChannel, and >=85% connection success across consumer NAT test pairs. Also verify: launcher idle < 15 MB after session teardown; per-session child app-attributable < 30 MB NVIDIA / < 50 MB Intel and total < 120 MB NVIDIA / < 200 MB Intel; controlled-motion bitrate adherence over 60 s on both GPUs (if Intel stays > 15 % over target for > 5 s, the host cuts fps or resolution until the emitted rate is under target × 1.15); SPS VUI colour tagging present on Intel streams (read back in Edge); frame rate holds on a 144 Hz display with and without the minimum update interval; zero idle wakeups in the launcher (ETW / WPA); 12 back-to-back sessions leave the launcher within 1 MB of its post-startup baseline.

**Phase 4 — Per-App Audio (WASAPI Process Tree + Resampler + Opus):**

- Add WASAPI process-tree loopback (with Win10 client fallback and manual system-loopback toggle for browser audio-service edge cases), 48 kHz resampler + channel downmixer, Opus encoding (verify useinbandfec=1, usedtx=0, stereo=1, sprop-stereo=1), RTCP Sender Reports, and audio track fan-out in str0m.
- **Verify:** Browser plays only the shared application's audio (tested on games, multi-process apps, Chrome/Edge/Firefox, and 44.1 kHz / surround host devices) in sync with video, with zero system or voice-chat echo.

**Phase 5 — Native Viewer & Frameless Desktop UI (app-desktop):**

- Implement H.264 RTP depacketizer/AU assembly, low-latency jitter buffer with active PLI/FIR sending, WMF D3D11 hardware decoder, NV12 -> BGRA blit to a waitable DXGI swapchain (MaximumFrameLatency = 1), Opus decoder + WASAPI playback with RTCP SR A/V sync, and the frameless UI (EnumWindows picker, room code copy, LAN/WAN preset toggle, viewer list + kick, Viewer mode).
- **Verify:** .exe -> .exe and .exe -> Browser run simultaneously (multi-peer fan-out), meeting the RAM targets of §2.A via GetProcessMemoryInfo PrivateUsage, checked separately: (1) launcher idle < 15 MB at startup and after every session ends; (2) per-session child app-attributable < 30 MB on NVIDIA / < 50 MB on Intel and total < 120 MB on NVIDIA / < 200 MB on Intel, each on its own configuration. Also separate host/viewer CPU targets, and zero idle wakeups in the launcher (verified via ETW / WPA).

## 6. Testing & Verification Strategy

- **Unit Tests:** RTP packetizer/depacketizer round-trip (Single NAL, STAP-A, FU-A), SPS/PPS prepending before IDR, Annex-B parsing, and Opus frame boundary/downmix handling.
- **Signaling Integration Tests:** Automated tests covering create/room-created, host_token rejection, host_not_present, room_full, bad_schema, rate_limited, Origin policy, and room-state reconnect.
- **Network Impairment Tests:** Test Host -> Browser and Host -> Native Viewer using clumsy (Windows) at 1–5% packet loss and 50–150 ms RTT; verify PLI/FIR + periodic IDR recovery within 1–2 s and no unbounded latency growth.
- **Multi-Peer & Stability Check:** Run 1, 3, and 5 concurrent viewers (mixed native + browser) to verify flat shared-encode GPU load and predictable CPU/uplink scaling, plus a 30-minute continuous streaming run verifying flat PrivateUsage memory and zero handle/thread leaks.

## 7. Critical Edge Cases & Robustness Rules

- **Window Resizing & DPI Changes:** When the shared HWND resizes or moves across DPI monitors, recreate the WGC frame pool cleanly and update D3D11 VideoProcessor source/destination rects (letterboxing + cursor coordinate transform) without restarting the H.264 encoder or dropping WebRTC peers.
- **Minimized, Closed, Cloaked, or Protected Windows:** Detect minimized, closed, or cloaked UWP windows; pause frame submission gracefully and emit a status event over the control DataChannel instead of panicking.
- **Encoder / Network Backpressure:** If the hardware encoder input queue or outbound network buffer backs up, drop incoming capture frames at the capture boundary rather than queuing frames and inflating latency.
- **GPU Device Removal / Missing Hardware MFT:** Detect DXGI_ERROR_DEVICE_REMOVED / DXGI_ERROR_DEVICE_RESET to tear down and reinitialize the D3D11/WMF pipeline cleanly; surface a clear error if no hardware H.264 MFT is available or rejects the requested profile/bitrate.
- **Symmetric NAT / CGNAT & Network Changes:** Surface a clear ICE/DTLS timeout or failure state in both native and web UIs (with a clean config hook for optional TURN credentials) and support ICE restart (renegotiate) over the live signaling WebSocket on network change.
- **Late-Joining Viewers:** Immediately trigger an IDR keyframe (with SPS/PPS) once a new peer completes DTLS so video renders within 500 ms.
- **Lightweight Diagnostics:** Maintain a small in-memory structured log ring buffer (JSON lines) with an export-logs action for debugging latency or MFT issues without disk I/O during streaming.
