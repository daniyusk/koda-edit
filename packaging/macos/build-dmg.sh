#!/usr/bin/env bash
# Monta Koda.app universal (arm64 + x86_64 via lipo) com extensions/ em Contents/Resources/,
# executa assinatura bottom-up (Hardened Runtime sem entitlement JIT), cria DMG e notariza.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSION="${KODA_VERSION:-0.1.0}"
ARM64_DIR="${ARM64_DIST_DIR:-$ROOT_DIR/target/aarch64-apple-darwin/dist}"
X64_DIR="${X64_DIST_DIR:-$ROOT_DIR/target/x86_64-apple-darwin/dist}"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/target/packages}"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

APP_BUNDLE="$STAGE_DIR/Koda.app"
mkdir -p \
  "$APP_BUNDLE/Contents/MacOS" \
  "$APP_BUNDLE/Contents/Resources/extensions"

# 1. Binários universais via lipo (arm64 + x86_64)
lipo -create \
  "$ARM64_DIR/koda" \
  "$X64_DIR/koda" \
  -output "$APP_BUNDLE/Contents/MacOS/koda"
lipo -create \
  "$ARM64_DIR/koda-tui" \
  "$X64_DIR/koda-tui" \
  -output "$APP_BUNDLE/Contents/MacOS/koda-tui"
chmod 0755 "$APP_BUNDLE/Contents/MacOS/koda" "$APP_BUNDLE/Contents/MacOS/koda-tui"

# 2. Info.plist + 7 pacotes declarativos de linguagem offline em Contents/Resources/extensions/
cp "$ROOT_DIR/packaging/macos/Info.plist" "$APP_BUNDLE/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString ${VERSION}" "$APP_BUNDLE/Contents/Info.plist" || true
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion ${VERSION}" "$APP_BUNDLE/Contents/Info.plist" || true
cp -a "$ROOT_DIR/extensions/." "$APP_BUNDLE/Contents/Resources/extensions/"

# 3. Assinatura bottom-up estrita (--options runtime --timestamp, zero entitlement JIT)
SIGN_ID="${APPLE_SIGN_IDENTITY:-}"
ENTITLEMENTS="$ROOT_DIR/packaging/macos/entitlements.plist"
if [[ -n "$SIGN_ID" ]]; then
  # 3a. Eventuais bibliotecas dinâmicas em Contents/Resources/ ou Contents/Frameworks/
  while IFS= read -r -d '' dylib; do
    codesign --force --options runtime --timestamp \
      --entitlements "$ENTITLEMENTS" \
      --sign "$SIGN_ID" "$dylib"
  done < <(find "$APP_BUNDLE/Contents" -type f -name '*.dylib' -print0)

  # 3b. Executável secundário (koda-tui) -> executável principal (koda) -> bundle Koda.app
  codesign --force --options runtime --timestamp \
    --entitlements "$ENTITLEMENTS" \
    --sign "$SIGN_ID" "$APP_BUNDLE/Contents/MacOS/koda-tui"
  codesign --force --options runtime --timestamp \
    --entitlements "$ENTITLEMENTS" \
    --sign "$SIGN_ID" "$APP_BUNDLE/Contents/MacOS/koda"
  codesign --force --options runtime --timestamp \
    --entitlements "$ENTITLEMENTS" \
    --sign "$SIGN_ID" "$APP_BUNDLE"

  codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"
else
  # Assinatura ad-hoc local quando APPLE_SIGN_IDENTITY não estiver configurado (ex.: build não publicado).
  codesign --force --deep --sign - "$APP_BUNDLE"
fi

# 4. Empacota DMG comprimido e notariza quando credenciais Apple estiverem presentes
mkdir -p "$OUT_DIR"
DMG_PATH="$OUT_DIR/Koda-${VERSION}-universal.dmg"
rm -f "$DMG_PATH"
ln -s /Applications "$STAGE_DIR/Applications"
hdiutil create -volname "Koda" -srcfolder "$STAGE_DIR" -ov -format UDZO "$DMG_PATH"

if [[ -n "$SIGN_ID" ]]; then
  codesign --force --timestamp --sign "$SIGN_ID" "$DMG_PATH"
fi

if [[ -n "${APPLE_NOTARY_PROFILE:-}" ]]; then
  xcrun notarytool submit "$DMG_PATH" --keychain-profile "$APPLE_NOTARY_PROFILE" --wait
  xcrun stapler staple "$DMG_PATH"
elif [[ -n "${APPLE_NOTARY_KEY_PATH:-}" && -n "${APPLE_NOTARY_KEY_ID:-}" && -n "${APPLE_NOTARY_ISSUER:-}" ]]; then
  xcrun notarytool submit "$DMG_PATH" \
    --key "$APPLE_NOTARY_KEY_PATH" \
    --key-id "$APPLE_NOTARY_KEY_ID" \
    --issuer "$APPLE_NOTARY_ISSUER" \
    --wait
  xcrun stapler staple "$DMG_PATH"
fi

echo "Built macOS DMG: $DMG_PATH"
