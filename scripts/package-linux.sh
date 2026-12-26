#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT_DIR/Cargo.toml" | head -n 1)"
ARCH="$(uname -m)"
DIST_DIR="$ROOT_DIR/dist/junkyard-studio-$VERSION-linux-$ARCH"
APP_NAME="junkyard-studio"
COMPANION_NAME="junkyard-studio-companion.apk"

JAVA_CANDIDATES=("${JAVA_HOME:-}" /usr/lib/jvm/java-17-openjdk /usr/lib/jvm/java-17-openjdk-amd64 /usr/lib/jvm/temurin-17-jdk-amd64)
JAVA_HOME=""
for candidate in "${JAVA_CANDIDATES[@]}"; do
    if [[ -x "$candidate/bin/java" ]] && "$candidate/bin/java" -version 2>&1 | head -n 1 | grep -q 'version "17\.'; then
        JAVA_HOME="$candidate"
        break
    fi
done
if [[ -z "$JAVA_HOME" ]]; then
    echo "Java 17 is required. Install a JDK 17 or set JAVA_HOME to its installation." >&2
    exit 1
fi
export JAVA_HOME
export PATH="$JAVA_HOME/bin:$PATH"

if [[ -z "$VERSION" ]]; then
    echo "Could not determine the package version from Cargo.toml" >&2
    exit 1
fi
if [[ -z "${ANDROID_KEYSTORE_FILE:-}" || -z "${ANDROID_KEYSTORE_PASSWORD:-}" || -z "${ANDROID_KEY_ALIAS:-}" || -z "${ANDROID_KEY_PASSWORD:-}" ]]; then
    echo "Set ANDROID_KEYSTORE_FILE, ANDROID_KEYSTORE_PASSWORD, ANDROID_KEY_ALIAS, and ANDROID_KEY_PASSWORD to sign the companion release APK." >&2
    exit 1
fi

cd "$ROOT_DIR"
cargo build --release
(cd android && ./gradlew :app:assembleRelease)

APK="$ROOT_DIR/android/app/build/outputs/apk/release/app-release.apk"
if [[ ! -f "$APK" ]]; then
    echo "Android release APK was not produced: $APK" >&2
    exit 1
fi

rm -rf "$DIST_DIR"
mkdir -p "$DIST_DIR"
install -m 0755 "$ROOT_DIR/target/release/$APP_NAME" "$DIST_DIR/$APP_NAME"
install -m 0644 "$APK" "$DIST_DIR/$COMPANION_NAME"
install -m 0644 "$ROOT_DIR/README.md" "$DIST_DIR/README.md"
echo "Release bundle created at $DIST_DIR"
