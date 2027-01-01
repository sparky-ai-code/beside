#!/usr/bin/env bash
# Signs an APK with the standard Android debug key, which CI needs only to test the build.
# The key is created on the runner when it is missing and is never committed or uploaded.
# The release APK is signed by the maintainer, not here. Usage: sign_apk.sh <unsigned.apk> <signed.apk>
set -euo pipefail

in="$1"
out="$2"

ks="$HOME/.android/debug.keystore"
alias_name=androiddebugkey
store_pass=android
key_pass=android
if [ ! -f "$ks" ]; then
  mkdir -p "$(dirname "$ks")"
  keytool -genkeypair -keystore "$ks" -storepass android -alias androiddebugkey -keypass android \
    -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Android Debug,O=Android,C=US"
fi
echo "signing with the standard Android debug key"

apksigner="$(ls -d "$ANDROID_HOME"/build-tools/*/ | sort -V | tail -1)apksigner"
"$apksigner" sign --ks "$ks" --ks-key-alias "$alias_name" --ks-pass "pass:$store_pass" --key-pass "pass:$key_pass" --out "$out" "$in"
"$apksigner" verify --print-certs "$out" > /dev/null
echo "signed $out"
