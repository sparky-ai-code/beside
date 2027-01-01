#!/usr/bin/env bash
# Signs an APK. Uses the release key from the secrets when they are set. Otherwise it
# uses the standard Android debug key, created on the runner only when it is missing
# (it is never committed or uploaded). Usage: sign_apk.sh <unsigned.apk> <signed.apk>
set -euo pipefail

in="$1"
out="$2"

if [ -n "${ANDROID_KEYSTORE_FILE:-}" ]; then
  ks="$ANDROID_KEYSTORE_FILE"
  alias_name="${ANDROID_KEY_ALIAS:?ANDROID_KEY_ALIAS is required with a keystore}"
  store_pass="${ANDROID_KEYSTORE_PASSWORD:?ANDROID_KEYSTORE_PASSWORD is required with a keystore}"
  key_pass="${ANDROID_KEY_PASSWORD:-$store_pass}"
  echo "signing with the release key"
else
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
fi

apksigner="$(ls -d "$ANDROID_HOME"/build-tools/*/ | sort -V | tail -1)apksigner"
"$apksigner" sign --ks "$ks" --ks-key-alias "$alias_name" --ks-pass "pass:$store_pass" --key-pass "pass:$key_pass" --out "$out" "$in"
"$apksigner" verify --print-certs "$out" > /dev/null
echo "signed $out"
