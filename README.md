# KlangDeck

A self-hosted Rust/Axum music request jukebox, live DJ microphone console, HTTP Listen-Along streamer, and VBAN UDP audio router with versioned SQLite persistence, broadcast-grade audio processing, scoped Bearer API keys, OpenAPI 3.1 docs, and zero-CDN client UI.

## Architecture

```mermaid
flowchart LR
    Guests["Guests (Mobile / PWA)\n/request · /api/stream/live.mp3"] --> Web
    Admin["Admin / Moderators\n/admin/dashboard · TOTP 2FA"] --> Web
    DJ["Multi-DJ Console\n/dj (Opus / PCM WS + Handover)"] --> Web
    Screens["TV & OBS Displays\n/now-playing · /overlay/obs"] --> Web
    Bots["Stream Deck / Home Assistant / Bots\nBearer API Keys · /api/openapi.json"] --> Web

    subgraph Server["KlangDeck (Rust / Axum / Tokio)"]
        Web["HTTP + SSE (/api/events) + WebSocket + Listen-Along MP3"]
        DB["SQLite (WAL + sqlx Migrations)\nRequests · Media Library · VBAN Routes · API Keys · Audit"]
        Station["Server-Side Radio Station\nFair Queue · Drag Reorder · Vote-to-Skip · Scheduled Auto-DJ & Jingles"]
        Downloader["yt-dlp / spotdl + Playlist Importer + Multi-Format Audio Validator"]
        Enricher["MusicBrainz / Cover Art Archive / Last.fm Enricher"]
        Hooks["Discord & Telegram Webhooks (Requests · DJ · Skip · Silence)"]
        Mixer["AudioPlayer & Real-Time AudioMixer\nEBU R128 · Crossfade · 3-Band EQ · Peak Limiter · VU Meters · Silence Watchdog"]
        LiveMP3["Shared Lazy 192 kbps MP3 Encoder\n(/api/stream/live.mp3)"]
        Icecast["Icecast2 / Shoutcast Source Relay\n(MP3 / Ogg Opus + Reconnect Supervisor)"]
        VBAN["VBAN UDP Engine\nSQLite Routes · Gain/Mute · Telemetry · PING0 · VBAN-Text"]
    end

    Web <--> DB
    Web --> Downloader
    Downloader --> DB
    Downloader --> Enricher
    Enricher --> DB
    Web --> Hooks
    Station --> Hooks
    Station <--> DB
    Station --> Mixer
    Web -->|"DJ Opus/PCM & Soundboard"| Mixer
    Mixer -->|"PCM Tap"| LiveMP3
    Mixer -->|"PCM Tap"| Icecast
    LiveMP3 --> Web
    Icecast --> IcecastSrv["External Icecast2 / Shoutcast Server"]
    Mixer -->|"Paced 48 kHz VBAN Audio + Text"| VBAN
    VBAN --> Receivers["Voicemeeter / LAN VBAN Receivers"]
```

## Key Features

### Server-Side Station & Audio Quality
- **Unattended Radio Engine & Smart Auto-DJ**: Server-side playback controller automatically advances the queue, enforces moderation (never playing unapproved tracks), respects explicit drag-and-drop queue ordering, and falls back to **Auto-DJ** with named **Playlists / Mood Collections**, priority-ordered **Time-Slot Schedules** (supporting overnight midnight wrap), and 4-tier repeat-guard rotation.
- **Scheduled Jingles & Station IDs**: Configure recurring Soundboard clips to trigger automatically every *N* tracks or every *N* minutes while music is playing, smoothly attenuating background music via sample-accurate auto-ducking in `AudioMixer`.
- **Track & Artist Repeat Cooldowns**: Enforce configurable duplicate-track (`duplicate_window_minutes`) and same-artist (`artist_cooldown_minutes`) cooldown windows across active queue items, recent requests, `play_history`, and Auto-DJ selection (while ignoring generic placeholders like `"Unknown Artist"`).
- **Play History, Event Recap & Setlist Export**: Persist timestamped playback events (`play_history`, tracking origin, playlist, requester, and skip status) with timeframe analytics (top tracks, artists, requesters, skips) and one-click **M3U / CSV / JSON** setlist exports.
- **EBU R128 Loudness Normalization**: Asynchronously measures integrated loudness (`loudness_lufs`) via `ffmpeg` and applies soft-limited replay gain toward a configurable target (default `-14 LUFS`).
- **3-Band Master EQ, Stereo Peak Limiter & Real-Time L/R VU Metering**: Pure-Rust Direct Form II Transposed 48 kHz biquad EQ (Low Shelf 120 Hz, Mid Peaking 1 kHz, High Shelf 8 kHz, `-12..=+12 dB`, zero-cost bypass when flat) followed by a stereo-linked broadcast peak limiter (`-6.0..=-0.1 dBFS` ceiling with gain-reduction telemetry) and live stereo L/R RMS/Peak VU meters in both `/admin/dashboard` and `/dj`.
- **Silence Detection Watchdog & Automatic Failover**: Pre-volume dead-air detector (configurable threshold `-70..=-30 dBFS` and timeout `5..=120 s` with 3 s startup grace) that automatically marks stalled tracks skipped, advances the queue (falling back to Auto-DJ), logs a `silence_failover` audit entry, and fires Discord/Telegram silence alerts.
- **Equal-Power Crossfade & Pre-decoding**: Smooth `cos`/`sin` crossfade (`CROSSFADE_SECS`) with background `ffmpeg` pre-decoding of the upcoming track and monotonic `VbanPacer` packet cadence.
- **Soundboard / Jingles Mixer Bus**: Real-time SFX overlay bus mixing up to 4 concurrent clips (MP3, FLAC, WAV, OGG, Opus, M4A, AAC; capped at 30 s, soft-limited) directly over live music or as standalone paced VBAN frames when idle, triggerable from both Admin Dashboard and `/dj`.
- **Broadcast DJ Console, Multi-DJ Handover & Vocal FX**: Studio `/dj` console with integrated **On-Air Deck** (click-to-scrub seek, Loop toggle, outro remaining countdown, Pause/Next transport, Music Volume fader, Program Cue Monitor `/api/stream/live.mp3`, inline Up Next Play-Next & Pending Approve/Reject moderation, listener & Icecast badges), **Input Microphone Picker**, click-free Web Audio vocal channel strip (**80 Hz HPF** + **3-band Voice EQ presets** + **Dynamics Compressor** + **pre-gate RMS Noise Gate** + Noise Suppression / Echo Cancellation), **Cough Mute**, **Push-to-Talk (`Space`)**, **Manual Talkover Duck (`POST /api/dj/talkover`)**, **Live TV Banner Push (`POST /api/dj/announcement`)**, low-bandwidth WebM/Opus streaming (`/ws/dj?codec=opus`, automatic raw PCM fallback), FIFO handover queue, Soundboard SFX gain & keybindings (`1`–`9` / `0`), remappable hotkeys, Compact layout toggle, On-Air Cue Notes, off-air Mic Preview, Headphone Monitor, Master Output L/R VU & Limiter GR telemetry, Dark/Light theme, and EN/DE i18n.
- **HTTP Listen-Along MP3 Stream & Icecast2 / Shoutcast Source Relay**: Lazy shared 192 kbps MP3 encoder (`/api/stream/live.mp3`, up to 64 listeners) plus a supervised Icecast2/Shoutcast source relay (MP3 or Ogg Opus, 64–320 kbps, exponential backoff reconnect, secret-redacted error reporting, continuous 20 ms silence bridging) both fed from the post-mixer real-time PCM tap.
- **SQLite-Persisted VBAN Routing & Telemetry**: Multi-destination UDP routing persisted in SQLite `audio_channels` (with one-time legacy `vban_config.json` import), per-route gain & mute sliders, live PPS/RMS telemetry, unrouted stream auto-discovery, VBAN `PING0` identification replies, and VBAN-Text `NowPlaying` metadata packets.

### Guest & Venue Experience
- **Search Preview, Venue Catalog Browser & Favorites**: Search YouTube directly from `/request` with thumbnails and durations, browse cached venue Media Library tracks filtered by playlist mood pills for instant 1-click requests (gated by `public_guest_library_browse`), bookmark tracks to per-user **Favorites**, and enrich missing artwork via **MusicBrainz / Cover Art Archive / Last.fm**.
- **Fair Queue Ordering, Upvoting, Vote-to-Skip & Live Reactions**: Guests upvote approved songs with SQLite `ROW_NUMBER()` interleaving, cast distinct **Vote-to-Skip** votes, and send rate-limited **Live Crowd Reactions** (`🔥 ❤️ 🎉 👏 💃 🙌`) that tally per track and float live across the venue TV display.
- **Listen Along Bar, Dedications & Live ETA**: Opt-in **Listen Along** audio bar, shout-out dedications, live Now Playing banner with LIVE DJ ON AIR badge, per-track wait-time estimates, "Your song is up next!" notifications, and a **My Requests** tab with owner-only cancel.
- **Media Library & Playlist Import**: Deduplicated Media Library (canonical URL + 64 KiB streaming SHA-256) with instant cache hits, reference-safe deletion, configurable LRU disk quota, and bounded batch **YouTube/Spotify Playlist Import** (up to 50 tracks).
- **Branded TV Display, Live Public QR, Visualizer & Customizable OBS Overlay**: Fullscreen venue TV screen (`/now-playing`) with custom venue branding & `#RRGGBB` accent color, ambient blurred cover-art glow, live 24-bar stereo audio-reactive visualizer (`/api/public/meters`), public-link-only **Scan-to-Request QR** (`/api/public/tv-qr.svg`), LIVE DJ ON AIR badge, announcement ticker banner, floating reactions, and bounded public SSE (`/api/public/events`); transparent **OBS Browser Source** overlay (`/overlay/obs`) with corner, layout (`card`/`compact`/`bar`), scale, accent, up-next, and idle-hide URL parameters + interactive Admin URL Builder; branded Light/Dark printable QR event posters (`/admin/poster`); **4 Studio Themes** (`Dark`, `Midnight OLED`, `Neon Club`, `Light`), **Reduced Motion** accessibility mode, **Admin `Ctrl+K` Command Palette**, dynamic venue branding (`/api/public/theme`), DE/EN i18n across all pages, and dynamically branded PWA manifest (`/manifest.webmanifest`).

### Security, Administration & Integrations
- **Hardened Web Security & TOTP 2FA**: SHA-256 hashed DB sessions with configurable IP binding, constant-time bcrypt login, **RFC 6238 TOTP 2FA** (pure-Rust QR SVG setup + replay protection + admin reset), 5-tier RBAC, same-origin CSRF protection, strict `script-src 'self'` CSP (zero inline JS or `innerHTML`), and per-IP rate limiting.
- **Scoped Bearer API Keys & OpenAPI 3.1**: Generate revocable, role-scoped `kd_...` API keys (`Authorization: Bearer` or `X-API-Key`, SHA-256 hashed, dynamic privilege cap) for Stream Deck, Home Assistant, and bots, backed by machine-readable `/api/openapi.json` and zero-JS `/api/docs`.
- **Streaming O(1)-Memory Multi-Format Audio Uploads**: Multipart uploads (MP3, FLAC, WAV, OGG, Opus, M4A, AAC) stream to temp files with per-chunk size cutoffs (`413`), 5-layer validation (extension, per-format magic bytes, MIME cross-check, streaming post-header threat scanner, quarantine), and metadata-stripping FFmpeg 48 kHz stereo 192 kbps MP3 transcoding.
- **Webhooks, Runtime Settings, Backup & Ops**: Discord & Telegram webhooks (SSRF-safe host validation + masked secrets), browser Desktop Alerts, persisted Runtime Settings UI, JSON Backup/Restore, one-click `yt-dlp -U` self-update, drag-and-drop queue reordering, analytics dashboard, formula-safe CSV export, active session revocation, versioned `sqlx::migrate!` migrations, and Prometheus `/metrics`.

---

## Prerequisites

Install these external binaries (KlangDeck auto-discovers them on `PATH`, as well as common Windows `winget`/`scoop`/`choco` paths, or via explicit `.env` overrides):

| Binary | Required | Purpose |
| --- | --- | --- |
| `ffmpeg` & `ffprobe` | **Yes** | Audio decoding, multi-format upload transcoding & sanitization, EBU R128 loudness analysis, Opus DJ decoding, Listen-Along MP3 & Icecast2 relay encoding, cover art extraction |
| `yt-dlp` | Recommended | YouTube search preview, media & playlist downloads, and live stream resolution |
| `spotdl` | Optional | Spotify track & playlist resolution and download |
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
sudo cp target/release/klangdeck /opt/klangdeck/klangdeck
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
| `SESSION_TIMEOUT_MINUTES` | `30` | Sliding session lifetime in minutes (also editable at runtime in UI) |
| `SESSION_IP_BINDING` | `none` | Cookie IP binding: `none` (mobile-friendly), `subnet` (`/24`/`/64`), or `exact` |
| `MAX_REQUESTS_PER_MINUTE` | `60` | Per-IP HTTP rate limit (exempts `/static/*`, `/favicon.ico`, `/health`, and `GET` meter telemetry) |
| `LINK_EXPIRY_MINUTES` | `10` | Default access-link lifetime |
| `AUDIT_LOG_RETENTION_DAYS` | `30` | Audit log retention window (`1..=3650` days) for background cleanup |
| `WEB_HOST` / `WEB_PORT` | `127.0.0.1` / `8000` | HTTP bind address and port |
| `UDP_PORT` / `VBAN_DEST_PORT` | `6980` / `6980` | VBAN UDP listen port and outbound destination port (`.env.example` uses `6981` / `6980` for local Voicemeeter) |
| `DATABASE_PATH` | `data/klangdeck.db` | Explicit SQLite DB path (auto-falls back to existing legacy `data/vban_bridge.db`) |
| `KLANGDECK_BASE_DIR` | *(cwd)* | Optional override for `templates/`, `static/`, `data/` (legacy `VBAN_BASE_DIR` supported) |
| `MAX_UPLOAD_SIZE_MB` | `50` | Maximum streamed audio upload size in MiB (MP3, FLAC, WAV, OGG, Opus, M4A, AAC) |
| `UPLOAD_BASE` | `../vban_data_uploads` | Directory containing `mp3/` and `quarantine/` |
| `MUSIC_STREAM_NAME` | `CableAS1` | Outbound VBAN stream name (max 16 chars) for music playback |
| `MUSIC_DEST_IPS` | *(empty)* | Optional comma-separated destination IPs for music output (falls back to matching active routes) |
| `DJ_STREAM_NAME` / `DJ_SAMPLE_RATE` | `DJLive` / `48000` | VBAN stream name and sample rate for `/dj` live microphone |
| `LOUDNESS_NORMALIZE` / `LOUDNESS_TARGET_LUFS` | `true` / `-14.0` | EBU R128 loudness normalization (`-30.0..=-5.0` LUFS) |
| `CROSSFADE_SECS` | `2.0` | Equal-power track crossfade duration (`0.0..=10.0` s; `0` = gapless) |
| `AUTO_DUCK_ENABLED` / `AUTO_DUCK_DB` / `AUTO_DUCK_THRESHOLD_DB` | `true` / `-12.0` / `-36.0` | Automatic music ducking when the DJ speaks |
| `DJ_MIX_INTO_MUSIC` | `false` | Mix DJ voice directly into the music bus (single-strip Voicemeeter mode) |
| `VBAN_TEXT_ENABLED` / `VBAN_TEXT_STREAM_NAME` | `true` / `NowPlaying` | Broadcast VBAN-Text `NowPlaying` metadata packets on track changes |
| `METADATA_ENRICHMENT_ENABLED` | `true` | Automatically enrich missing artist/artwork via MusicBrainz & Cover Art Archive |
| `LASTFM_API_KEY` | *(empty)* | Optional Last.fm API key for fallback track metadata and cover art enrichment |
| `MAX_CONCURRENT_DOWNLOADS` / `DOWNLOAD_TIMEOUT_SECS` | `2` / `120` | Concurrency cap and timeout for `yt-dlp`/`spotdl` jobs |
| `DOWNLOADER_PROXIES` | *(empty)* | Optional comma-separated HTTP(S) proxy failover list |
| `CLOUDFLARE_TUNNEL_TOKEN` / `DOMAIN` | *(empty)* / `localhost` | Named Cloudflare Tunnel credentials and public domain |
| `FFMPEG_PATH` / `FFPROBE_PATH` / `YTDLP_PATH` / `SPOTDL_PATH` | *(auto)* | Explicit overrides for external binary paths |

---

## Key Routes & Endpoints

Browse the complete interactive specification at `/api/docs` or download `/api/openapi.json`.

| Path | Access | Description |
| --- | --- | --- |
| `/request` | Authenticated | Guest request portal (search preview, venue catalog browser, favorites, multi-format audio upload, live reactions, upvotes, Vote-to-Skip, Listen Along, ETA, My Requests) |
| `/now-playing` | Public | Branded fullscreen venue TV display (live public QR, stereo visualizer, DJ ON AIR banner, ticker, floating reactions, public SSE) |
| `/overlay/obs` | Public | Customizable transparent OBS Browser Source overlay (`?pos=`, `?layout=`, `?accent=`, `?scale=`, `?upnext=`, `?hide_idle=`) |
| `/dj`, `/ws/dj?codec=opus\|pcm` | `live_mic` | Broadcast DJ Console (seekable On-Air Deck + Loop + outro countdown + Program Cue + inline queue moderation, mic picker, 80 Hz HPF + 3-band Voice EQ + compressor + noise gate, cough mute, PTT, Talkover, TV banner push, Opus/PCM WS, handover queue, soundboard gain + hotkeys, Compact mode & remappable keys) |
| `/admin/dashboard` | `view_dashboard` | Full management dashboard (`Ctrl+K` Command Palette, 4 themes + Reduced Motion, Queue + Broadcast DSP/VU + DnD Reorder, Media Library + Playlists + Import, Soundboard, Automation & History, VBAN + Icecast2 Relay, Links + Venue Display/OBS Builder, Users, Bans, Audit, System & Insights) |
| `/admin/poster` | `generate_links` | Branded Light/Dark printable QR event poster for active guest access links |
| `/admin/api/display` | `view_dashboard` / `manage_users` | Configure venue branding, accent color, TV ticker, public QR link, visualizer, reactions, DJ banner, and guest catalog toggle |
| `/api/public/{now-playing,theme,tv-qr.svg,meters,reactions,events}` & `/manifest.webmanifest` | Public | Unauthenticated TV/OBS display JSON, station branding theme, dynamically branded PWA manifest, active public-link QR SVG, normalized stereo meters, reaction counts/bursts, and bounded public SSE |
| `/api/requests/now-playing/react` | `view_queue` | Send a rate-limited crowd reaction (`fire`, `heart`, `party`, `clap`, `dance`, `hands`) to the playing track |
| `/api/requests/catalog{,/playlists,/:media_id/request}` | `view_queue` / `submit_request` | Browse venue Media Library catalog by search/playlist and submit instant cached track requests |
| `/api/requests/favorites{,/toggle,/:id}` | `view_queue` | List, toggle, and remove per-user saved favorite tracks |
| `/api/stream/live.mp3` & `/api/stream/status` | `view_queue` | HTTP Listen-Along continuous 192 kbps MP3 stream & listener status |
| `/admin/api/audio/settings` & `/admin/api/audio/meters` | `view_dashboard` / `live_mic` | Broadcast DSP (3-band EQ, peak limiter, silence watchdog, loudness, crossfade, auto-duck) config and real-time stereo L/R VU & GR meter telemetry |
| `/admin/api/icecast` & `/admin/api/icecast/reconnect` | `view_dashboard` / `manage_users` | Icecast2 / Shoutcast source output relay configuration, live connection status, and manual reconnect |
| `/api/requests/now-playing/skip-vote` | `view_queue` | Toggle Vote-to-Skip on active track (auto-advances at configured threshold) |
| `/api/soundboard` & `/api/soundboard/:id/trigger` | `live_mic` | List, trigger, or stop real-time Soundboard / Jingles overlay clips |
| `/api/dj/{status,handover,talkover,announcement}` | `live_mic` | Multi-DJ status/telemetry snapshot, live mic pass/takeover, manual Talkover ducking, and live TV ticker banner push |
| `/admin/api/requests/reorder` | `manage_requests` | Persist or reset manual drag-and-drop queue ordering |
| `/admin/api/requests/:id/enrich` | `manage_requests` | On-demand MusicBrainz / Cover Art Archive / Last.fm metadata enrichment |
| `/admin/api/library` & `/admin/api/playlists/import` | `view_dashboard` / `manage_requests` | Deduplicated Media Library CRUD (with `?playlist_id=` filter), instant re-queue, and YouTube/Spotify playlist import |
| `/admin/api/playlists` & `/admin/api/automation/{schedules,jingles}` | `view_dashboard` / `manage_requests` | Named Media Library playlists, Auto-DJ day/time-slot schedules, and auto-ducked scheduled jingles / Station IDs |
| `/admin/api/play-history{,/recap,/export}` | `view_dashboard` | Timestamped play history, event recap leaderboards, and M3U / CSV / JSON setlist export |
| `/admin/api/webhooks` & `/admin/api/webhooks/test` | `view_dashboard` / `manage_users` | Configure and test Discord & Telegram webhook notifications |
| `/admin/api/auth/2fa/{status,setup,qr.svg,enable,disable}` | `view_dashboard` | RFC 6238 TOTP 2FA setup, pure-Rust QR code, activation, and deactivation |
| `/admin/api/settings`, `/admin/api/backup{,/restore}` | `view_dashboard` / `manage_users` | Runtime Settings persistence and transactional JSON Backup/Restore |
| `/admin/api/system/update-ytdlp` | `manage_users` | Run `yt-dlp -U` self-update (90 s timeout) |
| `/admin/api/api-keys` & `/api/auth/me` | `manage_users` / Authenticated | Scoped Bearer / `X-API-Key` management and caller identity probe |
| `/api/openapi.json` & `/api/docs` | Public | OpenAPI 3.1.0 JSON schema and zero-JS HTML API reference |
| `/api/events` | Authenticated | Server-Sent Events live stream (`queue_updated`, `player_updated`, `reaction_posted`, `display_updated`, `routes_updated`) |
| `/admin/api/stats` & `/admin/api/history.csv` | `view_dashboard` | Queue, vote, user, session, top songs analytics, and formula-safe RFC 4180 CSV export |
| `/admin/api/system/health` & `/admin/api/sessions` | `view_dashboard` / `manage_users` | Binary health probe and active session listing/revocation |
| `/health` & `/metrics` | Public / `view_dashboard` | Lightweight JSON health check and Prometheus 0.0.4 metrics exposition |

---

## Development & Testing

```bash
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
