#!/usr/bin/env bash
# Build and sign Mimir.app macOS application bundle (inspired by AirJedi macOS packaging)
#
# Environment variables:
#   BUILD_MODE     - release (default) or debug
#   SIGN_IDENTITY  - explicit codesign identity (default: auto-detect Developer ID Application, fallback ad-hoc "-")

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MACOS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
ROOT_DIR="$(cd "$MACOS_DIR/.." && pwd)"

APP_NAME="Mimir"
BINARY_NAME="mimir"
DAEMON_BINARY_NAME="mimird"
BUILD_DIR="$MACOS_DIR/build"
APP_DIR="$BUILD_DIR/$APP_NAME.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_BIN_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

BUILD_MODE="${BUILD_MODE:-release}"
BINARY_PATH="$ROOT_DIR/target/$BUILD_MODE/$BINARY_NAME"
DAEMON_BINARY_PATH="$ROOT_DIR/target/$BUILD_MODE/$DAEMON_BINARY_NAME"
ICNS_FILE="$MACOS_DIR/icons/AppIcon.icns"
PLIST_TEMPLATE="$MACOS_DIR/Info.plist.template"
ENTITLEMENTS="$MACOS_DIR/entitlements.plist"

VERSION=$(grep '^version' "$ROOT_DIR/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/')
echo "Building $APP_NAME v$VERSION ($BUILD_MODE)..."

# Step 1: Build Apple Silicon native binaries (client + headless v1.1 daemon)
echo "Step 1: Building $BUILD_MODE binaries (mimir client + mimird daemon)..."
if [ "$BUILD_MODE" = "release" ]; then
    (cd "$ROOT_DIR" && cargo build --release -p mimir-app -p mimir-daemon)
else
    (cd "$ROOT_DIR" && cargo build -p mimir-app -p mimir-daemon)
fi

if [ ! -f "$BINARY_PATH" ]; then
    echo "Error: Binary not found at $BINARY_PATH"
    exit 1
fi
if [ ! -f "$DAEMON_BINARY_PATH" ]; then
    echo "Error: Daemon binary not found at $DAEMON_BINARY_PATH"
    exit 1
fi

# Step 2: Create .app bundle directory structure
echo "Step 2: Creating .app bundle structure..."
rm -rf "$APP_DIR"
mkdir -p "$MACOS_BIN_DIR" "$RESOURCES_DIR"

# Step 3: Copy binaries (ephemeral mimir client + always-on headless mimird daemon)
echo "Step 3: Copying binaries..."
cp "$BINARY_PATH" "$MACOS_BIN_DIR/$BINARY_NAME"
chmod +x "$MACOS_BIN_DIR/$BINARY_NAME"
cp "$DAEMON_BINARY_PATH" "$MACOS_BIN_DIR/$DAEMON_BINARY_NAME"
chmod +x "$MACOS_BIN_DIR/$DAEMON_BINARY_NAME"

# Step 4: Copy bundled skills/ and plugins/ into Contents/Resources/
echo "Step 4: Copying bundled skills and plugin descriptors..."
if [ -d "$ROOT_DIR/skills" ]; then
    rsync -a "$ROOT_DIR/skills/" "$RESOURCES_DIR/skills/"
fi
if [ -d "$ROOT_DIR/plugins" ]; then
    rsync -a "$ROOT_DIR/plugins/" "$RESOURCES_DIR/plugins/"
fi

# Step 5: Generate Info.plist
echo "Step 5: Generating Info.plist..."
sed "s/__VERSION__/$VERSION/g" "$PLIST_TEMPLATE" > "$CONTENTS_DIR/Info.plist"

# Step 6: Copy AppIcon.icns
echo "Step 6: Copying app icon..."
if [ -f "$ICNS_FILE" ]; then
    cp "$ICNS_FILE" "$RESOURCES_DIR/AppIcon.icns"
else
    echo "Warning: $ICNS_FILE not found; run 'make -C macos icons' first."
fi

# Step 7: Sign bundle (Developer ID Application with Hardened Runtime, or ad-hoc fallback)
echo "Step 7: Code signing bundle..."
if [ -z "${SIGN_IDENTITY:-}" ]; then
    SIGN_IDENTITY=$(security find-identity -v -p codesigning 2>/dev/null \
        | grep "Developer ID Application:" \
        | head -1 \
        | sed -E 's/.*"([^"]+)".*/\1/' || true)
fi

if [ -n "${SIGN_IDENTITY:-}" ] && [ "$SIGN_IDENTITY" != "-" ]; then
    echo "  Signing with: $SIGN_IDENTITY (Hardened Runtime + timestamp + entitlements)"
    codesign \
        --force \
        --deep \
        --options runtime \
        --timestamp \
        --entitlements "$ENTITLEMENTS" \
        --sign "$SIGN_IDENTITY" \
        "$APP_DIR"
else
    echo "  No Developer ID Application cert found; falling back to ad-hoc signing (-)"
    codesign \
        --force \
        --deep \
        --entitlements "$ENTITLEMENTS" \
        --sign - \
        "$APP_DIR"
fi

# Step 8: Verify signature
echo "Step 8: Verifying code signature..."
codesign --verify --deep --strict --verbose=2 "$APP_DIR"

echo ""
echo "Signed bundle ready: $APP_DIR"
echo "  Contents/MacOS/mimir  - ephemeral tray/HUD client (auto-starts mimird on launch)"
echo "  Contents/MacOS/mimird - always-on headless daemon (install: mimird --install-daemon)"
echo "Install to /Applications: make -C macos install"
