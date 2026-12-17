#!/usr/bin/env python3
"""Integration tests for music-app with a mock YouTube Music upstream and fake yt-dlp.

No real YouTube account is touched and no real Firefox cookies are read.
Run: python3 tests/integration.py
"""
import base64
import json
import os
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

import requests

ROOT = Path(__file__).resolve().parent.parent
_RELEASE = ROOT / "gateway/target/release/music-app"
_DEBUG = ROOT / "gateway/target/debug/music-app"
BIN = os.environ.get("MUSIC_APP_BIN") or str(_RELEASE if _RELEASE.exists() else _DEBUG)
DENO = str(ROOT / "runtime/deno")
FFMPEG = "/usr/local/bin/ffmpeg"
VIDEO_ALPHA = "AAAAAAAAAAA"
VIDEO_BETA = "BBBBBBBBBBB"
VIDEO_GAMMA = "CCCCCCCCCCC"
VIDEO_SEARCH = "DDDDDDDDDDD"
VIDEO_EXTRA = "EEEEEEEEEEE"
VIDEO_LIVE = "LLLLLLLLLLL"
COOKIE_SECRET = "test-sapisid-secret-xyz"
TOKEN_ALPHA = "TOKEN_ALPHA_SECRET_XYZ"
TOKEN_BETA = "TOKEN_BETA_SECRET_XYZ"

PNG_1X1 = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/p9sAAAAASUVORK5CYII="
)


def item_renderer(video_id, title, subtitle, token=None, thumbnail=None):
    menu_items = []
    if token:
        menu_items.append(
            {
                "menuServiceItemRenderer": {
                    "text": {"runs": [{"text": "Not interested"}]},
                    "serviceEndpoint": {
                        "feedbackEndpoint": {"feedbackToken": token}
                    },
                }
            }
        )
    renderer = {
        "flexColumns": [
            {
                "musicResponsiveListItemFlexColumnRenderer": {
                    "text": {"runs": [{"text": title}]}
                }
            },
            {
                "musicResponsiveListItemFlexColumnRenderer": {
                    "text": {"runs": [{"text": subtitle}]}
                }
            },
        ],
        "playlistItemData": {"videoId": video_id},
        "menu": {"menuRenderer": {"items": menu_items}},
    }
    if thumbnail:
        renderer["thumbnail"] = {
            "musicThumbnailRenderer": {
                "thumbnail": {
                    "thumbnails": [
                        {"url": thumbnail, "width": 60},
                        {"url": thumbnail, "width": 226},
                    ]
                }
            }
        }
    return {"musicResponsiveListItemRenderer": renderer}


class MockState:
    def __init__(self):
        self.lock = threading.Lock()
        self.fail_home = False
        self.fail_search = False
        self.fail_feedback = False
        self.signed_out = False
        self.cover_url = ""
        self.home_calls = 0
        self.search_calls = []
        self.dislikes = []
        self.feedback_tokens = []
        self.cover_hits = 0
        self.bad_auth = 0
        self.requests = []


class MockHandler(BaseHTTPRequestHandler):
    state: MockState

    def log_message(self, *args):
        pass

    def _json(self, status, payload):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _check_cookie(self):
        cookie = self.headers.get("Cookie", "")
        if COOKIE_SECRET not in cookie:
            with self.state.lock:
                self.state.bad_auth += 1
            return False
        return True

    def do_GET(self):
        st = self.state
        parsed = urlparse(self.path)
        with st.lock:
            st.requests.append(("GET", parsed.path))
        if parsed.path == "/":
            if st.signed_out or not self._check_cookie():
                html = '"LOGGED_IN": false'
            else:
                html = (
                    '"INNERTUBE_CLIENT_VERSION":"1.20261213.16.00",'
                    '"VISITOR_DATA":"VISITOR_TEST","LOGGED_IN": true'
                )
            body = html.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if parsed.path.startswith("/cover/"):
            with st.lock:
                st.cover_hits += 1
            self.send_response(200)
            self.send_header("Content-Type", "image/png")
            self.send_header("Content-Length", str(len(PNG_1X1)))
            self.end_headers()
            self.wfile.write(PNG_1X1)
            return
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
        st = self.state
        parsed = urlparse(self.path)
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        try:
            body = json.loads(raw)
        except Exception:
            body = {}
        with st.lock:
            st.requests.append(("POST", parsed.path))
        auth = self.headers.get("Authorization", "")
        if not auth.startswith("SAPISIDHASH ") or not self._check_cookie():
            self._json(401, {"error": {"message": "unauthorized"}})
            return
        if parsed.path.startswith("/youtubei/v1/browse"):
            if body.get("continuation"):
                payload = {
                    "responseContext": {},
                    "continuationContents": {
                        "sectionListContinuation": {
                            "contents": [
                                {
                                    "musicCarouselShelfRenderer": {
                                        "header": {
                                            "musicCarouselShelfBasicHeaderRenderer": {
                                                "title": {
                                                    "runs": [{"text": "More for you"}]
                                                }
                                            }
                                        },
                                        "contents": [
                                            item_renderer(
                                                VIDEO_GAMMA,
                                                "Gamma Song",
                                                "Artist C · 2:00",
                                                token=None,
                                            )
                                        ],
                                    }
                                }
                            ],
                            "continuations": [],
                        }
                    },
                }
                self._json(200, payload)
                return
            with st.lock:
                st.home_calls += 1
            if st.fail_home:
                self._json(500, {"error": {"message": "mock failure"}})
                return
            with st.lock:
                cover = st.cover_url
            payload = {
                "contents": {
                    "singleColumnBrowseResultsRenderer": {
                        "tabs": [
                            {
                                "tabRenderer": {
                                    "content": {
                                        "sectionListRenderer": {
                                            "contents": [
                                                {
                                                    "musicCarouselShelfRenderer": {
                                                        "header": {
                                                            "musicCarouselShelfBasicHeaderRenderer": {
                                                                "title": {
                                                                    "runs": [
                                                                        {"text": "Listen together"}
                                                                    ]
                                                                }
                                                            }
                                                        },
                                                        "contents": [
                                                            item_renderer(
                                                                VIDEO_LIVE,
                                                                "Live Station",
                                                                "Artist L • 104 watching",
                                                            )
                                                        ],
                                                    }
                                                },
                                                {
                                                    "musicCarouselShelfRenderer": {
                                                        "header": {
                                                            "musicCarouselShelfBasicHeaderRenderer": {
                                                                "title": {
                                                                    "runs": [
                                                                        {"text": "Song mixes"}
                                                                    ]
                                                                }
                                                            }
                                                        },
                                                        "contents": [
                                                            item_renderer(
                                                                VIDEO_ALPHA,
                                                                "Alpha Song",
                                                                "Artist A · 3:00",
                                                                TOKEN_ALPHA,
                                                                cover,
                                                            ),
                                                            item_renderer(
                                                                VIDEO_BETA,
                                                                "Beta Song",
                                                                "Artist B · 2:30",
                                                                TOKEN_BETA,
                                                            ),
                                                        ],
                                                    }
                                                }
                                            ],
                                            "continuations": [
                                                {
                                                    "nextContinuationData": {
                                                        "continuation": "CONT_TOKEN_1"
                                                    }
                                                }
                                            ],
                                        }
                                    }
                                }
                            }
                        ]
                    }
                }
            }
            self._json(200, payload)
            return
        if parsed.path.startswith("/youtubei/v1/search"):
            query = body.get("query", "")
            with st.lock:
                st.search_calls.append(query)
            if st.fail_search:
                self._json(503, {"error": {"message": "search down"}})
                return
            payload = {
                "contents": {
                    "searchResultsRenderer": {
                        "tabs": [
                            {
                                "tabRenderer": {
                                    "content": {
                                        "sectionListRenderer": {
                                            "contents": [
                                                {
                                                    "musicShelfRenderer": {
                                                        "contents": [
                                                            item_renderer(
                                                                VIDEO_SEARCH,
                                                                "Delta Result",
                                                                "Artist D · 4:00",
                                                                None,
                                                            ),
                                                            item_renderer(
                                                                VIDEO_LIVE,
                                                                "Live Station",
                                                                "Artist L · 104 watching",
                                                                None,
                                                            )
                                                        ]
                                                    }
                                                }
                                            ]
                                        }
                                    }
                                }
                            }
                        ]
                    }
                }
            }
            self._json(200, payload)
            return
        if parsed.path.startswith("/youtubei/v1/like/dislike"):
            vid = body.get("target", {}).get("videoId", "")
            with st.lock:
                st.dislikes.append(vid)
            if st.fail_feedback:
                self._json(503, {"error": {"message": "feedback down"}})
                return
            self._json(200, {"responseContext": {}})
            return
        if parsed.path.startswith("/youtubei/v1/like/removelike"):
            self._json(200, {"responseContext": {}})
            return
        if parsed.path.startswith("/youtubei/v1/feedback"):
            tokens = body.get("feedbackTokens", [])
            with st.lock:
                st.feedback_tokens.extend(tokens)
            if st.fail_feedback:
                self._json(503, {"error": {"message": "feedback down"}})
                return
            self._json(200, {"responseContext": {}})
            return
        self._json(404, {"error": {"message": "not found"}})


def start_mock():
    state = MockState()
    handler = type("BoundMockHandler", (MockHandler,), {"state": state})
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    port = server.server_address[1]
    state.cover_url = f"http://127.0.0.1:{port}/cover/alpha.png"
    return server, state, f"http://127.0.0.1:{port}"


def make_fake_firefox_home(base: Path):
    profile = base / "snap/firefox/common/.mozilla/firefox/test.default-release"
    profile.mkdir(parents=True, exist_ok=True)
    db = profile / "cookies.sqlite"
    con = sqlite3.connect(db)
    con.execute(
        "CREATE TABLE moz_cookies (id INTEGER PRIMARY KEY, host TEXT, path TEXT, name TEXT, value TEXT, expiry INTEGER, isSecure INTEGER, originAttributes TEXT)"
    )
    con.execute("PRAGMA user_version = 17")
    expiry = int(time.time() * 1000) + 365 * 24 * 3600 * 1000
    for name, value in [
        ("__Secure-3PAPISID", COOKIE_SECRET),
        ("SAPISID", COOKIE_SECRET),
        ("LOGIN_INFO", "mock-login"),
    ]:
        con.execute(
            "INSERT INTO moz_cookies(host, path, name, value, expiry, isSecure, originAttributes) VALUES (?,?,?,?,?,?,?)",
            (".youtube.com", "/", name, value, expiry, 1, ""),
        )
    con.commit()
    con.close()
    return base


def make_fake_ytdlp(base: Path, fixture: Path):
    log = base / "fake-ytdlp.jsonl"
    script = base / "fake-yt-dlp"
    script.write_text(
        "#!/usr/bin/env python3\n"
        "import json, os, shutil, sys\n"
        f"LOG = {str(log)!r}\n"
        f"FIXTURE = {str(fixture)!r}\n"
        "args = sys.argv[1:]\n"
        "out = args[args.index('-o') + 1] if '-o' in args else ''\n"
        "path = out.replace('%(ext)s', 'm4a')\n"
        "os.makedirs(os.path.dirname(path), exist_ok=True)\n"
        "shutil.copyfile(FIXTURE, path)\n"
        "with open(LOG, 'a') as fh: fh.write(json.dumps(args) + '\\n')\n"
    )
    script.chmod(0o755)
    return script, log


def make_fixture(base: Path):
    fixture = base / "fixture.m4a"
    subprocess.run(
        [
            FFMPEG,
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.8",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            str(fixture),
        ],
        check=True,
    )
    assert fixture.stat().st_size > 0
    return fixture


class Server:
    def __init__(self, base: Path, yt_base: str, fake_ytdlp: Path, fake_home: Path, name="main", extra=None, dev_auth=True):
        self.base = base / name
        self.base.mkdir(parents=True, exist_ok=True)
        self.port = self._free_port()
        self.origin = f"http://localhost:{self.port}"
        self.state_dir = self.base / "state"
        self.data_dir = self.base / "data"
        self.log_path = self.base / "server.log"
        self.log = open(self.log_path, "w")
        args = [
            BIN,
            "--bind",
            f"127.0.0.1:{self.port}",
            "--origin",
            self.origin,
            "--rp-id",
            "localhost",
            "--allowed-host",
            f"localhost:{self.port}",
            "--allowed-host",
            f"127.0.0.1:{self.port}",
            "--insecure-cookie",
            "--state-dir",
            str(self.state_dir),
            "--data-dir",
            str(self.data_dir),
            "--firefox-home",
            str(fake_home),
            "--yt-base-url",
            yt_base,
            "--yt-dlp",
            str(fake_ytdlp),
            "--ffmpeg",
            FFMPEG,
            "--deno",
            DENO,
            "--static-dir",
            str(ROOT / "web/dist"),
            "--cache-max-gb",
            "1",
            "--auth-limit-per-min",
            "200",
            "--auth-limit-per-hour",
            "1000",
        ]
        if dev_auth:
            args.append("--dev-auth")
        if extra:
            args.extend(extra)
        self.proc = subprocess.Popen(args, stdout=self.log, stderr=subprocess.STDOUT)
        for _ in range(150):
            if self.proc.poll() is not None:
                raise RuntimeError(
                    "music-app exited early:\n" + self.log_path.read_text()
                )
            try:
                requests.get(self.origin + "/api/auth/config", timeout=0.2)
                break
            except Exception:
                time.sleep(0.1)
        else:
            raise RuntimeError("music-app did not start")
        self.session = requests.Session()
        self.csrf = ""
        self.token = (self.state_dir / "dev-token").read_text().strip() if dev_auth else ""

    @staticmethod
    def _free_port():
        import socket

        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
        s.close()
        return port

    def close(self):
        self.proc.terminate()
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        self.log.close()

    def login(self):
        r = self.session.post(
            self.origin + "/api/login",
            json={"token": self.token},
            headers={"Origin": self.origin},
        )
        assert r.status_code == 200, (r.status_code, r.text)
        self.csrf = r.json()["csrf"]

    def post(self, path, body=None, headers=None, csrf=True):
        h = {"Origin": self.origin}
        if csrf:
            h["X-CSRF-Token"] = self.csrf
        if headers:
            h.update(headers)
        return self.session.post(self.origin + path, json=body or {}, headers=h)

    def get(self, path, headers=None):
        return self.session.get(self.origin + path, headers=headers or {})

    def delete(self, path):
        return self.session.delete(
            self.origin + path,
            headers={"Origin": self.origin, "X-CSRF-Token": self.csrf},
        )


def check(condition, message):
    if not condition:
        raise AssertionError(message)
    print("PASS", message)


def main():
    base = Path(tempfile.mkdtemp(prefix="music-app-it-", dir="/tmp/opencode"))
    mock_server = None
    server = None
    try:
        fixture = make_fixture(base)
        fake_home = make_fake_firefox_home(base)
        fake_ytdlp, ytdlp_log = make_fake_ytdlp(base, fixture)
        mock_server, mock, yt_base = start_mock()
        server = Server(base, yt_base, fake_ytdlp, fake_home)
        origin = server.origin

        # --- unauthenticated / guard basics ---
        r = server.get("/api/home")
        check(r.status_code == 401, "unauthenticated /api/home is 401")
        r = server.get("/api/shuffle")
        check(r.status_code == 401, "unauthenticated /api/shuffle is 401")
        r = server.get("/api/playlists")
        check(r.status_code == 401, "unauthenticated /api/playlists is 401")
        r = requests.get(origin + "/", headers={"Host": "evil.example"})
        check(r.status_code == 421, "wrong Host is 421")
        r = requests.post(origin + "/api/login", json={"token": "x"}, headers={"Origin": "https://evil.example"})
        check(r.status_code == 403, "wrong Origin on POST is 403")
        r = server.get("/")
        check(r.status_code == 200 and "music" in r.text, "static index served")
        csp = r.headers.get("Content-Security-Policy", "")
        check("default-src 'none'" in csp and "wasm-unsafe-eval" in csp, "strict CSP served")
        check("no-store" in r.headers.get("Cache-Control", ""), "HTML is no-store")
        r = server.get("/music_web_bg.wasm")
        check(r.status_code == 200 and r.headers.get("Cache-Control") == "no-cache", "WASM served with no-cache")
        r = server.get("/api/me")
        check(r.status_code == 401, "/api/me is 401 before login")

        # --- login / CSRF ---
        server.login()
        r = server.get("/api/me")
        check(r.status_code == 200 and r.json().get("csrf") == server.csrf, "/api/me returns csrf")
        r = server.post("/api/feedback", {"video_id": VIDEO_BETA, "mode": "dislike"}, csrf=False)
        check(r.status_code == 403, "mutating request without CSRF is 403")
        r = server.post("/api/feedback", {"video_id": VIDEO_BETA, "mode": "dislike"}, headers={"X-CSRF-Token": "wrong"})
        check(r.status_code == 403, "mutating request with wrong CSRF is 403")

        # --- home + continuation + cache ---
        r = server.get("/api/home")
        check(r.status_code == 200, f"home 200 ({r.status_code}: {r.text[:120]})")
        data = r.json()
        sections = data["sections"]
        titles = [it["title"] for sec in sections for it in sec["items"]]
        check(
            "Alpha Song" in titles and "Beta Song" in titles and "Gamma Song" in titles,
            "home parsed sections, items and continuation",
        )
        check("Listen together" not in [sec["title"] for sec in sections],
              "live stations shelf excluded from home")
        check(VIDEO_LIVE not in [it["video_id"] for sec in sections for it in sec["items"]],
              "live station row excluded from home")
        alpha = next(it for sec in sections for it in sec["items"] if it["video_id"] == VIDEO_ALPHA)
        check(alpha.get("feedback_token") == TOKEN_ALPHA, "home item carries feedback token")
        check(any(m == "GET" and p == "/" for m, p in mock.requests), "mock recorded bootstrap GET")
        check(mock.home_calls == 1, "home upstream called once (including continuation)")
        check(mock.bad_auth == 0, "upstream always received valid SAPISIDHASH and cookie")
        r = server.get("/api/home")
        check(r.status_code == 200 and r.json().get("cached") is True, "second home request served from cache")
        check(mock.home_calls == 1, "cache avoided upstream call")
        r = server.get("/api/home?refresh=1")
        check(r.status_code == 200 and r.json().get("cached") is False, "refresh hits upstream")
        check(mock.home_calls == 2, "refresh incremented upstream calls")

        # stale fallback
        mock.fail_home = True
        r = server.get("/api/home?refresh=1")
        mock.fail_home = False
        check(r.status_code == 200, "failed refresh returns cached home")
        j = r.json()
        check(j.get("stale") is True and "warning" in j, "failed refresh marks stale and warns")
        check(len([it for sec in j["sections"] for it in sec["items"]]) >= 3, "stale home still has cached items")

        # --- shuffle suggestions ---
        calls_before = mock.home_calls
        r = server.get("/api/shuffle?count=2&refresh=1&exclude=AAAAAAAAAAA,BBBBBBBBBBB")
        check(r.status_code == 200, f"shuffle 200 ({r.status_code}: {r.text[:120]})")
        j = r.json()
        check(len(j["items"]) == 2 and j["items"][0]["video_id"] == VIDEO_GAMMA, "shuffle prioritizes unseen suggestions")
        check(
            all(it["video_id"] in {VIDEO_ALPHA, VIDEO_BETA, VIDEO_GAMMA} for it in j["items"]),
            "shuffle items come from home suggestions",
        )
        check(j.get("refreshed") is True and mock.home_calls == calls_before + 1, "shuffle refresh hits YouTube home")
        calls_before = mock.home_calls
        r = server.get("/api/shuffle?count=1")
        check(r.status_code == 200 and len(r.json()["items"]) == 1, "shuffle uses cached home when fresh")
        check(mock.home_calls == calls_before, "fresh shuffle cache skips upstream")
        mock.fail_home = True
        r = server.get("/api/shuffle?count=1&refresh=1")
        mock.fail_home = False
        check(r.status_code == 200 and r.json().get("warning") and len(r.json()["items"]) == 1, "shuffle falls back to cached suggestions")

        # --- search + cache ---
        r = server.get("/api/search?q=mock%20song")
        check(r.status_code == 200, f"search 200 ({r.status_code}: {r.text[:120]})")
        items = r.json()["items"]
        check(len(items) == 1 and items[0]["video_id"] == VIDEO_SEARCH, "search parsed result and skipped live station")
        check(mock.search_calls == ["mock song"], "search reached upstream with query")
        r = server.get("/api/search?q=mock%20song")
        check(r.status_code == 200 and r.json().get("cached") is True, "search served from cache")
        check(len(mock.search_calls) == 1, "cached search skipped upstream")
        r = server.get("/api/search?q=")
        check(r.status_code == 400 and r.json()["error"] == "invalid_query", "empty search rejected")
        mock.fail_search = True
        r = server.get("/api/search?q=mock%20song&refresh=1")
        mock.fail_search = False
        check(r.status_code == 200 and r.json().get("stale") is True, "search falls back to cache when upstream fails")

        # --- cover cache + SSRF ---
        cover_url = mock.cover_url
        r = server.get("/api/cover", headers={}) if False else server.get(
            "/api/cover?url=" + requests.utils.quote(cover_url, safe="")
        )
        check(r.status_code == 200 and r.headers.get("Content-Type") == "image/png", "cover fetched")
        check(r.content == PNG_1X1, "cover bytes preserved")
        r = server.get("/api/cover?url=" + requests.utils.quote(cover_url, safe=""))
        check(r.status_code == 200 and mock.cover_hits == 1, "cover second request served from cache")
        r = server.get("/api/cover?url=" + requests.utils.quote("https://evil.example/x.png", safe=""))
        check(r.status_code == 400 and r.json()["error"] == "invalid_url", "cover SSRF host rejected")
        check(
            not any(p.startswith("/cover/evil") for _, p in mock.requests),
            "no request made for rejected cover host",
        )

        # --- audio prepare / cache / range ---
        r = server.post(f"/api/tracks/{VIDEO_ALPHA}/prepare", {"title": "Alpha Song", "artist": "Artist A"})
        check(r.status_code == 200, f"prepare accepted ({r.status_code}: {r.text[:120]})")
        status = ""
        for _ in range(60):
            r = server.get(f"/api/tracks/{VIDEO_ALPHA}/status")
            status = r.json()["status"]
            if status in ("ready", "error"):
                break
            time.sleep(0.15)
        check(status == "ready", f"track prepared (status={status}, body={r.text[:120]})")
        args = json.loads(ytdlp_log.read_text().splitlines()[0])
        check("--cookies-from-browser" in args and "firefox" in args, "yt-dlp used Firefox cookies")
        check(f"deno:{DENO}" in args, "yt-dlp got Deno runtime")
        check("ejs:github" in args, "yt-dlp enabled EJS remote component")
        check("bestaudio[ext=m4a]/bestaudio" in args, "yt-dlp requested bestaudio/m4a")
        fixture_bytes = fixture.read_bytes()
        r = server.get(f"/api/audio/{VIDEO_ALPHA}", headers={"Range": "bytes=0-9"})
        check(r.status_code == 206, f"range request 206 ({r.status_code})")
        check(r.headers.get("Content-Range") == f"bytes 0-9/{len(fixture_bytes)}", "Content-Range exact")
        check(r.headers.get("Accept-Ranges") == "bytes", "Accept-Ranges bytes")
        check(r.content == fixture_bytes[:10], "range bytes exact")
        r = server.get(f"/api/audio/{VIDEO_ALPHA}")
        check(r.status_code == 200 and r.content == fixture_bytes, "full audio streamed")
        r = server.get(f"/api/audio/{VIDEO_ALPHA}", headers={"Range": "bytes=999999-"})
        check(r.status_code == 416, "unsatisfiable range 416")
        r = server.get("/api/audio/notanid")
        check(r.status_code == 400, "invalid video id rejected")
        r = server.get(f"/api/audio/{VIDEO_BETA}")
        check(r.status_code == 404, "uncached audio is 404")

        # --- feedback: dislike, not interested, remote failure ---
        r = server.post("/api/feedback", {"video_id": VIDEO_BETA, "mode": "dislike", "title": "Beta Song", "subtitle": "Artist B"})
        check(r.status_code == 200 and r.json().get("remote") is True, "dislike sent to YouTube")
        check(VIDEO_BETA in mock.dislikes, "mock recorded like/dislike")
        r = server.get("/api/hidden")
        check(r.status_code == 200 and any(x["video_id"] == VIDEO_BETA for x in r.json()["items"]), "disliked track hidden locally")
        r = server.get("/api/home?refresh=1")
        check(VIDEO_BETA not in [it["video_id"] for sec in r.json()["sections"] for it in sec["items"]], "hidden track filtered from home")
        r = server.get("/api/shuffle?refresh=1&count=50")
        shuffle_ids = [it["video_id"] for it in r.json()["items"]]
        check(VIDEO_BETA not in shuffle_ids and set(shuffle_ids) <= {VIDEO_ALPHA, VIDEO_GAMMA}, "hidden track filtered from shuffle")
        r = server.get("/api/search?q=mock%20song&refresh=1")
        check(r.status_code == 200, "search refresh still works")

        r = server.post("/api/feedback", {"video_id": VIDEO_ALPHA, "mode": "dont_recommend", "feedback_token": TOKEN_ALPHA, "title": "Alpha Song", "subtitle": "Artist A"})
        check(r.status_code == 200 and r.json().get("remote") is True, "not-interested feedback sent")
        check(TOKEN_ALPHA in mock.feedback_tokens, "mock recorded feedbackToken")
        check(VIDEO_ALPHA not in mock.dislikes, "not-interested used feedback endpoint, not dislike")

        r = server.post("/api/feedback", {"video_id": VIDEO_SEARCH, "mode": "dont_recommend", "title": "Delta Result", "subtitle": "Artist D"})
        check(r.status_code == 200, "not-interested without token accepted")
        check(VIDEO_SEARCH in mock.dislikes, "missing token falls back to like/dislike")

        mock.fail_feedback = True
        r = server.post("/api/feedback", {"video_id": VIDEO_EXTRA, "mode": "dislike", "title": "Extra", "subtitle": "X"})
        mock.fail_feedback = False
        check(r.status_code == 200 and r.json().get("remote") is False and r.json().get("warning"), "remote failure still hides locally with warning")
        r = server.get("/api/hidden")
        hidden_ids = [x["video_id"] for x in r.json()["items"]]
        check({VIDEO_ALPHA, VIDEO_BETA, VIDEO_SEARCH, VIDEO_EXTRA} <= set(hidden_ids), "all hidden rows stored")

        # unhide
        r = server.delete(f"/api/hidden/{VIDEO_BETA}")
        check(r.status_code == 200, "hidden restore works")
        r = server.get("/api/hidden")
        check(VIDEO_BETA not in [x["video_id"] for x in r.json()["items"]], "restored track removed from hidden")
        r = server.get("/api/home?refresh=1")
        check(VIDEO_BETA in [it["video_id"] for sec in r.json()["sections"] for it in sec["items"]], "restored track returns to home")

        # --- playlists ---
        r = server.post("/api/playlists", {"name": "  Road Trip  "})
        check(r.status_code == 200, f"playlist create 200 ({r.status_code}: {r.text[:120]})")
        playlist_id = r.json()["playlist"]["id"]
        check(r.json()["playlist"]["name"] == "Road Trip", "playlist name trimmed")
        r = server.post("/api/playlists", {"name": "road trip"})
        check(r.status_code == 409 and r.json()["error"] == "playlist_exists", "duplicate playlist name rejected")
        r = server.post("/api/playlists", {"name": "   "})
        check(r.status_code == 400 and r.json()["error"] == "invalid_name", "empty playlist name rejected")
        r = server.post("/api/playlists", {"name": "No CSRF"}, csrf=False)
        check(r.status_code == 403, "playlist mutation requires CSRF")
        r = server.get("/api/playlists")
        check(r.status_code == 200 and any(p["id"] == playlist_id and p["track_count"] == 0 for p in r.json()["playlists"]), "playlist list shows new playlist")
        item = {
            "video_id": VIDEO_ALPHA,
            "title": "Alpha Song",
            "subtitle": "Artist A",
            "thumbnail": mock.cover_url,
            "feedback_token": TOKEN_ALPHA,
        }
        r = server.post(f"/api/playlists/{playlist_id}/items", item)
        check(r.status_code == 200 and r.json()["added"] is True, "add track to playlist")
        r = server.post(f"/api/playlists/{playlist_id}/items", item)
        check(r.status_code == 200 and r.json()["added"] is False, "duplicate playlist item is idempotent")
        r = server.post(
            f"/api/playlists/{playlist_id}/items",
            {"video_id": VIDEO_BETA, "title": "Beta Song", "subtitle": "Artist B"},
        )
        check(r.status_code == 200 and r.json()["added"] is True, "add second track to playlist")
        r = server.get(f"/api/playlists/{playlist_id}")
        detail = r.json()
        check(r.status_code == 200 and detail["name"] == "Road Trip", "playlist detail fetched")
        check([it["video_id"] for it in detail["items"]] == [VIDEO_ALPHA, VIDEO_BETA], "playlist preserves insertion order")
        check(detail["items"][0]["thumbnail"] == mock.cover_url, "playlist item metadata stored")
        r = server.post("/api/playlists/999999/items", item)
        check(r.status_code == 404 and r.json()["error"] == "playlist_not_found", "add to missing playlist is 404")
        r = server.delete(f"/api/playlists/{playlist_id}/items/{VIDEO_ALPHA}")
        check(r.status_code == 200, "remove playlist item")
        r = server.delete(f"/api/playlists/{playlist_id}/items/{VIDEO_ALPHA}")
        check(r.status_code == 404 and r.json()["error"] == "playlist_item_not_found", "removing missing item is 404")
        r = server.get(f"/api/playlists/{playlist_id}")
        check([it["video_id"] for it in r.json()["items"]] == [VIDEO_BETA], "playlist item removed")
        r = server.delete(f"/api/playlists/{playlist_id}")
        check(r.status_code == 200, "delete playlist")
        r = server.get(f"/api/playlists/{playlist_id}")
        check(r.status_code == 404 and r.json()["error"] == "playlist_not_found", "deleted playlist is gone")

        # --- cache stats and clear ---
        r = server.get("/api/cache")
        check(r.status_code == 200 and r.json()["audio_count"] == 1 and r.json()["audio_bytes"] > 0, "cache stats report audio")
        r = server.delete("/api/cache/audio")
        check(r.status_code == 200 and r.json()["bytes_freed"] > 0, "clear audio cache reports freed bytes")
        r = server.get(f"/api/audio/{VIDEO_ALPHA}")
        check(r.status_code == 404, "audio gone after clear")
        r = server.get("/api/cache")
        check(r.json()["audio_count"] == 0, "cache stats empty after clear")

        # --- signed-out fresh instance ---
        mock.signed_out = True
        server2 = Server(base, yt_base, fake_ytdlp, fake_home, name="signedout")
        try:
            server2.login()
            r = server2.get("/api/home")
            check(r.status_code == 503 and r.json()["error"] == "yt_not_signed_in", "signed-out Firefox returns yt_not_signed_in")
        finally:
            server2.close()
        mock.signed_out = False

        # --- Netscape cookies.txt source (headless setup without Firefox) ---
        cookies_file = base / "cookies.txt"
        cookies_file.write_text(
            "# Netscape HTTP Cookie File\n"
            f"#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t{int(time.time()) + 86400 * 365}\t"
            f"__Secure-3PAPISID\t{COOKIE_SECRET}\n"
        )
        empty_home = base / "empty-home"
        empty_home.mkdir()
        server3 = Server(
            base, yt_base, fake_ytdlp, empty_home, name="cookiefile",
            extra=["--cookies-file", str(cookies_file)],
        )
        try:
            server3.login()
            r = server3.get("/api/home")
            check(r.status_code == 200, f"cookies.txt source returns home ({r.status_code})")
            r = server3.post(f"/api/tracks/{VIDEO_ALPHA}/prepare", {"title": "Alpha", "artist": "A"})
            for _ in range(60):
                if server3.get(f"/api/tracks/{VIDEO_ALPHA}/status").json()["status"] == "ready":
                    break
                time.sleep(0.15)
            args = json.loads(ytdlp_log.read_text().splitlines()[-1])
            check("--cookies" in args and str(cookies_file) in args, "yt-dlp used --cookies file")
            check("--cookies-from-browser" not in args, "cookie file mode does not read browser DB")
        finally:
            server3.close()

        # CLI check-cookies (no values printed)
        r = subprocess.run(
            [BIN, "--cookies-file", str(cookies_file), "check-cookies"],
            capture_output=True,
            text=True,
        )
        check(r.returncode == 0 and "OK:" in r.stdout and COOKIE_SECRET not in r.stdout, "CLI check-cookies accepts cookies.txt")
        r = subprocess.run(
            [BIN, "--cookies-file", str(base / "missing-cookies.txt"), "check-cookies"],
            capture_output=True,
            text=True,
        )
        check(r.returncode == 1 and "MISSING:" in r.stdout, "CLI check-cookies reports missing file")

        # --- no secrets in logs or audit ---
        csrf_value = server.csrf
        server.close()
        server = None
        log_text = server_log(base)
        for secret in [COOKIE_SECRET, TOKEN_ALPHA, TOKEN_BETA, csrf_value]:
            check(secret not in log_text, f"secret-like value not in server logs ({secret[:6]}…)")
        audit = (base / "main/state/audit.log").read_text()
        check(COOKIE_SECRET not in audit and TOKEN_ALPHA not in audit, "no cookies/tokens in audit log")
        check("request" in (base / "main/server.log").read_text(), "request metadata logged")

        # --- CLI subcommands on temp state ---
        cli_state = base / "cli-state"
        r = subprocess.run(
            [BIN, "enroll-code", "--state-dir", str(cli_state)],
            capture_output=True,
            text=True,
        )
        check(r.returncode == 0 and "Enrolment code" in r.stdout, "CLI enroll-code works")
        mode = stat.S_IMODE((cli_state / "enroll.json").stat().st_mode)
        check(mode == 0o600, "enroll.json is 0600")
        r = subprocess.run(
            [BIN, "list-passkeys", "--state-dir", str(cli_state)],
            capture_output=True,
            text=True,
        )
        check(r.returncode == 0 and "No passkeys" in r.stdout, "CLI list-passkeys works")
        r = subprocess.run(
            [BIN, "revoke-all-sessions", "--state-dir", str(cli_state)],
            capture_output=True,
            text=True,
        )
        check(r.returncode == 0 and "Revocation epoch is now 1" in r.stdout, "CLI revoke-all-sessions works")

        print("\nALL INTEGRATION TESTS PASSED")
    finally:
        if server:
            server.close()
        if mock_server:
            mock_server.shutdown()
        shutil.rmtree(base, ignore_errors=True)


def server_log(base):
    text = ""
    for path in (base / "main/server.log", base / "main/state/audit.log"):
        if path.exists():
            text += path.read_text()
    if (base / "signedout/state/audit.log").exists():
        text += (base / "signedout/state/audit.log").read_text()
    return text


if __name__ == "__main__":
    try:
        main()
    except AssertionError as exc:
        print("FAIL:", exc)
        sys.exit(1)
