# Browser engines

Ferryx browser tabs run on one of two engines. The system webview is the default and the fallback. The Chromium engine is an optional download that adds Chrome Web Store extensions and logins shared across tabs.

## The two engines

| | System webview | Chromium engine |
| --- | --- | --- |
| What it is | The OS webview, driven through wry | CEF 156.2.0 (Chrome style, via cef-rs), a separate process |
| macOS | WKWebView | Engine app in a frameless window placed over the pane |
| Windows | WebView2 | Engine as a child window of the Ferryx window |
| Linux | WebKitGTK | Engine window reparented into the Ferryx X11 window (X11 or XWayland); on native Wayland, tabs painted off screen and shown on a subsurface over the pane |
| Ships with Ferryx | Yes | No, downloaded on demand |
| Process model | Inside the Ferryx process | One engine process per browser profile, shared by all tabs of that profile |

The system webview is a standing decision. See `OS_WEBVIEW_LIMITS.md` for what it can't do.

## Chromium engine install

Download it from Settings > Browser > Chromium Engine. The button reads Download, then Remove once the engine is installed.

| Item | Value |
| --- | --- |
| Engine version | `156.2.0-ferryx.3` (`ENGINE_VERSION` in `src-tauri/src/browser/engine_install.rs`); an installed `156.2.0-ferryx.2` or `156.2.0-ferryx.1` still runs (`SUPPORTED_ENGINE_VERSIONS`) |
| Install dir | `<app data>/browser-engine/156.2.0-ferryx.3_<sha12>` |
| Profile data | `<app data>/browser-cef/<profile>` |
| Private tabs | In memory, no profile dir |
| Data root override | `FERRYX_DATA_DIR` replaces `<app data>` for the install dir and the profile dirs |
| Manifest override | `FERRYX_BROWSER_ENGINE_MANIFEST_URL` points a test or staging build at another manifest |

Once the engine is installed, new tabs use it. Tabs that are already open keep the engine they started with.

### Measured sizes

Published `156.2.0-ferryx.2` archives; on disk is the unpacked size of the zip entries.

| OS | Download | On disk |
| --- | --- | --- |
| macOS | 149.6 MB zip | 345.7 MB, 517 files |
| Windows | 189.7 MB zip | 437.3 MB, 240 files |
| Linux x86_64 | 375.5 MB zip | 1.59 GB, 233 files; `libcef.so` alone is 1.48 GB |

### Update model

- The app pins the engine version it was built for. A manifest for any other version is refused.
- The download is checked against the manifest `sha256` and `size`. A mismatch aborts the install.
- The archive is unpacked into a `.staging-<uuid>` directory and renamed into place, so a half-finished install is never picked up. An archive entry with an absolute path or `..` rejects the whole archive.
- A new Ferryx version that needs a new engine version asks for a new download.
- Remove deletes the install dir. Open Chromium tabs keep running until they are closed.
- On Windows the install also grants read access to the AppContainer SIDs. The engine sandbox needs it.
- On macOS the engine and its helper apps keep their executable bits from the zip.

### Microsoft Store build

The Store package can't take the engine the way the direct download does without care, because Store policy 10.2.2 forbids changing the app's described function by fetching code later. Policy 10.1.5 allows acquiring add-ons or extensions that enhance the product, with user consent, after the first install. Two paths fit that.

| Path | How | Status |
| --- | --- | --- |
| Runtime download (chosen) | The same Settings > Browser > Chromium Engine download as the direct build: the user asks for it, the manifest is ed25519-signed, the archive is sha256-checked, and the engine lands in the app's data dir, never in the package's install dir. The Store listing names the optional Chromium engine and the download, so the function doesn't change behind the user's back | Same code as the direct build. The release key is in `TRUSTED_MANIFEST_KEYS` and the manifest is published (see Published releases) |
| MSIX optional package | Ship the engine as an optional package in a related set with the main package, so the Store installs and updates it | Not built. An optional package that runs code must be in a related set, and submitting optional packages or related sets to the Store needs Microsoft's approval. Revisit if certification rejects the runtime download |

Store policy 10.2.1 requires a browsing product to use Chromium or Gecko no more than 2 major versions behind upstream. The system webview (WebView2) is Chromium-based and updated by Windows. The pinned engine (CEF 156) has to be re-pinned in step with Chromium releases, which happens through the update model above.

The packaged app runs with `runFullTrust`, so the engine process and its AppContainer read grant should work as in the direct build, and the engine under the app data dir should go with the package when the Store app is removed. Neither has been measured on a Store build yet.

## Downloads: the reqwest re-fetch path

Page downloads normally go through the engine's own download handler: the CEF `DownloadHandler` on Chromium tabs, and WKDownload, the WebView2 download operation or WebKitDownload on system-webview tabs. Ferryx still has one path that fetches the file again itself with reqwest and the tab's cookies (`browser_download_with_session` calling `download::download_url_with_cookies`). It stays, for these reasons:

- On a system-webview tab, a link the trusted bridge intercepts (a download link the user clicked, or one that needs confirmation) is cancelled in the page and handed to Ferryx as a URL. The engine never starts that download, so Ferryx has to fetch it. The fetch sends the cookies the webview itself would send for that URL, `HttpOnly` included.
- "Ask where to save" on a system-webview tab: the native download hook runs on the main thread and can't wait for a save dialog, so the download is handed to the pane's Save prompt, which saves through this path.
- The browser CLI `download start` and the `cmd_browser_download_with_cookies` command save a URL that no page started.
- Unlike the webview's native downloads, the reqwest path can be cancelled, and it reports progress on the shelf. The system webviews give no handle to stop a native download, so those show on the shelf without Cancel.

Limits of the re-fetch: it is a second request, so a one-time URL or a POST-only download can fail where the engine's own download would work. Chromium tabs don't use it: their downloads go through the engine and support pause, resume and cancel.

## Capabilities per OS

"Yes" means it was checked by hand or by a gate in the 2026-11-01 plan status. "In code" means the 2026-12-07 browser parity work implemented it, but it has not been run on that OS yet (Windows and Linux code has not been compiled either). "Not verified" means the sources don't say. "Not available" means the engine doesn't exist on that OS yet.

| Capability | macOS webview | macOS Chromium | Windows webview | Windows Chromium | Linux webview | Linux Chromium (X11 / XWayland) |
| --- | --- | --- | --- | --- | --- | --- |
| Page rendering | Yes | Yes | Yes | Yes | Yes | Yes, in CI under Xvfb and XWayland |
| Chrome Web Store extensions and popups | No | Yes | No | Yes | No | Yes, Web Store install and removal in the CI UI audit (Xvfb) |
| Extension management | No | Yes, Settings > Browser > Extensions | No | Yes, Settings > Browser > Extensions | No | Yes, Settings > Browser > Extensions |
| Shared logins and cookies across tabs of a profile | Not verified | Yes, one engine per profile | Not verified | Yes, one engine per profile | Not verified | One engine per profile, not verified by hand |
| Cookie persistence across restart | Not verified | Yes, checked by killing the engine | Not verified | Yes, checked by killing the engine | Not verified | Not verified |
| Popups, target=_blank, window.open as Ferryx tabs | In code: a user-initiated popup opens a tab, anything else asks first with "Open in new tab?" | Yes. In code: popups without a user gesture are blocked, a background disposition opens without focus, and each opener is rate-capped | In code, as macOS webview | Yes, plus the macOS Chromium gating (in code) | In code, as macOS webview | Not verified; the gating is in code |
| DevTools | In code: the toolbar's DevTools button calls `cmd_browser_open_devtools`, which opens the Web Inspector through Tauri's `devtools` feature (enabled in `src-tauri/Cargo.toml`, with `macos-private-api` so release builds keep it). Checked 2026-12-09 by reading that path and by `BrowserToolbar.devtools.test.tsx` (button -> command); not opened by hand | In code: the same command routes an engine tab to `cef_engine::show_devtools` (`Command::ShowDevTools`, Chromium's own DevTools window). Checked as the webview column; not opened by hand | In code, as macOS webview (WebView2 DevTools) | In code, as macOS Chromium | In code, as macOS webview (WebKitGTK inspector) | In code, as macOS Chromium |
| Page and blank tab follow the Ferryx theme | In code (`NSAppearance` and the under-page background) | In code (engine color scheme and background) | In code (WebView2 profile color scheme; the default and private profiles share the app's profile) | In code | In code (GTK prefer-dark) | In code |
| Typed load-error codes (dns, connection-refused, timeout, offline, tls, ats, not-found, network) | In code. `ats` (NSURLErrorDomain -1022) now appears only in a bundle without the plain-http exception below, such as a dev bundle whose `Info.plist` was written before it | No. A refused engine reload or navigate ends the load with its message, without a code | In code | No, as macOS Chromium | In code | No, as macOS Chromium |
| Reload or Retry after a failed load | In code: loads the address the engine reported with the failure (`BrowserState.failedUrl`, from `NSErrorFailingURLStringKey`), else the tab's `url`, not the page still on screen; the CLI and remote `reload` do the same | Engine reload | In code, as macOS webview (the address from the navigation's `NavigationStarting`, after redirects) | Engine reload | In code, as macOS webview (WebKitGTK's failing URI) | Engine reload |
| Certificate and HTTP auth challenges | In code ("Proceed once", credentials form) | In code, with engine `156.2.0-ferryx.2`: certificate errors, HTTP logins and proxy logins use the same challenge bar (`cef_engine/challenges.rs`). With `ferryx.1` installed, Chromium's defaults apply (error page or raw 401) | In code | In code, as macOS Chromium | In code | In code, as macOS Chromium |
| Plain `http://` pages | In code: `src-tauri/Info.plist` (and the dev bundle plist from `scripts/macos-dev-runner.sh`) sets App Transport Security `NSAllowsArbitraryLoadsInWebContent`, so WKWebView loads them; the app's own URLSession traffic keeps full ATS | Not affected by that key: the engine is a separate app on its own network stack | Not applicable (no ATS) | Not applicable (no ATS) | Not applicable (no ATS) | Not applicable (no ATS) |
| Address bar connection marker | In code (`ui/src/components/browser/UrlSecurityIcon.tsx`, before the host in the classic toolbar and in Browser mode's contents header, `ui/src/components/browser/maho/MahoContentsHeader.tsx`, whose address button names the state): a lock for https, an open lock "Not secure" for http, a warning "Not secure (certificate error)" for https on a host the tab's engine loads past a certificate the user accepted (`BrowserState.certificateOverridden`, `src-tauri/src/browser/certificate_overrides.rs`); none for about:, file: or data: | The classic toolbar is hidden and the tab draws its own; Browser mode's contents header still shows the marker, from the host's `certificateOverridden` | In code, as macOS webview | As macOS Chromium | In code, as macOS webview | As macOS Chromium |
| Crash restore | Not applicable | In code: the engine restarts up to 3 times per 60 s and reopens its tabs at their URLs; after that the pane offers Reload | Not applicable | In code, as macOS Chromium | Not applicable | In code, as macOS Chromium |
| Agent cookie read includes `HttpOnly` | In code (the webview cookie store) | In code (CDP `Network.getCookies`) | In code | In code | In code | In code |
| Hard reload | `reloadFromOrigin` | Engine reload with ignore-cache | In code (CDP `Page.reload` with `ignoreCache`) | Engine reload with ignore-cache | `reload_bypass_cache` | Engine reload with ignore-cache |
| Back/forward from the engine's own history | WKWebView history | Engine history | In code (WebView2 `GoBack`/`GoForward`, `HistoryChanged`) | Engine history | In code (WebKitGTK back-forward list) | Engine history |
| Trusted agent keypress | Yes, AppKit `NSEvent` | Yes, CDP key events | In code (CDP `Input.dispatchKeyEvent`) | Yes, CDP key events | No, typed `UNSUPPORTED` | Not verified |
| User agent | Safari UA, no Chrome token | Engine default, not spoofed | Chrome UA with the installed WebView2 major version | Engine default, not spoofed | WebKitGTK Safari UA, no Chrome token | Engine default, not spoofed |
| Agent observe and act inside frames | Same-origin frames: in code (observe.js enters each reachable `contentDocument`; click points are mapped through each frame's content box). Cross-origin frames are listed with `entered: false` and reason `frame_unsupported`: WKWebView can evaluate in a frame only with a `WKFrameInfo`, which the host never receives for frames it did not message from | In code: the engine's flattened child sessions (`Target.setAutoAttach`) are entered in their own isolated worlds, refs become `f<N>:<ref>`, and clicks are offset by the frame owner's content box (`agent/cdp_automation.rs`). Each frame's origin needs its own grant (`frame_grant_required`); an engine without forwarded CDP events gets `engine_update_required` | Same-origin frames as macOS webview; cross-origin `frame_unsupported` (WebView2's frame CDP sessions are not wired) | In code, as macOS Chromium | As Windows webview | In code, as macOS Chromium |
| Agent network log (`browser.network.list`, `browser.network.body`) | No: typed `UNSUPPORTED` with reason `system_webview` (WKWebView has no page request observer) | In code: CDP `Network.*` events in a per-tab ring of 500 requests, recorded from the first call; credential headers, cookies and secret URL parameters redacted; bodies need an eval grant and are capped (64 KiB default, 1 MiB max) | No, as macOS webview (WebView2's `WebResourceResponseReceived` is not wired) | In code, as macOS Chromium | No, as macOS webview | In code, as macOS Chromium |
| Agent drag (`act` kind `drag`) | No: typed `UNSUPPORTED` with reason `system_webview` (synthetic DOM drag events are untrusted and most drop targets ignore them) | In code: trusted `Input.dispatchMouseEvent` press, steps and release; an HTML5 drag the page starts is intercepted (`Input.setInterceptDrags`) and delivered with `Input.dispatchDragEvent` | No, as macOS webview | In code, as macOS Chromium | No, as macOS webview | In code, as macOS Chromium |
| Agent viewport and device emulation (`browser.viewport.set`, `browser.viewport.reset`) | No: typed `UNSUPPORTED` with reason `system_webview` (the page lays out at the pane's size) | In code: `Emulation.setDeviceMetricsOverride`, touch emulation and an optional user-agent override until reset | No, as macOS webview | In code, as macOS Chromium | No, as macOS webview | In code, as macOS Chromium |
| Media the engine cannot play (H.264, AAC, Widevine) | Plays through the platform | In code: a page-world probe reports a media decode or unsupported-source error, or a refused `requestMediaKeySystemAccess`, and the pane offers "Open this page in the system engine"; the choice is kept per site in `browser-site-engines.json` and later tabs for that site open on the system webview (a named macOS profile keeps Chromium). Needs an engine that forwards CDP events | Plays through the platform | In code, as macOS Chromium | Depends on the GStreamer plugins installed | In code, as macOS Chromium |
| Local `file://` types | html, htm, xhtml, pdf, png, jpg, jpeg, gif, webp, txt, md and json (no svg), on every engine (`LOCAL_FILE_EXTENSIONS` in `src-tauri/src/browser/security.rs`) | Same | Same | Same | Same | Same |
| Named profiles | No, macOS WebKit rejects them | Yes, `browser-cef/<profile>` | Yes | Yes, `browser-cef/<profile>` | Yes | Yes, `browser-cef/<profile>` |
| Sandbox | Not verified | Not verified; the engine is now Developer ID signed and notarized, but the sandbox has not been checked | Not verified | Yes, after the AppContainer read grant | Not verified | Namespace sandbox where user namespaces are allowed, otherwise off (see Linux) |

### Linux

The Chromium engine runs on Linux. `platform_key()` in `src-tauri/src/browser/engine_install.rs` returns `linux-x86_64` or `linux-aarch64`, so Linux installs the same way as the other OSes from Settings > Browser > Chromium Engine. `scripts/browser-engine/release-engine.mjs` bundles `engine-linux-<arch>.zip` with `ferryx_engine` at its root.

Placement (`src-tauri/src/browser/cef_engine/linux.rs`): on X11 and XWayland (Ferryx started with `GDK_BACKEND=x11`) the engine reparents each tab's window into the Ferryx toplevel X window and places it in pixels, as on Windows.

Native Wayland (off-screen tabs): a native Wayland Ferryx window has no X window id, and another client's surface can't be placed inside it. There Ferryx starts the engine with `--ferryx-osr` (`engine_parent` returns `OFFSCREEN_PARENT`) and every tab is a windowless CEF browser:

- Painting (`crates/ferryx-browser-engine/src/engine/osr.rs`): CEF's software `OnPaint` (BGRA with dirty rectangles) is copied, damage only, into a shared-memory file the engine creates under `$XDG_RUNTIME_DIR` (mode 0600, random name). The file holds three frame slots (`crates/browser-engine-protocol/src/osr.rs`: `BufferLayout`, `SlotDamage`). The engine announces it with `osr-buffer` and each frame with one `osr-frame <tab> <generation> <slot> <damage>` line, so no pixel crosses the pipe. A `<select>` list or other popup widget (`OnPopupShow`/`OnPopupSize`, `PET_POPUP`) is composited over the page in the slot. `OnAcceleratedPaint` (dmabuf) is not used: a dmabuf frame would need a `zwp_linux_dmabuf_v1` import in Ferryx and is left for later. The engine's Ozone platform is X11 when `DISPLAY` is set (XWayland; system clipboard and DevTools windows work), otherwise headless.
- Showing (`src-tauri/src/browser/cef_engine/wayland_osr.rs`): Ferryx opens and unlinks the file, makes it a `wl_shm` pool whose slots are `wl_buffer`s, and attaches them to a desynchronized `wl_subsurface` of the window over the pane, with a `wp_viewport` mapping the device-pixel frame onto the pane. The compositor reads the engine's pages directly. As with the native terminal's subsurface, the objects live on a private event queue of GTK's `wl_display`, and the subsurface has an empty input region. A released `wl_buffer` hands its slot back to the engine (`osr-release`). Hiding the tab (inactive tab, drag, overlay) unmaps the subsurface before the engine hears of it, so a drag never shows the page over another pane.
- Input (`ui/src/components/browser/BrowserOffscreenInput.tsx`, `src-tauri/src/ipc/browser_osr.rs`): the pane's element under the subsurface takes pointer, wheel and key events and a hidden textarea at the page's caret takes input-method composition; they go to the engine as `osr-mouse`, `osr-wheel`, `osr-key`, `osr-ime` and `osr-focus` (CEF `Send*Event` and `Ime*`). The page's cursor (`OnCursorChange`) and caret (`OnImeCompositionRangeChanged`) come back as `browser_osr_cursor` and `browser_osr_caret`. Chords Ferryx claims (its capture-phase shortcuts) don't reach the page. The tab has no Chrome toolbar, so the pane shows Ferryx's own toolbar, as for the system webview.
- Device scale: the pane rectangle stays in pixels and `osr-scale` sends the window's scale, so the page lays out in CSS pixels and paints at device resolution.
- Agent automation (CDP) is unchanged: it talks to the engine's DevTools endpoint, which windowless browsers have too.

Fallback: when the compositor lacks `wl_subcompositor`, `wl_shm` or `wp_viewporter`, or `FERRYX_DISABLE_BROWSER_OSR=1` is set, an installed engine reports `Installed` with `inactive: "wayland-session"` (`WAYLAND_REASON`) and `inactiveDetail` naming the cause (`no-wl-subcompositor`, `no-wl-shm`, `no-wp-viewporter`, `no-wayland-surface`, `osr-disabled`; `OffscreenUnavailable`). Settings names the cause and says to start Ferryx with `GDK_BACKEND=x11`, every browser tab uses WebKitGTK, and a tab that asked for Chromium shows the fallback notice in the pane.

Sandbox (`crates/ferryx-browser-engine/src/engine/linux_sandbox.rs`): the engine lives in the user's data dir, where `chrome-sandbox` can never be setuid root, so the setuid sandbox isn't shipped. Chromium's namespace sandbox is used when unprivileged user namespaces are allowed. Where the kernel or its policy denies them (for example Ubuntu's AppArmor restriction), the engine runs without the sandbox and says so on stderr. Not yet checked on a real GPU desktop.

The `.deb` declares `libxtst6`, which the engine needs for input.

### macOS signing

The published macOS engines (`156.2.0-ferryx.1` and `156.2.0-ferryx.2`, built 2026-12-09; `156.2.0-ferryx.3`, built and signed on maho-mac and notarized on the owner's Mac 2026-12-18) are signed with `Developer ID Application: Indo Yoon (5DUM8WPB4C)` under the hardened runtime, notarized, and stapled. `spctl --assess --type execute` on the app unpacked from the published zip reports `accepted, source=Notarized Developer ID`. The outer app carries `scripts/browser-engine/entitlements/engine.plist` (allow-jit, allow-unsigned-executable-memory, audio-input, camera) and each helper app carries `helper.plist` (allow-jit, allow-unsigned-executable-memory).

From `156.2.0-ferryx.3` on, the base helper (`ferryx_engine Helper.app`) carries `utility-helper.plist` instead: `helper.plist` plus `disable-library-validation`. That helper hosts Chromium's utility services, including the on-device translation service behind the page Translator API. The service loads TranslateKit (`libtranslatekit.so`), which Chromium's component updater downloads into the profile's `TranslateKit/` folder. Google signs that library with its own team ID (`EQHXZ8M8AV`). Under library validation the load fails with "mapping process and mapped file (non-platform) have different Team IDs", so `Translator.availability` reports `downloadable` and the model downloads, but every `Translator.create` rejects with "Unable to create translator". This was measured on the `156.2.0-ferryx.2` engine. The renderer, GPU, plugin and alerts helpers keep library validation on. The model is fetched once by the engine, not by the page; inference runs locally, and no page text leaves the machine. The published `156.2.0-ferryx.1` and `156.2.0-ferryx.2` engines predate this change and cannot translate on macOS.

### Windows and Linux signing

The published Windows engines are not Authenticode-signed: the build host has no code-signing certificate, and `engine-windows-x86_64.json` records `"codeSigned": false`. Linux engines are never code-signed. On both, integrity comes from the ed25519-signed manifest's sha256 and size, which the app checks before it unpacks anything.

### Published releases

| Release | For apps with `ENGINE_VERSION` | Platforms |
| --- | --- | --- |
| [`browser-engine-156.2.0-ferryx.1`](https://github.com/Indosaram/ferryx/releases/tag/browser-engine-156.2.0-ferryx.1) | `156.2.0-ferryx.1` (v2026.1203.1 and earlier); engine built from the `v2026.1203.1` source | macos-aarch64, windows-x86_64, linux-x86_64 |
| [`browser-engine-156.2.0-ferryx.2`](https://github.com/Indosaram/ferryx/releases/tag/browser-engine-156.2.0-ferryx.2) | `156.2.0-ferryx.2` (main after v2026.1203.1) | macos-aarch64, windows-x86_64, linux-x86_64 |
| [`browser-engine-156.2.0-ferryx.3`](https://github.com/Indosaram/ferryx/releases/tag/browser-engine-156.2.0-ferryx.3) | `156.2.0-ferryx.3`: off-screen tabs on macOS and Windows, and the macOS utility helper that can load TranslateKit | macos-aarch64, windows-x86_64, linux-x86_64 |

The `ferryx.1` and `ferryx.2` manifests are signed with the release key created on 2026-11-02 (`E4hDSjwJ9pydchacNAataX+j2/nWHaZ3csiXV7VrTKs=`). Its private half was lost, so `ferryx.3` is signed with the key created on 2026-12-18 (`jz0m4medX7T8ZT1GUl9Un/jZDhvuRkPogbHeeV4m56M=`). `TRUSTED_MANIFEST_KEYS` lists both; shipped apps pin their own manifest URL, so none of them ever reads a manifest the new key signed. No `linux-aarch64` engine is published (there is no aarch64 Linux build host). On that platform Settings still offers the download, and the install stops with `Unsupported { platform: "linux-aarch64" }` because the manifest has no entry for it; tabs keep using WebKitGTK.

## Extensions

- Chrome Web Store installs work in Chromium tabs. The Chrome-style toolbar extension menu is drawn inside the pane.
- Settings > Browser > Extensions lists the profile's extensions and enables, disables, pins and removes them. Remove asks for confirmation in Ferryx first. Details and options open as a Ferryx Chromium tab.
- These changes go through the engine. CEF 156 has no `CefExtension` API (it was removed upstream with the Alloy runtime), so the engine keeps one hidden browser on Chrome's `chrome://extensions` WebUI and runs each command there (`crates/ferryx-browser-engine/src/engine/extensions.rs`). Chromium shows its own uninstall confirmation on top while a removal runs.
- System-webview tabs can't run Chrome extensions. They show an "Install engine" prompt that leads to Settings > Browser > Chromium Engine.
- Measured on macOS: uBlock Origin Lite installed from the Web Store in one tab appears in another tab's Extensions menu, and it survives an engine restart. On Windows, uBlock Origin Lite and a VPN extension popup worked.

## Media and DRM

| Case | Status |
| --- | --- |
| H.264 and AAC | Not supported. The standard CEF build has proprietary codecs off, so a site that serves only H.264 or AAC fails to play |
| Widevine (Netflix, Disney+, Spotify web) | Not supported, needs an owner decision |

Enabling H.264 and AAC needs a custom CEF build with `proprietary_codecs=true` and `ffmpeg_branding=Chrome`. That build comes with codec licensing questions that need an owner decision before anyone builds it.

Widevine playback needs the host app to be VMP-signed. That is Google Widevine VMP signing, for example through castLabs EVS, and it needs Google approval. Ferryx has no such signing, so the Chromium engine does not play DRM video.

## Google sign-in

Google may block sign-in inside embedded browsers with "This browser or app may not be secure".

- The Chromium engine uses the engine-default user agent with no spoofing, and the full Chrome-style runtime. That's the best chance of passing, but it isn't guaranteed.
- The system webview is more likely to be blocked.
- Signing the browser itself into a Google account, or Chrome Sync, isn't available in CEF.

When a system-webview tab lands on an identity provider's refusal page (Google
`disallowed_useragent` or "This browser or app may not be secure"; Apple, Microsoft or Okta
"unsupported browser"), a bar above the page offers a handoff that keeps the user in Ferryx.
`src-tauri/src/browser/sign_in_handoff.rs` builds the offer and
`ui/src/components/BrowserSignInHandoffBar.tsx` shows it:

| Platform | Engine installed | Offered first | Then |
| --- | --- | --- | --- |
| macOS | yes | Sign in with Chromium engine (same profile) | Sign in with macOS (`ASWebAuthenticationSession`), then Open in default browser after "Not now" |
| macOS | no | Install Chromium engine and sign in | Sign in with macOS, then Open in default browser after "Not now" |
| Windows, Linux | yes | Sign in with Chromium engine (same profile) | Open in default browser after "Not now" |
| Windows, Linux | no | Install Chromium engine and sign in | Open in default browser after "Not now" |
| Any | unusable or unsupported | Sign in with macOS where available, otherwise Open in default browser | Open in default browser after "Not now" |

Windows and Linux have no OS web-authentication session
(`src-tauri/src/browser/auth_session/unsupported.rs` reports it as unavailable), so the Chromium
engine is their in-app path. Cancelling any handoff leaves the original tab as it was.

## Fallback behavior

| Situation | Result |
| --- | --- |
| Engine not installed | New tabs use the system webview |
| Platform without an engine build (any OS/arch `platform_key()` doesn't name) | Tabs use the system webview, status is `Unsupported` |
| Linux on a native Wayland session whose compositor lacks `wl_subcompositor`, `wl_shm` or `wp_viewporter`, or with an engine older than `156.2.0-ferryx.3` (the published `156.2.0-ferryx.2` has no off-screen tabs on any OS) | Tabs use WebKitGTK, status is `Installed` with `inactive: "wayland-session"` and the cause in `inactiveDetail` |
| Engine process exits or refuses a command | Ferryx closes that profile's Chromium tabs |
| Engine window closed inside the engine | Ferryx reaps the engine and closes the Ferryx tab |

## Known gaps

- Linux on native Wayland: off-screen tabs paint in software (no dmabuf `OnAcceleratedPaint`), drag-and-drop of files into the page isn't forwarded, and the input-method window follows the caret only as far as CEF reports it.
- Chromium tabs: no typed load-error codes. Certificate and HTTP/proxy auth challenges need engine `156.2.0-ferryx.2`; a tab on an installed `ferryx.1` gets Chromium's defaults.
- The Windows engine is not Authenticode-signed (no certificate on the build host).
- No `linux-aarch64` engine is published.
- The Linux engine is large: `libcef.so` is 1.48 GB unpacked and the zip is 375 MB.

## Source

| Topic | File |
| --- | --- |
| Install, verify, unpack | `src-tauri/src/browser/engine_install.rs` |
| Engine process driver | `src-tauri/src/browser/cef_engine/mod.rs` |
| Engine process | `crates/ferryx-browser-engine/src/engine/mod.rs` |
| Data dirs and install commands | `src-tauri/src/ipc/browser.rs` (`engine_data_dir`, `cmd_browser_engine_*`) |
| Settings UI | `ui/src/components/settings/BrowserEngineGroup.tsx` |
