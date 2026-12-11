//! Platform-neutral WebView backend abstraction (`WebViewBackend`).
//!
//! `MacOsBackend` (`wk.rs`) and `LinuxGtkBackend` (`wk_gtk.rs`) implement identical
//! trait signatures so `app.rs` contains zero `#[cfg(target_os = "...")]` branches
//! and never touches raw `wry::WebView` or platform WebKit handles directly.

use crate::{
    protocol::{Container, TabId, TlsState, UiOrigin, ViewId},
    vault::CookieRec,
};
use tao::window::{Theme, Window};
use wry::{RGBA, Rect};

/// Concrete platform backend type selected once at compile time.
#[cfg(target_os = "macos")]
pub type PlatformBackend = crate::wk::MacOsBackend;

/// Concrete platform backend type selected once at compile time.
#[cfg(target_os = "linux")]
pub type PlatformBackend = crate::wk::LinuxGtkBackend;

/// Backend creation error (thin alias over `wry::Error`).
pub type BackendError = wry::Error;

/// Strict HTTP Content-Security-Policy header for all internal `crow://ui/*` surfaces.
/// Preserves `'unsafe-inline'` for inline styles/scripts so toolbar/panel rendering stays intact
/// while completely blocking external loads, framing, base-URI hijacking, and form exfiltration.
pub const UI_CSP_HEADER: &str = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// Matching `<meta http-equiv="Content-Security-Policy">` defense-in-depth value (without
/// `frame-ancestors`, which browsers enforce via HTTP header and ignore in `<meta>`).
pub const UI_CSP_META: &str = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; base-uri 'none'; form-action 'none'";

/// Injects the defense-in-depth CSP `<meta>` and the frozen unified `window.crowBridge`
/// bootstrap script into `<head>` before `i18n.js` and the page's own script.
pub fn prepare_ui_html(html: &str, platform: &str, native_decorations: bool) -> String {
    let bridge = format!(
        "(function(){{'use strict';const env=Object.freeze({{platform:{platform:?},nativeDecorations:{native_decorations}}});const send=(cmd)=>window.ipc.postMessage(JSON.stringify(cmd));window.crowBridge=Object.freeze({{send,env}});}})();"
    );
    let inject = format!(
        "<head><meta http-equiv=\"Content-Security-Policy\" content=\"{UI_CSP_META}\"><script>{bridge}</script>"
    );
    html.replacen("<head>", &inject, 1)
}

/// Specification for creating a tab WebView (ephemeral, no IPC bridge).
pub struct TabViewSpec {
    pub tab_id: TabId,
    pub container: Container,
    pub url: Option<String>,
    pub rect: Rect,
    pub background: RGBA,
    pub adblock: bool,
}

/// Specification for creating an internal UI WebView (isolated `crow://ui/*` context + IPC bridge).
pub struct UiViewSpec {
    pub origin: UiOrigin,
    pub html: String,
    pub rect: Rect,
    pub background: RGBA,
    pub focused: bool,
}

/// Navigation guard for tab WebViews (SEC-05): permits standard web schemes, built-in
/// offline pages (`https://crow.invalid/`), `about:blank`, `data:`, `blob:`, `file:`,
/// and `mailto:`; refuses the internal UI scheme (`crow:`) and script pseudo-protocols
/// (`javascript:`, `vbscript:`) as top-level navigations.
pub fn is_allowed_tab_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "about:blank" {
        return true;
    }
    const ALLOWED: &[&str] = &[
        "http://",
        "https://",
        "data:",
        "blob:",
        "file:",
        "mailto:",
    ];
    ALLOWED.iter().any(|scheme| lower.starts_with(scheme))
}

/// Navigation guard for internal UI WebViews: only the exact `crow://ui/<route>` URL
/// assigned to that UI surface is permitted.
pub fn is_allowed_ui_url(url: &str, expected: &str) -> bool {
    url.trim_end_matches('/') == expected
}

/// Unified interface implemented by both `MacOsBackend` (`wk.rs`) and `LinuxGtkBackend` (`wk_gtk.rs`).
pub trait WebViewBackend {
    // --- Platform capabilities & window ---
    fn supports_pip(&self) -> bool;
    fn supports_block_stats(&self) -> bool;
    fn window(&self) -> &Window;
    fn set_theme(&self, theme: Option<Theme>);
    fn is_light_theme(&self) -> bool;
    fn left_button_down(&self) -> bool;
    fn reveal_file(&self, path: &str);

    // --- Tab ID allocator (shared with popup creation callbacks) ---
    fn next_tab_id(&self) -> TabId;

    // --- Global scripts & popup defaults ---
    fn set_defuser_script(&mut self, page_js: String);
    fn set_isolated_script(&mut self, isolated_js: String);
    fn set_adblock_default(&self, enabled: bool);

    // --- View lifecycle ---
    fn create_tab_view(&mut self, spec: TabViewSpec) -> Result<ViewId, BackendError>;
    fn adopt_popup(&mut self, tab_id: TabId) -> Option<ViewId>;
    fn create_ui_view(&mut self, spec: UiViewSpec) -> Result<ViewId, BackendError>;
    fn destroy_view(&mut self, id: ViewId);

    // --- View operations ---
    fn set_bounds(&self, id: ViewId, rect: Rect);
    fn set_visible(&self, id: ViewId, visible: bool);
    fn focus(&self, id: ViewId);
    fn set_background_color(&self, id: ViewId, color: RGBA);
    fn zoom(&self, id: ViewId, factor: f64);
    fn load_url(&self, id: ViewId, url: &str);
    fn load_html(&self, id: ViewId, html: &str);
    fn load_internal_html(&self, id: ViewId, html: &str, base_url: &str);
    fn reload(&self, id: ViewId);
    fn eval(&self, id: ViewId, script: &str);
    fn eval_with_callback(
        &self,
        id: ViewId,
        script: &str,
        done: Box<dyn Fn(String) + Send + 'static>,
    );
    fn eval_isolated(&self, id: ViewId, script: &str, done: Box<dyn FnOnce(String) + 'static>);

    // --- Security, TLS & Content Rules ---
    fn tls_state(&self, id: ViewId) -> TlsState;
    fn cert_chain(&self, id: ViewId) -> Option<(Vec<Vec<u8>>, Vec<&'static str>)>;
    fn set_content_rules(&self, id: ViewId, enabled: bool);
    fn compile_rules(&self, list_id: &'static str, json: String, done: Box<dyn Fn() + 'static>);
    fn load_rules(
        &self,
        list_id: &'static str,
        ok: Box<dyn Fn() + 'static>,
        fail: Box<dyn Fn() + 'static>,
    );
    fn drop_rules(&self, list_id: &'static str);
    fn take_blocked(&self) -> (Vec<(TabId, u32)>, Vec<(String, u32)>);

    // --- Ephemeral stores, containers & cookies ---
    fn init_default_store(&mut self);
    fn drop_default_store(&mut self);
    fn drop_container(&mut self, container: Container);
    fn drop_all_containers(&mut self);
    fn export_cookies(&self, done: Box<dyn Fn(Vec<CookieRec>) + 'static>);
    fn import_cookies(&self, cookies: &[CookieRec], done: Box<dyn Fn() + 'static>);
    fn delete_cookies(&self, cookies: &[CookieRec], done: Box<dyn Fn() + 'static>);
    fn clear_default_store(&self, done: Box<dyn FnOnce() + 'static>);

    // --- Downloads ---
    fn decide_download(&self, key: u32, allow: bool, url: &str, view: Option<ViewId>);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_navigation_guard_blocks_internal_and_script_schemes() {
        assert!(is_allowed_tab_url("https://example.com"));
        assert!(is_allowed_tab_url("http://localhost:3000/test"));
        assert!(is_allowed_tab_url("https://crow.invalid/"));
        assert!(is_allowed_tab_url("about:blank"));
        assert!(is_allowed_tab_url("data:text/plain,hi"));
        assert!(is_allowed_tab_url("blob:https://example.com/123"));
        assert!(is_allowed_tab_url("file:///tmp/test.html"));
        assert!(is_allowed_tab_url("mailto:user@example.com"));

        assert!(!is_allowed_tab_url("crow://ui/toolbar"));
        assert!(!is_allowed_tab_url("CROW://ui/panel"));
        assert!(!is_allowed_tab_url("javascript:alert(1)"));
        assert!(!is_allowed_tab_url("vbscript:msgbox(1)"));
        assert!(!is_allowed_tab_url("smb://evil.local/share"));
    }

    #[test]
    fn ui_navigation_guard_allows_only_exact_route() {
        assert!(is_allowed_ui_url("crow://ui/toolbar", "crow://ui/toolbar"));
        assert!(is_allowed_ui_url("crow://ui/toolbar/", "crow://ui/toolbar"));
        assert!(!is_allowed_ui_url("crow://ui/panel", "crow://ui/toolbar"));
        assert!(!is_allowed_ui_url("https://example.com", "crow://ui/toolbar"));
        assert!(!is_allowed_ui_url("about:blank", "crow://ui/toolbar"));
    }

    #[test]
    fn prepare_ui_html_injects_csp_and_frozen_bridge_before_scripts() {
        let html = "<!doctype html><html><head><script>i18n()</script></head><body></body></html>";
        let out = prepare_ui_html(html, "linux", false);
        let bridge_idx = out.find("window.crowBridge=Object.freeze").unwrap();
        let i18n_idx = out.find("i18n()").unwrap();
        assert!(bridge_idx < i18n_idx);
        assert!(out.contains("Content-Security-Policy"));
        assert!(out.contains("script-src 'self' 'unsafe-inline'"));
        assert!(out.contains("style-src 'self' 'unsafe-inline'"));
        assert!(out.contains("platform:\"linux\""));
        assert!(out.contains("nativeDecorations:false"));
    }
}
