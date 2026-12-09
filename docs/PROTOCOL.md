# Fenestra signaling protocol (v1)

Transport: WebSocket, text frames carrying JSON (max 64 KiB). Media never passes through the server.

| URL | Purpose |
|---|---|
| `wss://<worker>/room/` | Create a new room. The server allocates the code. |
| `wss://<worker>/room/<code>` | Join an existing room (6 chars `[a-z0-9]`, case-insensitive) as host or viewer. |
| `https://<worker>/health` | Liveness check. |

**Heartbeat:** send the literal text `ping`; the server answers `pong`. The Durable Object answers this without waking from hibernation. Clients send it every 25 s.

## Messages

Client → server. Validation is strict: an unknown key, wrong type or wrong `v` returns `bad_schema`.

```json
{"type":"create","v":1,"peer_id":"..."}                                   // only on /room/
{"type":"join","v":1,"role":"host","peer_id":"...","host_token":"..."}
{"type":"join","v":1,"role":"viewer","peer_id":"..."}
{"type":"offer"|"answer"|"renegotiate","target":"<peer_id>","sdp":"..."}
{"type":"ice","target":"<peer_id>","candidate":{"candidate":"...","sdpMid":"0","sdpMLineIndex":0,"usernameFragment":"..."}}
{"type":"kick","target":"<peer_id>","reason":"..."}                       // host only (extension)
```

`peer_id` must match `[A-Za-z0-9_-]{1,64}`. Clients generate it, and a client that reconnects with the same `peer_id` replaces its old socket.

Server → client:

```json
{"type":"room-created","room_code":"x7k9p2","host_token":"<256-bit base64url>"}
{"type":"room-state","viewers":[{"peer_id":"...","joined_at":1700000000}]}   // host only
{"type":"joined","room_code":"x7k9p2"}                                       // viewer ack (extension)
{"type":"offer"|"answer"|"renegotiate","sdp":"...","from":"<peer_id>"}
{"type":"ice","candidate":{...},"from":"<peer_id>"}
{"type":"peer-left","peer_id":"..."}
{"type":"kicked","reason":"..."}                                             // extension
{"type":"error","code":"room_full"|"host_not_present"|"unauthorized"|"bad_schema"|"rate_limited","message":"..."}
```

On relayed messages the server replaces `target` with the sender's `from`.

## Rules

- **Host** gets `room-state` on create, on reconnect, and whenever the viewer set changes. Viewers never see peer lists.
- **Viewer** may signal only the current host. When a viewer joins and the host is absent, it gets `host_not_present`.
- **Host** signalling a target that has gone gets `peer-left` for that target back.
- **Host reconnect:** a new authenticated host socket replaces the old one, which is closed with 4009. The server stores only the SHA-256 of `host_token`.
- **Kick:** the server closes the viewer's socket and refuses that `peer_id` for the rest of the room's life. Kick reasons on the P2P `control` DataChannel are separate, and come from the host.
- **TTL:** the room stays alive while the host is connected. After the host has been gone for `ROOM_TTL_SECONDS` (default 86400), all sockets are closed with 4010 and the room is deleted.
- **Viewer cap:** `MAX_VIEWERS`, default 5.
- **Rate limits:**
  - `CONNECT_LIMIT_PER_MIN` (default 30) is per IP, over a sliding 60 s window.
  - The per-socket token bucket is `MSG_BURST` (120) at `MSG_PER_SEC` (40). Messages over the budget are dropped with `rate_limited`, and a sustained flood closes the socket with 4029.
- **Origin policy:** an `Origin` header must exactly match an entry in `ALLOWED_ORIGINS`, otherwise the server returns HTTP 403. A request with no `Origin` (the native client) is allowed.

## Security properties

- **Signaling-URL override is local-only.** The web viewer honours its `?signal=<url>` override only when the page itself is served from `localhost`, `127.0.0.1` or `[::1]` (development and automated tests). On any deployed origin the signaling endpoint comes only from the `fenestra-signaling` meta tag, so a crafted share link cannot point viewers at a rogue signaling server. Do not relax this.
- The host token is 256 bits of CSPRNG output; only its SHA-256 is stored, and it is compared in constant time.
- Viewers never receive peer lists, and they can signal only the host.

## Close codes

| Code | Meaning | Client should reconnect? |
|---|---|---|
| 4001 | unauthorized | no |
| 4003 | room_full | no |
| 4004 | host_not_present | yes, slowly (5 s) |
| 4008 | kicked | no |
| 4009 | replaced by a newer connection with the same identity | no |
| 4010 | room expired | no |
| 4029 | rate_limited | yes, with backoff |

## Deployment

- **Worker:** `cd signaling-worker && npx wrangler deploy`. First set `ALLOWED_ORIGINS` in `wrangler.toml` to the viewer's HTTPS origin.
- **Web viewer:** host `web-viewer/` as static files over HTTPS, for example on Cloudflare Pages or GitHub Pages. Set `<meta name="fenestra-signaling" content="wss://<worker>/room/">` in `index.html`. Optional TURN servers go in `<meta name="fenestra-ice-servers">` as a JSON `RTCIceServer[]`.
- **Share link:** `https://<viewer-origin>/#<room_code>`.
