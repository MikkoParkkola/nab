#!/bin/sh
# Builds the program that says what a picture shows, for nab to carry inside.
#   scripts/build-picture-helper.sh OUT && NAB_PICTURE_HELPER=OUT cargo build --release
# OUT is an absolute path. Needs an Apple silicon Mac with Xcode 27.
set -eu
swiftc -O -swift-version 6 -warnings-as-errors -target arm64-apple-macos27.0 \
  "$(dirname "$0")/../helpers/describe-picture.swift" -o "$1"
