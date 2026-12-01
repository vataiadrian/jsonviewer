#!/usr/bin/env bash
# macOS Universal (Apple Silicon + Intel) bináris és .app — helyi build saját Macen.
# (A CI-ból kivettük: a hosztolt macOS-runnerre sokat kellett várni.)
#
# Előfeltétel: Xcode Command Line Tools, rustup. Futtatás a repó gyökeréből:
#   ./packaging/macos/build-universal.sh
# Eredmény: dist/jsonviewer-macos-universal, dist/jsonviewer-macos-universal.app.zip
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
# Ad-hoc aláírás (Apple Siliconon kötelező). Más gépre vitt példánynál a Gatekeeper karanténba
# teszi: jobb klikk → Megnyitás, vagy `xattr -d com.apple.quarantine`; zökkenőmentesen csak
# Developer ID-aláírással + notarizálással indul.
codesign --force --deep --sign - dist/jsonviewer.app
codesign --force --sign - dist/jsonviewer-macos-universal
(cd dist && rm -f jsonviewer-macos-universal.app.zip \
  && ditto -c -k --keepParent jsonviewer.app jsonviewer-macos-universal.app.zip \
  && rm -rf jsonviewer.app)
ls -la dist
