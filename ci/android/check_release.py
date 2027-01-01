"""Fails if a release APK carries anything that only a debug build may have.

The test-only peer address, the test-only file list, and their class must not be
in any file of the APK. Usage: check_release.py <apk>
"""

import sys
import zipfile

# The class itself, by its dex type descriptor. The plugin's reflective lookup mentions the
# name as plain text, which is harmless: with the class absent, the lookup finds nothing.
DEBUG_CLASS = b"Llocal/beside/desktop/DebugPeer;"
BANNED = [b"beside_peer", b"beside_pick", DEBUG_CLASS]


def main(path, expect_debug=False):
    problems = []
    with zipfile.ZipFile(path) as apk:
        names = apk.namelist()
        found = False
        for name in names:
            data = apk.read(name)
            for needle in BANNED:
                if needle in data:
                    if expect_debug:
                        found = found or needle == DEBUG_CLASS
                        continue
                    problems.append(f"{name} contains {needle.decode()}")
        manifest = apk.read("AndroidManifest.xml")
        if b"debuggable" in manifest and not expect_debug:
            problems.append("AndroidManifest.xml mentions debuggable")
        if expect_debug and not found:
            problems.append("the debug build has no DebugPeer class")
    if problems:
        print("\n".join(problems))
        sys.exit(1)
    print(f"release check passed for {len(names)} files")


if __name__ == "__main__":
    main(sys.argv[1], expect_debug="--expect-debug" in sys.argv)
