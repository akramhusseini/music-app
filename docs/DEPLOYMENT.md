# Self-hosting and deployment

## Local (single machine) — default

```bash
./install.sh
```

This builds/installs to `~/.local/lib/music-app`, checks/guides cookie setup,
writes `~/.config/systemd/user/music-app.service` and starts it on
`http://localhost:8453`. Register your first passkey:

```bash
~/.local/lib/music-app/music-app enroll-code
```

You can manage the unit with:

```bash
systemctl --user status music-app.service
systemctl --user restart music-app.service
journalctl --user -u music-app.service -n 50 --no-pager
```

To start at boot without an interactive login, enable lingering for your user
(one-time, needs sudo): `sudo loginctl enable-linger "$USER"`.

Use `--no-service` to skip writing/starting the unit; the installer prints the
foreground command.

## Remote / phone access

The backend is loopback-only. For phone or remote use:

1. Put an HTTPS reverse proxy in front of `127.0.0.1:8453`.
2. Restrict who can reach the proxy. The recommended pattern is a VPN
   (WireGuard/Tailscale) or a firewall allow-list for the proxy site — the app
   is private and should not be exposed to the public internet. Passkeys are
   enforced, but the login page and API should still be network-restricted.
3. Re-run the installer with your public origin and (optionally) a narrower
   allowed Host:

   ```bash
   ./install.sh --origin https://music.example.com
   # or add --allowed-host music.example.com if your proxy sends a different Host
   ```

WebAuthn passkeys require HTTPS for non-localhost origins. The installer
rejects an `http://` origin for non-localhost hosts.

### nginx example

Sanitized templates with placeholders are in `deploy-examples/`:

- `deploy-examples/nginx/music.http.conf.example` — HTTP-only ACME challenge
  block (install before certbot).
- `deploy-examples/nginx/music.conf.example` — TLS server block proxying to
  `127.0.0.1:8453`, with allow-list placeholders.
- `deploy-examples/nginx/music-proxy.snippet.conf.example` — proxy headers,
  buffering off for streaming.

Order for a new nginx site (adjust names/domains/certificates):

```bash
# 1. HTTP-only site for ACME challenge, reload nginx
# 2. certbot certonly --nginx --cert-name music.example.com -d music.example.com
# 3. Install the full TLS site, nginx -t, systemctl reload nginx
# 4. Add a certbot renewal deploy hook that runs nginx -t && systemctl reload nginx
```

### WireGuard / VPN note

If you use WireGuard, add a DNS host-record or point the domain at the tunnel
address, and restrict the nginx `location` blocks to `allow 127.0.0.1;`,
`allow ::1;`, your VPN subnet, then `deny all;`. Do not rely on a public DNS
record alone for privacy.

## Systemd

The installer generates a per-user unit with sandbox options. For a system-wide
deployment, adapt `deploy-examples/systemd/music-app.service.example`:

- Run as an unprivileged `User=` (the service needs read access to the Firefox
  cookie database or `cookies.txt`, the install dir, and write access to data
  and state directories).
- Set `--origin`, `--rp-id`, and `--allowed-host` explicitly for your HTTPS
  origin.
- Keep `ProtectSystem=strict`, `ProtectHome=read-only` (with `ReadWritePaths`
  exceptions), `NoNewPrivileges=yes`, `PrivateTmp=yes`, `RestrictAddressFamilies`,
  `MemoryMax`, and a restrictive `UMask=0077`.
- Paths in `ExecStart` should be absolute; `/home/YOUR_USER` in the example is a
  placeholder.

After installing/updating the binary (`make install-local` with the build),
restart the unit. Restarting signs browsers out (Face ID/passkey again) while
keeping passkeys, cached audio/covers/feeds and hidden tracks.

## Configuration reference

Run `music-app --help` for all flags. Important ones:

- `--bind 127.0.0.1:8453` (loopback only; process refuses anything else)
- `--origin` and `--rp-id` and `--allowed-host` (match your HTTPS URL/Host)
- `--state-dir` (passkeys/recovery/audit; default `~/.local/state/music-app`)
- `--data-dir` (SQLite cache, audio, covers; default `~/.local/share/music-app`)
- `--firefox-home` or `--cookies-file` (YouTube cookie source)
- `--yt-dlp`, `--ffmpeg`, `--deno` (external tools; Deno runtime is fetched by
  `make runtime`/`install.sh`)
- `--cache-max-gb` (LRU audio cache cap, default 20)
- `--dev-auth`/`--insecure-cookie`: loopback-only development/test escape
  hatches; never enable in a deployed service.

## Backups and data

- State (`credentials.json`, `recovery.json`, `audit.log`, `epoch.json`) is
  small and secret: back it up privately; never commit it.
- Data (`music.db`, `audio/`, `covers/`) is a cache plus the hidden list; audio
  and covers can be re-downloaded, but hidden choices live in SQLite.
- Clearing cached audio from Settings deletes files/index rows only; passkeys,
  hidden tracks and covers remain.

## Rollback / uninstall

```bash
systemctl --user disable --now music-app.service
rm -f ~/.config/systemd/user/music-app.service
systemctl --user daemon-reload
# Optional: remove installed files and, if you are sure, data/state.
```

If you used a reverse proxy, remove its site config and reload the proxy.
