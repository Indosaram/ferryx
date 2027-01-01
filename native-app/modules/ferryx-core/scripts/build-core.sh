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
# The generator is a Rust program that ships without a lockfile; ours is committed beside this script.
generator="$PWD/../../node_modules/uniffi-bindgen-react-native"
cp scripts/ubrn.Cargo.lock "$generator/Cargo.lock"
ubrn() { cargo run --locked --quiet --manifest-path "$generator/crates/ubrn_cli/Cargo.toml" -- "$@"; }
NDK_VERSION=27.1.12297006
# The root workspace's size profile: this library is most of what a phone downloads for the module.
PROFILE=release-headless
# The generator reads the interface from the library's symbols; the app build strips them later.
export CARGO_PROFILE_RELEASE_HEADLESS_STRIP=false
# A phone target cannot link the build machine's OpenSSL, which scripts/build-remote.sh asks for.
unset OPENSSL_NO_VENDOR

case "$platform" in
  android)
    export ANDROID_NDK_HOME="${ANDROID_HOME:?set ANDROID_HOME}/ndk/$NDK_VERSION"
    [ -d "$ANDROID_NDK_HOME" ] || { echo "build-core: install the NDK $NDK_VERSION" >&2; exit 1; }
    args=(--config ubrn.config.yaml --and-generate --profile "$PROFILE")
    [ -z "${FERRYX_CORE_ABIS:-}" ] || args+=(--targets "${FERRYX_CORE_ABIS// /,}")
    ubrn build android "${args[@]}"
    # The Keystore side of the attach key, the upgrade store and the car's tokens, compiled from the
    # files the current app ships. jniChecks.js looks for every class Rust needs in the built app.
    templates=../../../mobile/android-templates
    kotlin=android/src/main/java/com/ferryx/mobile
    mkdir -p "$kotlin/auto"
    cp "$templates"/{NotificationTapBridge,PushPayloadDecoder,MailKeystoreBridge}.kt "$kotlin/"
    cp "$templates/auto/CarCredentialsStore.kt" "$kotlin/auto/"
    printf '%s\n' '-keep class com.ferryx.core.** { *; }' '-keep class com.ferryx.mobile.** { *; }' >android/proguard-rules.pro
    # The generator writes build.gradle anew; this is what src/test needs.
    printf '%s\n' '' 'android { testOptions { unitTests.returnDefaultValues = true } }' \
      "dependencies { testImplementation 'junit:junit:4.13.2' }" >>android/build.gradle
    ;;
  ios)
    export IPHONEOS_DEPLOYMENT_TARGET=16.4
    for target in aarch64-apple-ios aarch64-apple-ios-sim; do
      # Only the static library: the dynamic one of the same crate does not link for iOS.
      cargo rustc --locked --profile "$PROFILE" --target "$target" --manifest-path ../../../crates/ferryx-mobile-ffi/Cargo.toml --lib --crate-type staticlib
    done
    ubrn build ios --config ubrn.config.yaml --and-generate --profile "$PROFILE" --no-cargo
    ;;
  *) echo "build-core: unknown platform $platform" >&2; exit 2 ;;
esac

# What is committed is what gets built.
git diff --exit-code --stat -- src/generated || { echo "build-core: the generated bindings differ from the committed ones" >&2; exit 1; }
