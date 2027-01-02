# Native phone app release runbook

For the Expo app in `native-app/`. The Tauri app in `mobile/` keeps its own steps.
Releases are local: a build host produces unsigned artifacts, the owner's machine signs them.
No key, password or provisioning profile is copied to a build host or a hosted runner, and GitHub
Actions does not build, sign or publish these artifacts. No Expo cloud service is used.

## Over-the-air updates

**Over-the-air updates are disabled in the first release.** The app has no `expo-updates` and
downloads no code. Every change reaches users as a new store build (or, for test phones, a new
installed build).

## Build

Commit first: the build host builds the pushed `HEAD`. The command pushes a temporary
`ci/native-app-release-*` branch and deletes it when it ends.

```bash
bun native-app/scripts/release/release.mjs android --variant release
bun native-app/scripts/release/release.mjs ios --variant release            # device, unsigned
bun native-app/scripts/release/release.mjs ios-simulator --variant development
```

Android builds on `bb0cbcf0d1d3`, iOS on `maho-mac`; set `FERRYX_BUILD_ONLY_HOST` for another relay
line of the roster. Exit 3 means the host is busy: wait and run it again. One build at a time.

The result is in `native-app/dist/release/<platform>/`:

| Platform | Artifacts | `symbols/` |
|---|---|---|
| `android` | `ferryx-unsigned.apk`, `ferryx-unsigned.aab` | Hermes source map, R8 `mapping.txt`, unstripped native libraries |
| `ios` | `ferryx-unsigned.xcarchive` | Hermes source map, dSYMs |
| `ios-simulator` | `ferryx-simulator.app` | Hermes source map, dSYMs |

`build.json` names the commit and build number. **Keep the whole directory of every build that
reaches a phone or a store** (for example `~/ferryx-releases/mobile/<build number>/`): a crash report
can only be read with the symbols of exactly that build.

Each build fails when two clean prebuilds differ, when an artifact holds a secret or a key file, and
when it is above its budget in `native-app/scripts/release/size-budget.json`. Android is budgeted by
what one phone of each ABI gets from the AAB (download and installed size; the universal APK has no
budget), plus a loose total for the AAB. Raise a budget only in a reviewed commit that says what grew.

## Build numbers

One number serves Android `versionCode` and iOS `CFBundleVersion`. It is the higher of the number
derived from the version (2.0.0 -> 2000000) and one above the highest row of
`native-app/scripts/release/published.json`. `--build-number` is refused unless it is above every row.

**After publishing a build (test phone, TestFlight, Play or store), add its row to
`published.json` and commit it.** Before the first store upload, read the highest version code in
Play Console and the highest build number in App Store Connect and add them; neither has been read.

## Sign (owner's machine)

Android, with the key named every time:

```bash
cd native-app
bun scripts/release/sign-android.mjs --key upload --out dist/signed/ferryx.aab dist/release/android/ferryx-unsigned.aab
bun scripts/release/sign-android.mjs --key debug  --out dist/signed/ferryx.apk dist/release/android/ferryx-unsigned.apk
```

| `--key` | Key | Use |
|---|---|---|
| `local` | `~/.config/ferryx/android-local.jks`, created on first use | checks on your own devices; updates only installs signed by it |
| `debug` | `~/.android/debug.keystore` of the owner's MacBook | updating the sideloaded 1.4.0 on the owner's phone |
| `upload` | `mobile/upload-keystore.jks` with `mobile/keystore.properties` | the AAB for Play |

Android refuses an update signed by another key or with a lower version code.

iOS needs the profiles of `native-app/scripts/sign/` (App Group and push capabilities first):

```bash
bun native-app/scripts/sign/sign.mjs --profiles <directory> --identity <certificate SHA-1> \
  native-app/dist/release/ios/ferryx-unsigned.xcarchive
bun native-app/scripts/release/inspect.mjs native-app/dist/release/ios/ferryx-unsigned.xcarchive
```

The signed app is `Products/Applications/*.app` inside the archive. Install it on an AdHoc device with
`xcrun devicectl device install app`, or export it for TestFlight with `xcodebuild -exportArchive`.
Uploading to TestFlight or Play needs the owner's decision and is not part of these commands.

## Crash reports

`native-app/modules/ferryx-crash` captures crashes and hangs only after the user turns it on, keeps at
most 20 reports on the phone (not backed up, never sent) and stores code locations only. On Android,
native crashes and ANRs need Android 11 or later and are read at the next start; native stack frames
need Android 12 or later. On iOS, signal crashes and hang stacks come from MetricKit, which delivers
them later.

Read a stack with the build's symbols: `retrace symbols/mapping.txt` for Java frames,
`bunx metro-symbolicate symbols/index.android.bundle.map` for `jsFrames`, and `ndk-stack` or
`llvm-addr2line` with the libraries of `native-libraries.tar.gz` for native frames.

To check capture on a phone, build with `--crash-qa`. That build has a receiver that any app on the
phone can call to crash it. **Never publish a crash QA build.**

```bash
r="<app id>/com.ferryx.crash.qa.CrashQaReceiver"
adb shell am broadcast -n $r --es do optin          # also: optout, js, native, hang, export
adb shell am broadcast -n $r --es do js --es plant "text that must not appear"
adb pull /sdcard/Android/data/<app id>/files/crash-reports
```

## Rollback

There is no over-the-air path and no store allows a lower build number, so a rollback is a **new
build of the last good commit with a higher build number**.

1. Play: halt the staged rollout in Play Console. App Store: pause the phased release. This stops new
   installs; it does not change phones that already updated.
2. In a worktree at the last good commit, run the build command above. If `published.json` there does
   not list the bad build, pass `--build-number` above it.
3. Sign with the same key as the installed app and publish or install over it. Never uninstall
   first: that deletes the user's data.
4. Add the row to `published.json` on the main line.

A rollback must still read the data the bad build wrote. If it changed a stored format, fix forward
instead. Returning from 2.x to the Tauri 1.4.x app follows the same rule (version code above the
installed one, same key) and is only safe while 2.x has not migrated the stored data one way.

## Install a QA build on a real iPhone

The development variant (`com.ferryx.mobile.next`) has no extensions, App Group or push, so a wildcard
development profile signs it. Build on a Mac build host, sign and install on the Mac the phone is paired
with. Nothing is registered at Apple and no key leaves that Mac.

```bash
# from a clean, committed checkout; exit 3 means the build host is busy, run it again
bun native-app/scripts/release/release.mjs ios --variant development --out /tmp/ferryx-ios
xcrun devicectl list devices                     # the UDID
bun native-app/scripts/sign/device.mjs --device <UDID> /tmp/ferryx-ios/ferryx-unsigned.xcarchive
```

The phone has to be unlocked; a first install may need "Trust" on the phone, and a codesign keychain
dialog needs the Mac's password. The device checks build the same way with
`FERRYX_QA_HOST=<LAN address of the test peer> native-app/modules/ferryx-core/qa/build.sh ios <peer key>`
(allow "local network" on the phone when asked).
