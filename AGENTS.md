# music-app — contributor and agent guide

Public repository `akramhusseini/music-app`. Keep tracked files free of
personal hostnames, usernames, home paths, private network addresses, cookie
values, credentials, local deployment scripts, catalog/app-map entries and
runtime data.

## What this is

Single-user, self-hosted YouTube Music player: Rust (axum/tokio) backend on
loopback, Rust/WASM frontend, passkey-only auth (WebAuthn), YouTube Music
InnerTube client using Firefox cookies or a Netscape `cookies.txt`, SQLite
cache, yt-dlp + Deno/EJS + ffmpeg audio cache with Range streaming, and
dislike / "Not interested" feedback.

## Layout

- `gateway/` — Rust backend `music-app` (default `127.0.0.1:8453`).
  - `main.rs` CLI/routes/CSP/logging; `config.rs` flags (including
    `--cookies-file`, `check-cookies`); `auth.rs`/`passkey.rs`/`webauthn.rs`/
    `guard.rs` passkey/session/CSRF/guard; `cookies.rs` Firefox DB + Netscape
    file reader; `ytmusic.rs` signed-in InnerTube client; `db.rs` SQLite WAL
    cache; `download.rs` yt-dlp/Deno/ffmpeg pipeline; `api.rs` HTTP handlers.
- `web/` — Rust wasm-bindgen frontend (`web/src/lib.rs`, `web/static/`).
- `scripts/` — pinned Deno / wasm-bindgen fetch scripts (checksum verified).
- `install.sh` — user-facing installer (builds, cookie guidance, systemd user
  unit, passkey instructions).
- `deploy-examples/` — sanitized nginx/systemd examples with placeholders.
- `docs/` — architecture, security architecture, cookies, deployment, roadmap.
- `tests/` — integration (mock InnerTube + fake yt-dlp), browser smoke, passkey
  browser test. Never read real cookies or mutate real YouTube accounts.

## Commands

```bash
make runtime          # fetch Deno 2.9.9 + wasm-bindgen 0.2.130
make build            # gateway release + web WASM
make test             # Rust unit + integration + browser smoke + passkey browser
make install-local    # ~/.local/lib/music-app
cd gateway && cargo test -j 4
```

CLI on the release binary: `check-cookies`, `enroll-code`,
`list-passkeys`, `remove-passkey <uuid>` (refuses last), `revoke-all-sessions`.

## Ground rules

- Never commit cookie values, `cookies.txt`, `cookies.sqlite`, `.env`,
  `credentials.json`, recovery/enrolment codes, state, data or logs. Run the
  `secret-scan` skill before publishing.
- Logs contain request metadata only; do not log bodies, cookies, tokens,
  search queries or feedback tokens.
- Production auth is passkeys only; `--dev-auth` is loopback-only for tests and
  must never be used in a deployed service.
- Keep `--bind` on loopback. HTTPS is required for non-localhost WebAuthn;
  remote deployments should use a reverse proxy plus VPN/firewall restriction.
- If this checkout has machine-specific ignored files (for example a local
  `deploy/` directory, `restart.sh` or local status files), never force-add
  them. Prefer generic flags/examples in tracked files.
- No AI attribution in commits/PRs.
