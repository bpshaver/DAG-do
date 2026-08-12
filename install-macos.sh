#!/usr/bin/env bash
#
# Build DAG-do as a macOS app and install it to /Applications, so it can be
# launched from the Dock, Launchpad or Spotlight without a terminal.
#
# The interesting part is the environment. An app launched from the Dock does
# not inherit your shell, so XDG_DATA_HOME set in .zshrc is invisible to it —
# the app would fall back to ~/.local/share/dagdo and you would silently end up
# with two separate graphs depending on how you started it. This script records
# your current data directory into the bundle's Info.plist so both agree.
#
# Re-run it after changing that directory, or after changing the code.

set -euo pipefail

cd "$(dirname "$0")"

APP_NAME="DAG-do"
BUNDLE_SRC="target/dx/dagdo-app/bundle/macos/macos/DagdoApp.app"
# ~/Applications by default: it needs no sudo and still shows up in Spotlight,
# Launchpad and the Dock. Set DEST_DIR=/Applications (with sudo) for all users.
DEST_DIR="${DEST_DIR:-$HOME/Applications}"
DEST="$DEST_DIR/$APP_NAME.app"

echo "==> Building release bundle"
(cd crates/dagdo-app && dx bundle --release --platform desktop --package-types macos >/dev/null)
[ -d "$BUNDLE_SRC" ] || { echo "error: expected a bundle at $BUNDLE_SRC" >&2; exit 1; }

echo "==> Staging"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
cp -R "$BUNDLE_SRC" "$STAGE/$APP_NAME.app"
PLIST="$STAGE/$APP_NAME.app/Contents/Info.plist"

plist() { /usr/libexec/PlistBuddy -c "$1" "$PLIST" >/dev/null 2>&1 || true; }

echo "==> Naming it $APP_NAME"
plist "Set :CFBundleName $APP_NAME"
plist "Set :CFBundleDisplayName $APP_NAME"

# Pass through only the variables that decide where data lives. Anything the
# app resolves for itself is deliberately left alone.
echo "==> Recording the data location for Dock launches"
plist "Delete :LSEnvironment"
plist "Add :LSEnvironment dict"
recorded=""
for var in XDG_DATA_HOME DAGDO_DATA_DIR; do
    value="${!var-}"
    if [ -n "$value" ]; then
        plist "Add :LSEnvironment:$var string $value"
        recorded="$recorded    $var=$value"$'\n'
    fi
done
if [ -n "$recorded" ]; then
    printf '%s' "$recorded"
else
    echo "    (none set — the app will use ~/.local/share/dagdo, same as your shell)"
fi

echo "==> Installing to $DEST"
mkdir -p "$DEST_DIR"
if [ -e "$DEST" ]; then
    # Replacing in place would leave stale files from the previous build.
    rm -rf "$DEST"
fi
# ditto preserves bundle structure and resource forks; cp -R can mangle them.
ditto "$STAGE/$APP_NAME.app" "$DEST"

# LaunchServices caches bundle metadata; without this the old name or a stale
# icon can linger in Spotlight and the Dock.
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister \
    -f "$DEST" >/dev/null 2>&1 || true

echo
echo "Installed $DEST"
echo
echo "  Open it from Spotlight or Launchpad, then right-click its Dock icon"
echo "  and choose Options > Keep in Dock."
echo
echo "  Piping still works from a terminal and lands in the same window:"
echo "      cat tasks.md | dagdo-app"
