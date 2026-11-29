//! Quick Look (BRAI-467, macOS): the web app's "Preview" of a file (issue attachments, bookmark
//! files) shows it in the system's Quick Look panel instead of the web viewer.
//!
//! The page calls the bridge command `brainitive_quick_look {url, name}` (`bridge.rs`). The file
//! must be on the **current server's origin**; Rust loads it with that tab's cookies (only sent to
//! that origin — reqwest drops them on a redirect to another host; redirects follow the instance
//! check's rules: allowed origins, never https → http), at most [`MAX_BYTES`], into a private
//! folder `<app cache>/quicklook/<id>/<name>` (0700 / 0600, quarantined like a download). Only the
//! latest preview is kept; the folder is cleared at start. Windows / Linux answer `false` and the
//! web app shows its own viewer.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tauri::{AppHandle, Manager, Webview};
use url::Url;

use crate::server::ServerOrigin;

/// Largest file shown in Quick Look.
pub const MAX_BYTES: u64 = 200 * 1024 * 1024;

/// The file's address, if it is on the current server's exact origin.
pub fn file_url(origin: &ServerOrigin, raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    origin.contains(&url).then_some(url)
}

/// The name the preview shows: the page's name for the file, else the URL's last segment,
/// cleaned like a download's (no path, no bidi / control characters, never empty or hidden).
pub fn preview_name(name: Option<&str>, url: &Url) -> String {
    let suggested = name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .or_else(|| url.path_segments().and_then(|mut s| s.next_back()).map(str::to_string))
        .unwrap_or_default();
    crate::downloads::clean_name(&suggested)
}

/// `Some(reason)` when a file of `declared` bytes (Content-Length) or `received` so far is too big.
pub fn too_large(declared: Option<u64>, received: u64) -> Option<&'static str> {
    (declared.unwrap_or(0) > MAX_BYTES || received > MAX_BYTES).then_some("The file is too large for Quick Look.")
}

fn root(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_cache_dir().ok().map(|d| d.join("quicklook"))
}

/// Leftovers of the previous run.
pub fn clean(app: &AppHandle) {
    if let Some(root) = root(app) {
        let _ = std::fs::remove_dir_all(root);
    }
}

/// Loads `url` with `webview`'s cookies and shows it in Quick Look. `Ok(false)`: no Quick Look
/// on this platform (the web app falls back to its viewer).
pub async fn preview(app: &AppHandle, webview: &Webview, url: Url, name: String) -> Result<bool, String> {
    if !cfg!(target_os = "macos") {
        return Ok(false);
    }
    let root = root(app).ok_or("no cache folder")?;
    // only the latest preview is kept
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join(crate::queue::new_request_id());
    crate::private_fs::ensure_dir(&dir).map_err(|_| "no cache folder")?;
    let path = dir.join(&name);

    // HTTP-only session cookies included; read off the main thread (WebView2 deadlocks otherwise)
    let cookie = webview
        .cookies_for_url(url.clone())
        .ok()
        .map(|cookies| {
            cookies
                .iter()
                .map(|c| format!("{}={}", c.name(), c.value()))
                .collect::<Vec<_>>()
                .join("; ")
        })
        .filter(|c| !c.is_empty());
    fetch(&url, cookie, &path).await?;
    let _ = crate::downloads::mark_downloaded(&path);

    let shown = path.clone();
    app.run_on_main_thread(move || panel::show(&shown))
        .map_err(|e| e.to_string())?;
    Ok(true)
}

async fn fetch(url: &Url, cookie: Option<String>, to: &Path) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .user_agent(crate::shell::user_agent())
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::custom(
            |attempt| match crate::api::redirect_refusal(attempt.previous(), attempt.url()) {
                Some(reason) => attempt.error(reason),
                None => attempt.follow(),
            },
        ))
        .build()
        .map_err(|e| e.to_string())?;
    let mut request = client.get(url.clone());
    if let Some(cookie) = cookie {
        request = request.header(reqwest::header::COOKIE, cookie);
    }
    let mut response = request.send().await.map_err(|_| "The file could not be loaded.")?;
    if !response.status().is_success() {
        return Err(format!("The server answered {}.", response.status().as_u16()));
    }
    if let Some(reason) = too_large(response.content_length(), 0) {
        return Err(reason.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "The file could not be loaded.")? {
        if let Some(reason) = too_large(None, (bytes.len() + chunk.len()) as u64) {
            return Err(reason.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    crate::private_fs::write(to, &bytes).map_err(|_| "The file could not be saved for Quick Look.".to_string())
}

#[cfg(target_os = "macos")]
mod panel {
    use std::cell::RefCell;
    use std::ffi::CString;
    use std::path::Path;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, NSObject};
    use objc2::{define_class, msg_send, AnyThread, DefinedClass};

    #[link(name = "QuickLookUI", kind = "framework")]
    unsafe extern "C" {}

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; no Drop.
        #[unsafe(super(NSObject))]
        #[name = "BrainitiveQuickLookSource"]
        #[ivars = Vec<CString>]
        struct Source;

        /// QLPreviewPanelDataSource: one item, the file's URL.
        impl Source {
            #[unsafe(method(numberOfPreviewItemsInPreviewPanel:))]
            fn count(&self, _panel: *mut AnyObject) -> isize {
                self.ivars().len() as isize
            }

            #[unsafe(method(previewPanel:previewItemAtIndex:))]
            fn item(&self, _panel: *mut AnyObject, index: isize) -> *mut AnyObject {
                let (Some(path), Some(url_class), Some(string_class)) = (
                    usize::try_from(index).ok().and_then(|i| self.ivars().get(i)),
                    AnyClass::get(c"NSURL"),
                    AnyClass::get(c"NSString"),
                ) else {
                    return std::ptr::null_mut();
                };
                // SAFETY: class methods returning autoreleased objects (NSURL conforms to
                // QLPreviewItem); the panel retains what it keeps
                unsafe {
                    let string: *mut AnyObject = msg_send![string_class, stringWithUTF8String: path.as_ptr()];
                    msg_send![url_class, fileURLWithPath: string]
                }
            }
        }
    );

    thread_local! {
        /// The panel's data source is a weak reference: the current one lives here.
        static SOURCE: RefCell<Option<Retained<Source>>> = const { RefCell::new(None) };
    }

    /// On the main thread: the shared Quick Look panel with `path`.
    pub fn show(path: &Path) {
        let Some(path) = path.to_str().and_then(|p| CString::new(p).ok()) else {
            return;
        };
        let Some(panel_class) = AnyClass::get(c"QLPreviewPanel") else {
            log::warn!("Quick Look is not available");
            return;
        };
        let source: Retained<Source> = {
            let this = Source::alloc().set_ivars(vec![path]);
            // SAFETY: NSObject's init on a freshly allocated object
            unsafe { msg_send![super(this), init] }
        };
        // SAFETY: main thread; the shared panel exists for the app's lifetime; the data source is
        // kept alive in SOURCE for as long as the panel may ask it
        unsafe {
            let panel: *mut AnyObject = msg_send![panel_class, sharedPreviewPanel];
            if panel.is_null() {
                return;
            }
            let _: () = msg_send![panel, setDataSource: &*source];
            let _: () = msg_send![panel, reloadData];
            let _: () = msg_send![panel, setCurrentPreviewItemIndex: 0isize];
            let _: () = msg_send![panel, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
        }
        SOURCE.with(|s| *s.borrow_mut() = Some(source));
    }
}

#[cfg(not(target_os = "macos"))]
mod panel {
    pub fn show(_path: &std::path::Path) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(s: &str) -> ServerOrigin {
        ServerOrigin::from_url(&Url::parse(s).unwrap()).unwrap()
    }

    #[test]
    fn only_files_of_the_current_server() {
        let o = origin("https://brainitive.example.com");
        assert!(file_url(&o, "https://brainitive.example.com/storage/a/report.pdf").is_some());
        assert!(file_url(&o, "https://evil.example.com/storage/a/report.pdf").is_none());
        assert!(file_url(&o, "http://brainitive.example.com/storage/a/report.pdf").is_none());
        assert!(file_url(&o, "https://brainitive.example.com:8443/x.pdf").is_none());
        assert!(file_url(&o, "file:///etc/passwd").is_none());
        assert!(file_url(&o, "/storage/relative.pdf").is_none());
    }

    #[test]
    fn names_are_cleaned() {
        let url = Url::parse("https://b.example.com/storage/x/Q3%20plan.pdf").unwrap();
        assert_eq!(preview_name(Some("Budget.xlsx"), &url), "Budget.xlsx");
        assert_eq!(preview_name(Some("../../etc/passwd"), &url), "passwd");
        assert_eq!(preview_name(Some("  "), &url), "Q3%20plan.pdf");
        assert!(!preview_name(Some("\u{202e}fdp.exe"), &url).contains('\u{202e}'));
    }

    #[test]
    fn size_limit() {
        assert!(too_large(Some(MAX_BYTES), 0).is_none());
        assert!(too_large(Some(MAX_BYTES + 1), 0).is_some());
        assert!(too_large(None, MAX_BYTES + 1).is_some());
        assert!(too_large(None, 10).is_none());
    }
}
