# Changelog

## Unreleased

### Added
- Playlists: create/list/delete named playlists, add tracks from any track row
  (＋ overlay), remove tracks, view playlist detail, and play a playlist in a
  continuous loop (next/previous wrap around). New SQLite tables and API
  endpoints under `/api/playlists`.
- Endless shuffle mode: “Shuffle my suggestions” button loads random tracks
  from YouTube home suggestions (hidden filtered, random order, excludes recent
  queue IDs when possible) and automatically appends new batches so playback
  continues non-stop. New `GET /api/shuffle` endpoint with cached-home fallback.
- Browser and integration tests covering playlist CRUD/loop and shuffle
  refresh/fallback/UI flows.
- Smoother playback transitions: pressing next/previous or clicking another
  track keeps the current audio playing while the next track is prepared or
  downloaded; the next 2 queue tracks are prefetched in the background and
  shuffle fetches the next suggestion batch before the queue runs out. Playback
  status now shows "Preparing next track…" / download progress instead of
  silently stopping.

## v0.1.0 — 2026-12-17

First public release.

### Added
- Rust/axum gateway with passkey-only WebAuthn authentication, one-time
  enrolment codes, single-use recovery code, in-memory `__Host-msess` sessions,
  step-up, CSRF/Origin/Host/Sec-Fetch-Site guards and rate limits.
- Signed-in YouTube Music InnerTube WEB_REMIX client using live Firefox
  cookies or a Netscape `cookies.txt` file, with SAPISIDHASH authorization,
  home feed + continuation rows, search, dislike, "Not interested" feedback and
  signed-out detection.
- SQLite WAL cache for home/search/hidden/audio/covers, stale-cache fallback,
  metadata-only logs/audit.
- yt-dlp + pinned Deno/EJS challenge solver + ffmpeg M4A pipeline, atomic
  audio publish, range streaming, LRU cache cap, cache stats/clear.
- Cover proxy with host allow-list, 2 MiB cap and disk cache.
- Rust/WASM frontend (wasm-bindgen/web-sys): login/setup/recovery screens,
  For you / Search / Hidden tabs, player with queue/seek, dislike/not
  interested, settings, passkey and session management.
- `install.sh` that builds/installs as the invoking user, checks YouTube
  cookies and interactively guides Firefox or `cookies.txt` setup, generates a
  sandboxed systemd user unit, and prints passkey enrolment instructions.
- `deploy-examples/` generic nginx and systemd templates.
- Unit/integration/browser/passkey test suites using mock upstreams and a
  CDP virtual authenticator (no real cookies or account mutations).
