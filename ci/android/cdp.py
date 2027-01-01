"""A small Chrome DevTools client for the Android WebView of a debug build.

The WebView's DevTools socket is forwarded to localhost, so the tests can read the
screen, press buttons and take screenshots the way a person would.
"""

import base64
import json
import subprocess
import time
import urllib.request

import websocket  # websocket-client, installed by the workflow


def adb(serial, *args, check=True):
    return subprocess.run(["adb", "-s", serial, *args], check=check, capture_output=True)


class WebView:
    def __init__(self, serial, package, local_port=9222):
        self.serial = serial
        self.package = package
        self.port = local_port
        self.socket = None
        self.ws = None
        self.next_id = 0
        self.blank_since = None

    def connect(self, timeout=180):
        """Attaches to the app's page. The page appears only once the WebView has loaded, so this keeps trying."""
        deadline = time.time() + timeout
        last = "no process yet"
        while time.time() < deadline:
            pid = adb(self.serial, "shell", "pidof", self.package, check=False).stdout.decode().strip()
            if pid:
                names = adb(self.serial, "shell", "cat", "/proc/net/unix", check=False).stdout.decode()
                target = f"webview_devtools_remote_{pid}"
                if target in names:
                    adb(self.serial, "forward", "--remove", f"tcp:{self.port}", check=False)
                    adb(self.serial, "forward", f"tcp:{self.port}", f"localabstract:{target}")
                    try:
                        pages = json.load(urllib.request.urlopen(f"http://127.0.0.1:{self.port}/json", timeout=10))
                    except OSError as problem:
                        pages = []
                        last = f"DevTools did not answer: {problem}"
                    # Prefer the app's own page (Tauri serves it from tauri.localhost) over splash or blank targets.
                    pages = [p for p in pages if p.get("webSocketDebuggerUrl") and p.get("type") == "page"]
                    own = [p for p in pages if "tauri" in p.get("url", "") or "localhost" in p.get("url", "")]
                    page = (own or [None])[0]
                    if page is not None:
                        self.ws = websocket.create_connection(page["webSocketDebuggerUrl"], timeout=30, suppress_origin=True)
                        print(f"attached to {page.get('url')}", flush=True)
                        return
                    last = f"no page yet: {[p.get('url') for p in pages]}"
                else:
                    last = "the WebView has no DevTools socket yet"
            time.sleep(1)
        raise AssertionError(f"the app's WebView never showed a page ({last})")

    def _call(self, method, params=None):
        self.next_id += 1
        request_id = self.next_id
        self.ws.send(json.dumps({"id": request_id, "method": method, "params": params or {}}))
        while True:
            message = json.loads(self.ws.recv())
            if message.get("id") == request_id:
                if "error" in message:
                    raise AssertionError(f"DevTools error: {message['error']}")
                return message.get("result", {})

    def eval(self, expression):
        result = self._call(
            "Runtime.evaluate",
            {"expression": expression, "returnByValue": True, "awaitPromise": True},
        )
        if "exceptionDetails" in result:
            raise AssertionError(f"script failed: {result['exceptionDetails']}")
        return result.get("result", {}).get("value")

    def text(self):
        """The visible text. If it stays empty for a few seconds, the attached page was probably replaced,
        so the driver attaches to the app's current page again."""
        try:
            value = self.eval("document.body ? document.body.innerText : ''") or ""
        except Exception:
            value = ""
        if value.strip():
            self.blank_since = None
            return value
        if self.blank_since is None:
            self.blank_since = time.time()
        elif time.time() - self.blank_since > 5:
            self.blank_since = None
            self.reconnect()
            value = self.eval("document.body ? document.body.innerText : ''") or ""
        return value

    def reconnect(self):
        if self.ws is not None:
            try:
                self.ws.close()
            except Exception:
                pass
            self.ws = None
        self.connect(timeout=60)

    def wait_text(self, words, timeout=60):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if words in self.text():
                return
            time.sleep(0.5)
        raise AssertionError(f"the screen never showed {words!r}; it shows:\n{self.text()}")

    def wait_gone(self, words, timeout=60):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if words not in self.text():
                return
            time.sleep(0.5)
        raise AssertionError(f"the screen still shows {words!r}")

    def tap_button(self, label, timeout=30):
        """Presses the button whose text is `label`. Waits for it to appear first."""
        expression = (
            "(() => { const want = %s; const b = [...document.querySelectorAll('button')]"
            ".find(x => x.innerText.trim() === want && !x.disabled); if (!b) return false; b.click(); return true; })()"
        ) % json.dumps(label)
        deadline = time.time() + timeout
        while time.time() < deadline:
            if self.eval(expression):
                return
            time.sleep(0.5)
        raise AssertionError(f"no button {label!r} on screen; it shows:\n{self.text()}")

    def tap_friend(self, name, timeout=60):
        expression = (
            "(() => { const b = [...document.querySelectorAll('[data-act=select]')]"
            ".find(x => x.innerText.includes(%s)); if (!b) return false; b.click(); return true; })()"
        ) % json.dumps(name)
        deadline = time.time() + timeout
        while time.time() < deadline:
            if self.eval(expression):
                return
            time.sleep(0.5)
        raise AssertionError(f"friend {name!r} never appeared; the screen shows:\n{self.text()}")

    def code(self):
        return (self.eval("(document.querySelector('.code') || {}).innerText") or "").strip()

    def screenshot(self, path):
        data = self._call("Page.captureScreenshot", {"format": "png"})["data"]
        with open(path, "wb") as handle:
            handle.write(base64.b64decode(data))

    def close(self):
        if self.ws is not None:
            self.ws.close()
