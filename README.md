# music-app

A private, single-user YouTube Music player you run yourself: personalised
recommendations from your own YouTube account, search, cached playback,
async audio downloads, and dislike / "Not interested" feedback that reaches
YouTube. The backend is Rust; the frontend is Rust compiled to WebAssembly.
Login is passkey-only (WebAuthn), with no third-party CDN or frontend framework.

> You need a signed-in YouTube session for the app: either Firefox on the
> machine running music-app, or an exported Netscape `cookies.txt` file.
> Cookie values stay server-side and are never logged or committed.

## Features

- **Personalised home feed** from YouTube Music (`FEmusic_home`) including
  continuation rows, filtered against your local hidden list.
- **Search** with cached results and stale-cache fallback when YouTube is
  temporarily unreachable.
- **Audio caching:** yt-dlp + Firefox/cookie-file auth downloads the best M4A
  audio (ffmpeg AAC fallback), publishes atomically, and streams with HTTP
  Range support. LRU eviction keeps disk use bounded (20 GiB default).
- **Covers and metadata** proxied through an allow-listed, size-capped cache.
- **Dislike / Not interested:** calls YouTube Music's `like/dislike` or sends
  the item's `feedback` token, and hides the track locally. The Hidden tab can
  restore local visibility (remote feedback is not undone).
- **Playlists with continuous loop:** create named playlists, add tracks with
  the ＋ button on any row, remove tracks or delete playlists, and play a
  playlist in a continuous loop (next/previous wrap around).
- **Endless shuffle mode:** “Shuffle my suggestions” loads a random mix from
  your YouTube Music home suggestions (with hidden tracks filtered out), plays
  continuously, and automatically fetches another random batch when the queue
  runs out.
- **Passkey auth:** WebAuthn resident key with user verification, first-run
  enrolment via a one-time CLI code, single-use recovery code, per-browser
  sessions, step-up for sensitive actions, and `logout-all`.
- **Hardened by default:** loopback bind only, exact Host/Origin/CSRF checks,
  strict CSP, no-store API/HTML, metadata-only request logs, optional
  WireGuard/network allow-list when placed behind a reverse proxy.
- **Rust/WASM UI:** mobile-first dark interface with persistent player, queue,
  seek controls, Settings (cache stats/clear, passkeys, sessions).
- **Installer with cookie guidance:** builds and installs as your normal user,
  detects/verifies YouTube cookies, walks you through Firefox or `cookies.txt`
  setup, and creates a systemd user unit.

## Requirements

- Linux (the installer generates a systemd **user** unit; use `--no-service`
  for foreground/other setups)
- `cargo`, `rustc` (Rust toolchain), `make`, `python3`, `curl`, `tar`
- `yt-dlp` (e.g. `pipx install yt-dlp`)
- `ffmpeg`
- A browser with a signed-in YouTube account (**Firefox** recommended) **or**
  a Netscape-format `cookies.txt` export

The build fetches pinned, checksum-verified copies of **Deno 2.9.9** (for
yt-dlp's EJS challenge solver) and **wasm-bindgen 0.2.130** (for the WASM
frontend) into `runtime/` and `tools/` (both ignored by git).

## Quick start

```bash
git clone https://github.com/akramhusseini/music-app.git
cd music-app
./install.sh
```

The installer:

1. Checks prerequisites and builds the release gateway + WASM frontend as
   your normal user (never root).
2. Installs to `~/.local/lib/music-app` (binary, frontend, pinned Deno runtime).
3. Creates `~/.local/share/music-app` (cache/audio/covers) and
   `~/.local/state/music-app` (passkeys/recovery/audit) with mode `0700`.
4. **Checks your YouTube cookies and guides you if they are missing** (see
   below). It never prints cookie values.
5. Writes and starts `~/.config/systemd/user/music-app.service` (unless
   `--no-service`), and verifies the loopback health endpoint.
6. Prints the one-time command to enrol your first passkey.

After the installer finishes:

```bash
~/.local/lib/music-app/music-app enroll-code
```

Then open the configured URL and use **First-time setup** with that code and
a device label. Save the recovery code shown once.

### iPhone / remote access

The default origin is local-only (`http://localhost:8453`). For phone or remote
access, put an **HTTPS reverse proxy** (nginx or Caddy) in front of
`127.0.0.1:8453`, restrict access with WireGuard/VPN or firewall allow-lists,
and rerun:

```bash
./install.sh --origin https://music.example.com
```

WebAuthn passkeys require HTTPS except on `localhost`. The gateways validate
the `Host` header; the installer derives the allowed host from `--origin`
(override with `--allowed-host` if your proxy differs). See
[`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md) and
[`deploy-examples/`](deploy-examples/) for nginx/systemd examples.

## YouTube cookies

music-app supports two cookie sources:

### Option A — Firefox (recommended)

Sign in to <https://music.youtube.com> in Firefox on the machine running
music-app (or copy a Firefox profile's `cookies.sqlite` tree to the server).
The app finds the newest `cookies.sqlite` under standard Firefox roots
(native, Snap, Flatpak) and copies it to a private temp file for reading.
Nothing is sent to the browser; cookies go only to YouTube Music requests and
yt-dlp.

### Option B — Netscape `cookies.txt`

For headless servers or browsers other than Firefox: in a browser signed in to
YouTube Music, export the `youtube.com` cookies as a **Netscape HTTP Cookie
File** using a reputable open-source cookie-export extension, copy the file to
the server, and run:

```bash
chmod 600 ~/music-cookies.txt
./install.sh --cookies-file ~/music-cookies.txt
```

The installer tightens `cookies.txt` to mode `0600` if needed and validates
that a login cookie (`__Secure-3PAPISID` or `SAPISID`) is present. You can
re-check any time without printing values:

```bash
~/.local/lib/music-app/music-app check-cookies --cookies-file ~/music-cookies.txt
~/.local/lib/music-app/music-app check-cookies          # Firefox mode
```

See [`docs/COOKIES.md`](docs/COOKIES.md) for details and troubleshooting.

## Installer options

```text
./install.sh [options]

  --origin URL           Public URL the browser opens (default http://localhost:8453)
  --bind ADDR            Loopback listen address (default 127.0.0.1:8453)
  --allowed-host HOST    Expected Host header (default derived from --origin)
  --data-dir DIR         Cache/audio/covers (default ~/.local/share/music-app)
  --state-dir DIR        Passkeys/audit (default ~/.local/state/music-app)
  --firefox-home DIR     Home directory containing Firefox profiles (default $HOME)
  --cookies-file FILE    Use Netscape cookies.txt instead of Firefox cookies
  --cache-max-gb N       Audio cache cap in GiB (default 20)
  --no-service           Do not write/start the systemd user unit
  --skip-cookie-check    Do not prompt/verify cookies during install
```

The installed service can be managed with:

```bash
systemctl --user status music-app.service
systemctl --user restart music-app.service
journalctl --user -u music-app.service -n 50 --no-pager
```

A restart signs browsers out (sessions are in memory; Face ID again); passkeys,
cached audio/covers/feeds and hidden tracks persist.

## Development

```bash
make runtime      # fetch pinned Deno and wasm-bindgen (checksum-verified)
make build        # gateway release + web WASM
make test         # Rust unit, integration, browser smoke, passkey browser tests
make install-local
```

- Tests use synthetic cookie databases, a mock YouTube Music server and a fake
  `yt-dlp`; they never read real cookies or mutate a real YouTube account.
- Playwright tests use the pipx Playwright environment (see `Makefile`); the
  passkey test uses Chromium's CDP virtual authenticator.
- Architecture: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)
- Security model: [`docs/SECURITY-ARCHITECTURE.md`](docs/SECURITY-ARCHITECTURE.md) and [`SECURITY.md`](SECURITY.md)
- Roadmap: [`docs/ROADMAP.md`](docs/ROADMAP.md)

## Security notes

- Bind stays on loopback (`127.0.0.1` / `::1`); do not expose it directly.
- For remote use, use HTTPS + passkey auth and ideally a VPN/allow-list.
- Keep cookie files mode `0600`; never commit `.env`, `cookies.txt`,
  `cookies.sqlite`, `credentials.json`, state or data directories.
- Report security issues privately as described in [`SECURITY.md`](SECURITY.md).

## License

MIT © 2026 Akram Husseini. See [`LICENSE`](LICENSE).
