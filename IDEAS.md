# KlangDeck: Roadmap & Completed Improvements

Living tracker of security hardening, correctness fixes, audio engine upgrades, product features, integrations, and remaining nice-to-have ideas.

---

## Completed Milestones

### 1. Security Hardening (S1–S13)
- [x] **S1**: VBAN route endpoints enforce `manage_channels`, strict IP validation, and audit logging.
- [x] **S2**: `yt-dlp` and `spotdl` subprocess builders place `--` before targets, reject leading `-`, and enforce URL host allow-lists.
- [x] **S3**: Zero inline JS, zero `innerHTML`, strict `script-src 'self'` CSP, and automated XSS/CSP template tests.
- [x] **S4**: `/ws/dj` validates `Origin` against `Host` before WebSocket upgrade.
- [x] **S5**: Text requests enforce bans, link quotas, bounded download concurrency (`Semaphore`), and timeouts.
- [x] **S6**: Auto-advance strictly plays `approved` tracks (or Auto-DJ library tracks) and never plays unmoderated `pending` rows.
- [x] **S7**: Access-link generation clamps `count` (`1..=100`) and validates role & purpose.
- [x] **S8**: Atomic transactional consumption prevents link/invite `max_uses` race conditions.
- [x] **S9**: Session tokens stored as SHA-256 hashes in SQLite.
- [x] **S10**: Constant-time `bcrypt` runs in `spawn_blocking` with dummy hash verification for missing accounts.
- [x] **S11**: Cloudflare tunnel token passed via `TUNNEL_TOKEN` child env instead of CLI arguments.
- [x] **S12**: Same-origin `POST /logout` and sanitized client error responses (`ApiError`).
- [x] **S13**: Guest queue hides other guests' `pending` requests.
- [x] **TOTP 2FA**: RFC 6238 TOTP 2FA with pure-Rust QR SVG setup, ±1 step skew window, atomic replay prevention, and admin reset (`migrations/0006_totp_2fa.sql`).

### 2. Correctness & Architecture Foundation (B1–B12 + Tech Debt)
- [x] **B1–B12**: Fixed default access-link capability flags, server-side background radio station (`station.rs`), `VBAN_DEST_PORT` forwarding, monotonic `VbanPacer` (clean pause/resume & live pacing), dedicated music output routing, chunked DJ VBAN headers with `DJ_SAMPLE_RATE`, LAN self-loop prevention, Spotify ID3 metadata resolution, failed-download approval preservation, raw metadata storage, and configurable `SESSION_IP_BINDING`.
- [x] **Versioned SQLx Migrations**: `build.rs` + `migrations/0001..0008` with legacy pre-migration DB upgrade support (`aef4335`).
- [x] **SQLite VBAN Routes**: Persisted in `audio_channels` with one-time transactional `vban_config.json` import (`fe367a3`).
- [x] **Crate & Identity Rename**: Renamed crate, binary, DB default (`data/klangdeck.db` with legacy fallback), Docker, and systemd unit to `klangdeck` (`3114c86`).
- [x] **Streaming Uploads, Periodic Cleanup & Pagination**: O(1)-memory multipart MP3 streaming, background cleanup job, and `X-Total-Count` pagination.

### 3. Audio Engine & Live DJ
- [x] **Real-Time Clock-Paced Sender & Internal AudioMixer**: Monotonic 5.333 ms pacing, EBU R128 loudness normalization, equal-power crossfade, background pre-decoding, and smooth RMS DJ auto-ducking / talk-over.
- [x] **Soundboard / Jingles Mixer Bus**: Up to 4 concurrent 30 s overlays mixed into live music or standalone paced VBAN frames (`7f85301`).
- [x] **Multi-DJ Handover Queue & Local Monitor**: FIFO handover queue, live mic pass/takeover without reconnect, off-air Mic Preview, and opt-in Headphone Monitor (`22a0a85`).
- [x] **Opus over DJ WebSocket**: Low-bandwidth WebM/Opus decoding via low-delay `ffmpeg` pipe with automatic raw PCM fallback (`aecb039`).
- [x] **HTTP Listen-Along MP3 Stream**: Lazy shared 192 kbps MP3 encoder fed from post-mixer PCM tap (`/api/stream/live.mp3`) with silence bridging (`bd5c780`).
- [x] **VBAN Telemetry, Discovery & Protocol**: Per-route gain/mute, PPS/RMS stats, unrouted stream discovery, `PING0` service replies, and VBAN-Text `NowPlaying`.

### 4. Product Features, Admin Ops & Integrations
- [x] **Live SSE Updates, Search Preview, Fair Upvotes, Dedications, ETA, My Requests, QR Posters, TV/OBS Displays, PWA, DE/EN i18n, Dark/Light Themes**.
- [x] **Media Library & Deduplication**: Canonical URL + streaming SHA-256 dedup, instant cache hits, reference-safe deletion, LRU disk quota, and Auto-DJ reuse (`ba2c5ad`).
- [x] **Drag-and-Drop Queue Reordering**: Persistent `queue_position` overrides, keyboard reordering, Reset Order, and `Play Next` jump-to-top (`251a442`).
- [x] **Discord & Telegram Webhooks + Browser Desktop Alerts**: SSRF-safe host/token validation, masked secrets, test button, and event triggers (`714cd76`).
- [x] **Runtime Settings UI, Backup/Restore & `yt-dlp` Self-Update**: Hot-applied DB settings, redacted JSON export / validated transactional restore, and `POST /admin/api/system/update-ytdlp` (`582f001`).
- [x] **Vote-to-Skip**: Configurable distinct-guest threshold with automatic track skip & webhook notification (`16b3e58`).
- [x] **YouTube & Spotify Playlist Import**: Bounded batch importer (1–50 tracks) reusing Media Library cache (`02ba489`).
- [x] **Scoped Bearer API Keys & OpenAPI 3.1**: Revocable `kd_...` tokens (`Authorization: Bearer` / `X-API-Key`), `/api/auth/me`, `/api/openapi.json`, and zero-JS `/api/docs` (`a3c40cb`).
- [x] **MusicBrainz, Cover Art Archive & Last.fm Metadata Enrichment**: Automatic background enrichment + on-demand `POST /admin/api/requests/:id/enrich` (`f927eca`).
- [x] **DevOps & CI**: Committed `Cargo.lock`, GitHub Actions CI (Linux + Windows), Dockerfile, `docker-compose.yml`, systemd unit, Prometheus `/metrics`, and 113 automated unit & HTTP integration tests.

---

## Remaining Future Ideas (Backlog)

- [ ] **Scheduled Playlists / Cron Events**: Time-based rules to start/stop playback, switch Auto-DJ pools, or trigger scheduled station IDs automatically.
- [ ] **Live Session Recording**: Optional server-side recording of the mixed output bus to dated MP3/FLAC archive files.
- [ ] **Synchronized Lyrics View**: Fetch LRC/synced lyrics for `/now-playing` TV display and `/request`.
- [ ] **Dedicated Twitch / Discord Chat Bot Companion**: Lightweight companion script using KlangDeck's Bearer API keys for `!sr <song>`, `!np`, and `!skip` chat commands.
- [ ] **Typed Axum Auth Extractors & Audit Middleware**: Refactor per-handler `require_permission` calls into `RequirePermission<P>` extractors and structured audit helpers.
- [ ] **Structured JSON Logging & Request IDs**: Optional `LOG_FORMAT=json` tracing subscriber with per-request correlation IDs.
- [ ] **Multi-Format VBAN Audio**: Optional 24-bit integer and 32-bit float VBAN stream support alongside 48 kHz stereo `s16le`.
