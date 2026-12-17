#!/usr/bin/env python3
"""Browser smoke test for the Rust/WASM frontend with a mock upstream.

Run with the Playwright venv:
  ~/.local/share/pipx/venvs/playwright/bin/python tests/browser_smoke.py
"""
import os
import shutil
import sys
import tempfile
import time
from pathlib import Path

from playwright.sync_api import sync_playwright

sys.path.insert(0, str(Path(__file__).resolve().parent))
# The Playwright pipx venv is minimal; it is the same Python 3.12 as the
# system interpreter, which provides `requests` for the shared test helpers.
sys.path.append("/usr/lib/python3/dist-packages")
import integration as it  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


def check(cond, msg):
    if not cond:
        raise AssertionError(msg)
    print("PASS", msg)


def main():
    base = Path(tempfile.mkdtemp(prefix="music-app-browser-", dir="/tmp/opencode"))
    mock_server = None
    server = None
    try:
        fixture = it.make_fixture(base)
        fake_home = it.make_fake_firefox_home(base)
        fake_ytdlp, _log = it.make_fake_ytdlp(base, fixture)
        mock_server, mock, yt_base = it.start_mock()
        server = it.Server(base, yt_base, fake_ytdlp, fake_home, name="browser")
        origin = server.origin

        console_errors = []
        page_errors = []
        requests_seen = []

        def on_console(msg):
            if msg.type != "error":
                return
            # The initial signed-out session probe is a deliberate 401 and
            # Chromium logs every failed fetch as a console error.
            location = (msg.location or {}).get("url", "")
            if "401" in msg.text and location.endswith("/api/me"):
                return
            console_errors.append(msg.text)

        with sync_playwright() as p:
            browser = p.chromium.launch(
                headless=True, args=["--autoplay-policy=no-user-gesture-required"]
            )
            context = browser.new_context(viewport={"width": 390, "height": 844})
            page = context.new_page()
            page.on("console", on_console)
            page.on("pageerror", lambda err: page_errors.append(str(err)))
            page.on(
                "request",
                lambda req: requests_seen.append(req.url)
                if not req.url.startswith(origin) and not req.url.startswith("data:")
                else None,
            )

            response = page.goto(origin + "/", wait_until="domcontentloaded")
            check(response.status == 200, "page loads 200")
            csp = response.headers.get("content-security-policy", "")
            check("wasm-unsafe-eval" in csp and "default-src 'none'" in csp, "CSP header on HTML")
            page.wait_for_selector("body[data-ready='1']", timeout=10000)
            page.wait_for_function(
                "() => !document.getElementById('setup-block').classList.contains('hidden')",
                timeout=10000,
            )
            check(page.locator("#screen-login:not(.hidden)").count() == 1, "login screen shown when signed out")
            check(page.locator("#setup-block:not(.hidden)").count() == 1, "first-time setup shown when no passkeys")
            check(page.locator("#dev-block:not(.hidden)").count() == 1, "dev login shown on loopback dev-auth")

            page.fill("#dev-token", server.token)
            page.click("#btn-dev")
            page.wait_for_selector("#screen-app:not(.hidden)", timeout=10000)
            page.wait_for_selector("#home-sections .track-row", timeout=10000)
            rows = page.locator("#home-sections .track-row")
            check(rows.count() >= 3, f"home renders recommended rows ({rows.count()})")
            titles = page.locator("#home-sections .track-title").all_text_contents()
            check("Alpha Song" in titles and "Beta Song" in titles and "Gamma Song" in titles, "home titles rendered")
            cover_src = page.locator(".track-row[data-video-id='AAAAAAAAAAA'] img.cover").get_attribute("src")
            check(cover_src is not None and cover_src.startswith("/api/cover?url="), "cover proxied through app")
            page.wait_for_function(
                """() => { const i = document.querySelector(".track-row[data-video-id='AAAAAAAAAAA'] img.cover"); return i && i.complete && i.naturalWidth > 0; }""",
                timeout=10000,
            )
            check(True, "cover image loaded from cache")

            # Search
            page.click("#tab-search")
            page.wait_for_selector("#view-search:not(.hidden)")
            page.fill("#search-input", "mock song")
            page.click("#search-form button[type=submit]")
            page.wait_for_selector("#search-results .track-row", timeout=10000)
            check(
                page.locator("#search-results .track-title").first.text_content() == "Delta Result",
                "search result rendered",
            )
            check(mock.search_calls == ["mock song"], "search reached mock upstream")

            # Playback flow
            page.click("#tab-home")
            page.wait_for_selector("#view-home:not(.hidden)")
            page.click(".track-row[data-video-id='AAAAAAAAAAA'] button[aria-label='Play']")
            page.wait_for_selector("#player:not(.hidden)", timeout=5000)
            page.wait_for_function(
                """() => { const a = document.getElementById('audio'); return a.src && a.src.indexOf('/api/audio/AAAAAAAAAAA') >= 0; }""",
                timeout=15000,
            )
            check(True, "audio element pointed at /api/audio/AAAAAAAAAAA")
            page.wait_for_function(
                """() => document.getElementById('audio').readyState >= 1 && document.getElementById('audio').duration > 0""",
                timeout=10000,
            )
            check(True, "audio metadata loaded (valid M4A)")
            status_text = page.locator("#player-status").text_content() or ""
            if "tap ▶" in status_text.lower():
                page.click("#btn-play")
                page.wait_for_timeout(500)
            page.wait_for_function(
                "() => !document.getElementById('audio').paused && document.getElementById('audio').currentTime > 0",
                timeout=10000,
            )
            check(True, "audio plays in browser")

            # Playlists: create, add a track, play looping
            page.click("#tab-playlists")
            page.wait_for_selector("#view-playlists:not(.hidden)")
            page.fill("#new-playlist-name", "Favorites")
            page.click("#new-playlist-form button[type=submit]")
            page.wait_for_selector("#playlists-list .list-row", timeout=10000)
            check("Favorites" in page.locator("#playlists-list").inner_text(), "playlist created in UI")

            page.click("#tab-home")
            page.wait_for_selector("#view-home:not(.hidden)")
            page.click(".track-row[data-video-id='CCCCCCCCCCC'] button[aria-label='Add to playlist']")
            page.wait_for_selector("#panel-playlist-add:not(.hidden)", timeout=10000)
            check("Gamma Song" in page.locator("#playlist-add-track").inner_text(), "add overlay shows track title")
            page.locator("#playlist-choices button", has_text="Favorites").click()
            page.wait_for_function(
                "() => document.getElementById('panel-playlist-add').classList.contains('hidden')",
                timeout=10000,
            )
            check("Favorites" in (page.locator("#toast").text_content() or ""), "toast confirms add to playlist")

            page.click("#tab-playlists")
            page.wait_for_selector("#playlists-list .list-row", timeout=10000)
            page.locator("#playlists-list .list-row", has_text="Favorites").locator("button", has_text="Open").click()
            page.wait_for_selector("#playlist-detail:not(.hidden)", timeout=10000)
            check("Favorites" in (page.locator("#playlist-title").text_content() or ""), "playlist detail opens")
            check("Gamma Song" in page.locator("#playlist-tracks").inner_text(), "playlist detail lists selected track")
            page.click("#btn-playlist-play")
            page.wait_for_function(
                "() => { const a = document.getElementById('audio'); return a.src && a.src.indexOf('/api/audio/CCCCCCCCCCC') >= 0; }",
                timeout=15000,
            )
            page.wait_for_function(
                "() => (document.getElementById('player-status').textContent || '').includes('Looping playlist: Favorites')",
                timeout=10000,
            )
            check(True, "playlist play shows looping status")
            # Fixture is ~0.8s; a single-item normal queue would end and pause.
            page.wait_for_timeout(1500)
            page.wait_for_function(
                "() => { const a = document.getElementById('audio'); return !a.paused && a.src.indexOf('/api/audio/CCCCCCCCCCC') >= 0 && a.currentTime > 0; }",
                timeout=5000,
            )
            check(True, "playlist loops continuously")

            # Shuffle mode: loads random suggestions and keeps playing
            page.click("#tab-home")
            page.wait_for_selector("#view-home:not(.hidden)")
            calls_before = mock.home_calls
            page.click("#btn-shuffle")
            page.wait_for_function(
                "() => { const a = document.getElementById('audio'); return a.src && a.src.indexOf('/api/audio/') >= 0; }",
                timeout=15000,
            )
            page.wait_for_function(
                "() => (document.getElementById('player-status').textContent || '').includes('Shuffle suggestions')",
                timeout=10000,
            )
            check(mock.home_calls > calls_before, "shuffle refreshed suggestions from mock upstream")
            check(True, "shuffle mode plays random suggestions")
            for _ in range(4):
                page.click("#btn-next")
                page.wait_for_timeout(450)
            page.wait_for_function(
                "() => { const a = document.getElementById('audio'); return !a.paused && a.src.indexOf('/api/audio/') >= 0; }",
                timeout=15000,
            )
            check(True, "shuffle keeps playing across batches")

            # Dislike removes the row and reaches YouTube
            page.click(".track-row[data-video-id='BBBBBBBBBBB'] button[aria-label='Dislike']")
            page.wait_for_function(
                "() => !document.querySelector(\".track-row[data-video-id='BBBBBBBBBBB']\")",
                timeout=10000,
            )
            check(it.VIDEO_BETA in mock.dislikes, "dislike action sent to mock upstream")
            page.wait_for_timeout(200)
            check(page.locator("#toast").text_content() is not None and "hidden" in (page.locator("#toast").text_content() or "").lower(), "toast shown after hiding")

            # Not interested (feedback token)
            page.click(".track-row[data-video-id='AAAAAAAAAAA'] button[aria-label='Not interested']")
            page.wait_for_function(
                "() => !document.querySelector(\".track-row[data-video-id='AAAAAAAAAAA']\")",
                timeout=10000,
            )
            check(it.TOKEN_ALPHA in mock.feedback_tokens, "not-interested sent feedback token")
            check(it.VIDEO_ALPHA not in mock.dislikes, "not-interested did not use dislike endpoint")

            # Hidden tab restore
            page.click("#tab-hidden")
            page.wait_for_selector("#hidden-list .list-row", timeout=10000)
            hidden_text = page.locator("#hidden-list").inner_text()
            check("Beta Song" in hidden_text and "Alpha Song" in hidden_text, "hidden list shows both tracks")
            page.locator("#hidden-list .list-row", has_text="Beta Song").locator("button").click()
            page.wait_for_function(
                "() => !document.getElementById('hidden-list').innerText.includes('Beta Song')",
                timeout=10000,
            )
            check(True, "restore removes track from hidden list")

            # Settings panel
            page.click("#btn-settings")
            page.wait_for_selector("#panel-settings:not(.hidden)")
            page.wait_for_function(
                "() => document.getElementById('cache-stats').textContent.includes('tracks')",
                timeout=10000,
            )
            cache_text = page.locator("#cache-stats").text_content()
            check("tracks" in (cache_text or "") and "0 tracks" not in (cache_text or ""), f"cache stats shown ({cache_text})")
            check(page.locator("#passkey-list").count() == 1, "passkey list rendered")
            page.click("#btn-settings-close")
            page.wait_for_function(
                "() => document.getElementById('panel-settings').classList.contains('hidden')",
                timeout=10000,
            )

            # Logout returns to login
            page.click("#btn-settings")
            page.wait_for_selector("#panel-settings:not(.hidden)")
            page.click("#btn-logout")
            page.wait_for_selector("#screen-login:not(.hidden)", timeout=10000)
            check(True, "logout returns to login screen")

            browser.close()

        third_party = [u for u in requests_seen if not u.startswith(origin)]
        check(not third_party, f"no third-party requests ({third_party[:3]})")
        check(not page_errors, f"no page errors ({page_errors[:3]})")
        check(not console_errors, f"no console errors ({console_errors[:3]})")
        print("\nALL BROWSER SMOKE TESTS PASSED")
    finally:
        if server:
            server.close()
        if mock_server:
            mock_server.shutdown()
        shutil.rmtree(base, ignore_errors=True)


if __name__ == "__main__":
    try:
        main()
    except AssertionError as exc:
        print("FAIL:", exc)
        sys.exit(1)
