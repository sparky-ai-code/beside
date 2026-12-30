# Beside

Send files, folders and photos to a friend's Windows PC on the same network. No accounts, no cloud, no codes to type to find each other.

**[Download for Windows](https://github.com/sparky-ai-code/beside/releases/latest)**

![Beside connected to a friend](docs/beside.png)

1. Both of you open Beside. You appear on each other's screen.
2. Click your friend and press **Connect**. Compare the six-digit code on both screens. Your friend presses **Accept**, you press **Codes match**.
3. Drop files on your friend's screen, or use the buttons. Your friend sees every name, the size and their free space, and accepts or declines.

Received files go to `Downloads\Beside`. Friends you have paired with reconnect without a code, but files always need accepting.

**Friends can't see you?** Allow Beside for private networks when Windows Firewall asks, or in Windows Security → Firewall → Allow an app.

## How the security works

- Each install makes its own key and certificate. Everything after discovery runs over TLS 1.3 (rustls), and both sides prove they hold their key. A device is the SHA-256 of its certificate.
- The pairing code comes from both certificates and two fresh random values. The asker commits to theirs before seeing the other, so someone in the middle gets one blind guess in a million and can't search for a matching code. Both people have to confirm it.
- A remembered friend is recognised only by their key. If it changes, you are warned and have to pair again.
- A device you haven't paired with can do one thing: ask to connect. Messages are size-capped, connections are rate-limited, each device gets one pending request, and names are shown as plain text.
- Files are limited to 10 GB (10 GiB) each, checked on both ends. The receiver stops if more arrives than announced and refuses when the disk lacks room.
- Names are cleaned (no `..`, absolute paths, drive letters, alternate data streams or reserved names), links are never followed, nothing is overwritten and nothing is opened or run for you.
- Each file is written to a `.part` file, checked against its SHA-256, tagged as coming from the internet (so SmartScreen still checks it) and only then given its name.
- Beside listens only on private network addresses. It makes no internet requests and has no relay, port forwarding or telemetry.

## What it does not protect against

- **Pressing Accept without comparing the code.** The code is the only thing that tells your friend apart from an impostor using their name.
- **A friend who sends something harmful.** Programs and scripts are flagged, not scanned. Your antivirus and SmartScreen are still the check.
- **Malware already running as you.** It can read Beside's key (`%LOCALAPPDATA%\local.beside.desktop`) and your files.
- **Others on the network seeing that you use it.** Your name and computer name are announced in the clear while "Visible on this network" is on, and anyone watching can see how much data moves.
- **Nuisance.** Someone on your network can send fake announcements or flood it. Block stops one key, not a new one.
- **Drives that aren't NTFS** can't hold the "from the internet" tag.

## Limits

- A transfer cut off by a dropped connection carries on when you reconnect, as long as neither app was closed.
- One transfer at a time in each direction, up to 5,000 files.
- IPv4 only. Some guest or public Wi-Fi networks stop devices from seeing each other.

## Build

```
pnpm install
pnpm build      # installer in src-tauri/target/release/bundle/nsis
pnpm test
```

Two copies on one PC, for trying it out: `beside.exe --profile a` and `beside.exe --profile b`.
