#!/usr/bin/env python3
"""Interactive browser login that captures Phenikaa credentials automatically.

Opens a Playwright-driven Chromium window at the student portal. The user signs
in manually; the session bootstrap (userId + tokenJWT) is captured passively by
watching network traffic, mirroring exactly what a logged-in browser receives.
Credentials are never printed and only ever written to a 0600 JSON file.
"""

from __future__ import annotations

import json
import os
import sys
import time
from pathlib import Path
from typing import Any, Callable

import base64
import re

PORTAL_BASE_URL = "https://qldtbeta.phenikaa-uni.edu.vn"
BOOTSTRAP_KEY = "AzzS"
_BOOTSTRAP = re.compile(r"""AXYZCLRVN\s*=\s*\(\)\s*=>\s*["']([^"']+)["']""")


def _xor_b64_decode(encoded: str, key: str) -> str:
    raw = base64.b64decode(encoded)
    text = raw.decode("utf-8")
    chars = []
    for i, ch in enumerate(text):
        chars.append(chr(ord(ch) ^ ord(key[i % len(key)])))
    return "".join(chars)


def parse_bootstrap_html(html: str) -> dict[str, Any]:
    match = _BOOTSTRAP.search(html)
    if not match:
        raise ValueError("bootstrap marker not found")
    decoded = _xor_b64_decode(match.group(1), BOOTSTRAP_KEY)
    value = json.loads(decoded)
    if not isinstance(value, dict) or not value.get("userId") or not value.get("tokenJWT"):
        raise ValueError("bootstrap missing credentials")
    return value

PORTAL_CALENDAR_URL = PORTAL_BASE_URL + "/congsinhvien/index.aspx#lichhoc"
DEFAULT_PROFILE_DIR = ".browser-profile"
DEFAULT_AUTH_JSON = ".auth.json"
DEFAULT_TIMEOUT = 300
_MARKER = "AXYZCLRVN"


def session_from_response(url: str, body: str) -> dict[str, Any] | None:
    """Extract a session from an HTML response containing the bootstrap blob."""
    if _MARKER not in body:
        return None
    try:
        return parse_bootstrap_html(body)
    except ValueError:
        return None


def token_from_authorization(value: str | None) -> str | None:
    """Return the raw JWT from an Authorization header value, or None."""
    if value and value.startswith("Bearer ") and len(value) > 7:
        return value[7:].strip()
    return None


USER_ID_SCRIPT = "window.edu?.system?.userId || null"


class LoginTimeout(RuntimeError):
    """Raised when the sign-in was not completed within the allotted time."""


def login_flow(
    profile_dir: Path | str = DEFAULT_PROFILE_DIR,
    *,
    timeout: float = DEFAULT_TIMEOUT,
    portal_url: str = PORTAL_CALENDAR_URL,
    headless: bool = False,
    progress: Callable[[str], None] = lambda message: print(message, file=sys.stderr, flush=True),
) -> dict[str, Any]:
    """Open the portal, wait for manual sign-in, and capture userId + tokenJWT.

    The persistent profile keeps cookies between runs, so subsequent calls skip
    the sign-in while the portal session remains valid.
    """
    try:
        from playwright.sync_api import sync_playwright
    except ImportError as error:  # pragma: no cover - environment dependent
        raise RuntimeError(
            "playwright is required for --browser-login; install it with "
            "`pip install playwright` then `playwright install chromium`"
        ) from error

    session: dict[str, Any] = {}

    def merge_candidate(candidate: Any) -> None:
        if isinstance(candidate, dict):
            for key in ("userId", "tokenJWT"):
                value = candidate.get(key)
                if value:
                    session[key] = str(value)

    with sync_playwright() as playwright:
        context = playwright.chromium.launch_persistent_context(
            str(Path(profile_dir).expanduser()),
            headless=headless,
            viewport={"width": 1280, "height": 860},
        )
        page = context.pages[0] if context.pages else context.new_page()

        def on_response(response: Any) -> None:
            try:
                if _MARKER not in (response.url or ""):
                    content_type = response.headers.get("content-type", "")
                    if "html" not in content_type:
                        return
                body = response.text()
            except Exception:
                return
            merge_candidate(session_from_response(response.url, body))

        def on_request(request: Any) -> None:
            try:
                url = request.url or ""
                if "/sinhvienapi3/" not in url:
                    return
                token = token_from_authorization(request.header_value("authorization"))
            except Exception:
                return
            if token:
                session["tokenJWT"] = token

        page.on("response", on_response)
        page.on("request", on_request)
        progress(f"Opening {portal_url} — sign in and wait for the calendar to load.")
        try:
            page.goto(portal_url, wait_until="domcontentloaded", timeout=60_000)
        except Exception:
            progress("Navigation warning: continuing; complete sign-in in the open window.")

        deadline = time.monotonic() + timeout
        while set(session) != {"userId", "tokenJWT"}:
            page.wait_for_timeout(1_000)
            if time.monotonic() > deadline:
                context.close()
                raise LoginTimeout(
                    "timed out waiting for sign-in; run the command again and finish "
                    "signing in before the timeout expires"
                )
            try:
                merge_candidate({"userId": page.evaluate(USER_ID_SCRIPT)})
            except Exception:
                pass
            if "userId" not in session:
                try:
                    merge_candidate(session_from_response(portal_url, page.content()))
                except Exception:
                    pass

        auth_cookie = None
        for c in context.cookies():
            if c.get("name") == ".Auth" and "qldtbeta" in c.get("domain", ""):
                auth_cookie = c.get("value")
                break
        context.close()
    progress("Sign-in captured.")
    result = {"userId": session["userId"], "tokenJWT": session["tokenJWT"]}
    if auth_cookie:
        result["authCookie"] = auth_cookie
    return result


def save_auth_json(session: dict[str, Any], path: Path | str = DEFAULT_AUTH_JSON) -> Path:
    """Write credentials to a 0600 JSON file without exposing them in output."""
    destination = Path(path).expanduser()
    data = {"userId": session["userId"], "tokenJWT": session["tokenJWT"]}
    if session.get("authCookie"):
        data["authCookie"] = session["authCookie"]
    payload = json.dumps(data, ensure_ascii=False, indent=2)
    handle = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(handle, "w", encoding="utf-8") as stream:
        stream.write(payload + "\n")
    return destination


_SPECIAL_KEYS = {
    "Backspace": 8,
    "Tab": 9,
    "Enter": 13,
    "Escape": 27,
    "Delete": 46,
    "ArrowLeft": 37,
    "ArrowUp": 38,
    "ArrowRight": 39,
    "ArrowDown": 40,
}


def _dispatch_cdp_event(cdp: Any, event: dict[str, Any]) -> None:
    kind = event.get("type")
    if kind == "click":
        x = max(0.0, min(float(event.get("x", 0)), 10000.0))
        y = max(0.0, min(float(event.get("y", 0)), 10000.0))
        for action in ("mousePressed", "mouseReleased"):
            cdp.send("Input.dispatchMouseEvent", {
                "type": action, "x": x, "y": y, "button": "left", "clickCount": 1,
            })
    elif kind == "char":
        key = str(event.get("key") or "")
        if len(key) == 1:
            cdp.send("Input.dispatchKeyEvent", {"type": "keyDown", "text": key})
            cdp.send("Input.dispatchKeyEvent", {"type": "keyUp", "key": key})
    elif kind == "special":
        key = str(event.get("key") or "")
        if key in _SPECIAL_KEYS:
            code = _SPECIAL_KEYS[key]
            for action in ("keyDown", "keyUp"):
                payload: dict[str, Any] = {
                    "type": action, "key": key, "code": key,
                    "windowsVirtualKeyCode": code, "nativeVirtualKeyCode": code,
                }
                if key == "Enter" and action == "keyDown":
                    payload["text"] = "\r"
                    payload["unmodifiedText"] = "\r"
                cdp.send("Input.dispatchKeyEvent", payload)
    elif kind == "insert":
        text = str(event.get("text") or "")[:512]
        if text:
            cdp.send("Input.insertText", {"text": text})


def stream_stdio_flow(
    profile_dir: Path | str = DEFAULT_PROFILE_DIR,
    *,
    timeout: float = DEFAULT_TIMEOUT,
    portal_url: str = PORTAL_CALENDAR_URL,
) -> dict[str, Any]:
    import queue
    import threading
    from playwright.sync_api import sync_playwright

    events: queue.Queue[dict[str, Any]] = queue.Queue(maxsize=256)

    def read_stdin() -> None:
        for line in sys.stdin:
            line = line.strip()
            if not line:
                continue
            try:
                ev = json.loads(line)
                if isinstance(ev, dict):
                    events.put_nowait(ev)
            except Exception:
                pass

    threading.Thread(target=read_stdin, daemon=True).start()
    session: dict[str, Any] = {}

    def merge_candidate(candidate: Any) -> None:
        if isinstance(candidate, dict):
            for key in ("userId", "tokenJWT"):
                value = candidate.get(key)
                if value:
                    session[key] = str(value)

    with sync_playwright() as playwright:
        context = playwright.chromium.launch_persistent_context(
            str(Path(profile_dir).expanduser()),
            headless=True,
            viewport={"width": 1280, "height": 860},
            args=[
                "--no-sandbox",
                "--disable-blink-features=AutomationControlled",
                "--disable-infobars",
            ],
        )
        page = context.pages[0] if context.pages else context.new_page()
        cdp = context.new_cdp_session(page)

        def on_frame(params: dict[str, Any]) -> None:
            data = params.get("data") or ""
            sid = params.get("sessionId")
            if data:
                sys.stdout.write(json.dumps({"frame": data}) + "\n")
                sys.stdout.flush()
            if sid is not None:
                try:
                    cdp.send("Page.screencastFrameAck", {"sessionId": sid})
                except Exception:
                    pass

        def on_response(response: Any) -> None:
            try:
                if _MARKER not in (response.url or "") and "html" not in response.headers.get("content-type", ""):
                    return
                merge_candidate(session_from_response(response.url, response.text()))
            except Exception:
                pass

        def on_request(request: Any) -> None:
            try:
                if "/sinhvienapi3/" in (request.url or ""):
                    tok = token_from_authorization(request.header_value("authorization"))
                    if tok:
                        session["tokenJWT"] = tok
            except Exception:
                pass

        cdp.on("Page.screencastFrame", on_frame)
        cdp.send("Page.startScreencast", {
            "format": "jpeg", "quality": 70, "maxWidth": 1280, "maxHeight": 860, "everyNthFrame": 1,
        })
        page.on("response", on_response)
        page.on("request", on_request)
        try:
            page.goto(portal_url, wait_until="domcontentloaded", timeout=60_000)
        except Exception:
            pass

        deadline = time.monotonic() + timeout
        while set(session) != {"userId", "tokenJWT"}:
            if time.monotonic() > deadline:
                context.close()
                raise LoginTimeout("timed out waiting for sign-in")
            while not events.empty():
                try:
                    _dispatch_cdp_event(cdp, events.get_nowait())
                except Exception:
                    pass
            page.wait_for_timeout(100)
            try:
                merge_candidate({"userId": page.evaluate(USER_ID_SCRIPT)})
            except Exception:
                pass

        result = {"userId": session["userId"], "tokenJWT": session["tokenJWT"]}
        context.close()
    sys.stdout.write(json.dumps({"captured": result}) + "\n")
    sys.stdout.flush()
    return result


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser()
    parser.add_argument("--profile", default=DEFAULT_PROFILE_DIR)
    parser.add_argument("--out", default=DEFAULT_AUTH_JSON)
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT)
    parser.add_argument("--headless", action="store_true")
    parser.add_argument("--stream-stdio", action="store_true")
    args = parser.parse_args()
    if args.stream_stdio:
        save_auth_json(
            stream_stdio_flow(args.profile, timeout=args.timeout),
            args.out,
        )
    else:
        saved = save_auth_json(
            login_flow(args.profile, timeout=args.timeout, headless=args.headless),
            args.out,
        )
        print(json.dumps({"saved": str(saved.resolve())}))
