#!/usr/bin/env bash
# macOS Universal (Apple Silicon + Intel) binary and .app — local build on your own Mac.
# (Removed from CI: hosted macOS runners meant long queue waits.)
#
# Prerequisites: Xcode Command Line Tools, rustup. Run from the repo root:
#   ./packaging/macos/build-universal.sh
# Output: dist/jsonviewer-macos-universal, dist/jsonviewer-macos-universal.app.zip
set -euo pipefail
cd "$(dirname "$0")/../.."

rustup target add aarch64-apple-darwin x86_64-apple-darwin
export MACOSX_DEPLOYMENT_TARGET=11.0

cargo test --workspace --release
cargo build --release -p jv-app --target aarch64-apple-darwin
cargo build --release -p jv-app --target x86_64-apple-darwin

mkdir -p dist
lipo -create -output dist/jsonviewer-macos-universal \
  target/aarch64-apple-darwin/release/jsonviewer \
  target/x86_64-apple-darwin/release/jsonviewer
lipo -info dist/jsonviewer-macos-universal
otool -L dist/jsonviewer-macos-universal

VERSION=$(grep -m1 '^version' crates/jv-app/Cargo.toml | cut -d'"' -f2)
APP=dist/jsonviewer.app/Contents
rm -rf dist/jsonviewer.app
mkdir -p "$APP/MacOS" "$APP/Resources"
cp dist/jsonviewer-macos-universal "$APP/MacOS/jsonviewer"
sed "s/VERSION/$VERSION/g" packaging/macos/Info.plist > "$APP/Info.plist"
# Ad-hoc signature (mandatory on Apple Silicon). A copy moved to another machine gets
# quarantined by Gatekeeper: right-click → Open, or `xattr -d com.apple.quarantine`; it launches
# seamlessly only with a Developer ID signature + notarization.
codesign --force --deep --sign - dist/jsonviewer.app
codesign --force --sign - dist/jsonviewer-macos-universal
(cd dist && rm -f jsonviewer-macos-universal.app.zip \
  && ditto -c -k --keepParent jsonviewer.app jsonviewer-macos-universal.app.zip \
  && rm -rf jsonviewer.app)
ls -la dist
