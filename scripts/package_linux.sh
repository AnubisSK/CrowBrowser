#!/bin/sh
# Builds (release) and packages CrowBrowser for Linux into dist/CrowBrowser-<version>-linux-<arch>.tar.gz.
# The tarball contains the stripped binary, .desktop entry, icon, and a standalone install.sh
# matching scripts/install_linux.sh.
# Usage: ./scripts/package_linux.sh [--skip-build]
set -e
cd "$(dirname "$0")/.."

SKIP=
for a in "$@"; do
  case "$a" in
    --skip-build) SKIP=1 ;;
    *) echo "Neznámy argument: $a" >&2; exit 1 ;;
  esac
done

CARGO_VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
VERSION="${VERSION:-$CARGO_VERSION}"
ARCH="${ARCH:-$(uname -m)}"
ID="com.crow.browser"
BIN="target/release/crow-browser"
PKG_NAME="CrowBrowser-${VERSION}-linux-${ARCH}"
ARCHIVE="dist/${PKG_NAME}.tar.gz"

if [ -z "$SKIP" ]; then
  cargo build --release
fi

[ -f "$BIN" ] || { echo "Chýba $BIN – spusti bez --skip-build" >&2; exit 1; }

# Ensure debug symbols are stripped for minimal binary size.
if command -v strip >/dev/null 2>&1; then
  strip --strip-all "$BIN" 2>/dev/null || strip "$BIN"
fi

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT

ROOT="$STAGE/$PKG_NAME"
mkdir -p "$ROOT"

install -m755 "$BIN" "$ROOT/crow-browser"
install -m644 "assets/icon-256.png" "$ROOT/$ID.png"

cat > "$ROOT/$ID.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=CrowBrowser
GenericName=Webový prehliadač
Comment=Ľahký, súkromný a šifrovaný webový prehliadač
Exec=crow-browser %u
Icon=com.crow.browser
Terminal=false
Categories=Network;WebBrowser;
MimeType=x-scheme-handler/http;x-scheme-handler/https;
StartupWMClass=com.crow.browser
EOF

cat > "$ROOT/install.sh" <<'EOF'
#!/bin/sh
# Installs CrowBrowser for the current user: binary, .desktop entry, icon.
# Usage: ./install.sh          Uninstall: ./install.sh --uninstall
set -e
DIR="$(cd "$(dirname "$0")" && pwd)"
ID="com.crow.browser"
BIN="$HOME/.local/bin/crow-browser"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
DESKTOP="$DATA/applications/$ID.desktop"
ICON="$DATA/icons/hicolor/256x256/apps/$ID.png"

if [ "$1" = "--uninstall" ]; then
    rm -f "$BIN" "$DESKTOP" "$ICON"
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$DATA/applications" 2>/dev/null || true
    command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q "$DATA/icons/hicolor" 2>/dev/null || true
    echo "Odinštalované (trezor v $DATA/crow zostal)."
    exit 0
fi

install -Dm755 "$DIR/crow-browser" "$BIN"
install -Dm644 "$DIR/$ID.png" "$ICON"
mkdir -p "$(dirname "$DESKTOP")"
sed "s|^Exec=.*|Exec=$BIN %u|" "$DIR/$ID.desktop" > "$DESKTOP"
chmod 644 "$DESKTOP"

command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$DATA/applications" 2>/dev/null || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q "$DATA/icons/hicolor" 2>/dev/null || true
echo "Nainštalované: $BIN"
EOF
chmod 755 "$ROOT/install.sh"

mkdir -p dist
rm -f "$ARCHIVE"
tar -C "$STAGE" -czf "$ARCHIVE" "$PKG_NAME"

echo "Hotovo: $ARCHIVE ($(du -h "$ARCHIVE" | cut -f1))"
