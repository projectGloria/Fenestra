# Fenestra launcher ↔ session IPC (v1)

The process model is in SPEC §2.A and §3.E. `fenestra.exe` is the **launcher**: pure Win32, with the tray, settings, host_token and preset. `fenestra-session.exe` is the **session child**: it owns the signaling WebSocket, WGC, D3D11, the HW MFT, str0m, the control DataChannel and the frameless session window. There is one child per Share or Watch, and it lives exactly as long as that session.

The wire types are in `crates/ipc` (`fenestra-ipc`). The launcher depends only on that crate and never links `core-*` (see "Launcher footprint" below).

## Transport: JSON lines over inherited anonymous pipes

The launcher spawns the child with `std::process::Command` and piped stdin and stdout. stderr goes to `--child-log <file>` if given, otherwise to NUL.

- **launcher → child:** the child's **stdin**, one JSON object per line.
- **child → launcher:** the child's **stdout**, one JSON object per line. Nothing else may write to stdout; diagnostics go to stderr.
- Line limit: 1 MiB (`fenestra_ipc::read_line`). Encoding: UTF-8.

**Why anonymous pipes and not a named pipe:**
- No name to squat or guess, and no ACL to get right.
- The handles exist only in the two processes.
- EOF is a free liveness signal in both directions:
  - If the launcher dies, the child reads EOF on stdin and ends the session.
  - If the child dies, the launcher's reader thread reads EOF.

**Lifetime guards:**
- The child is placed in a **kill-on-close Job Object**, so it cannot outlive the launcher, even if the launcher is killed.
- The launcher's pipe reader thread exists only while a child runs. Each line is boxed and posted to the launcher window as `WM_APP+2`. EOF plus process exit is posted as `WM_APP+3` (wparam = exit code, lparam = whether `ended` was received).
- An idle launcher therefore has no extra threads, timers or waits; it sits in `GetMessage`.

## Messages

Every message has `"type"`, in kebab-case.

### launcher → child

| type | fields | notes |
|---|---|---|
| `start` | `v` (=1), `mode` (`share`\|`watch`), `signaling_url`, `viewer_url`, `peer_id`, `preset` (`lan`\|`wan`), `room_code?`, `host_token?`, `target?` | Sent once, immediately after spawn. The child exits with code 2 if `start` does not arrive within 10 s or `v` ≠ 1. |
| `stop` | — | Graceful stop. The launcher arms a 5 s timer; if the child has not exited by then, `TerminateJobObject`. |
| `ice-restart` | — | Test hook: trigger an ICE restart for every connected peer (`renegotiate`). |
| `kick` | `peer_id` | Test hook: kick a viewer over the control DataChannel (then signaling), same as the session window's Kick button. |

**`target`** (tag `kind`) is one of:
- `{"kind":"pick"}`: show the picker in the session window.
- `{"kind":"monitor","index":n?}`: no index means the primary monitor.
- `{"kind":"window","hwnd":u64}`
- `{"kind":"title","contains":"…"}`

**Share** passes the stored `room_code` and `host_token` when present. The child re-authenticates as host of that room. If signaling closes with 4001 or 4010 before the join completes, the room is gone; the child forgets it and sends `create`. **Watch** passes the room code typed by the user and never a host_token.

### child → launcher

| type | fields | notes |
|---|---|---|
| `hello` | `v`, `pid` | First line, after a valid `start`. |
| `room` | `room_code`, `host_token`, `share_url` | Sent **once** per session, when the host is authenticated (on `room-created` or the first `room-state`). The launcher persists it: host_token is DPAPI-protected in `%APPDATA%\Fenestra\settings.json`. The launcher shows the code and link. |
| `status` | `text` | Informational, e.g. `sharing Display 1`. |
| `viewers` | `count` | Current viewer count (tray tooltip). |
| `ended` | `reason` (`stopped`\|`source-closed`\|`kicked`\|`error`), `message` | Last line before a normal exit. |

## Exit codes

| code | meaning | launcher shows |
|---|---|---|
| 0 | `ended` sent; reason stopped, source-closed or kicked | "Session ended." / "…the shared window closed." / "You were removed by the host…" |
| 2 | no valid `start` (protocol mismatch) | "Session ended unexpectedly (exit code 2)." |
| 3 | `ended` sent with reason `error` | "Session ended: <message>" |
| anything else, or no `ended` | crash or kill | "Session ended unexpectedly (exit code N)." |

While the child runs, the launcher hides its window. On exit it re-shows the window, unless the user chose Quit.

## Launcher CLI and test hooks

`fenestra.exe` takes these flags (all optional):

| flag | effect |
|---|---|
| `--settings <file>` | Settings file. Default: `%APPDATA%\Fenestra\settings.json`. |
| `--signal <ws-url>` | Override the signaling base URL, e.g. `ws://127.0.0.1:8787/room/` for `wrangler dev`. |
| `--viewer <url>` | Override the viewer link prefix. |
| `--target pick\|primary\|monitor:<n>\|hwnd:<hex>\|title:<text>` | Share target passed to the child. Default: `pick`. |
| `--child-log <file>` | Append the child's stderr to a file. |
| `--hidden` | Start in the tray, without showing the window. |

These are the automation hooks used by `tools/session-verify/` and the Phase 3+ harnesses. They are stable, and nothing else is.

- **Launcher window:** class `FenestraLauncher`.
  - `WM_COMMAND` ids: 101 Share, 102 Watch, 103 Stop, 104 Quit, 105 Copy link, 106 Open, 110 LAN, 111 WAN, 112 `ice-restart` (no control; test hook).
  - Static control ids: 130 status text, 131 link text. Room edit: 120.
- **Session window:** class `FenestraSession`. It is excluded from capture with `WDA_EXCLUDEFROMCAPTURE`.
- **Test env var:** `FENESTRA_TEST_PROFILE=high|main` overrides the starting H.264 profile in `fenestra-session.exe` (used to exercise Firefox refusal).

## Launcher footprint

To keep the launcher < 15 MB PrivateUsage with zero idle wakeups (SPEC §2.A), `fenestra.exe` must not import or load D3D, DXGI, Media Foundation, WASAPI, winmm (timeBeginPeriod) or any WebRTC/TLS stack.

Checked on the release build (2026-12-09):
- **fenestra.exe imports:** kernel32, user32, gdi32, shell32, dwmapi, crypt32 (DPAPI), bcrypt (random), oleaut32, the CRT.
- **fenestra-session.exe additionally imports:** d3d11, dxgi, mfplat, winmm, ws2_32.

Scaffolding smoke test (`python tools/session-verify/scaffold.py`, against `wrangler dev`, target primary):

| check | result |
|---|---|
| launcher idle at startup | 1.73 MB PrivateUsage, 4 threads |
| Share → child → room code stored | pass |
| a viewer can join | pass |
| launcher after Stop | 2.20 MB (+0.48 MB vs startup) |
| second Share re-joins the same room with the stored token | pass |
| killing the child | "Session ended unexpectedly (exit code 1)."; launcher 2.32 MB afterwards |
