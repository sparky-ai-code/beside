"""Shared helpers for the CI tests: a desktop peer process, and a file-hash check.

Runs only on the CI runner. Nothing here is shipped with the app.
"""

import hashlib
import os
import queue
import re
import subprocess
import threading
import time


class Peer:
    """One `beside-peer` process. Commands go in on stdin; its event lines come out on stdout."""

    def __init__(self, binary, workdir, port, name):
        self.name = name
        self.dir = os.path.join(workdir, f"peer-{name}")
        self.downloads = os.path.join(self.dir, "downloads")
        os.makedirs(self.downloads, exist_ok=True)
        self.log = open(os.path.join(workdir, f"peer-{name}.log"), "w", encoding="utf-8")
        self.proc = subprocess.Popen(
            [binary, os.path.join(self.dir, "profile"), str(port), name, self.downloads],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
        )
        self.lines = []
        self.lock = threading.Lock()
        threading.Thread(target=self._read, daemon=True).start()
        self.id = self.wait_for(r"^ID ([0-9a-f]{64})$", 30).group(1)

    def _read(self):
        for line in self.proc.stdout:
            line = line.rstrip("\n")
            self.log.write(line + "\n")
            self.log.flush()
            with self.lock:
                self.lines.append(line)

    def send(self, line):
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()

    def mark(self):
        with self.lock:
            return len(self.lines)

    def wait_for(self, pattern, timeout=60, after=0):
        """Waits for a line matching `pattern`, looking only at lines after index `after`."""
        regex = re.compile(pattern)
        deadline = time.time() + timeout
        while True:
            with self.lock:
                for line in self.lines[after:]:
                    match = regex.search(line)
                    if match:
                        return match
            if self.proc.poll() is not None:
                raise AssertionError(f"peer {self.name} exited while waiting for {pattern!r}")
            if time.time() > deadline:
                raise AssertionError(f"peer {self.name}: timed out waiting for {pattern!r}")
            time.sleep(0.2)

    def stop(self):
        try:
            self.send("quit")
            self.proc.wait(timeout=10)
        except Exception:
            self.proc.kill()
        self.log.close()


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def check_same(original, received):
    """Fails the test unless both files exist and have the same SHA-256."""
    assert os.path.isfile(received), f"{received} was not saved"
    assert sha256(original) == sha256(received), f"{received} differs from {original}"
