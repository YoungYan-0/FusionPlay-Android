#!/usr/bin/env bash
# macOS / Linux equivalent of build_universal.ps1. A checkout may keep its SDKs
# in .tooling; otherwise use the caller's normal Flutter, Android and Rust SDKs.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
tools="$root/.tooling"
cd "$root/flutter"

suffix=""
case "${1:-}" in
    --sync-test)
        export ORG_GRADLE_PROJECT_fusionPlaySyncTest=true
        suffix="-SyncTest"
        ;;
    "") export ORG_GRADLE_PROJECT_fusionPlaySyncTest=false ;;
    *) echo "Usage: bash flutter/tool/build_universal.sh [--sync-test]" >&2; exit 2 ;;
esac

if [[ -x "$tools/flutter/bin/flutter" ]]; then
    export FLUTTER_ROOT="$tools/flutter"
    export PUB_CACHE="$tools/pub-cache"
fi
if [[ -d "$tools/android-sdk" ]]; then
    export ANDROID_HOME="$tools/android-sdk"
    export ANDROID_SDK_ROOT="$ANDROID_HOME"
    export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
    export GRADLE_USER_HOME="$tools/gradle"
fi
if [[ -d "$tools/rustup/toolchains" ]]; then
    export RUSTUP_HOME="$tools/rustup" CARGO_HOME="$tools/cargo" CARGO_TARGET_DIR="$tools/rust-target"
fi
# The Rust manifest directory pins a Windows host toolchain for desktop builds.
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-stable}"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export PATH="${FLUTTER_ROOT:+$FLUTTER_ROOT/bin:}$CARGO_HOME/bin:$HOME/.cargo/bin:$PATH"
export ANDROID_HOME="${ANDROID_HOME:-${ANDROID_SDK_ROOT:?Set ANDROID_HOME to your Android SDK}}"
if [[ -z "${JAVA_HOME:-}" && "$(uname -s)" == Darwin ]]; then
    JAVA_HOME="$(/usr/libexec/java_home)"
    export JAVA_HOME
fi

version="$(tr -d '\r\n' < "$root/VERSION")"
if [[ ! "$version" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)([-\ ].*)?$ ]]; then
    echo 'VERSION must begin with major.minor.patch' >&2
    exit 1
fi
code=$((10#${BASH_REMATCH[1]} * 10000 + 10#${BASH_REMATCH[2]} * 100 + 10#${BASH_REMATCH[3]}))
flutter pub get --enforce-lockfile
flutter build apk --release --no-pub \
    --build-name="$version" --build-number="$code" \
    --target-platform android-arm,android-arm64,android-x64 \
    --dart-define="FUSIONPLAY_VERSION=$version" \
    --obfuscate --split-debug-info="$PWD/build/symbols"

release="$root/artifacts/releases"
mkdir -p "$release"
apk="$release/FusionPlay-Android-$version$suffix.apk"
cp build/app/outputs/flutter-apk/app-release.apk "$apk"
(cd build/symbols && zip -q "$release/FusionPlay-$version$suffix-symbols.zip" ./*.symbols)
printf 'APK: %s\n' "$apk"
