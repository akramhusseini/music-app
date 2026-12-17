# music-app — architecture

Private, single-user music player: personalised YouTube Music recommendations
and search, cached playback, and dislike / "Not interested" feedback to YouTube.
The backend is Rust (axum/tokio); the frontend is Rust compiled to WebAssembly.
Login is passkey-only.

## Design constraints

- **Single user, private by default.** The backend binds loopback only and
  refuses non-loopback binds. The default origin is `http://localhost:8453`
  (WebAuthn works on localhost). Remote use is expected to go through an HTTPS
  reverse proxy, ideally restricted with a VPN/firewall allow-list.
- **Passkeys only in production.** WebAuthn with `userVerification=required`
  and resident/discoverable credentials. First enrolment uses a one-time CLI
  code (`enroll-code`); recovery uses a single-use recovery code stored as a
  SHA-256 hash. Separate credential/session state per installation.
- **Own YouTube session.** Cookies come from the newest Firefox profile under
  standard native/Snap/Flatpak roots, or from a Netscape `cookies.txt` file
  (`--cookies-file`). Cookie values stay server-side; only a temporary copy is
  read and removed. No cookie values are logged or returned.
- **Rust + WebAssembly.** Backend is Rust; frontend is Rust compiled to
  `wasm32-unknown-unknown` with `wasm-bindgen`/`web-sys` and a plain HTML/CSS
  shell. No JS framework, no CDN, no inline scripts.
- **Cache everything.** Recommendations, search results, covers and full audio
  files are persisted under the data directory. Home/search read from cache
  with stale fallback if YouTube is temporarily unreachable.
- **Feedback reaches YouTube.** Dislike calls YouTube Music's `like/dislike`;
  "Don't recommend" sends the item's `feedbackToken` via `feedback` (falling
  back to `like/dislike` when no token exists). The track is also hidden
  locally and filtered from future home/search responses.

## Components

```
 Browser (phone/desktop)
   Rust/WASM frontend (music_web_bg.wasm)
   passkey login / home / search / player / hidden / settings
        │ HTTPS (or http://localhost)
        ▼
 Reverse proxy (optional: nginx/Caddy + TLS; restrict with VPN/firewall)
        │ 127.0.0.1:8453
        ▼
 music-app (Rust, axum)
   auth/guard   passkey sessions, CSRF, Host/Origin/Sec-Fetch-Site
   api          JSON + audio Range streaming + cover cache
   ytmusic      InnerTube WEB_REMIX client (SAPISIDHASH)
   cookies      Firefox cookies.sqlite or Netscape cookies.txt reader
   db           SQLite WAL cache (home/search/hidden/audio/covers)
   downloader   yt-dlp + pinned Deno/EJS + ffmpeg -> M4A
        │                         │
        │ HTTP to YouTube         │ subprocess argv (no shell)
        ▼                         ▼
 music.youtube.com          yt-dlp / Deno / ffmpeg
```

## Backend modules (`gateway/src`)

| Module | Responsibility |
|---|---|
| `main.rs` | CLI, router, CSP/security headers, cache-control, request metadata logging (method, route template, status, latency only). |
| `config.rs` | Flags: bind, origin, rp-id, allowed hosts, static/state/data dirs, Firefox home or cookies file, yt-dlp/ffmpeg/deno paths, cache cap, loopback dev-auth/test flags, subcommands (`check-cookies`, `enroll-code`, `list-passkeys`, `remove-passkey`, `revoke-all-sessions`). |
| `auth.rs` | In-memory sessions keyed by SHA-256 of cookie value, `__Host-msess` cookie, CSRF, rate limiter, atomic helpers. |
| `passkey.rs` | Credential store, enrolment/recovery codes, metadata-only audit log, revocation epoch, atomic 0600 writes. |
| `webauthn.rs` | webauthn-rs builder, in-memory ceremonies (5 min TTL), resident key + UV required. |
| `guard.rs` | Host allow-list, exact Origin, CSRF header, Sec-Fetch-Site, route templates. |
| `cookies.rs` | Newest Firefox `cookies.sqlite` (native/Snap/Flatpak roots) copied with WAL/SHM to a private temp dir and queried; or Netscape `cookies.txt` parser. Filters expired/partitioned/container cookies and dedupes by cookie name. |
| `ytmusic.rs` | Signed-in InnerTube WEB_REMIX client: bootstrap `clientVersion`/visitor data, SAPISIDHASH authorization from `__Secure-3PAPISID` (fallback `SAPISID`), home (`FEmusic_home` + continuations), search, `like/dislike`, `feedback`, `like/removelike`, recursive JSON parsers and feedback-token extraction. |
| `db.rs` | SQLite WAL cache: kv home cache, search cache, hidden list, audio index/history, covers. |
| `download.rs` | Bounded-concurrency download manager (2 at a time): yt-dlp with `--cookies-from-browser firefox` or `--cookies <file>`, pinned Deno via `--js-runtimes deno:<path>`, `--remote-components ejs:github`, `bestaudio[ext=m4a]/bestaudio`, ffmpeg AAC/M4A fallback, atomic publish, LRU eviction, per-track status. |
| `state.rs` | Shared application state: sessions, auth store, DB, YT client, download manager. |
| `api.rs` | Auth endpoints and music endpoints. |

## YouTube Music access

### Cookie sources

- **Firefox:** search `<home>/snap/firefox/common/.mozilla/firefox`,
  `<home>/.mozilla/firefox`, and
  `<home>/.var/app/org.mozilla.firefox/.mozilla/firefox`; pick the newest
  `cookies.sqlite` by mtime. Copy `cookies.sqlite` plus `-wal`/`-shm` if present
  to a private temp dir (0700, copy 0600), query it, delete the copy.
- **Netscape file:** `--cookies-file PATH` reads tab-separated lines, handles
  `#HttpOnly_` prefixes, filters hosts to `.youtube.com`/`youtube.com`/
  `music.youtube.com`, skips comments/malformed lines, and removes expired
  cookies.
- In both modes: keep future-expiry (or session) cookies, skip partitioned /
  container cookies for Firefox, dedupe by name preferring path `/`.
- `Authorization: SAPISIDHASH <ts>_<sha1(ts + " " + __Secure-3PAPISID/SAPISID + " " + origin)>`
  plus `X-Goog-AuthUser: 0`, `X-Origin`, `Origin`, `Referer`, Firefox UA and
  the cookie header. Bootstrap `INNERTUBE_CLIENT_VERSION` and visitor data from
  `GET https://music.youtube.com/` (cached, refreshed when stale).
- Signed-out detection returns a clear `yt_not_signed_in` / `yt_no_cookies`
  error; cached feed/search/audio still work.

### Endpoints (POST `https://music.youtube.com/youtubei/v1/<ep>?prettyPrint=false`)

- **Home:** `browse` `{browseId:"FEmusic_home"}` plus up to two continuation
  pages. Recursively extracts playable items, section titles, thumbnails, and
  the `feedbackToken` from each item's "Not interested" menu.
- **Search:** `search` `{query}`; parses playable results, cached by
  normalised query (24 h TTL).
- **Dislike:** `like/dislike` `{target:{videoId}}`.
- **Not interested / feedback:** `feedback` `{feedbackTokens:[token]}`. When no
  token is available, falls back to `like/dislike`.
- **Hidden list:** local SQLite; filtered out of home/search/shuffle responses
  and shown in the Hidden tab for local restore.

### Playlists and shuffle

- **Playlists:** SQLite `playlists` and `playlist_items` tables. Endpoints:
  `GET/POST /api/playlists`, `GET/DELETE /api/playlists/{id}`,
  `POST /api/playlists/{id}/items`, `DELETE /api/playlists/{id}/items/{video_id}`.
  Names are trimmed, 1–80 chars, unique case-insensitively; items store title,
  subtitle, thumbnail and optional feedback token so playlists work without
  home/search cache. Adding the same video twice is idempotent.
- **Playlist loop:** the frontend plays a playlist queue with `LoopPlaylist`
  mode; `ended`/next/previous wrap around the queue index, so playback keeps
  looping continuously.
- **Shuffle:** `GET /api/shuffle?count=N&exclude=id1,id2&refresh=1` builds a
  pool from the current YouTube home suggestions (live refresh or cached
  fallback, hidden tracks removed, deduped), randomly prioritises tracks not in
  `exclude`, and fills from seen tracks only when the unseen pool is exhausted
  so playback can continue non-stop. The frontend appends each batch to the
  shuffle queue and requests more automatically at the end; failed batches are
  retried with a short backoff.

### Upstream failure policy

- Home: return cached data with a stale warning if live fetch fails; otherwise
  return a short error code/message.
- Search: same cached fallback.
- Feedback: local hide still applies; response reports `remote: false` with a
  warning if YouTube feedback failed.
- No cookie, token, query, or raw upstream body is logged.

## Audio and covers cache

- `POST /api/tracks/{videoId}/prepare` starts a download if not cached;
  `GET /api/tracks/{videoId}/status` reports `absent|queued|downloading|transcoding|ready|error`.
- yt-dlp writes to `data/tmp/<random>/`; if output is M4A it is staged
  atomically, otherwise ffmpeg converts to AAC/M4A (`-c:a aac -b:a 160k
  -movflags +faststart -vn`). Final file is atomically renamed to
  `data/audio/<videoId>.m4a`.
- `GET /api/audio/{videoId}` requires the session cookie and supports HTTP
  Range (206), `Content-Range`, `Accept-Ranges`, `Content-Length`, `audio/mp4`;
  invalid/unsatisfiable ranges get 416. Video ids are validated
  `^[A-Za-z0-9_-]{11}$`.
- Cache cap default 20 GiB (`--cache-max-gb`), LRU by `last_played_at`; cache
  stats and clear-audio actions are in Settings.
- Covers: `GET /api/cover?url=<encoded>` requires auth, allows only HTTPS hosts
  `*.googleusercontent.com`, `*.ggpht.com`, `*.ytimg.com`, or
  `music.youtube.com/image/*` (loopback HTTP only for loopback test origins),
  caps at 2 MiB, caches under `data/covers/<sha256(url)>` for 30 days.

## Data model (`data/music.db`)

```sql
kv(key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL);
search_cache(query TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL);
tracks(video_id TEXT PRIMARY KEY, title TEXT, artist TEXT, duration TEXT, thumbnail TEXT, updated_at INTEGER);
hidden(video_id TEXT PRIMARY KEY, title TEXT, artist TEXT, reason TEXT, created_at INTEGER);
audio_cache(video_id TEXT PRIMARY KEY, filename TEXT, size_bytes INTEGER, title TEXT, artist TEXT, added_at INTEGER, last_played_at INTEGER);
covers(url_hash TEXT PRIMARY KEY, url TEXT, content_type TEXT, fetched_at INTEGER, size_bytes INTEGER);
history(id INTEGER PRIMARY KEY AUTOINCREMENT, video_id TEXT, title TEXT, artist TEXT, played_at INTEGER);
playlists(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE COLLATE NOCASE, created_at INTEGER, updated_at INTEGER);
playlist_items(id INTEGER PRIMARY KEY AUTOINCREMENT, playlist_id INTEGER REFERENCES playlists(id) ON DELETE CASCADE,
               video_id TEXT, title TEXT, subtitle TEXT, thumbnail TEXT, feedback_token TEXT,
               position INTEGER, added_at INTEGER, UNIQUE(playlist_id, video_id));
```

State dir is `0700` with files `0600`; data dir is `0700`. Credential, code,
audit and epoch files use atomic `O_EXCL` temp + fsync + rename writes.

## Frontend (`web/`)

- Rust crate compiled with `wasm-bindgen --target web` to
  `web/dist/music_web.js` + `music_web_bg.wasm`; `index.html`, `styles.css` and
  a two-line `main.js` loader are static.
- Screens: login (passkey / first-time setup / recovery / loopback dev token),
  and app with **For you**, **Search**, **Lists** (playlists), **Hidden** tabs,
  persistent player, queue/seek/prev/next, dislike/not-interested and
  add-to-playlist buttons, hidden restore, playlist detail with loop playback,
  “Shuffle my suggestions”, and Settings (cache stats/clear, passkeys with
  step-up, browser sessions, logout, logout-all).
- Playback: clicking a row prepares/downloads, then points `<audio>` at
  `/api/audio/{id}`; UI shows progress states and handles Safari's
  gesture-after-download case by asking for a tap on ▶ if needed. Queue modes:
  normal (bounded), playlist loop (wraps around) and shuffle (auto-fetches the
  next random suggestion batch).
- WebAuthn is implemented in Rust/WASM using `js_sys`/`Reflect` and
  `navigator.credentials`: base64url decode/encode, option conversion, and
  credential JSON assembly. No inline JS.
- CSP: `default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src
  'self'; img-src 'self' data:; media-src 'self'; connect-src 'self'; font-src
  'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'`.
- Cache policy: HTML/API `no-store`; JS/WASM/CSS `no-cache`; audio/covers set
  `private` cache headers after auth.

## Installer and deployment

`install.sh` builds as the invoking user, installs to `~/.local/lib/music-app`,
creates private data/state dirs, verifies/guides YouTube cookie setup, writes a
sandboxed systemd user unit, and prints first-passkey instructions. Generic
nginx/systemd examples live in `deploy-examples/`; see `docs/DEPLOYMENT.md`.
