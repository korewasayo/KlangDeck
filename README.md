# KlangDeck (VBAN-Bridge)

A self-hosted Rust/Axum music request jukebox, live DJ microphone console, and VBAN UDP audio router with SQLite persistence, broadcast-grade audio processing, and zero-dependency client UI.

## Architecture

```mermaid
flowchart LR
    Guests["Guests (Mobile / PWA)\n/request"] --> Web
    Admin["Admin / Moderators\n/admin/dashboard"] --> Web
    DJ["Live DJ Mic\n/dj (AudioWorklet WS)"] --> Web
    Screens["TV & OBS Displays\n/now-playing · /overlay/obs"] --> Web

    subgraph Server["KlangDeck (Rust / Axum / Tokio)"]
        Web["HTTP + SSE (/api/events) + WebSocket"]
        DB["SQLite (WAL)\nRequests · Votes · Rules · Audit"]
        Station["Server-Side Radio Station\nFair Queue · Auto-DJ · Preload"]
        Downloader["yt-dlp / spotdl + Streaming MP3 Validator"]
        Mixer["AudioPlayer & Real-Time AudioMixer\nEBU R128 · Crossfade · Auto-Duck"]
        VBAN["VBAN UDP Engine\nRouting · Gain/Mute · Telemetry · PING0 · VBAN-Text"]
    end

    Web <--> DB
    Web --> Downloader
    Downloader --> DB
    Station <--> DB
    Station --> Mixer
    Web -->|"DJ PCM"| Mixer
    Mixer -->|"Paced 48 kHz VBAN Audio + Text"| VBAN
    VBAN --> Receivers["Voicemeeter / LAN VBAN Receivers"]
```

## Key Features

### Server-Side Station & Audio Quality
- **Unattended Radio Engine**: Server-side playback controller automatically advances the queue, enforces moderation (never playing unapproved tracks), and falls back to **Auto-DJ** library replay when enabled.
- **EBU R128 Loudness Normalization**: Asynchronously measures integrated loudness (`loudness_lufs`) via `ffmpeg` and applies soft-limited replay gain toward a configurable target (default `-14 LUFS`).
- **Equal-Power Crossfade & Pre-decoding**: Smooth `cos`/`sin` crossfade (`CROSSFADE_SECS`) with background `ffmpeg` pre-decoding of the upcoming track and monotonic `VbanPacer` packet cadence.
- **Live DJ Mic & RMS Auto-Ducking**: Browser `AudioWorklet` low-latency PCM mic stream (`/dj`) with smooth attack/hold/release music ducking and optional talk-over mixing (`DJ_MIX_INTO_MUSIC`).
- **VBAN Routing, Telemetry & Discovery**: Multi-destination UDP routing, per-route gain & mute sliders, live PPS/RMS telemetry, unrouted stream auto-discovery, VBAN `PING0` identification replies, and VBAN-Text `NowPlaying` metadata packets.

### Guest & Venue Experience
- **Search Preview & Instant Metadata**: Search YouTube directly from `/request` with thumbnails and durations before submitting.
- **Fair Queue Ordering & Upvoting**: Guests can upvote approved songs; SQLite `ROW_NUMBER()` interleaving prevents a single guest from monopolizing the queue while honoring admin **Play Next** priority overrides.
- **Dedications, Live ETA & Notifications**: Optional shout-outs/dedications, live Now Playing banner, per-track wait-time estimates, "Your song is up next!" toast notifications, and a **My Requests** tab with owner-only cancel.
- **Printable QR Event Posters**: Built-in pure-Rust ISO/IEC 18004 QR SVG encoder (`/admin/poster` & `/admin/api/links/:id/qr.svg`) with zero third-party CDNs.
- **TV Display & OBS Overlay**: Fullscreen venue screen (`/now-playing`) and transparent lower-third Browser Source widget (`/overlay/obs`) exposing only the playing track and top 3 approved up-next titles.
- **i18n, Theme & PWA**: Instant DE/EN language toggle, Dark/Light themes, keyboard/a11y focus styles, and installable PWA manifest.

### Security, Administration & Operations
- **Hardened Web Security**: SHA-256 hashed DB sessions with configurable IP binding, constant-time bcrypt login, 5-tier RBAC, same-origin CSRF protection, strict `script-src 'self'` CSP (zero inline JS or `innerHTML`), and per-IP sliding-window rate limiting.
- **Streaming O(1)-Memory MP3 Uploads**: Multipart uploads stream directly to auto-cleaned temporary files with per-chunk size cutoffs (`413`), 5-layer validation (extension, magic bytes, MIME, streaming post-header threat scanner, quarantine), and FFmpeg metadata-stripping re-encoding.
- **Moderation & Insights**: Bulk approve/reject, **Play Next**, configurable station rules (auto-approve, Auto-DJ, max duration, duplicate window, blocked keywords), analytics dashboard (`/admin/api/stats`), formula-safe RFC 4180 CSV export (`/admin/api/history.csv`), active session management, system binary health probe, and Prometheus `/metrics`.

---

## Prerequisites

Install these external binaries (KlangDeck auto-discovers them on `PATH`, as well as common Windows `winget`/`scoop`/`choco` paths, or via explicit `.env` overrides):

| Binary | Required | Purpose |
| --- | --- | --- |
| `ffmpeg` & `ffprobe` | **Yes** | Audio decoding, MP3 sanitization, EBU R128 loudness analysis, cover art & metadata extraction |
| `yt-dlp` | Recommended | YouTube search preview, media downloads, and live stream resolution |
| `spotdl` | Optional | Spotify URL resolution & download |
| `cloudflared` | Optional | Built-in Cloudflare Tunnel when launching with `--tunnel` |

---

## Quick Start

### 1. Local Build (Windows / Linux / macOS)

```bash
# Copy configuration template and set a strong SUPER_ADMIN_PASSWORD (>= 12 chars)
cp .env.example .env

# Build and run in release mode
cargo run --release
```

On Windows PowerShell:

```powershell
Copy-Item .env.example .env
# Edit .env and set SUPER_ADMIN_PASSWORD to a unique 12+ character password
cargo run --release
```

Optional CLI flags:
- `--port <PORT>`: Override `WEB_PORT` from `.env`.
- `--tunnel`: Automatically spawn `cloudflared` alongside the server (named tunnel if `CLOUDFLARE_TUNNEL_TOKEN` is set, otherwise quick `trycloudflare.com` tunnel).

Open the Admin Dashboard at `http://127.0.0.1:8000/login`.

### 2. Docker & Docker Compose

```bash
cp .env.example .env
# Edit .env and set SUPER_ADMIN_PASSWORD (>= 12 chars)
docker compose up -d --build
```

- Web UI: `http://localhost:8000`
- VBAN UDP input: port `6981/udp` (configurable via `UDP_PORT`)
- Persistent data is stored in the `klangdeck_data` and `klangdeck_uploads` volumes.
- On Linux hosts routing VBAN across a LAN (e.g. to Voicemeeter), consider using `network_mode: host` in `docker-compose.yml` so UDP source IPs match your host LAN interface.

### 3. Linux systemd Service

```bash
cargo build --release --locked
sudo useradd --system --home-dir /opt/klangdeck --shell /usr/sbin/nologin klangdeck
sudo mkdir -p /opt/klangdeck/data /opt/klangdeck/uploads
sudo cp target/release/vban-bridge /opt/klangdeck/klangdeck
sudo cp -r templates static .env.example /opt/klangdeck/
sudo cp /opt/klangdeck/.env.example /opt/klangdeck/.env
# Edit /opt/klangdeck/.env (set SUPER_ADMIN_PASSWORD and UPLOAD_BASE=/opt/klangdeck/uploads)
sudo chown -R klangdeck:klangdeck /opt/klangdeck

sudo cp deploy/klangdeck.service /etc/systemd/system/klangdeck.service
sudo systemctl daemon-reload
sudo systemctl enable --now klangdeck
```

---

## Configuration Reference (`.env`)

| Variable | Default | Description |
| --- | --- | --- |
| `SUPER_ADMIN_USERNAME` | `admin` | Initial super-admin username seeded on first start |
| `SUPER_ADMIN_PASSWORD` | *(required)* | Unique password (**min 12 chars**, placeholders rejected) |
| `SESSION_TIMEOUT_MINUTES` | `30` | Sliding session lifetime in minutes |
| `SESSION_IP_BINDING` | `none` | Cookie IP binding: `none` (mobile-friendly), `subnet` (`/24`/`/64`), or `exact` |
| `MAX_REQUESTS_PER_MINUTE` | `60` | Per-IP HTTP rate limit (exempts `/static/*`, `/favicon.ico`, `/health`) |
| `LINK_EXPIRY_MINUTES` | `10` | Default access-link lifetime |
| `AUDIT_LOG_RETENTION_DAYS` | `30` | Audit log retention window (`1..=3650` days) for background cleanup |
| `WEB_HOST` / `WEB_PORT` | `127.0.0.1` / `8000` | HTTP bind address and port |
| `UDP_PORT` / `VBAN_DEST_PORT` | `6980` / `6980` | VBAN UDP listen port and outbound destination port (`.env.example` uses `6981` / `6980` for local Voicemeeter) |
| `MAX_UPLOAD_SIZE_MB` | `50` | Maximum streamed MP3 upload size in MiB |
| `UPLOAD_BASE` | `../vban_data_uploads` | Directory containing `mp3/` and `quarantine/` |
| `VBAN_BASE_DIR` | *(cwd)* | Optional override for `templates/`, `static/`, `data/`, and `vban_config.json` |
| `MUSIC_STREAM_NAME` | `CableAS1` | Outbound VBAN stream name (max 16 chars) for music playback |
| `MUSIC_DEST_IPS` | *(empty)* | Optional comma-separated destination IPs for music output (falls back to matching active routes) |
| `DJ_STREAM_NAME` / `DJ_SAMPLE_RATE` | `DJLive` / `48000` | VBAN stream name and sample rate for `/dj` live microphone |
| `LOUDNESS_NORMALIZE` / `LOUDNESS_TARGET_LUFS` | `true` / `-14.0` | EBU R128 loudness normalization (`-30.0..=-5.0` LUFS) |
| `CROSSFADE_SECS` | `2.0` | Equal-power track crossfade duration (`0.0..=10.0` s; `0` = gapless) |
| `AUTO_DUCK_ENABLED` / `AUTO_DUCK_DB` / `AUTO_DUCK_THRESHOLD_DB` | `true` / `-12.0` / `-36.0` | Automatic music ducking when the DJ speaks |
| `DJ_MIX_INTO_MUSIC` | `false` | Mix DJ voice directly into the music bus (single-strip Voicemeeter mode) |
| `VBAN_TEXT_ENABLED` / `VBAN_TEXT_STREAM_NAME` | `true` / `NowPlaying` | Broadcast VBAN-Text `NowPlaying` metadata packets on track changes |
| `MAX_CONCURRENT_DOWNLOADS` / `DOWNLOAD_TIMEOUT_SECS` | `2` / `120` | Concurrency cap and timeout for `yt-dlp`/`spotdl` jobs |
| `DOWNLOADER_PROXIES` | *(empty)* | Optional comma-separated HTTP(S) proxy failover list |
| `CLOUDFLARE_TUNNEL_TOKEN` / `DOMAIN` | *(empty)* / `localhost` | Named Cloudflare Tunnel credentials and public domain |
| `FFMPEG_PATH` / `FFPROBE_PATH` / `YTDLP_PATH` / `SPOTDL_PATH` | *(auto)* | Explicit overrides for external binary paths |

---

## Key Routes & Endpoints

| Path | Access | Description |
| --- | --- | --- |
| `/request` | Authenticated | Guest request portal (search preview, MP3 upload, upvotes, ETA, My Requests) |
| `/now-playing` | Public | Fullscreen venue TV / projector Now Playing display |
| `/overlay/obs` | Public | Transparent lower-third OBS Browser Source overlay |
| `/dj` & `/ws/dj` | `live_mic` | Browser `AudioWorklet` live DJ microphone console |
| `/admin/dashboard` | Admin / Super Admin | Full management dashboard (Queue, Rules, VBAN, Links, Users, Bans, Audit, System & Insights) |
| `/admin/poster` | `generate_links` | Printable QR event poster for active guest access links |
| `/api/events` | Authenticated | Server-Sent Events live stream (`queue_updated`, `player_updated`, `routes_updated`) |
| `/admin/api/stats` | `view_dashboard` | Queue, vote, user, session, top songs, and 24-hour request analytics |
| `/admin/api/history.csv` | `view_dashboard` | Formula-safe RFC 4180 CSV export of request history |
| `/admin/api/system/health` | `view_dashboard` | DB, VBAN port, and external binary version/availability check |
| `/admin/api/sessions` | `manage_users` | List and revoke active user sessions |
| `/health` | Public | Lightweight JSON liveness/readiness check |
| `/metrics` | `view_dashboard` | Prometheus 0.0.4 metrics exposition |

---

## Development & Testing

```bash
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
