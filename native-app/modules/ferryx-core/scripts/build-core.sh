#!/usr/bin/env bash
# Builds the Rust library for one platform and writes its React Native glue, before `expo prebuild`.
#
#   scripts/build-core.sh android|ios
#
# Needs cargo; Android also needs cargo-ndk and ANDROID_NDK_HOME (or ANDROID_HOME with one NDK).
# FERRYX_CORE_ABIS narrows the Android ABIs, for example "arm64-v8a".
set -euo pipefail
cd "$(dirname "$0")/.."
platform=${1:?usage: build-core.sh <android|ios>}
ubrn() { bun --bun ../../node_modules/uniffi-bindgen-react-native/bin/cli.cjs "$@"; }
# The generator reads the interface from the library's symbols; the app build strips them later.
export CARGO_PROFILE_RELEASE_STRIP=false
# A phone target cannot link the build machine's OpenSSL, which scripts/build-remote.sh asks for.
unset OPENSSL_NO_VENDOR

case "$platform" in
  android)
    if [ -z "${ANDROID_NDK_HOME:-}" ]; then
      ANDROID_NDK_HOME=$(ls -d "${ANDROID_HOME:?set ANDROID_HOME or ANDROID_NDK_HOME}"/ndk/* | sort -V | tail -1)
      export ANDROID_NDK_HOME
    fi
    args=(--config ubrn.config.yaml --and-generate --release)
    [ -z "${FERRYX_CORE_ABIS:-}" ] || args+=(--targets "${FERRYX_CORE_ABIS// /,}")
    ubrn build android "${args[@]}"
    # The Keystore side of the attach key, compiled from the file the current app ships.
    mkdir -p android/src/main/java/com/ferryx/mobile
    cp ../../../mobile/android-templates/{NotificationTapBridge,PushPayloadDecoder}.kt android/src/main/java/com/ferryx/mobile/
    printf '%s\n' '-keep class com.ferryx.core.** { *; }' '-keep class com.ferryx.mobile.** { *; }' >android/proguard-rules.pro
    ;;
  ios)
    export IPHONEOS_DEPLOYMENT_TARGET=16.4
    for target in aarch64-apple-ios aarch64-apple-ios-sim; do
      # Only the static library: the dynamic one of the same crate does not link for iOS.
      cargo rustc --locked --release --target "$target" --manifest-path ../../../crates/ferryx-mobile-ffi/Cargo.toml --lib --crate-type staticlib
    done
    ubrn build ios --config ubrn.config.yaml --and-generate --release --no-cargo
    ;;
  *) echo "build-core: unknown platform $platform" >&2; exit 2 ;;
esac
