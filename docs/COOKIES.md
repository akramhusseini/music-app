# YouTube cookies

music-app needs a signed-in YouTube session to load your YouTube Music home
feed, search, and fetch audio stream URLs. Cookies are read on the server and
used only for YouTube Music InnerTube requests and the yt-dlp subprocess. They
are never sent to the browser in responses, logged, or committed to git.

## Option A — Firefox (recommended)

1. On the machine running music-app (or on a desktop whose Firefox profile you
   copy to the server), open Firefox and sign in to
   <https://music.youtube.com>.
2. Keep that Firefox profile on the server. music-app searches the standard
   roots under your home directory and picks the newest `cookies.sqlite`:
   - `~/.mozilla/firefox/*/cookies.sqlite` (native Firefox)
   - `~/snap/firefox/common/.mozilla/firefox/*/cookies.sqlite` (Snap)
   - `~/.var/app/org.mozilla.firefox/.mozilla/firefox/*/cookies.sqlite` (Flatpak)
3. Check the installer sees a login cookie:

   ```bash
   ~/.local/lib/music-app/music-app check-cookies
   ```

   Expected output: `OK: N valid YouTube cookie(s); login cookie present.`
   (The tool prints counts/status only, never cookie values.)
4. If you store the Firefox home somewhere else, pass `--firefox-home DIR` to
   `install.sh` or `--firefox-home DIR` to `music-app`.

The app copies `cookies.sqlite` plus its `-wal`/`-shm` sidecars to a private
temp directory, queries it, and deletes the copy. A running Firefox can stay
open; copying snapshots the current database.

## Option B — Netscape `cookies.txt` (headless servers or other browsers)

1. In a browser where you are signed in to <https://music.youtube.com>, use a
   reputable open-source cookie-export extension to export the **youtube.com**
   cookies as a **Netscape HTTP Cookie File** (`cookies.txt`). Do not paste
   cookie values into chats, issues, or logs.
2. Copy the file to the machine running music-app and restrict permissions:

   ```bash
   chmod 600 ~/music-cookies.txt
   ```

3. Install/run with the file (the installer tightens permissions to `0600` if
   needed):

   ```bash
   ./install.sh --cookies-file ~/music-cookies.txt
   ```

   Or point an existing install at it with `--cookies-file PATH` on the
   service command line. yt-dlp receives the same path via `--cookies`.

4. Validate without printing any values:

   ```bash
   ~/.local/lib/music-app/music-app check-cookies --cookies-file ~/music-cookies.txt
   ```

The parser skips comments and malformed lines, supports `#HttpOnly_` prefixes,
keeps only `.youtube.com` / `youtube.com` / `music.youtube.com` hosts, filters
expired cookies, and deduplicates by name preferring path `/`.

## Troubleshooting

| Symptom | Fix |
|---|---|
| `MISSING: No Firefox cookies.sqlite found` | Sign in to YouTube Music in Firefox on the server, or use `--cookies-file`. |
| `MISSING: N YouTube cookie(s) found, but no login cookie` | You are not signed in (or exported only non-auth cookies). Sign in to `music.youtube.com`, or export `youtube.com` cookies again including `__Secure-3PAPISID`/`SAPISID`. |
| Web UI says `Sign in to YouTube in Firefox...` after cookies worked before | The YouTube session expired or was signed out. Sign in again in Firefox or refresh `cookies.txt` and restart the service. |
| yt-dlp download fails after cookies changed | Restart the service to reload config; new downloads read cookies on each request, but make sure the file path still exists and is readable by the service user. |
| Snap Firefox profile | The installer/app already searches the Snap root; no extra flags needed. |

Cookies are credentials for your YouTube account. Treat `cookies.txt` and
`cookies.sqlite` like passwords: mode `0600`, never committed, never shared in
screenshots or issue reports.
