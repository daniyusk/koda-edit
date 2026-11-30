#!/usr/bin/env bash
# Empacotador AppImage Type-2 estático (zero dependência de libfuse2 em runtime).
# Respeita a AppImage official excludelist e embute koda, koda-tui e /usr/share/koda/extensions/.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ARCH="${APPIMAGE_ARCH:-$(uname -m)}"
TARGET_DIR="${TARGET_DIR:-$ROOT_DIR/target/dist}"
OUT_PATH="${1:-$ROOT_DIR/target/Koda-${ARCH}.AppImage}"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

APPDIR="$STAGE_DIR/Koda.AppDir"
mkdir -p \
  "$APPDIR/usr/bin" \
  "$APPDIR/usr/lib" \
  "$APPDIR/usr/share/applications" \
  "$APPDIR/usr/share/icons/hicolor/scalable/apps" \
  "$APPDIR/usr/share/koda/extensions"

install -m 0755 "$TARGET_DIR/koda" "$APPDIR/usr/bin/koda"
install -m 0755 "$TARGET_DIR/koda-tui" "$APPDIR/usr/bin/koda-tui"
install -m 0644 "$ROOT_DIR/packaging/linux/koda.desktop" "$APPDIR/usr/share/applications/koda.desktop"
install -m 0644 "$ROOT_DIR/packaging/linux/koda.desktop" "$APPDIR/koda.desktop"
install -m 0644 "$ROOT_DIR/packaging/icons/koda.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/koda.svg"
install -m 0644 "$ROOT_DIR/packaging/icons/koda.svg" "$APPDIR/koda.svg"
cp -a "$ROOT_DIR/extensions/." "$APPDIR/usr/share/koda/extensions/"

# Official AppImage excludelist (jamais empacotar glibc, libGL, libEGL, libvulkan, Wayland/X11 do host).
EXCLUDELIST_REGEX='^(ld-linux.*\.so|libc\.so|libm\.so|libdl\.so|libpthread\.so|librt\.so|libresolv\.so|libstdc\+\+\.so|libgcc_s\.so|libGL.*\.so|libEGL.*\.so|libvulkan\.so|libdrm\.so|libgbm\.so|libX11\.so|libxcb.*\.so|libwayland-.*\.so|libxkbcommon\.so|libfontconfig\.so|libfreetype\.so|libexpat\.so|libz\.so|libglib-2\.0\.so|libgobject-2\.0\.so|libgio-2\.0\.so)'

if [[ -n "${APPIMAGE_EXTRA_LIBS:-}" ]]; then
  for lib in ${APPIMAGE_EXTRA_LIBS}; do
    base="$(basename "$lib")"
    if [[ "$base" =~ $EXCLUDELIST_REGEX ]]; then
      echo "skipping excluded host library: $base"
      continue
    fi
    cp -L "$lib" "$APPDIR/usr/lib/$base"
  done
fi

# Verificação de segurança: falha se qualquer biblioteca da excludelist parar dentro do AppDir.
if find "$APPDIR/usr/lib" -maxdepth 1 -type f -printf '%f\n' | grep -Eq "$EXCLUDELIST_REGEX"; then
  echo "ERROR: prohibited system library bundled inside AppDir/usr/lib" >&2
  exit 1
fi

cat > "$APPDIR/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
HERE="$(dirname "$(readlink -f "$0")")"
export PATH="$HERE/usr/bin:${PATH}"
export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
if [[ -n "${1:-}" && "${1:-}" == "--tui" ]]; then
  shift
  exec "$HERE/usr/bin/koda-tui" "$@"
fi
exec "$HERE/usr/bin/koda" "$@"
EOF
chmod 0755 "$APPDIR/AppRun"

RUNTIME_BIN="${TYPE2_RUNTIME_BIN:-$STAGE_DIR/runtime-${ARCH}}"
if [[ ! -x "$RUNTIME_BIN" ]]; then
  RUNTIME_URL="https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-${ARCH}"
  echo "Downloading static AppImage type2-runtime (${ARCH})..."
  curl -fsSL "$RUNTIME_URL" -o "$RUNTIME_BIN"
  chmod +x "$RUNTIME_BIN"
fi

mkdir -p "$(dirname "$OUT_PATH")"
mksquashfs "$APPDIR" "$STAGE_DIR/koda.squashfs" -root-owned -noappend -comp zstd -Xcompression-level 19
cat "$RUNTIME_BIN" "$STAGE_DIR/koda.squashfs" > "$OUT_PATH"
chmod +x "$OUT_PATH"
echo "Built static type2-runtime AppImage: $OUT_PATH"
