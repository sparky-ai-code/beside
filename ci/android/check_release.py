"""Fails if a release APK carries anything that only a debug build may have.

The test-only peer address, the test-only file list, and their class must not be
in any file of the APK. Usage: check_release.py <apk>
"""

import sys
import zipfile

BANNED = [b"beside_peer", b"beside_pick", b"local/beside/desktop/DebugPeer", b"DebugPeer"]


def main(path):
    problems = []
    with zipfile.ZipFile(path) as apk:
        names = apk.namelist()
        for name in names:
            data = apk.read(name)
            for needle in BANNED:
                if needle in data:
                    problems.append(f"{name} contains {needle.decode()}")
        manifest = apk.read("AndroidManifest.xml")
        if b"debuggable" in manifest:
            problems.append("AndroidManifest.xml mentions debuggable")
    if problems:
        print("\n".join(problems))
        sys.exit(1)
    print(f"release check passed for {len(names)} files")


if __name__ == "__main__":
    main(sys.argv[1])
