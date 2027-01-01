# Beside

Send files, folders and photos between a friend's Windows PC or Android phone on the same network. No accounts, no cloud, no codes to type to find each other.

**[Download for Windows](https://github.com/sparky-ai-code/beside/releases/latest)**
**Android:** see [Install on Android](#install-on-android).

![Beside connected to a friend](docs/beside.png)

1. Both of you open Beside. You appear on each other's screen.
2. Click your friend and press **Connect**. Compare the six-digit code on both screens. Your friend presses **Accept**, you press **Codes match**.
3. Drop files on your friend's screen, or use the buttons. Your friend sees every name, the size and their free space, and accepts or declines.

Received files go to `Downloads\Beside`. Friends you have paired with reconnect without a code, but files always need accepting.

## Install on Android

Beside is not on Google Play. Every pull request's CI run builds the app: open the run on GitHub, then download the **Beside-android** artifact. Unzip it and open the APK on the phone. Android asks you to allow installs from this source once.

- **Lowest version:** Android 7.0 (API 24), the oldest supported. Only Android 14 runs in the required checks; Android 7.0 runs in the manual suite.
- **Architectures:** arm64-v8a and armeabi-v7a for phones, x86_64 for emulators.

Android asks for **Nearby devices** (Android 13 and newer; used only to see friends on the Wi-Fi, never for location) and **Notifications** (to show transfer progress). Without Nearby devices friends can't see each other. Allow it in Settings → Apps → Beside → Permissions.

### Send and receive on Android

1. Open Beside on both phones or phones and PCs. Friends appear in the list by themselves.
2. Tap your friend, then **Connect**. Compare the six-digit code on both screens. Your friend taps **Accept**, you tap **Codes match**.
3. **Send files**, **Send photos** or **Send a folder** opens Android's own picker. Or share a photo from any app to Beside (Share menu), then tap **Send the shared file to …** on a connected friend.
4. Your friend sees every name, the size and their free space, and taps **Accept** or **Decline**.

Received files go to **Download/Beside**, where Files and Gallery show them. Transfers keep going when the screen is off or you leave the app: a notification shows progress and a **Cancel** button. Beside never opens or installs anything for you.

### Android and Windows differ here

- **"From the internet" tag:** Windows tags downloads so SmartScreen checks them. Android has no such tag, so Beside cannot add it. Files are still checked with SHA-256 before they get their name.
- **Your key** is kept in the app's private storage and is excluded from cloud backup and device-to-device transfer. Like on Windows, anything that can read the app's data can read the key.
- **Discovery** needs Nearby devices (Android 13+) and, while visible, holds Wi-Fi multicast open. Beside makes no location requests.
- **Friends' keys, pairing, name cleaning, size limits and the accept-first rule** work exactly as on Windows.
- **Test-only hooks** (a peer address, and a file list the tests write into the app's private folder) exist only in debug builds. Release builds are checked in CI for them.
- **Not tested yet:** real phones; Android 7.0 and everything beyond the quick check below are covered only by the manual workflow (see the next section).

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

### Android

Needs JDK 17, Android SDK platform 37 with build-tools 37.0.0, NDK 27.3.13750724 and the Rust targets `aarch64-linux-android armv7-linux-androideabi x86_64-linux-android`.

```
pnpm install
pnpm tauri android init --ci
cp -R src-tauri/android/. src-tauri/gen/android/beside/   # Beside's manifest, activity and plugin
pnpm tauri android build --apk --target aarch64 armv7 x86_64
```

### What CI checks

- **Every pull request (required):** Rust tests and the UI check on Windows and Linux, the Windows installer, the release APK (and that it contains no test code), and an Android 14 emulator check: pair a desktop peer, send one file each way with SHA-256 checks, and no crash.
- **By hand (`Extra tests` workflow):** two desktop peers finding each other on one network; the full emulator suite on Android 14 and Android 7.0: several files, a folder, decline, cancel, a dropped connection that resumes, leaving the app mid-transfer, and relaunching with the friend remembered. The scripts are in `ci/`.
- **Not tested:** real phones, the Share menu tapped by a person, the system pickers, Wi-Fi changes on a phone, arm64 and armv7 behaviour at run time, and the "from the internet" tag (Android has none).

CI does exactly this in `.github/actions/android-project`, then signs the APK with the standard Android debug key, which CI needs only to test the build. The release APK is signed by the maintainer. CI runs the emulator tests in `ci/android/e2e.py`. `ci/discovery_test.py` runs two desktop peers built from the same code.

