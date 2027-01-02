#!/usr/bin/env bash
# Build the Entropy Console APK with the bare Android SDK (no Gradle / AndroidX / network).
#   ./build.sh
# Output: dist/entropy-console-v<versionName>.apk  (self-signed, installable)
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$HERE"

SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-/opt/android-sdk}}"
BT="$SDK/build-tools/34.0.0"
PLATFORM="$SDK/platforms/android-34/android.jar"
KEYSTORE="$HERE/entropy-console.keystore"
STOREPASS="${ENTROPY_KS_PASS:-entropy-console-dev}"
VERSION="$(sed -n 's/.*android:versionName="\([^"]*\)".*/\1/p' AndroidManifest.xml | head -n1)"
[ -n "$VERSION" ] || { echo "failed to parse android:versionName from AndroidManifest.xml" >&2; exit 1; }
OUT="$HERE/dist/entropy-console-v${VERSION}.apk"
WORK="$HERE/build"

for f in "$BT/aapt2" "$BT/d8" "$BT/zipalign" "$BT/apksigner" "$PLATFORM"; do
  [ -e "$f" ] || { echo "missing tool: $f" >&2; exit 1; }
done

echo "==> clean"
rm -rf "$WORK"
mkdir -p "$WORK/compiled" "$WORK/classes" "$WORK/dex" "$HERE/dist"

echo "==> aapt2 compile resources"
"$BT/aapt2" compile --dir res -o "$WORK/compiled/res.zip"

echo "==> aapt2 link (base APK)"
"$BT/aapt2" link \
  -o "$WORK/base.apk" \
  -I "$PLATFORM" \
  --manifest AndroidManifest.xml \
  -R "$WORK/compiled/res.zip" \
  --min-sdk-version 26 \
  --target-sdk-version 34 \
  --auto-add-overlay

echo "==> javac"
mapfile -t SOURCES < <(find java -name '*.java' | sort)
javac -encoding UTF-8 -source 8 -target 8 -cp "$PLATFORM" -d "$WORK/classes" "${SOURCES[@]}" \
  2> "$WORK/javac.log" || { cat "$WORK/javac.log" >&2; exit 1; }
# show non-warning lines if any
grep -v 'warning:' "$WORK/javac.log" || true

echo "==> d8 (classes.dex)"
mapfile -t CLASSES < <(find "$WORK/classes" -name '*.class' | sort)
"$BT/d8" --lib "$PLATFORM" --min-api 26 --output "$WORK/dex" "${CLASSES[@]}"

echo "==> package dex"
(cd "$WORK/dex" && zip -q -u "$WORK/base.apk" classes.dex)

echo "==> zipalign"
"$BT/zipalign" -f -p 4 "$WORK/base.apk" "$WORK/aligned.apk"

echo "==> keystore"
if [ ! -f "$KEYSTORE" ]; then
  keytool -genkeypair \
    -keystore "$KEYSTORE" -alias entropy -keyalg RSA -keysize 2048 \
    -validity 10950 -storepass "$STOREPASS" -keypass "$STOREPASS" \
    -dname "CN=Entropy Console, OU=Entropy, O=Entropy, L=NA, ST=NA, C=CN" >/dev/null 2>&1
fi

echo "==> apksigner"
"$BT/apksigner" sign \
  --ks "$KEYSTORE" --ks-pass "pass:$STOREPASS" --key-pass "pass:$STOREPASS" \
  --v1-signing-enabled true --v2-signing-enabled true --v3-signing-enabled true \
  --v4-signing-enabled false \
  --out "$OUT" "$WORK/aligned.apk"

"$BT/apksigner" verify --verbose "$OUT"
echo "==> APK: $OUT ($(du -h "$OUT" | cut -f1))"

# Auto-publish to authenticated web downloads directory if present
WEB_DL="/var/www/entropy-home-portal/downloads"
if [ -d "$WEB_DL" ]; then
  install -m 644 "$OUT" "$WEB_DL/$(basename "$OUT")"
  install -m 644 "$OUT" "$WEB_DL/entropy-console-latest.apk"
  python3 - "$WEB_DL" "$VERSION" "$(basename "$OUT")" "$OUT" <<'PY'
import json, sys
from pathlib import Path
dl_dir, ver, fname, fpath = Path(sys.argv[1]), sys.argv[2], sys.argv[3], Path(sys.argv[4])
meta_p = dl_dir / "latest.json"
meta = json.loads(meta_p.read_text(encoding="utf-8")) if meta_p.exists() else {}
meta["apk"] = {
    "version": ver,
    "file": fname,
    "url": f"/downloads/{fname}",
    "size_bytes": fpath.stat().st_size,
}
meta_p.write_text(json.dumps(meta, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
PY
  echo "==> Published to $WEB_DL/$(basename "$OUT") & latest.json"
fi
