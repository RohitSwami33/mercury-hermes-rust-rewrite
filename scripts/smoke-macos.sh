#!/bin/sh
# Start the packaged app and require a window of its own.
set -eu
app=$1; picture=$2
work=$(mktemp -d)
image="$(dirname "$app")/Hermes-macOS.dmg"
cmp "$(dirname "$app")/Mercury-macOS.dmg" "$image"
# Exercise the exact disk image requested by previously installed updaters.
(
    mount="$work/image"
    mkdir "$mount"
    hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$image"
    trap 'hdiutil detach "$mount" || hdiutil detach -force "$mount"' EXIT
    trap 'exit 1' HUP INT TERM
    bundle="$mount/Mercury.app"
    test -x "$bundle/Contents/MacOS/mercury"
    codesign --verify --deep --strict "$bundle"
    MERCURY_DATA_DIR="$work/data" "$bundle/Contents/MacOS/mercury" gateway --help
)
ditto -x -k "$(dirname "$app")/Hermes-macOS.zip" "$work"
codesign --verify --deep --strict "$work/Hermes.app"
MERCURY_DATA_DIR="$work/data" "$work/Hermes.app/Contents/MacOS/hermes-desktop" gateway --help
MERCURY_DATA_DIR="$work/data" "$app/Contents/MacOS/mercury" > "$work/log" 2>&1 &
pid=$!
trap 'kill $pid 2>/dev/null || true' EXIT
if ! swift "$(dirname "$0")/smoke-macos.swift" "$pid"; then cat "$work/log"; exit 1; fi
kill -0 $pid
# Runners may not allow screen capture; the window list is the check.
screencapture -x "$picture" 2>/dev/null || true
