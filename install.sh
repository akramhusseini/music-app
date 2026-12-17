#!/usr/bin/env bash
# music-app installer: builds the Rust gateway + WASM frontend as your user,
# installs to ~/.local/lib/music-app, verifies YouTube cookies (with guidance
# when they are missing), writes a systemd user unit, and prints passkey setup.
#
# Run as your normal user (not root):
#   ./install.sh
#   ./install.sh --origin https://music.example.com
#   ./install.sh --cookies-file ~/.config/music-app/cookies.txt
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ORIGIN="http://localhost:8453"
BIND="127.0.0.1:8453"
ALLOWED_HOST=""
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/music-app"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/music-app"
# shellcheck disable=SC2088
FIREFOX_HOME="$HOME"
COOKIES_FILE=""
CACHE_MAX_GB=20
NO_SERVICE=0
SKIP_COOKIE_CHECK=0

usage() {
  cat <<'EOF'
Usage: ./install.sh [options]

Builds music-app, installs it under ~/.local/lib/music-app, checks/guides YouTube
cookie setup, writes a systemd user unit (~/.config/systemd/user/music-app.service)
and starts it. Run as your normal user, not root.

Options:
  --origin URL           Public URL the browser will open. Default: http://localhost:8453
                         Use https://your.domain for phone/remote access (WebAuthn
                         passkeys require HTTPS except on localhost).
  --bind ADDR            Loopback listen address. Default: 127.0.0.1:8453
  --allowed-host HOST    Expected Host header (default: derived from --origin).
  --data-dir DIR         Cache/audio/cover directory. Default: ~/.local/share/music-app
  --state-dir DIR        Passkeys/recovery/audit directory. Default: ~/.local/state/music-app
  --firefox-home DIR     Directory containing Firefox profiles to read cookies from.
                         Default: $HOME (also detects Snap and Flatpak Firefox roots).
  --cookies-file FILE    Use a Netscape cookies.txt file instead of Firefox cookies.
  --cache-max-gb N       Audio cache cap in GiB (default: 20, LRU eviction).
  --no-service           Build/install and check cookies, but do not write or start
                         a systemd user unit; prints a foreground run command.
  --skip-cookie-check    Do not prompt or verify YouTube cookies during install.
  -h, --help             Show this help.

YouTube cookies:
  Option A (recommended): sign in to https://music.youtube.com in Firefox on this
  machine (or copy a Firefox profile to this server). music-app reads the newest
  Firefox cookies.sqlite automatically; cookie values never leave the server.
  Option B (headless/no Firefox): export youtube.com cookies from a signed-in
  browser as a Netscape cookies.txt file with an open-source cookie exporter
  extension, save it on the server with chmod 600, and pass --cookies-file PATH.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --origin) ORIGIN="${2:?--origin needs a value}"; shift 2 ;;
    --bind) BIND="${2:?--bind needs a value}"; shift 2 ;;
    --allowed-host) ALLOWED_HOST="${2:?--allowed-host needs a value}"; shift 2 ;;
    --data-dir) DATA_DIR="${2:?--data-dir needs a value}"; shift 2 ;;
    --state-dir) STATE_DIR="${2:?--state-dir needs a value}"; shift 2 ;;
    --firefox-home) FIREFOX_HOME="${2:?--firefox-home needs a value}"; shift 2 ;;
    --cookies-file) COOKIES_FILE="${2:?--cookies-file needs a value}"; shift 2 ;;
    --cache-max-gb) CACHE_MAX_GB="${2:?--cache-max-gb needs a value}"; shift 2 ;;
    --no-service) NO_SERVICE=1; shift ;;
    --skip-cookie-check) SKIP_COOKIE_CHECK=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

say() { printf '\n==> %s\n' "$*"; }
die() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }

if [[ ${EUID} -eq 0 ]]; then
  die "run as your normal user, not root (the service is unprivileged)."
fi
[[ "$(uname -s)" == Linux ]] || die "install.sh currently targets Linux."
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

expand_path() {
  python3 - "$1" <<'PY'
import os, sys
print(os.path.abspath(os.path.expanduser(sys.argv[1])))
PY
}

quote_arg() {
  local value="$1"
  if [[ "$value" =~ ^[A-Za-z0-9_./:@+=,-]+$ ]]; then
    printf '%s' "$value"
    return
  fi
  value="${value//\\/\\\\}"
  value="${value//\"/\\\"}"
  printf '"%s"' "$value"
}

no_root_check() {
  [[ ${EUID} -ne 0 ]] || die "internal: service setup must run as a normal user."
}

# --- prerequisites ----------------------------------------------------------
say "Checking prerequisites"
for cmd in cargo rustc make python3 curl tar; do
  command -v "$cmd" >/dev/null 2>&1 || {
    if [[ $cmd == cargo || $cmd == rustc ]]; then
      die "missing $cmd. Install Rust with: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh && . \"\$HOME/.cargo/env\""
    fi
    die "missing required command: $cmd"
  }
done
if ! command -v yt-dlp >/dev/null 2>&1; then
  die "missing yt-dlp. Install it with: pipx install yt-dlp  (or: python3 -m pip install --user yt-dlp)"
fi
if ! command -v ffmpeg >/dev/null 2>&1; then
  die "missing ffmpeg. Install it with your package manager, e.g.: sudo apt install ffmpeg"
fi
YTDLP="$(command -v yt-dlp)"
FFMPEG="$(command -v ffmpeg)"

ORIGIN="${ORIGIN%/}"
# Validate/normalise origin and derive rp-id/allowed-host. Use python3 to avoid
# URL parsing surprises.
PARSED="$(python3 - "$ORIGIN" "$BIND" <<'PY'
import ipaddress, sys, urllib.parse
origin, bind = sys.argv[1], sys.argv[2]
u = urllib.parse.urlparse(origin)
if u.scheme not in ("http", "https") or not u.hostname:
    print("ERROR: --origin must look like https://music.example.com or http://localhost:8453", file=sys.stderr)
    raise SystemExit(2)
if u.path not in ("", "/") or u.query or u.fragment:
    print("ERROR: --origin must not have a path, query or fragment", file=sys.stderr)
    raise SystemExit(2)
host = u.hostname
if ":" in host and not host.startswith("["):
    host_out = f"[{host}]"
else:
    host_out = host
loopback = host in ("localhost", "127.0.0.1", "::1")
if u.scheme == "http" and not loopback:
    print("ERROR: WebAuthn passkeys require https:// for non-localhost origins", file=sys.stderr)
    raise SystemExit(2)
port = u.port
if port is None:
    port = 443 if u.scheme == "https" else 80
default_port = (u.scheme == "https" and port == 443) or (u.scheme == "http" and port == 80)
authority = host_out if default_port else f"{host_out}:{port}"
# Validate loopback bind.
try:
    if bind.startswith("["):
        host_part, port_part = bind.rsplit("]:", 1)
        bind_host, bind_port = host_part[1:], int(port_part)
        bind_addr = ipaddress.ip_address(bind_host)
        if not bind_addr.is_loopback:
            raise ValueError("not loopback")
        bind_norm = f"[{bind_host}]:{bind_port}"
    else:
        bind_host, port_part = bind.rsplit(":", 1)
        bind_port = int(port_part)
        bind_addr = ipaddress.ip_address(bind_host)
        if not bind_addr.is_loopback:
            raise ValueError("not loopback")
        bind_norm = f"{bind_host}:{bind_port}"
    if not (1 <= bind_port <= 65535):
        raise ValueError("bad port")
except Exception:
    print("ERROR: --bind must be a loopback address like 127.0.0.1:8453 or [::1]:8453", file=sys.stderr)
    raise SystemExit(2)
clean_origin = f"{u.scheme}://{host_out}" + ("" if default_port else f":{port}")
print("\t".join([clean_origin, host, authority, bind_norm]))
PY
)" || exit 2
IFS=$'\t' read -r ORIGIN RP_ID DEFAULT_ALLOWED_HOST BIND <<< "$PARSED"
[[ -n "$ALLOWED_HOST" ]] || ALLOWED_HOST="$DEFAULT_ALLOWED_HOST"
[[ "$CACHE_MAX_GB" =~ ^[0-9]+$ && "$CACHE_MAX_GB" -ge 1 ]] || die "--cache-max-gb must be a positive integer"
DATA_DIR="$(expand_path "$DATA_DIR")"
STATE_DIR="$(expand_path "$STATE_DIR")"
FIREFOX_HOME="$(expand_path "$FIREFOX_HOME")"
if [[ -n "$COOKIES_FILE" ]]; then
  COOKIES_FILE="$(expand_path "$COOKIES_FILE")"
fi

# --- build/install ----------------------------------------------------------
say "Building and installing as $USER"
if command -v rustup >/dev/null 2>&1; then
  rustup target add wasm32-unknown-unknown >/dev/null 2>&1 || true
fi
(cd "$REPO" && make runtime && make build && make install-local)

APP_LIB="$HOME/.local/lib/music-app"
BIN="$APP_LIB/music-app"
DENO_INSTALL="$APP_LIB/runtime/deno"
install -d -m 0755 "$APP_LIB/runtime"
install -m 0755 "$REPO/runtime/deno" "$DENO_INSTALL"
install -d -m 0700 "$DATA_DIR" "$STATE_DIR"
[[ -x "$BIN" ]] || die "build finished but $BIN is missing"
[[ -x "$DENO_INSTALL" ]] || die "Deno runtime was not installed to $DENO_INSTALL"

if [[ -n "$COOKIES_FILE" && ! -f "$COOKIES_FILE" ]]; then
  echo "Note: cookies file does not exist yet: $COOKIES_FILE"
fi
if [[ -f "$COOKIES_FILE" ]]; then
  perms="$(stat -c '%a' "$COOKIES_FILE" 2>/dev/null || true)"
  if [[ -n "$perms" && "${perms: -2}" != "00" ]]; then
    if chmod 600 "$COOKIES_FILE" 2>/dev/null; then
      echo "Tightened permissions on $COOKIES_FILE to 0600 (it contains login cookies)."
    else
      echo "WARNING: $COOKIES_FILE is readable by other users; run: chmod 600 $COOKIES_FILE" >&2
    fi
  fi
fi

cookie_check() {
  local args=(--firefox-home "$FIREFOX_HOME")
  if [[ -n "$COOKIES_FILE" ]]; then
    args+=(--cookies-file "$COOKIES_FILE")
  fi
  "$BIN" "${args[@]}" check-cookies
}

print_cookie_guide() {
  cat <<EOF
YouTube cookies are not set up yet. music-app needs a signed-in YouTube session
to load personalised recommendations, search and stream audio.

Option A - Firefox (recommended, no export):
  1. Open Firefox on this machine (or copy a Firefox profile's cookies.sqlite
     into $FIREFOX_HOME/.mozilla/firefox/<profile>/ on the server).
  2. Visit https://music.youtube.com and sign in with your Google account.
  3. Keep that Firefox profile on the server. music-app reads the newest
     Firefox cookies.sqlite automatically; cookie values stay server-side and
     are only sent to YouTube.

Option B - Netscape cookies.txt (headless servers or another browser):
  1. In a browser signed in to https://music.youtube.com, export the
     youtube.com cookies with a reputable open-source cookies.txt exporter
     extension (Netscape HTTP Cookie File format).
  2. Copy the file to this server and restrict it:
       chmod 600 ~/music-cookies.txt
  3. Enter its path below, or rerun:
       ./install.sh --origin "$ORIGIN" --cookies-file /path/to/music-cookies.txt
EOF
}

if [[ $SKIP_COOKIE_CHECK -eq 0 ]]; then
  say "Checking YouTube cookies"
  if check_cookies="$(cookie_check 2>&1)"; then
    echo "$check_cookies"
  else
    echo "$check_cookies"
    if [[ -t 0 ]]; then
      while true; do
        print_cookie_guide
        printf '\nPath to cookies.txt (Enter to re-check Firefox, "skip" to continue): '
        if ! IFS= read -r answer; then
          echo
          break
        fi
        answer="${answer#"${answer%%[![:space:]]*}"}"
        answer="${answer%"${answer##*[![:space:]]}"}"
        if [[ "$answer" == "skip" ]]; then
          break
        fi
        if [[ -n "$answer" ]]; then
          candidate="$(expand_path "$answer" 2>/dev/null || true)"
          if [[ -f "$candidate" ]]; then
            COOKIES_FILE="$candidate"
            if chmod 600 "$COOKIES_FILE" 2>/dev/null; then :; fi
          else
            echo "File not found: $candidate"
            continue
          fi
        fi
        if check_cookies="$(cookie_check 2>&1)"; then
          echo "$check_cookies"
          break
        else
          echo "$check_cookies"
        fi
      done
    else
      print_cookie_guide
      echo
      echo "Continuing without verified cookies; the web UI will show a sign-in"
      echo "message until you sign in to YouTube in Firefox or pass --cookies-file."
    fi
  fi
fi

# --- foreground command + systemd user unit --------------------------------
build_exec_args() {
  EXEC_ARGS=(
    --bind "$BIND"
    --origin "$ORIGIN"
    --rp-id "$RP_ID"
    --allowed-host "$ALLOWED_HOST"
    --static-dir "$APP_LIB/dist"
    --state-dir "$STATE_DIR"
    --data-dir "$DATA_DIR"
    --firefox-home "$FIREFOX_HOME"
    --yt-dlp "$YTDLP"
    --ffmpeg "$FFMPEG"
    --deno "$DENO_INSTALL"
    --cache-max-gb "$CACHE_MAX_GB"
  )
  if [[ -n "$COOKIES_FILE" ]]; then
    EXEC_ARGS+=(--cookies-file "$COOKIES_FILE")
  fi
}
build_exec_args

foreground_command() {
  local out
  out="$(quote_arg "$BIN")"
  for arg in "${EXEC_ARGS[@]}"; do
    out+=" $(quote_arg "$arg")"
  done
  printf '%s\n' "$out"
}

started=0
if [[ $NO_SERVICE -eq 0 ]] && command -v systemctl >/dev/null 2>&1; then
  say "Installing systemd user service"
  for unit_path_value in "$REPO" "$HOME" "$DATA_DIR" "$STATE_DIR" "$APP_LIB" "$REPO/runtime/deno"; do
    [[ "$unit_path_value" =~ [[:space:]] ]] && die "paths containing whitespace are not supported by the generated systemd unit: $unit_path_value"
  done
  UNIT_DIR="$HOME/.config/systemd/user"
  UNIT_FILE="$UNIT_DIR/music-app.service"
  install -d -m 0755 "$UNIT_DIR"
  EXEC_LINE="$(quote_arg "$BIN")"
  for arg in "${EXEC_ARGS[@]}"; do
    EXEC_LINE+=" $(quote_arg "$arg")"
  done
  cat > "$UNIT_FILE" <<EOF
[Unit]
Description=music-app private YouTube Music player
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=$REPO
Environment=HOME=$HOME
Environment=USER=$USER
Environment=LOGNAME=$USER
Environment=LANG=en_US.UTF-8
Environment=XDG_CACHE_HOME=$DATA_DIR/cache
Environment=DENO_DIR=$DATA_DIR/deno-cache
ExecStart=$EXEC_LINE
Restart=on-failure
RestartSec=3
UMask=0077
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=read-only
ReadWritePaths=$DATA_DIR $STATE_DIR
PrivateTmp=yes
LockPersonality=yes
RestrictRealtime=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
MemoryMax=512M
TasksMax=256

[Install]
WantedBy=default.target
EOF
  chmod 0644 "$UNIT_FILE"
  if systemctl --user daemon-reload &&
     systemctl --user enable music-app.service &&
     systemctl --user restart music-app.service; then
    for _ in {1..20}; do
      if curl -fsS --max-time 1 -H "Host: $ALLOWED_HOST" "http://$BIND/api/auth/config" >/dev/null 2>&1; then
        started=1
        break
      fi
      sleep 0.5
    done
    if [[ $started -eq 1 ]]; then
      echo "music-app.service is running and answered its loopback check."
    else
      echo "WARNING: service started but did not answer http://$BIND/api/auth/config." >&2
      echo "Check: journalctl --user -u music-app.service -n 50 --no-pager" >&2
    fi
  else
    echo "WARNING: could not enable/start systemd user service. Run manually:" >&2
    echo "  $(foreground_command)" >&2
  fi
  if command -v loginctl >/dev/null 2>&1; then
    linger="$(loginctl show-user "$USER" -p Linger --value 2>/dev/null || true)"
    if [[ "$linger" != "yes" ]]; then
      echo "Tip: to start music-app at boot without logging in: sudo loginctl enable-linger $USER"
    fi
  fi
else
  say "Service not installed (--no-service or systemd unavailable)"
fi

cat <<EOF

music-app is installed.

  App URL:      $ORIGIN
  Binary:       $BIN
  Data:         $DATA_DIR
  State:        $STATE_DIR
  Cookies:      $(if [[ -n "$COOKIES_FILE" ]]; then printf 'file %s' "$COOKIES_FILE"; else printf 'Firefox profile under %s' "$FIREFOX_HOME"; fi)

First passkey setup (run once):
  $(quote_arg "$BIN") enroll-code --state-dir "$(printf '%s' "$STATE_DIR")"
Then open $ORIGIN in a browser (HTTPS or localhost) and use "First-time setup"
with that one-time code and a device label. Save the recovery code shown once.

EOF
if [[ $started -eq 1 ]]; then
  cat <<EOF
The systemd user service is enabled. Useful commands:
  systemctl --user status music-app.service
  systemctl --user restart music-app.service
  journalctl --user -u music-app.service -n 50 --no-pager
EOF
else
  cat <<EOF
Run it in the foreground:
  $(foreground_command)
EOF
fi
cat <<EOF

Remote/phone access: the default origin is local http://localhost only. For an
iPhone or another device, put an HTTPS reverse proxy (for example nginx or Caddy)
in front of $BIND and rerun this installer with --origin https://your.domain.
WebAuthn passkeys require HTTPS except on localhost. See README.md for details.
EOF
