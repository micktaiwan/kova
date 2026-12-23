#!/bin/bash
set -e
cargo build --release

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# Ask cargo: the target directory depends on this machine's cargo config.
TARGET_DIR="$(cargo metadata --no-deps --format-version 1 --manifest-path "$SCRIPT_DIR/Cargo.toml" | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
BINARY="$TARGET_DIR/release/kova"
BUNDLE="/Applications/Kova.app"
BUNDLE_BIN="$BUNDLE/Contents/MacOS/kova"

# Update bundle contents (binary + Info.plist for version)
if [ -d "$BUNDLE" ]; then
    rm -f "$BUNDLE_BIN"
    cp "$BINARY" "$BUNDLE_BIN"
    cp "$SCRIPT_DIR/Info.plist" "$BUNDLE/Contents/Info.plist"
fi

# Codesign. An Apple Development certificate lets macOS keep TCC permissions across rebuilds;
# without one, sign ad hoc: replacing the binary would otherwise leave an invalid signature.
# Sign the entire .app bundle when there is one.
if [ -d "$BUNDLE" ]; then TARGET="$BUNDLE"; else TARGET="$BINARY"; fi
sign() {
    codesign --force --sign "$1" --identifier com.micktaiwan.kova --entitlements "$SCRIPT_DIR/Kova.entitlements" "$TARGET"
}
if sign "Apple Development" 2>/dev/null; then
    echo "Build + codesign done"
else
    sign -
    echo "Build + ad-hoc codesign done (no certificate found)"
fi
