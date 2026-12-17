# Deployment examples

These are sanitized templates; replace placeholders (`music.example.com`,
`YOUR_USER`, `/home/YOUR_USER`, `YOUR_VPN_SUBNET`) with your own values. The
`install.sh` script generates a systemd **user** unit automatically for local
installs; these examples are for adapting a remote/HTTPS or system-wide setup.

- `nginx/music.http.conf.example` — HTTP-only ACME challenge block to enable
  before requesting a certificate.
- `nginx/music.conf.example` — HTTPS reverse proxy block with allow-list
  placeholders, forwarding to `127.0.0.1:8453`.
- `nginx/music-proxy.snippet.conf.example` — proxy headers and buffering off
  for audio range streaming.
- `systemd/music-app.service.example` — system unit running as an unprivileged
  user, sandboxed; adjust paths/user/origin.

See `docs/DEPLOYMENT.md` for the order of operations and rollback notes.
