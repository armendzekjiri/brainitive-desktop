//! Find in page (BRAI-467): Edit → Find… (⌘F / Ctrl+F) shows a find field in the top bar; it
//! searches the active tab. ⌘G / ⇧⌘G (Ctrl+G / Ctrl+Shift+G) repeat the last search.
//!
//! macOS: WKWebView's public `findString:withConfiguration:completionHandler:` (macOS 11+): it
//! selects the match, scrolls to it and reports whether there was one. Windows / Linux:
//! `window.find()` in the page (selects + scrolls, no result). The query is the user's own text
//! and only ever goes into the page JSON-encoded.

use std::sync::Mutex;

use tauri::{AppHandle, Emitter, Manager, Webview};

use crate::shell;
use crate::tabs::{self, topbar};

/// Sent to the top bar: show + focus the find field (`null`), or the last search's result.
pub const FIND_EVENT: &str = "topbar://find";

/// The last query, for ⌘G / ⇧⌘G while the field is closed.
static LAST_QUERY: Mutex<String> = Mutex::new(String::new());

/// At most 200 characters, no control characters (a pasted newline would never match anyway).
pub fn clean_query(query: &str) -> String {
    query.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// The Windows / Linux search: `window.find(text, caseSensitive, backwards, wrapAround)`.
pub fn find_script(query: &str, backwards: bool) -> String {
    let text = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".into());
    format!("window.find({text}, false, {backwards}, true)")
}

/// Edit → Find…: the top bar shows its field, focused.
pub fn show(app: &AppHandle) {
    if !shell::in_app(app) {
        return;
    }
    if let Some(bar) = app.get_webview(tabs::TOPBAR) {
        let _ = bar.set_focus();
        let _ = bar.emit_to(bar.label(), FIND_EVENT, Option::<bool>::None);
    }
}

/// Find Next / Find Previous from the menu: the last query again, else the field opens.
pub fn repeat(app: &AppHandle, backwards: bool) {
    let query = LAST_QUERY.lock().map(|q| q.clone()).unwrap_or_default();
    if query.is_empty() {
        show(app);
        return;
    }
    let h = app.clone();
    tauri::async_runtime::spawn(async move {
        let found = run(&h, &query, backwards).await;
        if let (Some(found), Some(bar)) = (found, h.get_webview(tabs::TOPBAR)) {
            let _ = bar.emit_to(bar.label(), FIND_EVENT, Some(found));
        }
    });
}

/// Searches the active tab. `Some(found)` where the platform reports it (macOS).
async fn run(app: &AppHandle, query: &str, backwards: bool) -> Option<bool> {
    let tab = shell::active_tab(app).filter(|_| shell::in_app(app))?;
    if let Ok(mut last) = LAST_QUERY.lock() {
        *last = query.to_string();
    }
    if query.is_empty() {
        return None;
    }
    platform_find(&tab, query, backwards).await
}

/// The top bar's find field: `action` "find" (Enter / typing, `backwards` with ⇧) or "close"
/// (Esc: the page gets the keyboard back). Returns whether the text was found, where known.
#[tauri::command]
pub async fn topbar_find(
    app: AppHandle,
    webview: Webview,
    action: String,
    query: Option<String>,
    backwards: Option<bool>,
) -> Result<Option<bool>, String> {
    topbar(&app, &webview)?;
    match action.as_str() {
        "find" => {
            let query = clean_query(query.as_deref().unwrap_or_default());
            Ok(run(&app, &query, backwards.unwrap_or(false)).await)
        }
        "close" => {
            if let Some(tab) = shell::active_tab(&app) {
                let _ = tab.set_focus();
            }
            Ok(None)
        }
        _ => Err("unknown action".into()),
    }
}

#[cfg(target_os = "macos")]
async fn platform_find(tab: &Webview, query: &str, backwards: bool) -> Option<bool> {
    use std::ffi::CString;

    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject, Bool};

    let text = CString::new(query).ok()?;
    let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
    let tx = Mutex::new(Some(tx));
    let started = tab.with_webview(move |platform| {
        let (Some(config_class), Some(string_class)) =
            (AnyClass::get(c"WKFindConfiguration"), AnyClass::get(c"NSString"))
        else {
            return; // older than macOS 11: no result, the field shows nothing
        };
        let web_view = platform.inner().cast::<AnyObject>();
        if web_view.is_null() {
            return;
        }
        let tx = Mutex::new(tx.lock().ok().and_then(|mut t| t.take()));
        let done = RcBlock::new(move |result: *mut AnyObject| {
            let found = !result.is_null() && {
                // SAFETY: WebKit hands a valid WKFindResult to its own completion handler
                let found: Bool = unsafe { msg_send![result, matchFound] };
                found.as_bool()
            };
            if let Some(tx) = tx.lock().ok().and_then(|mut t| t.take()) {
                let _ = tx.send(found);
            }
        });
        // SAFETY: on the main thread inside the webview's callback: `web_view` is its live
        // WKWebView; the configuration is ours (+1 from `new`, released after the call, WebKit
        // keeps what it needs); the string is autoreleased in the run loop's pool.
        unsafe {
            let config: *mut AnyObject = msg_send![config_class, new];
            let _: () = msg_send![config, setBackwards: Bool::new(backwards)];
            let _: () = msg_send![config, setWraps: Bool::YES];
            let _: () = msg_send![config, setCaseSensitive: Bool::NO];
            let string: *mut AnyObject = msg_send![string_class, stringWithUTF8String: text.as_ptr()];
            let _: () = msg_send![web_view, findString: string, withConfiguration: config, completionHandler: &*done];
            let _: () = msg_send![config, release];
        }
    });
    if started.is_err() {
        return None;
    }
    tokio::time::timeout(std::time::Duration::from_secs(3), rx)
        .await
        .ok()?
        .ok()
}

#[cfg(not(target_os = "macos"))]
async fn platform_find(tab: &Webview, query: &str, backwards: bool) -> Option<bool> {
    let _ = tab.eval(find_script(query, backwards));
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_cleaned() {
        assert_eq!(clean_query("  sprint\n12\t"), "  sprint12");
        assert_eq!(clean_query(&"a".repeat(500)).len(), 200);
        assert_eq!(clean_query(""), "");
    }

    #[test]
    fn the_page_script_only_gets_json() {
        assert_eq!(
            find_script("Sprint", false),
            r#"window.find("Sprint", false, false, true)"#
        );
        assert_eq!(
            find_script("a\"); alert(1); (\"", true),
            r#"window.find("a\"); alert(1); (\"", false, true, true)"#
        );
    }
}
