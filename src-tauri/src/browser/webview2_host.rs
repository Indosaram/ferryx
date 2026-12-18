//! The window wry makes for each WebView2 page webview, and the one a failed create leaves.
//!
//! wry hosts every Windows webview in a `WRY_WEBVIEW` child window of the app window and creates
//! that window before the WebView2 environment and controller. When either fails, wry 0.55
//! returns the error without destroying the window, so an empty, visible 800x600 window would
//! stay over the app until it quits, showing stale pixels and taking the clicks under it. The
//! browser host lists the containers before it adds a page webview and, when the create fails,
//! destroys the ones the create added that host no webview ([`destroy_leaked_containers`]).

/// Class name wry registers for its webview container windows.
pub const CONTAINER_CLASS: &str = "WRY_WEBVIEW";

/// One `WRY_WEBVIEW` child of the host window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Container {
    pub hwnd: isize,
    /// Whether a WebView2 window lives inside it; a leaked container has none.
    pub hosts_webview: bool,
}

/// The containers in `after` that were not in `before` and host no webview.
pub fn leaked_containers(before: &[Container], after: &[Container]) -> Vec<isize> {
    after
        .iter()
        .filter(|container| {
            !container.hosts_webview && !before.iter().any(|old| old.hwnd == container.hwnd)
        })
        .map(|container| container.hwnd)
        .collect()
}

/// The direct `WRY_WEBVIEW` children of `parent`. Call on the thread that owns `parent`.
#[cfg(target_os = "windows")]
pub fn containers(parent: isize) -> Vec<Container> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetWindow, GW_CHILD, GW_HWNDNEXT,
    };

    let mut found = Vec::new();
    // SAFETY: GetWindow and GetClassNameW only read window state; a null result ends the walk.
    let mut child: HWND = unsafe { GetWindow(parent as HWND, GW_CHILD) };
    while !child.is_null() {
        let mut class = [0u16; 32];
        let len = unsafe { GetClassNameW(child, class.as_mut_ptr(), class.len() as i32) };
        let len = usize::try_from(len).unwrap_or(0);
        if String::from_utf16_lossy(&class[..len]) == CONTAINER_CLASS {
            found.push(Container {
                hwnd: child as isize,
                hosts_webview: !unsafe { GetWindow(child, GW_CHILD) }.is_null(),
            });
        }
        child = unsafe { GetWindow(child, GW_HWNDNEXT) };
    }
    found
}

/// Destroys the empty containers a failed create left under `parent` (see [`containers`] for
/// `before`) and returns how many there were. Call on the thread that owns `parent`, which
/// created them.
#[cfg(target_os = "windows")]
pub fn destroy_leaked_containers(parent: isize, before: &[Container]) -> usize {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;

    let leaked = leaked_containers(before, &containers(parent));
    for hwnd in &leaked {
        // SAFETY: each handle is a child window this thread created and nothing else holds.
        unsafe { DestroyWindow(*hwnd as HWND) };
    }
    leaked.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(hwnd: isize, hosts_webview: bool) -> Container {
        Container {
            hwnd,
            hosts_webview,
        }
    }

    #[test]
    fn only_new_empty_containers_are_leaked() {
        let before = [container(1, true), container(2, false)];
        let after = [
            container(1, true),
            container(2, false),
            container(3, true),
            container(4, false),
        ];
        assert_eq!(leaked_containers(&before, &after), vec![4]);
        assert!(leaked_containers(&after, &after).is_empty());
    }

    /// Real WebView2 creates on a hidden top-level window (the Windows runner has the runtime).
    #[cfg(target_os = "windows")]
    mod webview2 {
        use super::super::*;
        use crate::browser::data_paths;
        use std::num::NonZeroIsize;
        use std::path::{Path, PathBuf};
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WNDCLASSW,
            WS_OVERLAPPEDWINDOW,
        };
        use wry::raw_window_handle::{
            HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
        };

        /// wry's own arguments for a webview with autoplay on: the app and default profile.
        const SHARED_ARGS: &str =
            "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required";

        struct Host(isize);

        impl Host {
            fn new() -> Self {
                let class: Vec<u16> = "FerryxWebView2TestHost\0".encode_utf16().collect();
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(DefWindowProcW),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: std::ptr::null_mut(),
                    hIcon: std::ptr::null_mut(),
                    hCursor: std::ptr::null_mut(),
                    hbrBackground: std::ptr::null_mut(),
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class.as_ptr(),
                };
                // SAFETY: plain Win32 window creation on this thread; registering twice is harmless.
                let hwnd = unsafe {
                    RegisterClassW(&wc);
                    CreateWindowExW(
                        0,
                        class.as_ptr(),
                        class.as_ptr(),
                        WS_OVERLAPPEDWINDOW,
                        0,
                        0,
                        800,
                        600,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                    )
                };
                assert!(!hwnd.is_null(), "test host window");
                Self(hwnd as isize)
            }
        }

        impl Drop for Host {
            fn drop(&mut self) {
                unsafe { DestroyWindow(self.0 as HWND) };
            }
        }

        impl HasWindowHandle for Host {
            fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
                let hwnd = NonZeroIsize::new(self.0).ok_or(HandleError::Unavailable)?;
                // SAFETY: the window lives as long as `self`.
                Ok(unsafe {
                    WindowHandle::borrow_raw(RawWindowHandle::Win32(Win32WindowHandle::new(hwnd)))
                })
            }
        }

        fn page_webview(host: &Host, folder: &Path, args: &str) -> wry::Result<wry::WebView> {
            use wry::WebViewBuilderExtWindows;
            let mut context = wry::WebContext::new(Some(folder.to_path_buf()));
            wry::WebViewBuilder::new_with_web_context(&mut context)
                .with_additional_browser_args(args)
                .with_bounds(wry::Rect {
                    position: wry::dpi::LogicalPosition::new(0.0, 0.0).into(),
                    size: wry::dpi::LogicalSize::new(320.0, 240.0).into(),
                })
                .with_url("about:blank")
                .build_as_child(host)
        }

        fn scratch(name: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "ferryx-webview2-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).expect("scratch dir");
            dir
        }

        struct RestoreFolderVar(Option<std::ffi::OsString>);

        impl Drop for RestoreFolderVar {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => {
                        std::env::set_var(data_paths::WEBVIEW2_USER_DATA_FOLDER_VAR, value)
                    }
                    None => std::env::remove_var(data_paths::WEBVIEW2_USER_DATA_FOLDER_VAR),
                }
            }
        }

        fn lock_env() -> (std::sync::MutexGuard<'static, ()>, RestoreFolderVar) {
            let guard = data_paths::WEBVIEW2_ENV_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let saved = std::env::var_os(data_paths::WEBVIEW2_USER_DATA_FOLDER_VAR);
            std::env::remove_var(data_paths::WEBVIEW2_USER_DATA_FOLDER_VAR);
            (guard, RestoreFolderVar(saved))
        }

        #[test]
        fn a_named_profile_opens_under_a_webview2_folder_override() {
            let _env = lock_env();
            let root = scratch("override");
            let forced = root.join("forced");
            std::env::set_var(data_paths::WEBVIEW2_USER_DATA_FOLDER_VAR, &forced);
            let shared = data_paths::take_webview2_folder_override().expect("override folder");
            assert_eq!(shared, forced);

            let host = Host::new();
            let app = page_webview(&host, &shared, SHARED_ARGS).expect("app and default webview");
            let named_dir = data_paths::named_profile_dir(&root, "qa");
            let named = page_webview(
                &host,
                &named_dir,
                crate::browser::gestures::WEBVIEW2_AUTOPLAY_ARG,
            )
            .unwrap_or_else(|error| panic!("the named profile's webview was not created: {error}"));
            assert!(
                named_dir.join("EBWebView").is_dir(),
                "the named profile keeps its own WebView2 folder"
            );
            drop(named);
            drop(app);
        }

        #[test]
        fn a_failed_create_leaves_no_window_over_the_app() {
            let _env = lock_env();
            let folder = scratch("clash");
            let host = Host::new();
            let first = page_webview(&host, &folder, SHARED_ARGS).expect("first webview");
            let before = containers(host.0);
            assert_eq!(before.len(), 1);

            // A second environment on one folder with other arguments: WebView2's
            // ERROR_INVALID_STATE, the r8 failure.
            let error = page_webview(
                &host,
                &folder,
                crate::browser::gestures::WEBVIEW2_AUTOPLAY_ARG,
            )
            .err()
            .expect("the clashing create fails");
            assert!(
                error.to_string().to_ascii_uppercase().contains("8007139F"),
                "{error}"
            );
            assert_eq!(
                leaked_containers(&before, &containers(host.0)).len(),
                1,
                "wry leaves the failed create's container behind"
            );

            assert_eq!(destroy_leaked_containers(host.0, &before), 1);
            assert_eq!(containers(host.0), before, "only the leaked container goes");
            drop(first);
        }
    }
}
