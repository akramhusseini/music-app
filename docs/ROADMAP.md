# Roadmap

## v0.1.0 (released)

- Passkey-only auth (WebAuthn resident key + UV, one-time enrolment code,
  recovery code, in-memory sessions, step-up, logout-all).
- YouTube Music InnerTube client with Firefox cookies or Netscape
  `cookies.txt`, home feed + continuations, search, dislike and "Not
  interested" feedback.
- SQLite cache (home/search/hidden/audio/covers), cover proxy allow-list.
- yt-dlp + pinned Deno/EJS + ffmpeg audio cache with Range streaming and LRU
  cap.
- Rust/WASM mobile-first frontend, strict CSP, sandboxed systemd unit.
- `install.sh` with interactive YouTube cookie verification/guidance.

## Planned ideas

- PWA upgrade: installable Home Screen app, service worker/offline shell,
  Media Session lock-screen controls, offline cached tracks.
- VLC export: server-managed export folder with M4A files and an auto-updated
  `.m3u8` playlist; optional tokenized live playlist URL for VLC network play.
- Music library integrations: optional export into a Jellyfin music library
  folder with embedded tags/artwork; download/export bundle for local players.
- Likes / playlists management and smarter up-next/radio queue.
- Multi-profile/multi-user support only if clearly needed; current design is
  deliberately single-user.
