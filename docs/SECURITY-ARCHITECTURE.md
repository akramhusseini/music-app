# music-app — security architecture

This app is private to one user and holds a live YouTube session via server-side
cookies. Treat it as a confidential personal service: an authenticated user can
read recommendations, stream cached audio, and send dislike / "Not interested"
feedback to the owner's YouTube account. Compromise of the server also means
access to the local Firefox cookie database or cookies file as the service user.

## Threat model

Design for an attacker who (1) reaches the network path or a reverse proxy,
(2) compromises another app on the same parent domain (same-site but not
same-origin), or (3) steals an unlocked phone that still has a browser session.
The default deployment is loopback-only; remote deployments add an HTTPS reverse
proxy and should restrict access with a VPN or firewall allow-list.

## Layers

1. **Network**: backend binds `127.0.0.1` (or `::1`) only and refuses
   non-loopback binds. The installer's default origin is `http://localhost:8453`;
   remote access is expected to terminate TLS at nginx/Caddy and allow only
   trusted networks/peers. Never expose the loopback port directly.
2. **TLS**: for remote use, terminate HTTPS at the reverse proxy. WebAuthn
   passkeys require a secure context (HTTPS, except `localhost`). The installer
   refuses an `http://` origin for non-localhost hosts. Use HSTS at the proxy.
3. **Authentication**: passkeys only via `webauthn-rs` 0.6.3,
   `userVerification=required`, resident key required, discoverable
   (usernameless) login. First enrolment consumes a 10-minute single-use CLI
   code (`music-app enroll-code`); recovery code is single-use and stored only
   as SHA-256. State (user handle, credentials, codes, audit, epoch) is per
   installation under the private state directory.
4. **Sessions**: opaque 256-bit session id in `__Host-msess` (Secure, HttpOnly,
   SameSite=Strict, Path=/, host-only) in production (`msess` only with
   `--insecure-cookie` on loopback tests). Only the SHA-256 of the id is
   stored, in memory; a restart forces a fresh passkey login. Idle 12 h,
   absolute 7 d. Duplicate session cookies are rejected with 401.
5. **Step-up**: fresh passkey assertion (5 min) required to add/remove passkeys
   and revoke other browser sessions. `logout-all` is exempt. Dev-auth sessions
   are exempt and only exist on loopback `--dev-auth`.
6. **CSRF / cross-site**: shared parent domains can be same-site but not
   same-origin. Every state-changing request requires exact `Origin` match,
   `Sec-Fetch-Site` (if present) `same-origin`, and per-session
   `X-CSRF-Token` (login/enrol/recovery endpoints exempt from token only).
7. **Host**: every request's `Host` must match configured allowed hosts
   (defaults: bind address and origin host[:port]; production service should
   list only its real proxy host) -> 421 otherwise.
8. **Browser**: CSP `default-src 'none'; script-src 'self' 'wasm-unsafe-eval';
   style-src 'self'; img-src 'self' data:; media-src 'self'; connect-src
   'self'; font-src 'self'; frame-ancestors 'none'; base-uri 'none';
   form-action 'self'`. `X-Content-Type-Options: nosniff`,
   `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY`, minimal
   `Permissions-Policy`. No inline scripts, no CDN, no third-party origins.
9. **Secrets and logs**: cookie values, SAPISIDHASH values, feedback tokens,
   enrolment/recovery codes, session ids and CSRF tokens never appear in logs,
   error bodies, or docs. Application logs contain method, route template,
   status and latency only. Audit log records auth/session/passkey events with
   an 8-hex session prefix only. `check-cookies` prints counts/status only.
10. **Upstream boundaries**: InnerTube requests only to fixed YouTube Music
    origin (test mock override is allowed only with a loopback `--origin` and
    loopback `--yt-base-url`; production refuses both). Cover proxy host
    allow-list (`*.googleusercontent.com`, `*.ggpht.com`, `*.ytimg.com`,
    `music.youtube.com/image/*`), HTTPS only except loopback tests, 2 MiB cap,
    cached by URL hash. Audio video ids validated `^[A-Za-z0-9_-]{11}$`.
    yt-dlp/ffmpeg invoked with argv arrays, never through a shell. Firefox
    cookie database copies use private `0700` temp dirs and `0600` files and
    are deleted immediately after reading; `cookies.txt` is expected mode
    `0600` (installer tightens it when possible).
11. **Process sandbox**: installer-generated systemd user unit runs as the
    invoking user with `NoNewPrivileges=yes`, `ProtectSystem=strict`,
    `ProtectHome=read-only`, `ReadWritePaths` limited to data/state dirs,
    `PrivateTmp=yes`, `LockPersonality=yes`, `RestrictRealtime=yes`,
    `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6`, `MemoryMax=512M`,
    `TasksMax=256`, `UMask=0077`. A system-wide deployment should use an
    unprivileged `User=` and the same style of sandboxing.
12. **Rate limits**: auth endpoints 5/min and 30/h global (configurable for
    tests, defaults verified); download concurrency 2; cover/audio sizes
    bounded.
13. **Repository hygiene**: `.gitignore` excludes data, runtime tools, build
    output, cookie files, credentials and secrets. Public releases are checked
    with a secret scan before pushing; deployments must never commit local
    host-specific config, domain details, catalog entries or state.

## Security tests in the repo

- Auth guard/config tests: wrong Host 421, wrong Origin 403, missing/incorrect
  CSRF 403, duplicate cookie 401, unauthenticated API 401, rate limits,
  `--dev-auth` refuses non-loopback origin, `--yt-base-url` override only on
  loopback.
- Cookie/ytmusic unit tests with synthetic SQLite DB and Netscape file
  fixtures: expired/partitioned/other-host cookies ignored, SAPISIDHASH format,
  signed-out detection, feedback token extraction, hidden filtering.
- Cover SSRF tests: non-allow-listed hosts rejected before network access.
- Audio range tests: 206 correct `Content-Range`, 416 on bad range, invalid
  video ids rejected.
- Integration test checks logs/audit for secret-like values and verifies CLI
  `check-cookies` never prints cookie values.
- Browser tests: strict CSP header, no external requests, no console/page
  errors; passkey test uses a CDP virtual authenticator without `--dev-auth`
  and covers enrolment, discoverable login, step-up, adding/deleting passkeys
  and logout-all.
