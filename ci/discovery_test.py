"""Two desktop peers on one network find each other by themselves, pair, and send a file.

Usage: discovery_test.py <beside-peer binary>
"""

import os
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Peer, check_same  # noqa: E402


def main(binary):
    work = tempfile.mkdtemp(prefix="beside-discovery-")
    alpha = Peer(binary, work, 48810, "Alpha")
    bravo = Peer(binary, work, 48811, "Bravo")
    try:
        # Nobody types an address or a code to find each other.
        alpha.wait_for(rf"PEER {bravo.id} Bravo nearby", 90)
        bravo.wait_for(rf"PEER {alpha.id} Alpha nearby", 90)
        print("discovery: both peers see each other", flush=True)

        alpha.send(f"connect {bravo.id}")
        shown_to_alpha = alpha.wait_for(r"pairing code=(\d{3} \d{3}) stage=waiting", 60)
        shown_to_bravo = bravo.wait_for(r"pairing code=(\d{3} \d{3}) stage=asking", 60)
        assert shown_to_alpha.group(1) == shown_to_bravo.group(1), "the two codes differ"
        bravo.send("pair yes")
        alpha.wait_for(r"stage=accepted", 60)
        alpha.send("pair yes")
        alpha.wait_for(r"SESSION \w+ connected=true", 60)
        bravo.wait_for(r"SESSION \w+ connected=true", 60)
        print("pairing: codes matched and both are connected", flush=True)

        payload = os.path.join(work, "hello.bin")
        with open(payload, "wb") as handle:
            handle.write(os.urandom(3 * 1024 * 1024))
        mark = bravo.mark()
        alpha.send(f"send {payload}")
        offer = bravo.wait_for(r"XFER (\w{16}) Asking incoming=true", 60, after=mark)
        bravo.send(f"answer {offer.group(1)} yes")
        done = bravo.wait_for(rf"RECEIVED {offer.group(1)} (.*)", 300, after=mark)
        check_same(payload, done.group(1).split("|")[0])
        print("transfer: the file arrived with the same SHA-256", flush=True)
    finally:
        alpha.stop()
        bravo.stop()


if __name__ == "__main__":
    main(sys.argv[1])
