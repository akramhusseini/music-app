#!/usr/bin/env python3
"""Real WebAuthn passkey browser test (CDP virtual authenticator, no --dev-auth).

Covers the Rust/WASM WebAuthn bridge end to end:
  CLI enroll-code -> first-time setup -> recovery code dialog -> home loads ->
  logout -> discoverable passkey login -> step-up -> add a second passkey ->
  delete a passkey -> last passkey cannot be deleted in UI.

Run with the Playwright venv:
  ~/.local/share/pipx/venvs/playwright/bin/python tests/browser_passkey.py
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from playwright.sync_api import sync_playwright

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.append("/usr/lib/python3/dist-packages")
import integration as it  # noqa: E402

RECOVERY_RE = re.compile(r"^[A-Z2-7]{5}(-[A-Z2-7]{5}){5}$")


def check(cond, msg):
    if not cond:
        raise AssertionError(msg)
    print("PASS", msg)


def enroll_code(state_dir):
    r = subprocess.run(
        [it.BIN, "enroll-code", "--state-dir", str(state_dir)],
        capture_output=True,
        text=True,
        check=True,
    )
    match = re.search(r"[A-Z2-7]{5}(?:-[A-Z2-7]{5}){3}", r.stdout)
    check(match is not None, "CLI printed enrolment code")
    return match.group(0)


def add_authenticator(cdp, transport="internal"):
    result = cdp.send(
        "WebAuthn.addVirtualAuthenticator",
        {
            "options": {
                "protocol": "ctap2",
                "transport": transport,
                "hasResidentKey": True,
                "hasUserVerification": True,
                "isUserVerified": True,
                "automaticPresenceSimulation": True,
            }
        },
    )
    return result["authenticatorId"]


def main():
    base = Path(tempfile.mkdtemp(prefix="music-app-passkey-", dir="/tmp/opencode"))
    mock_server = None
    server = None
    try:
        fixture = it.make_fixture(base)
        fake_home = it.make_fake_firefox_home(base)
        fake_ytdlp, _log = it.make_fake_ytdlp(base, fixture)
        mock_server, mock, yt_base = it.start_mock()
        server = it.Server(
            base,
            yt_base,
            fake_ytdlp,
            fake_home,
            name="passkey",
            dev_auth=False,
            extra=["--test-step-up-secs", "4"],
        )
        origin = server.origin

        console_errors = []
        page_errors = []

        def on_console(msg):
            if msg.type != "error":
                return
            text = msg.text
            # Expected deliberate errors: initial /api/me 401, step-up 403.
            if "status of 401" in text or "status of 403" in text:
                return
            console_errors.append(text)

        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True, args=["--autoplay-policy=no-user-gesture-required"])
            context = browser.new_context(**p.devices["iPhone 13"])
            page = context.new_page()
            page.on("console", on_console)
            page.on("pageerror", lambda err: page_errors.append(str(err)))

            cdp = context.new_cdp_session(page)
            cdp.send("WebAuthn.enable", {"enableUI": False})
            internal_id = add_authenticator(cdp, "internal")

            page.goto(origin + "/", wait_until="domcontentloaded")
            page.wait_for_selector("body[data-ready='1']", timeout=10000)
            page.wait_for_function(
                "() => !document.getElementById('setup-block').classList.contains('hidden')",
                timeout=10000,
            )
            check(page.locator("#btn-passkey").is_hidden(), "fresh install hides passkey login and offers setup")
            check(page.locator("#dev-block").is_hidden(), "dev login hidden without --dev-auth")

            code = enroll_code(server.state_dir)
            page.fill("#enrol-code", code)
            page.fill("#device-label", "iPhone")
            page.click("#btn-setup")
            page.wait_for_selector("#dialog-recovery:not(.hidden)", timeout=20000)
            recovery = (page.locator("#recovery-code-value").text_content() or "").strip()
            check(RECOVERY_RE.match(recovery) is not None, "recovery code shown once")
            page.click("#btn-saved-recovery")
            page.wait_for_selector("#screen-app:not(.hidden)", timeout=10000)
            page.wait_for_selector("#home-sections .track-row", timeout=10000)
            check(page.locator("#home-sections .track-row").count() >= 3, "enrolment logs in and loads home")

            creds = list((server.state_dir / "credentials.json").read_text().split('"id"'))
            check(len(creds) - 1 == 1, "one passkey persisted")
            check((server.state_dir / "recovery.json").exists(), "recovery hash persisted, not plaintext")
            check(recovery not in (server.state_dir / "recovery.json").read_text(), "plaintext recovery code not stored")

            # Logout, then discoverable passkey login.
            page.click("#btn-settings")
            page.wait_for_selector("#panel-settings:not(.hidden)")
            page.click("#btn-logout")
            page.wait_for_selector("#screen-login:not(.hidden)", timeout=10000)
            page.wait_for_function(
                "() => !document.getElementById('btn-passkey').classList.contains('hidden')",
                timeout=10000,
            )
            check(page.locator("#setup-block").is_hidden(), "setup hidden once a passkey exists")
            page.click("#btn-passkey")
            page.wait_for_selector("#screen-app:not(.hidden)", timeout=15000)
            page.wait_for_selector("#home-sections .track-row", timeout=10000)
            check(True, "discoverable passkey login works from Rust/WASM")

            # Step-up: after the 4 s window expires, adding a passkey first
            # returns step_up_required; the UI prompts with the existing
            # passkey and retries. With only the internal authenticator, the
            # retried registration is refused because that credential is
            # excluded, which still proves the step-up assertion happened.
            page.click("#btn-settings")
            page.wait_for_selector("#panel-settings:not(.hidden)")
            page.wait_for_function("() => document.getElementById('passkey-list').children.length === 1")
            time.sleep(4.3)
            page.fill("#add-passkey-label", "iPad")
            page.click("#btn-add-passkey")
            page.wait_for_function(
                "() => (document.getElementById('settings-error').textContent || '').length > 0",
                timeout=20000,
            )
            step_up_error = page.locator("#settings-error").text_content() or ""
            check("passkey" in step_up_error.lower() or "failed" in step_up_error.lower(), f"step-up re-assertion ran ({step_up_error})")
            audit_now = (server.state_dir / "audit.log").read_text()
            check(audit_now.count("event=login_ok") >= 3, "step-up produced a fresh passkey assertion")

            # Within the fresh step-up window, add a second (USB) authenticator
            # and enrol another passkey.
            second_id = add_authenticator(cdp, "usb")
            page.click("#btn-add-passkey")
            page.wait_for_function(
                "() => document.getElementById('passkey-list').children.length === 2",
                timeout=20000,
            )
            check(True, "second authenticator adds a passkey")
            labels = page.locator("#passkey-list .track-title").all_text_contents()
            check("iPhone" in labels and "iPad" in labels, "passkey labels listed")

            # Delete the second passkey (still within the step-up window),
            # then the last passkey has no Remove button.
            ipad = page.locator("#passkey-list .list-row", has_text="iPad")
            ipad.locator("button").click()
            page.wait_for_function(
                "() => document.getElementById('passkey-list').children.length === 1",
                timeout=20000,
            )
            check(True, "deleting a passkey works")
            remaining = page.locator("#passkey-list .list-row").count()
            remove_buttons = page.locator("#passkey-list button").count()
            check(remaining == 1 and remove_buttons == 0, "last passkey cannot be deleted in UI")

            # Logout-all is exempt from step-up and signs back out.
            page.click("#btn-logout-all")
            page.wait_for_selector("#screen-login:not(.hidden)", timeout=15000)
            check(True, "logout everywhere returns to login")

            browser.close()

        audit = (server.state_dir / "audit.log").read_text()
        check("register" in audit and "passkey_removed" in audit, "audit log recorded auth events")
        check(not page_errors, f"no page errors ({page_errors[:3]})")
        check(not console_errors, f"no unexpected console errors ({console_errors[:3]})")
        print("\nALL PASSKEY BROWSER TESTS PASSED")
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
