"""End-to-end test of the Android app against a real desktop peer (beside-peer).

Runs on the CI runner against an emulator with the debug build installed. The peer is
the same Rust code as the desktop app, run without a window. The emulator blocks
network broadcasts, so the app is pointed at the peer with a launch extra that only
debug builds read (see DebugPeer.kt), and the files to send are named the same way.

Usage: e2e.py --serial emulator-5554 --apk beside-debug.apk --peer beside-peer --out DIR
"""

import argparse
import hashlib
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import traceback

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, ".."))
sys.path.insert(0, HERE)

from cdp import WebView, adb  # noqa: E402
from harness import Peer, check_same  # noqa: E402

PKG = "local.beside.desktop"
ACT = f"{PKG}/.MainActivity"
PORT = 48800
BIG = 300 * 1024 * 1024
DEVICE_FILES = f"/data/user/0/{PKG}/files/beside-test"
SAVED_ON_PHONE = "/storage/emulated/0/Download/Beside"


class Run:
    def __init__(self, serial, peer, out, work):
        self.serial = serial
        self.peer = peer
        self.out = out
        self.work = work
        self.web = None
        self.shots = 0
        self.peer_extra = f"{peer.id}|10.0.2.2:{PORT}|{peer.name}"

    # ---------------------------------------------------------------- device

    def shell(self, *command, check=True):
        # adb joins its arguments into one string for the device's shell, so quote each one.
        return adb(self.serial, "shell", shlex.join(command), check=check).stdout.decode(errors="replace")

    def shot(self, name):
        self.shots += 1
        path = os.path.join(self.out, f"{self.shots:02d}-{name}.png")
        with open(path, "wb") as handle:
            handle.write(subprocess.run(["adb", "-s", self.serial, "exec-out", "screencap", "-p"], check=True, capture_output=True).stdout)

    def set_pick(self, paths):
        """Names the files the next picker request returns, in a file the debug build reads."""
        local = os.path.join(self.work, "pick.txt")
        with open(local, "w", encoding="utf-8") as handle:
            handle.write(",".join(paths))
        adb(self.serial, "push", local, "/data/local/tmp/pick.txt")
        self.shell("run-as", PKG, "mkdir", "-p", "files/beside-test")
        self.shell("run-as", PKG, "cp", "/data/local/tmp/pick.txt", "files/beside-test/pick.txt")

    def launch(self, pick=None):
        """Brings the app forward. Every launch carries the peer extra; a pick list is written when given."""
        if pick is not None:
            self.set_pick(pick.split(","))
        # The peer extra contains '|', which the device's shell would otherwise split.
        self.shell("am", "start", "-n", ACT, "--es", "beside_peer", self.peer_extra)

    def screen(self):
        if self.web is None:
            self.web = WebView(self.serial, PKG)
            self.web.connect()
        return self.web

    def friend_screen(self):
        """Opens the friend's screen unless it is already showing."""
        web = self.screen()
        if "Send files" not in web.text():
            web.tap_friend("Desk")
        web.wait_text("Send files")

    def push_test_file(self, name, size):
        local = os.path.join(self.work, name)
        with open(local, "wb") as handle:
            remaining = size
            while remaining:
                chunk = os.urandom(min(remaining, 8 * 1024 * 1024))
                handle.write(chunk)
                remaining -= len(chunk)
        remote = f"/data/local/tmp/{name}"
        adb(self.serial, "push", local, remote)
        self.shell("run-as", PKG, "mkdir", "-p", "files/beside-test")
        self.shell("run-as", PKG, "cp", remote, f"files/beside-test/{name}")
        return local, f"{DEVICE_FILES}/{name}"

    def phone_sha(self, relative):
        line = self.shell("sha256sum", f"{SAVED_ON_PHONE}/{relative}").strip()
        return line.split()[0]

    def phone_remove(self, relative):
        self.shell("rm", "-f", f"{SAVED_ON_PHONE}/{relative}", check=False)

    # ---------------------------------------------------------------- steps

    def pair(self):
        web = self.screen()
        web.wait_text("Desk", 90)
        web.tap_friend("Desk")
        web.tap_button("Connect")
        code = ""
        for _ in range(120):
            code = web.code()
            if re.fullmatch(r"\d{3} \d{3}", code):
                break
            time.sleep(0.5)
        assert re.fullmatch(r"\d{3} \d{3}", code), f"no code on the phone: {web.text()}"
        asked = self.peer.wait_for(r"pairing code=(\d{3} \d{3}) stage=asking incoming=true", 60)
        assert asked.group(1) == code, f"codes differ: phone {code}, peer {asked.group(1)}"
        self.shot("codes-match")
        self.peer.send("pair yes")
        web.wait_text("Codes match", 60)
        web.tap_button("Codes match")
        self.peer.wait_for(r"SESSION \w+ connected=true", 60)
        web.wait_text("Connected", 60)
        self.shot("connected")

    def send_from_phone(self, picks, button="Send files"):
        """Sends from the phone and accepts on the peer. Returns the peer's saved paths, by name."""
        mark = self.peer.mark()
        self.launch(pick=",".join(picks))
        self.friend_screen()
        self.web.tap_button(button)
        offer = self.peer.wait_for(r"XFER (\w{16}) Asking incoming=true", 60, after=mark)
        transfer = offer.group(1)
        self.peer.send(f"answer {transfer} yes")
        done = self.peer.wait_for(rf"RECEIVED {transfer} (.*)", 900, after=mark)
        return done.group(1).split("|")

    def verify_received(self, saved, originals):
        """originals: {relative path: local file}. Matches saved files by their trailing path."""
        for relative, original in originals.items():
            parts = relative.split("/")
            match = next((s for s in saved if os.path.normpath(s).endswith(os.path.normpath(os.path.join(*parts)))), None)
            assert match, f"{relative} was not saved; saved: {saved}"
            check_same(original, match)

    def one_from_phone(self):
        local, device = self.push_test_file("one.bin", 2 * 1024 * 1024)
        saved = self.send_from_phone([device])
        self.verify_received(saved, {"one.bin": local})
        self.shot("sent-one")

    def files_from_phone(self):
        small = []
        for index in range(3):
            local, _ = self.push_test_file(f"small-{index}.bin", 2 * 1024 * 1024 + index)
            small.append(local)
        self.shot("before-send")
        saved = self.send_from_phone([f"{DEVICE_FILES}/small-{i}.bin" for i in range(3)])
        self.verify_received(saved, {os.path.basename(p): p for p in small})
        self.shot("sent-three")

    def folder_from_phone(self):
        root = os.path.join(self.work, "t3-folder")
        os.makedirs(os.path.join(root, "nested", "deeper"), exist_ok=True)
        originals = {}
        for relative in ["one.txt", "nested/two.bin", "nested/deeper/three.dat"]:
            path = os.path.join(root, *relative.split("/"))
            with open(path, "wb") as handle:
                handle.write(os.urandom(300 * 1024))
            originals[f"t3-folder/{relative}"] = path
        folder_on_device = f"{DEVICE_FILES}/t3-folder"
        adb(self.serial, "push", root, "/data/local/tmp/t3-folder")
        self.shell("run-as", PKG, "cp", "-r", "/data/local/tmp/t3-folder", "files/beside-test/")
        saved = self.send_from_phone([folder_on_device], button="Send a folder")
        self.verify_received(saved, originals)
        self.shot("sent-folder")

    def file_to_phone(self, name="from-peer.bin", size=5 * 1024 * 1024):
        local = os.path.join(self.work, name)
        with open(local, "wb") as handle:
            handle.write(os.urandom(size))
        mark = self.peer.mark()
        self.peer.send(f"send {local}")
        web = self.screen()
        web.wait_text("wants to send you", 60)
        self.shot("offer-from-peer")
        web.tap_button("Accept")
        web.wait_text("Received", 120)
        self.peer.wait_for(rf"XFER \w{{16}} Done incoming=false", 120, after=mark)
        assert self.phone_sha(name) == self._sha(local), f"{name} on the phone differs"
        self.phone_remove(name)
        self.shot("received-from-peer")

    def _sha(self, path):
        digest = hashlib.sha256()
        with open(path, "rb") as handle:
            for block in iter(lambda: handle.read(1 << 20), b""):
                digest.update(block)
        return digest.hexdigest()

    def decline_from_peer(self):
        local = os.path.join(self.work, "declined.bin")
        with open(local, "wb") as handle:
            handle.write(os.urandom(1024 * 1024))
        mark = self.peer.mark()
        self.peer.send(f"send {local}")
        web = self.screen()
        web.wait_text("wants to send you", 60)
        web.tap_button("Decline")
        self.peer.wait_for(r"XFER \w{16} Declined incoming=false", 60, after=mark)
        self.shot("declined")

    def cancel_from_phone(self, big):
        mark = self.peer.mark()
        self.launch(pick=big)
        self.friend_screen()
        self.web.tap_button("Send files")
        offer = self.peer.wait_for(r"XFER (\w{16}) Asking incoming=true", 60, after=mark)
        self.peer.send(f"answer {offer.group(1)} yes")
        self.web.wait_text(" of ", 60)
        self.shot("sending-big")
        self.web.tap_button("Cancel")
        self.peer.wait_for(r"XFER \w{16} Cancelled incoming=true", 60, after=mark)
        self.web.wait_text("Cancelled", 60)
        self.shot("cancelled")

    def drop_and_resume(self, big, local):
        mark = self.peer.mark()
        self.launch(pick=big)
        self.friend_screen()
        self.web.tap_button("Send files")
        offer = self.peer.wait_for(r"XFER (\w{16}) Asking incoming=true", 60, after=mark)
        transfer = offer.group(1)
        self.peer.send(f"answer {transfer} yes")
        self.web.wait_text(" of ", 60)
        self.peer.send("drop")
        self.peer.wait_for(rf"XFER {transfer} Interrupted incoming=true", 60, after=mark)
        self.web.wait_text("Paused", 60)
        self.shot("paused")
        self.web.tap_button("Connect")
        done = self.peer.wait_for(rf"RECEIVED {transfer} (.*)", 900, after=mark)
        path = done.group(1).split("|")[0]
        check_same(local, path)
        self.web.wait_text("Sent", 120)
        self.shot("resumed")
        os.remove(path)

    def leave_mid_transfer(self, big, local):
        mark = self.peer.mark()
        self.launch(pick=big)
        self.friend_screen()
        self.web.tap_button("Send files")
        offer = self.peer.wait_for(r"XFER (\w{16}) Asking incoming=true", 60, after=mark)
        transfer = offer.group(1)
        self.peer.send(f"answer {transfer} yes")
        self.web.wait_text(" of ", 60)
        self.shell("input", "keyevent", "KEYCODE_HOME")
        notes = self.shell("dumpsys", "notification", "--noredact", check=False)
        with open(os.path.join(self.out, "notifications-while-away.txt"), "w") as handle:
            handle.write(notes)
        assert "transfers" in notes and PKG in notes, "no transfer notification while the app was in the background"
        done = self.peer.wait_for(rf"RECEIVED {transfer} (.*)", 900, after=mark)
        check_same(local, done.group(1).split("|")[0])
        os.remove(done.group(1).split("|")[0])
        self.launch()
        self.web.wait_text("Sent", 120)
        self.shot("back-in-app")

    def relaunch_remembered(self):
        self.shell("am", "force-stop", PKG)
        self.web = None
        mark = self.peer.mark()
        self.launch()
        web = self.screen()
        web.wait_text("Desk", 90)
        web.tap_friend("Desk")
        web.tap_button("Connect")
        web.wait_text("Connected", 90)
        assert web.code() == "", "a remembered friend should not need a code"
        self.peer.wait_for(r"SESSION \w+ connected=true", 60, after=mark)
        assert not any("pairing code=" in line for line in self.peer.lines[mark:]), "the peer asked for a code again"
        self.shot("remembered")


def check_logs(serial, out):
    """Saves logcat, and fails if the app crashed: a Java crash of the app, or a Rust panic."""
    logcat = subprocess.run(["adb", "-s", serial, "logcat", "-d", "-v", "time"], capture_output=True).stdout.decode(errors="replace")
    with open(os.path.join(out, "logcat.txt"), "w", encoding="utf-8") as handle:
        handle.write(logcat)
    lines = logcat.splitlines()
    crashes = []
    for index, line in enumerate(lines):
        if "FATAL EXCEPTION" in line and any(PKG in later for later in lines[index:index + 8]):
            crashes.append(line)
        if "panicked at" in line:
            crashes.append(line)
    assert not crashes, f"the app crashed: {crashes[:3]}"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--serial", required=True)
    parser.add_argument("--apk", required=True)
    parser.add_argument("--peer", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--quick", action="store_true", help="pair, one file each way, no crash (the required check)")
    args = parser.parse_args()
    os.makedirs(args.out, exist_ok=True)
    work = tempfile.mkdtemp(prefix="beside-e2e-")
    peer = Peer(args.peer, work, PORT, "Desk")
    run = Run(args.serial, peer, args.out, work)
    steps = []
    try:
        adb(args.serial, "install", "-r", "-g", args.apk)
        for permission in (
            "android.permission.POST_NOTIFICATIONS",
            "android.permission.NEARBY_WIFI_DEVICES",
            "android.permission.WRITE_EXTERNAL_STORAGE",
        ):
            adb(args.serial, "shell", "pm", "grant", PKG, permission, check=False)
        run.launch()
        run.shot("launched")
        steps.append(("pair", run.pair))
        if args.quick:
            steps.append(("phone sends one file", run.one_from_phone))
            steps.append(("peer sends a file to the phone", run.file_to_phone))
            for name, step in steps:
                print(f"STEP {name}", flush=True)
                step()
            print("QUICK CHECK PASSED", flush=True)
            return
        steps.append(("phone sends one file", run.files_from_phone))
        steps.append(("phone sends a folder", run.folder_from_phone))
        steps.append(("peer sends a file to the phone", run.file_to_phone))
        steps.append(("peer's file is declined", run.decline_from_peer))
        big = run.push_test_file("big.bin", BIG)
        steps.append(("phone cancels a transfer", lambda: run.cancel_from_phone(big[1])))
        steps.append(("dropped connection resumes", lambda: run.drop_and_resume(big[1], big[0])))
        steps.append(("app leaves mid-transfer", lambda: run.leave_mid_transfer(big[1], big[0])))
        steps.append(("relaunch remembers the friend", run.relaunch_remembered))
        for name, step in steps:
            print(f"STEP {name}", flush=True)
            step()
        print("ALL STEPS PASSED", flush=True)
    except BaseException:
        traceback.print_exc()
        try:
            run.shot("failure")
        except Exception:
            pass
        raise
    finally:
        check_logs(args.serial, args.out)
        peer_text = "\n".join(peer.lines)
        with open(os.path.join(args.out, "peer-output.txt"), "w", encoding="utf-8") as handle:
            handle.write(peer_text)
        if run.web is not None:
            run.web.close()
        peer.stop()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
