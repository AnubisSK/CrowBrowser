use crate::{
    adblock,
    backend::{TabViewSpec, UiViewSpec, WebViewBackend},
    cert, default_browser, download, gamepad,
    pages::{
        self, GAMEPAD_URL, INTERNAL_BASE, MAX_BLOCKED_HOSTS, SHIELDS_URL, ShieldStats, crash_page,
        game_page, gamepad_diag_js, internal_address, internal_page, interstitial, is_internal,
        to_url,
    },
    protocol::{
        AppCommand, AppEvent, ClearTarget, Container, PanelSection, SaveFollowUp, TlsState,
        UiOrigin, ViewId,
    },
    settings::{self, ENGINES, Settings},
    update,
    vault::{self, Bookmark, CookieRec, Download, HistoryEntry, MAX_HISTORY, Vault, VaultData},
};
use serde_json::json;
use std::{
    cell::RefCell,
    collections::HashMap,
    fmt::Write as _,
    path::Path,
    time::{Duration, Instant},
};
use tao::{
    event_loop::EventLoopProxy,
    window::{Fullscreen, Theme, Window},
};
use wry::{RGBA, Rect, dpi};
use zeroize::Zeroize;

const TABS_H: f64 = 36.0;
const NAV_H: f64 = 40.0;
const FIND_H: f64 = 36.0;
const ASK_H: f64 = 36.0;
const UPD_H: f64 = 36.0;
const SITE_W: f64 = 360.0;
const BG_DARK: RGBA = (0x1f, 0x1f, 0x23, 0xff);
const BG_LIGHT: RGBA = (0xf4, 0xf4, 0xf6, 0xff);
const ZOOM_STEPS: &[f64] = &[
    0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0,
];
const TICK: Duration = Duration::from_secs(30);
const QUIT_TIMEOUT: Duration = Duration::from_secs(3);
/// Max wait for WebKit to confirm the cookie import before the session starts anyway.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(3);
/// Favicon: polled after load (tab views have no IPC), a 32x32 PNG data URL of bounded size.
const FAV_POLL: Duration = Duration::from_millis(500);
const FAV_TRIES: u8 = 8;
const FAV_MAX: usize = 48 * 1024;
/// Read in Crow's isolated JS world (`wk::eval_isolated`), never the page's.
const FAV_READ: &str = "window.__crowIcon || ''";
/// The active page is asked this often what the page-world shim reported (isolated world).
const PAGE_POLL: Duration = Duration::from_secs(1);
/// Isolated world of every frame: counts what the page-world shim (`adblock::defuser`) signals
/// with the per-session event name `/*EVENT*/` (first gamepad read; `g` suffix: refused WebGL
/// context). Idempotent: popups may share the opener's scripts.
const PAGE_LISTEN_JS: &str = "(() => { if (window.__crowOn) return; window.__crowOn = 1; window.__crowPad = 0; \
window.__crowGl = 0; const e = /*EVENT*/''; document.addEventListener(e, () => { window.__crowPad = 1; }, true); \
document.addEventListener(e + 'g', () => { window.__crowGl++; }, true); })();";
/// Active page: gamepads read, WebGL contexts refused, a video ready for picture-in-picture
/// (metadata loaded: before that WebKit refuses the mode).
const PAGE_READ: &str = "JSON.stringify([window.__crowPad | 0, window.__crowGl | 0, \
Array.from(document.querySelectorAll('video')).some(v => v.readyState > 0) ? 1 : 0])";
/// Picture-in-picture toggle (macOS): the largest playing video, else the largest one. Run by
/// the app, so WebKit counts it as a user gesture.
const PIP_JS: &str = "(() => { const vs = Array.from(document.querySelectorAll('video')).filter(v => v.readyState > 0); \
const on = vs.find(v => v.webkitPresentationMode === 'picture-in-picture'); \
if (on) { on.webkitSetPresentationMode('inline'); return 'inline'; } \
const score = (v) => v.clientWidth * v.clientHeight + (v.paused ? 0 : 1e9); \
const v = vs.sort((a, b) => score(b) - score(a))[0]; \
if (!v || !v.webkitSupportsPresentationMode || !v.webkitSupportsPresentationMode('picture-in-picture')) return 'none'; \
v.webkitSetPresentationMode('picture-in-picture'); return 'pip'; })()";
const MAX_ALLOW: usize = 1000;
/// Reopen-closed-tab memory and download list are bounded (oldest entries go first).
const MAX_CLOSED_TABS: usize = 50;
const MAX_DOWNLOADS: usize = 500;
/// Shield estimates per blocked load (typical ad/tracker response size and request latency).
const BLOCK_BYTES: u64 = 50 * 1024;
const BLOCK_MS: u64 = 50;

const FIND_JS: &str = r"(function (q, dir) {
  const sel = getSelection();
  if (!q) { sel.removeAllRanges(); return 0; }
  if (dir === 'new') sel.removeAllRanges();
  const ok = window.find(q, false, dir === 'prev', true, false, false, false);
  const t = (document.body ? document.body.innerText : '').toLowerCase(), s = q.toLowerCase();
  let n = 0, i = 0;
  while ((i = t.indexOf(s, i)) !== -1) { n++; i += s.length; }
  return ok ? n : 0;
})";

/// Runs in Crow's isolated JS world of the page (same DOM, own globals: `__crowIcon` is invisible
/// to page scripts): tries <link rel=icon> candidates then /favicon.ico, re-encodes the first
/// one that loads into a PNG data URL (only CORS-readable images survive the canvas).
const FAV_JS: &str = r#"(function () {
  window.__crowIcon = '';
  const c = [...document.querySelectorAll('link[rel~="icon" i]')].map(l => l.href).filter(h => /^(https?|data):/i.test(h));
  if (/^https?:$/.test(location.protocol)) c.push(location.origin + '/favicon.ico');
  const next = () => {
    const src = c.shift();
    if (!src) { window.__crowIcon = '-'; return; }
    const img = new Image();
    if (!src.startsWith('data:')) img.crossOrigin = 'anonymous';
    img.onload = () => {
      try {
        const cv = document.createElement('canvas'); cv.width = cv.height = 32;
        cv.getContext('2d').drawImage(img, 0, 0, 32, 32);
        window.__crowIcon = cv.toDataURL('image/png');
      } catch (e) { next(); }
    };
    img.onerror = next;
    img.src = src;
  };
  next();
})()"#;

/// Site key for per-site lists (`www.` dropped), if `host` is a plain host name.
fn site_key(host: &str) -> Option<String> {
    let host = host.trim().to_ascii_lowercase();
    let host = host.trim_start_matches("www.");
    let ok = (host.contains('.') || host == "localhost")
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    ok.then(|| host.to_string())
}

/// Adds `host` to `list` or removes it; false if the list is full.
fn toggle_site(list: &mut Vec<String>, host: String) -> bool {
    if let Some(i) = list.iter().position(|d| *d == host) {
        list.remove(i);
    } else if list.len() < MAX_ALLOW {
        list.push(host);
    } else {
        return false;
    }
    true
}

struct Ask {
    id: u32,
    key: u32,
    tab: Option<u32>,
    url: String,
    name: String,
    /// Executable/script type: shown as a warning in the prompt.
    risk: Option<String>,
}

struct Tab {
    id: u32,
    url: String,
    title: String,
    view: Option<ViewId>, // None = unloaded to save memory
    hidden_since: Instant,
    loading: bool,
    icon: String,
    fav_tries: u8,
    /// Content blocker state last applied to `view` (None = unknown, apply on next check).
    blocking: Option<bool>,
    /// Loads blocked on the current page.
    blocked: u32,
    /// Engine-verified security of the committed page: "secure" | "mixed" | "broken" | "http" | "".
    tls: &'static str,
    /// Showing the certificate-error interstitial for `url`.
    tls_error: bool,
    /// Showing a built-in page (`url` = `crow:…`), rendered in the tab without network or IPC.
    internal: bool,
    /// Showing the crash page for `url` (web process ended).
    crashed: bool,
    /// Showing the network error page (with the offline game) for `url`.
    net_error: bool,
    /// The current page read the gamepads (toolbar chip).
    gamepad: bool,
    /// WebGL contexts refused on the current page (site has WebGL off).
    webgl_blocks: u32,
    /// The current page has a video (picture-in-picture chip, macOS).
    video: bool,
    /// Cookie/storage jar of the tab (`Container::Default` = the vault-backed one).
    container: Container,
}

impl Tab {
    fn new(id: u32, url: String, view: Option<ViewId>) -> Self {
        Self {
            id,
            url,
            title: String::new(),
            view,
            hidden_since: Instant::now(),
            loading: false,
            icon: String::new(),
            fav_tries: 0,
            blocking: None,
            blocked: 0,
            tls: "",
            tls_error: false,
            internal: false,
            crashed: false,
            net_error: false,
            gamepad: false,
            webgl_blocks: 0,
            video: false,
            container: Container::Default,
        }
    }

    /// Frees the page (unload/close/lock); stops its reporting and releases the view.
    fn drop_view<B: WebViewBackend>(&mut self, backend: &mut B) {
        if let Some(v) = self.view.take() {
            backend.destroy_view(v);
        }
    }

    fn label(&self) -> String {
        if !self.title.trim().is_empty() {
            return self.title.clone();
        }
        let host = self
            .url
            .split("://")
            .nth(1)
            .and_then(|r| r.split('/').next());
        // Empty = "new tab", worded by the toolbar in the UI language.
        host.filter(|h| !h.is_empty()).unwrap_or("").to_string()
    }
}

struct Session {
    vault: Vault,
    data: VaultData,
    toolbar: ViewId,
    tabs: Vec<Tab>,
    active: usize,
    panel: Option<ViewId>,
    panel_section: String,
    find_open: bool,
    zoom: f64,
    dirty: bool,
    saving: bool,
    /// Save requested while an export was running (strongest `SaveFollowUp` wins), run afterwards.
    queued: Option<SaveFollowUp>,
    /// Bumped whenever cookies are deleted; an export requested before that is stale.
    cookie_epoch: u64,
    /// Identifies this unlocked session: async results of a locked (older) session are dropped.
    token: u64,
    ready: bool,
    /// WebKit confirmed the cookie import (false if the session started on timeout).
    cookies_ok: bool,
    closed: Vec<String>,
    asks: Vec<Ask>,
    /// Popover under the address bar: site info (lock icon) or ad-block shield; left edge, height.
    site: Option<ViewId>,
    shield_open: bool,
    /// Tab whose page is in element fullscreen (video): its view fills the window, toolbar hidden.
    video_fullscreen: Option<u32>,
    site_x: f64,
    site_h: f64,
    site_closed: Instant,
    fav_due: Option<Instant>,
    page_due: Option<Instant>,
    /// Page shim settings changed: tab views still carry the old one; rebuilt on next activation.
    views_stale: bool,
    /// What the shields did this session (crow:shields).
    stats: ShieldStats,
    update: Option<update::Info>,
    update_bar: bool,
    update_busy: bool,
    /// Current UI language for notifications and error pages.
    lang: String,
    /// Last known default-browser status (None = not checked yet).
    default_browser: Option<default_browser::Status>,
}

impl Session {
    fn top(&self) -> f64 {
        TABS_H
            + NAV_H
            + if self.find_open { FIND_H } else { 0.0 }
            + if self.asks.is_empty() { 0.0 } else { ASK_H }
            + if self.update_bar { UPD_H } else { 0.0 }
    }

    fn poll_icons<B: WebViewBackend>(&mut self, backend: &B, proxy: &EventLoopProxy<AppEvent>) {
        self.fav_due = None;
        for t in &mut self.tabs {
            if t.fav_tries == 0 {
                continue;
            }
            let Some(v) = t.view else {
                t.fav_tries = 0;
                continue;
            };
            t.fav_tries -= 1;
            let (p, tab) = (proxy.clone(), t.id);
            backend.eval_isolated(
                v,
                FAV_READ,
                Box::new(move |data| {
                    let _ = p.send_event(AppEvent::Icon { tab, data });
                }),
            );
            if t.fav_tries > 0 {
                self.fav_due = Some(Instant::now() + FAV_POLL);
            }
        }
    }

    /// Active page, in the isolated world (no IPC in tabs): what the shim reported and whether
    /// it has a video. crow:gamepad gets the controllers Crow's bridge sees instead (`pads`).
    fn poll_page<B: WebViewBackend>(
        &self,
        backend: &B,
        proxy: &EventLoopProxy<AppEvent>,
        pads: Option<&[gamepad::PadInfo]>,
    ) {
        let Some(t) = self.cur() else { return };
        let Some(v) = t.view else { return };
        if t.internal && t.url == GAMEPAD_URL {
            let list = json!(pads);
            return backend.eval_isolated(
                v,
                &format!("window.__crowSys && window.__crowSys({list})"),
                Box::new(|_| {}),
            );
        }
        if !t.url.starts_with("http") {
            return;
        }
        let (p, tab) = (proxy.clone(), t.id);
        backend.eval_isolated(
            v,
            PAGE_READ,
            Box::new(move |data| {
                let _ = p.send_event(AppEvent::PageState { tab, data });
            }),
        );
    }

    /// Containers without tabs lose their store (and every cookie and cache in it).
    fn drop_unused_containers<B: WebViewBackend>(&self, backend: &mut B) {
        for c in Container::ALL {
            if c != Container::Default && !self.tabs.iter().any(|t| t.container == c) {
                backend.drop_container(c);
            }
        }
    }

    fn cur(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    fn view(&self) -> Option<ViewId> {
        self.cur().and_then(|t| t.view)
    }

    /// Re-evaluates the content blocker of every loaded tab (global toggle, allowlist, new rules).
    fn apply_rules_all<B: WebViewBackend>(&mut self, backend: &B, cfg: &Settings) {
        for t in &mut self.tabs {
            t.blocking = None;
            let url = t.url.clone();
            apply_rules(backend, cfg, t, &url);
        }
    }

    fn tab_idx(&self, id: u32) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn eval<B: WebViewBackend>(&self, backend: &B, js: &str) {
        backend.eval(self.toolbar, js);
    }

    fn toast<B: WebViewBackend>(&self, backend: &B, msg: &str) {
        self.eval(backend, &format!("toast({})", js(msg)));
    }

    fn tr(&self, key: &str, args: &[&str]) -> String {
        settings::tr(&self.lang, key, args)
    }

    /// Notification from `locales.json`, formatted in the current UI language.
    fn note<B: WebViewBackend>(&self, backend: &B, key: &str, args: &[&str]) {
        self.toast(backend, &self.tr(key, args));
    }

    fn loaded(&self) -> impl Iterator<Item = ViewId> + '_ {
        self.tabs.iter().filter_map(|t| t.view)
    }

    fn close_site<B: WebViewBackend>(&mut self, backend: &mut B) -> bool {
        if let Some(v) = self.site.take() {
            backend.destroy_view(v);
            true
        } else {
            false
        }
    }

    fn close_panel<B: WebViewBackend>(&mut self, backend: &mut B) -> bool {
        self.close_site(backend);
        let Some(p) = self.panel.take() else {
            return false;
        };
        backend.destroy_view(p);
        if let Some(v) = self.view() {
            backend.focus(v);
        }
        true
    }

    fn snapshot(&mut self) {
        self.data.session.clear();
        self.data.active = 0;
        for (i, t) in self.tabs.iter().enumerate() {
            if t.url.starts_with("http") && t.container == Container::Default {
                if i == self.active {
                    self.data.active = self.data.session.len();
                }
                self.data.session.push(t.url.clone());
            }
        }
    }

    fn save_now(&mut self, cfg: &Settings) {
        self.snapshot();
        self.data.settings = Some(cfg.clone());
        if let Err(e) = self.vault.save(&self.data) {
            eprintln!("vault save failed: {e}");
        }
        self.dirty = false;
    }

    fn sync<B: WebViewBackend>(&self, backend: &B, cfg: &Settings) {
        let cur = self.cur();
        let url = cur.map_or("", |t| t.url.as_str());
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .map(|t| json!({ "id": t.id, "title": t.label(), "loading": t.loading, "asleep": t.view.is_none(), "icon": t.icon, "c": t.container.key() }))
            .collect();
        let state = json!({
            "tabs": tabs,
            "active": self.active,
            "url": url,
            "loading": cur.is_some_and(|t| t.loading),
            "tls": cur.map_or("", |t| t.tls),
            "login": logged_in(&self.data.cookies, &host_of(url)),
            "blocked": cur.map_or(0, |t| t.blocked),
            "gamepad": cur.is_some_and(|t| t.gamepad),
            "video": backend.supports_pip() && cur.is_some_and(|t| t.video),
            "bookmarked": self.data.bookmarks.iter().any(|b| b.url == url),
            "downloads": self.data.downloads.iter().filter(|d| d.state == "active").count(),
            "panel": if self.panel.is_some() { self.panel_section.as_str() } else { "" },
            "adblock": cfg.adblock,
            "host": if url.starts_with("http") { host_of(url) } else { String::new() },
            "siteAllowed": cfg.allowed(&host_of(url)),
            "ask": self.asks.first().map(|a| json!({
                "id": a.id, "name": a.name, "url": a.url, "more": self.asks.len() - 1, "risk": a.risk,
            })),
            "update": self.update.as_ref().filter(|_| self.update_bar).map(|u| json!({
                "version": u.version, "busy": self.update_busy, "asset": u.asset.is_some(),
            })),
        });
        self.eval(backend, &format!("render({state})"));
    }

    /// Shield popover data (`get-adblock-stats`): current site and lifetime counts with estimates.
    fn shield_data<B: WebViewBackend>(&self, backend: &B, cfg: &Settings) -> serde_json::Value {
        let url = self.cur().map_or("", |t| t.url.as_str());
        let host = if url.starts_with("http") {
            host_of(url)
        } else {
            String::new()
        };
        let tab = u64::from(self.cur().map_or(0, |t| t.blocked));
        let total = self.data.blocked_total;
        json!({
            "host": host,
            "is_enabled": cfg.adblock,
            "allowed": cfg.allowed(&host),
            "available": backend.supports_block_stats(),
            "tab_blocked": tab,
            "tab_bytes": tab * BLOCK_BYTES,
            "tab_ms": tab * BLOCK_MS,
            "total_blocked": total,
            "total_bytes": total * BLOCK_BYTES,
            "total_ms": total * BLOCK_MS,
            "gamepad_api": cfg.gamepad_for(&host),
            "gamepad_global": cfg.gamepad_enabled,
            "webgl": !cfg.webgl_off_for(&host),
            "pad_read": self.cur().is_some_and(|t| t.gamepad),
            "gl_blocks": self.cur().map_or(0, |t| t.webgl_blocks),
        })
    }

    /// Built-in page for `url`; crow:shields gets this session's numbers rendered in.
    fn internal<B: WebViewBackend>(&self, backend: &B, url: &str, cfg: &Settings) -> Option<(&'static str, String)> {
        let address = internal_address(url)?;
        let stats = if address == SHIELDS_URL { self.shields_html(backend, cfg) } else { String::new() };
        internal_page(address, &cfg.language, &stats)
    }

    fn shields_html<B: WebViewBackend>(&self, backend: &B, cfg: &Settings) -> String {
        let counts = Container::ALL.map(|c| self.tabs.iter().filter(|t| t.container == c).count());
        pages::shields_html(cfg, &self.stats, self.data.blocked_total, backend.supports_block_stats(), counts)
    }

    fn push_shield<B: WebViewBackend>(&self, backend: &B, cfg: &Settings) {
        if let (Some(v), true) = (self.site, self.shield_open) {
            backend.eval(v, &format!("update({})", self.shield_data(backend, cfg)));
        }
    }

    fn panel_data(&self, cfg: &Settings, section: &str) -> String {
        let history: Vec<&HistoryEntry> = self.data.history.iter().rev().take(3000).collect();
        let downloads: Vec<&Download> = self.data.downloads.iter().rev().collect();
        let engines: Vec<[&str; 2]> = ENGINES.iter().map(|e| [e.0, e.1]).collect();
        json!({
            "section": section,
            "settings": cfg,
            "engines": engines,
            "history": history,
            "bookmarks": self.data.bookmarks,
            "downloads": downloads,
            "allow": cfg.adblock_allow,
            "adblockLists": adblock::status(),
            "defaultBrowser": self.default_browser,
            "version": update::CURRENT,
            "update": self.update,
            "updateBusy": self.update_busy,
        })
        .to_string()
    }

    fn refresh_panel<B: WebViewBackend>(&self, backend: &B, cfg: &Settings) {
        if let Some(p) = self.panel {
            backend.eval(p, &format!("setData({})", self.panel_data(cfg, "")));
        }
    }
}

pub struct App<B: WebViewBackend> {
    backend: B,
    proxy: EventLoopProxy<AppEvent>,
    lang: String,
    pad_event: String,
    cfg: Settings,
    lock: Option<ViewId>,
    s: Option<Session>,
    pub exit: bool,
    next_tick: Instant,
    quit_at: Option<Instant>,
    restore_by: Option<Instant>,
    update_checked: bool,
    /// Source of `Session::token`: unique per unlock, never reused.
    sessions: u64,
    /// Links received while locked or before the session restored, opened afterwards.
    incoming: Vec<String>,
    /// Native controller input, started once some site may use gamepads (`sync_pads`).
    pads: Option<gamepad::Bridge>,
    /// Tab, address and loading state that gets controller input (focused window only).
    pad_target: Option<(u32, String, bool)>,
    focused: bool,
}

impl<B: WebViewBackend> App<B> {
    pub fn new(mut backend: B, proxy: EventLoopProxy<AppEvent>) -> Self {
        refresh_rules(proxy.clone(), Vec::new(), false);
        let pad_event = pad_event_name();
        backend.set_isolated_script(PAGE_LISTEN_JS.replace("/*EVENT*/''", &js(&pad_event)));
        let mut app = Self {
            backend,
            proxy,
            lang: settings::stored_language(),
            pad_event,
            cfg: Settings::default(), // real settings live in the vault
            lock: None,
            s: None,
            exit: false,
            next_tick: Instant::now() + TICK,
            quit_at: None,
            restore_by: None,
            update_checked: false,
            sessions: 0,
            incoming: Vec::new(),
            pads: None,
            pad_target: None,
            focused: true,
        };
        app.show_lock();
        app
    }

    fn bg(&self) -> RGBA {
        if self.backend.is_light_theme() {
            BG_LIGHT
        } else {
            BG_DARK
        }
    }

    fn ui_view(&mut self, origin: UiOrigin, html: &str, rect: Rect) -> Option<ViewId> {
        let i18n = include_str!("i18n.js")
            .replace("/*LOCALES*/", include_str!("locales.json"))
            .replace("/*LANG*/", &js(&self.lang))
            .replace("</", "<\\/");
        // `backend::prepare_ui_html` prepends the CSP meta and frozen `window.crowBridge` right
        // after `<head>`, so `crowBridge` is guaranteed to initialize before `i18n.js` executes.
        let html = html.replacen("<head>", &format!("<head><script>{i18n}</script>"), 1);
        let bg = self.bg();
        self.backend
            .create_ui_view(UiViewSpec {
                origin,
                html,
                rect,
                background: bg,
                focused: true,
            })
            .ok()
    }

    fn set_lock(&mut self, new_lock: Option<ViewId>) {
        if let Some(old) = std::mem::replace(&mut self.lock, new_lock) {
            self.backend.destroy_view(old);
        }
    }

    fn show_lock(&mut self) {
        let mode = if Vault::exists() { "unlock" } else { "create" };
        let html = include_str!("lock.html")
            .replace("/*MODE*/", &js(mode))
            .replace("/*LOGO*/", include_str!("../assets/logo.svg"));
        let rect = full_rect(self.backend.window());
        let view = self.ui_view(UiOrigin::Lock, &html, rect);
        self.set_lock(view);
    }

    /// Lock-screen error (`key` in `locales.json`), shown in the UI language.
    fn lock_fail(&self, key: &str) {
        if let Some(l) = self.lock {
            self.backend.eval(l, &format!("fail(t({}))", js(key)));
        }
    }

    pub fn wake(&self) -> Instant {
        let fav = self.s.as_ref().and_then(|s| s.fav_due);
        let page = self.s.as_ref().map(|s| s.page_due.unwrap_or_else(|| Instant::now() + PAGE_POLL));
        [self.quit_at, self.restore_by, fav, page]
            .into_iter()
            .flatten()
            .fold(self.next_tick, Instant::min)
    }

    pub fn resize(&self) {
        let w = self.backend.window();
        if let Some(l) = self.lock {
            self.backend.set_bounds(l, full_rect(w));
        }
        if let Some(s) = &self.s {
            let full = s
                .video_fullscreen
                .and_then(|id| s.tab_idx(id))
                .and_then(|i| s.tabs[i].view);
            self.backend.set_visible(s.toolbar, full.is_none());
            self.backend.set_bounds(s.toolbar, toolbar_rect(w, s.top()));
            let c = content_rect(w, s.top());
            for v in s.loaded().chain(s.panel) {
                self.backend.set_bounds(v, c);
            }
            if let Some(v) = full {
                self.backend.set_bounds(v, full_rect(w));
            }
            if let Some(v) = s.site {
                self.backend.set_bounds(v, site_rect(w, s.site_x, s.site_h));
            }
        }
    }

    /// Greys out the drawn window controls (Linux) like macOS does for inactive windows.
    pub fn focused(&mut self, on: bool) {
        self.focused = on;
        let script = format!("setFocus({on})");
        for v in self.lock.into_iter().chain(self.s.as_ref().map(|s| s.toolbar)) {
            self.backend.eval(v, &script);
        }
        // Back from the macOS confirmation dialog / system settings: refresh the status.
        if on && self.s.as_ref().is_some_and(|s| s.panel.is_some() && s.panel_section == "settings") {
            default_browser::query(self.proxy.clone(), false);
        }
    }

    pub fn handle(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Menu(id) => {
                if let Some(cmd) = AppCommand::from_shortcut(&id) {
                    self.dispatch(UiOrigin::SystemMenu, cmd);
                }
            }
            AppEvent::Ipc { origin, mut payload } => {
                let parsed = serde_json::from_str::<AppCommand>(&payload);
                payload.zeroize(); // may contain a master password
                match parsed {
                    Ok(cmd) => self.dispatch(origin, cmd),
                    Err(e) => eprintln!("[CrowBrowser] rejected malformed IPC from {origin:?}: {e}"),
                }
            }
            AppEvent::PageLoad { tab, started, url } => self.page_load(tab, started, url),
            AppEvent::Title { tab, title } => self.title(tab, title),
            AppEvent::NewTab(url) => self.open_tab(url),
            AppEvent::OpenUrls(urls) => self.open_external(urls),
            AppEvent::DefaultBrowser { status, note } => {
                let Some(s) = self.s.as_mut() else { return };
                s.default_browser = Some(status);
                if let Some(key) = note {
                    s.note(&self.backend, key, &[]);
                }
                if let Some(p) = s.panel {
                    self.backend.eval(p, &format!("setDefaultBrowser({})", json!(status)));
                }
            }
            AppEvent::AdoptTab { id, opener } => self.adopt(id, opener),
            AppEvent::DownloadAsk {
                key,
                tab,
                url,
                name,
            } => self.download_ask(key, tab, url, &name),
            AppEvent::DownloadStarted { url, path } => self.download_started(url, &path),
            AppEvent::DownloadDone { url, ok } => self.download_done(&url, ok),
            AppEvent::FindResult(r) => {
                if let Some(s) = &self.s {
                    s.eval(
                        &self.backend,
                        &format!("findCount({})", r.trim().parse::<u32>().unwrap_or(0)),
                    );
                }
            }
            AppEvent::Cookies(c, after, token, epoch) => self.saved(c, after, token, epoch),
            AppEvent::CookiesRestored => self.restored(true),
            AppEvent::SiteCookies { cookies, clear } => self.site_cookies(cookies, clear),
            AppEvent::VaultSessions { cookies, revoke } => self.vault_sessions(cookies, revoke),
            AppEvent::RefreshVaultSessions => self.request_sessions(None),
            AppEvent::RulesCached { id, hash } => {
                let (p, p2) = (self.proxy.clone(), self.proxy.clone());
                let ok = move || {
                    let _ = p.send_event(AppEvent::RulesReady);
                };
                // WebKit lost its compiled copy: convert the group again, use this part.
                let fail = move || {
                    let (p, hash) = (p2.clone(), hash.clone());
                    std::thread::spawn(move || {
                        let Some((g, i)) = adblock::group_of(id) else {
                            return;
                        };
                        let Some(jsons) = adblock::build(g) else {
                            return;
                        };
                        let parts = jsons.len();
                        let e = match jsons.into_iter().nth(i) {
                            Some(json) => AppEvent::RulesBuilt {
                                id,
                                hash,
                                json,
                                parts,
                            },
                            None => AppEvent::RulesOff(id),
                        };
                        let _ = p.send_event(e);
                    });
                };
                self.backend.load_rules(id, Box::new(ok), Box::new(fail));
            }
            AppEvent::RulesBuilt {
                id,
                hash,
                json,
                parts,
            } => {
                let p = self.proxy.clone();
                self.backend.compile_rules(
                    id,
                    json,
                    Box::new(move || {
                        adblock::mark_compiled(id, &hash, parts);
                        let _ = p.send_event(AppEvent::RulesReady);
                    }),
                );
            }
            AppEvent::RulesOff(id) => {
                self.backend.drop_rules(id);
                adblock::forget(id);
                self.handle(AppEvent::RulesReady);
            }
            AppEvent::Blocked => {
                let (blocked, hosts) = self.backend.take_blocked();
                let Some(s) = self.s.as_mut() else { return };
                for (id, n) in blocked {
                    if let Some(i) = s.tab_idx(id) {
                        s.tabs[i].blocked += n;
                        s.data.blocked_total += u64::from(n);
                        s.stats.blocked += u64::from(n);
                        s.dirty = true;
                    }
                }
                for (host, n) in hosts {
                    let d = &mut s.stats.domains;
                    if d.len() < MAX_BLOCKED_HOSTS || d.contains_key(&host) {
                        *d.entry(host).or_default() += u64::from(n);
                    }
                }
                let n = s.cur().map_or(0, |t| t.blocked);
                s.eval(&self.backend, &format!("setBlocked({n})"));
                s.push_shield(&self.backend, &self.cfg);
            }
            AppEvent::TlsError { tab, url, reasons } => self.tls_error(tab, url, &reasons),
            AppEvent::WebProcessTerminated { tab_id } => self.web_process_terminated(tab_id),
            AppEvent::NetError { tab, url, reason } => self.net_error(tab, url, reason),
            AppEvent::StoreWiped => {
                let Some(s) = self.s.as_mut() else { return };
                s.dirty = true;
                self.persist(SaveFollowUp::Nothing);
            }
            AppEvent::Fullscreen { tab, on } => {
                let Some(s) = self.s.as_mut() else { return };
                s.video_fullscreen = if on { Some(tab) } else { s.video_fullscreen.filter(|t| *t != tab) };
                if on {
                    s.close_site(&mut self.backend);
                }
                // WebKit fullscreens the window itself; this makes the view fill it.
                self.resize();
            }
            AppEvent::RulesNote(errors) => {
                if let Some(s) = &self.s {
                    if errors.is_empty() {
                        s.note(&self.backend, "adblock_lists_updated", &[]);
                    } else {
                        let msg: Vec<_> = errors.iter().map(|&(k, name)| s.tr(k, &[name])).collect();
                        s.toast(&self.backend, &msg.join(", "));
                    }
                }
            }
            AppEvent::RulesReady => {
                if let Some(s) = self.s.as_mut() {
                    s.apply_rules_all(&self.backend, &self.cfg);
                    s.refresh_panel(&self.backend, &self.cfg);
                }
            }
            AppEvent::Icon { tab, data } => self.icon(tab, data),
            AppEvent::PageState { tab, data } => self.page_state(tab, &data),
            AppEvent::Pip(r) => {
                if let (Some(s), "none") = (&self.s, r.as_str()) {
                    s.note(&self.backend, "pip_none", &[]);
                }
            }
            AppEvent::Gamepads(state) => self.push_pads(&state),
            AppEvent::Update { result, manual } => self.update_result(result, manual),
            AppEvent::UpdateSaved(path) => {
                let Some(s) = self.s.as_mut() else { return };
                s.update_busy = false;
                match path {
                    // Installer is never run by Crow; the user opens it from the file manager.
                    Some(p) => {
                        self.backend.reveal_file(&p.to_string_lossy());
                        s.update_bar = false;
                        self.resize();
                    }
                    None => s.note(&self.backend, "update_download_failed", &[]),
                }
                if let Some(s) = &self.s {
                    s.sync(&self.backend, &self.cfg);
                    s.refresh_panel(&self.backend, &self.cfg);
                }
            }
        }
    }

    pub fn timer(&mut self) {
        let now = Instant::now();
        if self.quit_at.is_some_and(|q| now >= q) {
            // Cookie export never answered; save what we have.
            if let Some(s) = &mut self.s {
                s.save_now(&self.cfg);
            }
            self.exit = true;
            return;
        }
        if self.restore_by.is_some_and(|r| now >= r) {
            eprintln!("cookie restore timed out; starting session without waiting");
            self.restored(false);
        }
        if let Some(s) = self.s.as_mut()
            && s.fav_due.is_some_and(|d| now >= d)
        {
            s.poll_icons(&self.backend, &self.proxy);
        }
        if let Some(s) = self.s.as_mut()
            && s.page_due.is_none_or(|d| now >= d)
        {
            s.page_due = Some(now + PAGE_POLL);
            let pads = self.pads.as_ref().map(gamepad::Bridge::pads);
            s.poll_page(&self.backend, &self.proxy, pads.as_deref());
        }
        self.sync_pads();
        if now < self.next_tick {
            return;
        }
        self.next_tick = now + TICK;
        let Some(s) = self.s.as_mut() else { return };
        if self.cfg.unload > 0 {
            let limit = Duration::from_secs(u64::from(self.cfg.unload) * 60);
            let mut changed = false;
            for (i, t) in s.tabs.iter_mut().enumerate() {
                if i != s.active && t.view.is_some() && t.hidden_since.elapsed() >= limit {
                    t.drop_view(&mut self.backend);
                    t.loading = false;
                    changed = true;
                }
            }
            if changed {
                s.sync(&self.backend, &self.cfg);
            }
        }
        if s.dirty && !s.saving && s.ready {
            self.persist(SaveFollowUp::Nothing);
        }
    }

    /// NSApp terminated from outside (Dock, logout): synchronous save with last known cookies.
    /// The gamepad worker is stopped and joined.
    pub fn shutdown(&mut self) {
        if let Some(s) = &mut self.s {
            s.save_now(&self.cfg);
        }
        self.pads = None;
    }

    /// Controller input goes to the active tab only: focused window, unlocked session, a site
    /// with gamepads on (or crow:gamepad). A new target gets the full state once.
    fn sync_pads(&mut self) {
        if self.pads.is_none() && self.cfg.gamepad_anywhere() {
            self.pads = Some(gamepad::Bridge::start(self.proxy.clone()));
        }
        let Some(b) = &self.pads else { return };
        let session = self.s.as_ref().filter(|s| self.focused && s.ready);
        let target = session.and_then(|s| {
            let t = s.cur().filter(|t| t.view.is_some())?;
            let on = if t.internal {
                t.url == GAMEPAD_URL && self.cfg.gamepad_enabled
            } else {
                t.url.starts_with("http") && self.cfg.gamepad_for(&host_of(&t.url))
            };
            on.then(|| (t.id, t.url.clone(), t.loading))
        });
        if target != self.pad_target {
            b.resync();
            self.pad_target = target;
        }
        b.set_active(self.pad_target.is_some());
    }

    /// Bridge state to the target tab: the page shim (main world, per-session event name that
    /// pages cannot know) or crow:gamepad's isolated-world driver.
    fn push_pads(&self, state: &str) {
        let Some(t) = self.s.as_ref().and_then(Session::cur) else { return };
        let Some(v) = t.view else { return };
        if self.pad_target.as_ref().is_none_or(|(id, ..)| *id != t.id) {
            return;
        }
        if t.internal {
            self.backend.eval_isolated(v, &format!("window.__crowPads && window.__crowPads({state})"), Box::new(|_| {}));
        } else {
            let name = js(&format!("{}p", self.pad_event));
            self.backend.eval(v, &format!("document.dispatchEvent(new CustomEvent({name}, {{ detail: {} }}))", js(state)));
        }
    }

    fn dispatch(&mut self, origin: UiOrigin, cmd: AppCommand) {
        if !origin.allows(&cmd) {
            eprintln!("[CrowBrowser] denied command {cmd:?} from unauthorized origin {origin:?}");
            return;
        }
        match cmd {
            // Only while the press that asked for it is still held (IPC is async: after a quick
            // click the button is already up) and never in fullscreen, where there is nothing to move.
            AppCommand::DragWindow => {
                if self.backend.window().fullscreen().is_none() && self.backend.left_button_down() {
                    let _ = self.backend.window().drag_window();
                }
            }
            AppCommand::Quit => self.quit(),
            AppCommand::MinimizeWindow => self.backend.window().set_minimized(true),
            AppCommand::ToggleMaximizeWindow => {
                let w = self.backend.window();
                w.set_maximized(!w.is_maximized());
            }
            AppCommand::ToggleFullscreen => {
                let w = self.backend.window();
                w.set_fullscreen(if w.fullscreen().is_some() {
                    None
                } else {
                    Some(Fullscreen::Borderless(None))
                });
            }
            AppCommand::UnlockVault { password } if self.s.is_none() => {
                match Vault::unlock(password.as_str()) {
                    Ok((vault, data)) => self.start(vault, data),
                    Err(e) => self.lock_fail(e),
                }
            }
            AppCommand::CreateVault { password } if self.s.is_none() && !Vault::exists() => {
                if password.as_str().chars().count() < 8 {
                    return self.lock_fail("pw_too_short");
                }
                let vault = Vault::create(password.as_str());
                let data = VaultData::default();
                match vault.save(&data) {
                    Ok(()) => self.start(vault, data),
                    Err(_) => self.lock_fail("vault_save_failed"),
                }
            }
            AppCommand::ResetVault if self.s.is_none() => {
                Vault::destroy();
                self.show_lock();
            }
            other if self.s.as_ref().is_some_and(|s| s.ready) => self.dispatch_session(other),
            _ => {}
        }
    }

    fn start(&mut self, vault: Vault, mut data: VaultData) {
        let legacy = data.settings.is_none();
        self.cfg = data
            .settings
            .take()
            .or_else(Settings::take_legacy)
            .unwrap_or_default();
        self.backend.set_adblock_default(self.cfg.adblock);
        self.backend.set_defuser_script(adblock::defuser(
            self.cfg.gamepad_enabled,
            &self.cfg.gamepad_sites,
            &self.cfg.webgl_off,
            &self.pad_event,
        ));
        // The vault is authoritative; the plain copy only serves the next lock screen.
        settings::store_language(&self.cfg.language);
        self.lang.clone_from(&self.cfg.language);
        self.backend.set_theme(theme_of(&self.cfg.theme));
        let rect = toolbar_rect(self.backend.window(), TABS_H + NAV_H);
        let Some(toolbar) = self.ui_view(UiOrigin::Toolbar, include_str!("toolbar.html"), rect) else {
            return self.lock_fail("window_failed");
        };
        self.set_lock(None);
        self.backend.init_default_store();
        let p = self.proxy.clone();
        self.backend.import_cookies(
            &data.cookies,
            Box::new(move || {
                let _ = p.send_event(AppEvent::CookiesRestored);
            }),
        );
        // If WebKit never answers, the session still opens (see `timer`).
        self.restore_by = Some(Instant::now() + RESTORE_TIMEOUT);
        self.sessions += 1;
        self.s = Some(Session {
            lang: self.lang.clone(),
            token: self.sessions,
            vault,
            data,
            toolbar,
            tabs: Vec::new(),
            active: 0,
            panel: None,
            panel_section: String::new(),
            find_open: false,
            zoom: self.cfg.zoom,
            dirty: legacy,
            saving: false,
            queued: None,
            cookie_epoch: 0,
            ready: false,
            cookies_ok: false,
            closed: Vec::new(),
            asks: Vec::new(),
            site: None,
            shield_open: false,
            video_fullscreen: None,
            site_x: 0.0,
            site_h: 0.0,
            site_closed: Instant::now(),
            fav_due: None,
            page_due: None,
            views_stale: false,
            stats: ShieldStats::default(),
            update: None,
            update_bar: false,
            update_busy: false,
            default_browser: None,
        });
    }

    /// `confirmed`: WebKit finished the import; false = forced by `RESTORE_TIMEOUT`.
    fn restored(&mut self, confirmed: bool) {
        self.restore_by = None;
        let Some(s) = self.s.as_mut() else { return };
        s.cookies_ok |= confirmed;
        if s.ready {
            return;
        }
        s.ready = true;
        let restore = self.cfg.startup == "last" && !s.data.session.is_empty();
        let urls = if restore {
            s.data.session.to_vec()
        } else {
            vec![self.cfg.homepage.clone()]
        };
        let active = if restore {
            s.data.active.min(urls.len() - 1)
        } else {
            0
        };
        // Only the active tab is loaded; the rest load on first click.
        for url in urls {
            s.tabs.push(Tab::new(self.backend.next_tab_id(), url, None));
        }
        s.active = active;
        self.activate(active);
        for url in std::mem::take(&mut self.incoming) {
            self.open_tab(url);
        }
        if self.cfg.updates && !self.update_checked {
            self.update_checked = true;
            update::check(self.proxy.clone(), false);
            let stale = adblock::stale(self.cfg.adblock_easylist, self.cfg.adblock_hosts);
            if !stale.is_empty() {
                refresh_rules(self.proxy.clone(), stale, false);
            }
        }
    }

    fn activate(&mut self, idx: usize) {
        let Some(s) = self.s.as_mut() else { return };
        if idx >= s.tabs.len() {
            return;
        }
        s.close_panel(&mut self.backend);
        // New gamepad setting: every view is rebuilt with the new shim when it is shown again.
        if std::mem::take(&mut s.views_stale) {
            for t in &mut s.tabs {
                t.drop_view(&mut self.backend);
                t.loading = false;
            }
        }
        // Switching away from a fullscreen video ends it (WebKit then restores the window).
        if let Some(v) = s.video_fullscreen.take().and_then(|id| s.tab_idx(id)).and_then(|i| s.tabs[i].view) {
            self.backend.eval(v, "document.webkitExitFullscreen && document.webkitExitFullscreen()");
        }
        if s.active != idx
            && let Some(t) = s.tabs.get_mut(s.active) {
                t.hidden_since = Instant::now();
                if let Some(v) = t.view {
                    self.backend.set_visible(v, false);
                }
            }
        s.active = idx;
        let rect = content_rect(self.backend.window(), s.top());
        let bg = if self.backend.is_light_theme() { BG_LIGHT } else { BG_DARK };
        // Built before borrowing the tab: crow:shields renders session data.
        let page = if s.tabs[idx].view.is_none() { s.internal(&self.backend, &s.tabs[idx].url, &self.cfg) } else { None };
        let tab = &mut s.tabs[idx];
        if tab.view.is_none() {
            let on = blocks(&self.cfg, &tab.url);
            let url = if page.is_some() { None } else { Some(tab.url.clone()) };
            tab.view = self
                .backend
                .create_tab_view(TabViewSpec {
                    tab_id: tab.id,
                    container: tab.container,
                    url,
                    rect,
                    background: bg,
                    adblock: on,
                })
                .ok();
            tab.blocking = Some(on);
            if let (Some((address, html)), Some(v)) = (page, tab.view) {
                tab.internal = true;
                tab.url = address.into();
                self.backend.load_internal_html(v, &html, INTERNAL_BASE);
            }
            if let Some(v) = tab.view {
                self.backend.zoom(v, s.zoom);
            }
        }
        if let Some(v) = tab.view {
            self.backend.set_bounds(v, rect);
            self.backend.set_visible(v, true);
            self.backend.focus(v);
        }
        s.sync(&self.backend, &self.cfg);
    }

    fn open_tab(&mut self, url: String) {
        self.open_tab_in(url, Container::Default);
    }

    fn open_tab_in(&mut self, url: String, container: Container) {
        let Some(s) = self.s.as_mut() else { return };
        let at = (s.active + 1).min(s.tabs.len());
        let mut tab = Tab::new(self.backend.next_tab_id(), url, None);
        tab.container = container;
        s.tabs.insert(at, tab);
        s.dirty = true;
        self.activate(at);
    }

    /// Page shim for views built from now on; existing views are rebuilt when shown next (the
    /// visible one at once unless a panel is open, then when it closes).
    fn shim_changed(&mut self, now: bool) {
        self.backend.set_defuser_script(adblock::defuser(
            self.cfg.gamepad_enabled,
            &self.cfg.gamepad_sites,
            &self.cfg.webgl_off,
            &self.pad_event,
        ));
        let Some(s) = self.s.as_mut() else { return };
        s.views_stale = true;
        let active = s.active;
        for (i, t) in s.tabs.iter_mut().enumerate() {
            if i != active {
                t.drop_view(&mut self.backend);
                t.loading = false;
            }
        }
        if now {
            self.activate(active);
        }
    }

    /// Links from other apps: only http(s), each in a new tab; queued until the vault is
    /// unlocked and the session restored.
    fn open_external(&mut self, urls: Vec<String>) {
        let urls = urls.into_iter().filter_map(|u| {
            let u = u.trim();
            let l = u.to_ascii_lowercase();
            ((l.starts_with("http://") || l.starts_with("https://"))
                && u.len() <= MAX_EXTERNAL_URL
                && !u.chars().any(char::is_control))
            .then(|| u.to_string())
        });
        if self.s.as_ref().is_some_and(|s| s.ready) {
            for url in urls {
                self.open_tab(url);
            }
        } else {
            for url in urls {
                if self.incoming.len() < MAX_INCOMING {
                    self.incoming.push(url);
                }
            }
        }
        self.backend.window().set_focus();
    }

    fn adopt(&mut self, id: u32, opener: u32) {
        let view = self.backend.adopt_popup(id);
        let (Some(view), Some(s)) = (view, self.s.as_mut()) else {
            if let Some(v) = view {
                self.backend.destroy_view(v);
            }
            return;
        };
        self.backend.zoom(view, s.zoom);
        let mut tab = Tab::new(id, String::new(), Some(view));
        // The popup already lives in the opener's store (WebKit copies its configuration).
        tab.container = s.tab_idx(opener).map_or(Container::Default, |i| s.tabs[i].container);
        apply_rules(&self.backend, &self.cfg, &mut tab, "");
        let at = (s.active + 1).min(s.tabs.len());
        s.tabs.insert(at, tab);
        self.activate(at);
    }

    fn close_tab(&mut self, idx: usize) {
        let Some(s) = self.s.as_mut() else { return };
        if idx >= s.tabs.len() {
            return;
        }
        let mut tab = s.tabs.remove(idx);
        // Container tabs are ephemeral: not reopened (that would be in the default container).
        if tab.url.starts_with("http") && tab.container == Container::Default {
            s.closed.push(tab.url.clone());
            if s.closed.len() > MAX_CLOSED_TABS {
                s.closed.remove(0);
            }
        }
        tab.drop_view(&mut self.backend);
        s.drop_unused_containers(&mut self.backend);
        s.dirty = true;
        if s.tabs.is_empty() {
            s.active = 0;
            return self.open_tab(self.cfg.homepage.clone());
        }
        s.active = match idx.cmp(&s.active) {
            std::cmp::Ordering::Less => s.active - 1,
            std::cmp::Ordering::Equal => idx.min(s.tabs.len() - 1),
            std::cmp::Ordering::Greater => s.active,
        };
        let active = s.active;
        self.activate(active);
    }

    fn navigate(&mut self, url: String) {
        let Some(s) = self.s.as_mut() else { return };
        s.close_panel(&mut self.backend);
        let page = s.internal(&self.backend, &url, &self.cfg);
        if let Some(t) = s.tabs.get_mut(s.active)
            && let Some((address, html)) = page
        {
            // Built-in page: shown under its own address, no request leaves the browser.
            t.url = address.into();
            t.internal = true;
            t.tls = "";
            t.icon.clear();
            // Focus leaves the address bar as for any other page: WebKit hands keyboard and
            // gamepad input only to the focused view (crow:gamepad stayed "not connected").
            if let Some(v) = t.view {
                self.backend.load_internal_html(v, &html, INTERNAL_BASE);
                self.backend.focus(v);
            }
            return s.sync(&self.backend, &self.cfg);
        }
        if let Some(t) = s.tabs.get_mut(s.active) {
            match t.view {
                // Address bar (and TLS badge) follow the finished load, not the request.
                Some(v) => {
                    self.backend.load_url(v, &url);
                    self.backend.focus(v);
                }
                None => t.url = url,
            }
        }
        s.sync(&self.backend, &self.cfg);
    }

    fn page_load(&mut self, id: u32, started: bool, url: String) {
        let Some(s) = self.s.as_mut() else { return };
        let Some(i) = s.tab_idx(id) else { return };
        let t = &mut s.tabs[i];
        // The interstitial / built-in / crash page itself (about:blank, built-in pages under
        // `INTERNAL_BASE`) keeps the shown URL and state.
        let local = url.is_empty() || url == "about:blank" || url.starts_with(INTERNAL_BASE);
        let interstitial = (t.tls_error || t.internal || t.crashed || t.net_error) && local;
        // Allowlist follows the page being loaded: switched before its subresources are requested.
        if !url.is_empty() && !interstitial {
            apply_rules(&self.backend, &self.cfg, t, &url);
        }
        if started && !interstitial {
            t.tls_error = false;
            t.internal = false;
            t.crashed = false;
            t.net_error = false;
            t.gamepad = false;
            t.webgl_blocks = 0;
            t.video = false;
        }
        if !started && interstitial {
            t.loading = false;
            if t.internal
                && t.url == GAMEPAD_URL
                && let Some(v) = t.view
            {
                self.backend.eval_isolated(v, &gamepad_diag_js(self.cfg.gamepad_enabled), Box::new(|_| {}));
            }
            return s.sync(&self.backend, &self.cfg);
        }
        if started {
            // Anti-spoofing: the address bar keeps the last finished URL until this load
            // completes; only the spinner changes.
            t.loading = true;
            // New page: per-page blocked count starts over.
            t.blocked = 0;
            if i == s.active {
                if s.shield_open {
                    s.push_shield(&self.backend, &self.cfg); // stays open across its own on/off reload
                } else {
                    s.close_site(&mut self.backend); // describes the page being left
                }
                s.eval(&self.backend, "setBlocked(0)");
            }
            let js = format!("setLoading({id},true)");
            return s.eval(&self.backend, &js);
        }
        t.loading = false;
        if !url.is_empty() {
            t.url.clone_from(&url);
        }
        // Lock only for a certificate WebKit validated, never from the "https://" prefix.
        t.tls = match (url.split(':').next(), t.view) {
            (Some("https"), Some(v)) => match self.backend.tls_state(v) {
                TlsState::Secure => "secure",
                TlsState::Mixed => "mixed",
                TlsState::Unverified => "broken",
            },
            (Some("https"), None) => "broken",
            (Some("http"), _) => "http",
            _ => "",
        };
        match t.view {
            Some(v) if url.starts_with("http") => {
                self.backend.eval_isolated(v, FAV_JS, Box::new(|_| {}));
                t.fav_tries = FAV_TRIES;
                s.fav_due.get_or_insert_with(|| Instant::now() + FAV_POLL);
            }
            _ => t.icon.clear(),
        }
        // The isolated container leaves no history.
        if url.starts_with("http") && t.container != Container::Isolated {
            let title = t.title.clone();
            let h = &mut s.data.history;
            if h.last().is_none_or(|e| e.url != url) {
                h.push(HistoryEntry {
                    url,
                    title,
                    time: vault::now_ms(),
                });
                if h.len() > MAX_HISTORY {
                    h.drain(..h.len() - MAX_HISTORY);
                }
            }
            s.dirty = true;
        }
        s.sync(&self.backend, &self.cfg);
    }

    fn title(&mut self, id: u32, title: String) {
        let Some(s) = self.s.as_mut() else { return };
        let Some(i) = s.tab_idx(id) else { return };
        let t = &mut s.tabs[i];
        t.title = title;
        if let Some(e) = s.data.history.last_mut().filter(|e| e.url == t.url) {
            e.title.clone_from(&t.title);
        }
        s.sync(&self.backend, &self.cfg);
    }

    /// WebKit refused the navigation (certificate). Shows a static interstitial in the tab (no
    /// IPC, no way to proceed); the address bar shows the refused URL marked as broken.
    fn tls_error(&mut self, id: u32, url: String, reasons: &[&'static str]) {
        let Some(s) = self.s.as_mut() else { return };
        let Some(i) = s.tab_idx(id) else { return };
        let t = &mut s.tabs[i];
        t.loading = false;
        t.tls_error = true;
        t.tls = "broken";
        t.icon.clear();
        if !url.is_empty() {
            t.url = url;
        }
        if let Some(v) = t.view {
            self.backend.load_html(v, &interstitial(&s.lang, &host_of(&t.url), reasons));
        }
        if i == s.active {
            s.close_site(&mut self.backend);
        }
        s.sync(&self.backend, &self.cfg);
    }

    /// Panic (⌘⇧X / Ctrl+Shift+X): ends the browsing session at once, without locking. Every tab
    /// and its web process goes away; tab and closed-tab addresses, cookies and the download list
    /// are overwritten in memory (`zeroize`); WebKit's in-memory store (cookies, cache, storage,
    /// credentials) is wiped and, once that finished, the vault is saved without them
    /// (`StoreWiped`). History, bookmarks and the vault key stay: zeroizing the key would need
    /// the password before the next save. One empty tab remains.
    fn panic(&mut self) {
        let Some(s) = self.s.as_mut() else { return };
        eprintln!("[CrowBrowser] panic: wiping the session");
        s.close_panel(&mut self.backend);
        s.video_fullscreen = None;
        for mut a in s.asks.drain(..) {
            self.backend.decide_download(a.key, false, &a.url, None);
            a.url.zeroize();
            a.name.zeroize();
        }
        for t in &mut s.tabs {
            t.drop_view(&mut self.backend);
            t.url.zeroize();
            t.title.zeroize();
            t.icon.zeroize();
        }
        s.tabs.clear();
        self.backend.drop_all_containers();
        s.stats = ShieldStats::default();
        s.closed.iter_mut().for_each(Zeroize::zeroize);
        s.closed.clear();
        s.data.session.iter_mut().for_each(Zeroize::zeroize);
        s.data.session.clear();
        s.data.active = 0;
        // Both drop their entries, which zeroize themselves (`vault.rs`).
        s.data.cookies.clear();
        s.data.downloads.clear();
        // An export started before the wipe can never write its cookies back.
        s.cookie_epoch += 1;
        let p = self.proxy.clone();
        self.backend.clear_default_store(Box::new(move || {
            let _ = p.send_event(AppEvent::StoreWiped);
        }));
        s.tabs.push(Tab::new(self.backend.next_tab_id(), "about:blank".into(), None));
        s.active = 0;
        s.dirty = true;
        self.set_find(false);
        self.resize();
        self.activate(0);
        if let Some(s) = &self.s {
            s.note(&self.backend, "panic_done", &[]);
        }
    }

    /// Web process of a tab ended. A hidden tab is simply unloaded (reloads when shown again);
    /// the active one shows a static crash page whose button reloads `url`, never automatically,
    /// so a page that runs out of memory again cannot loop. Per-page state is reset.
    fn web_process_terminated(&mut self, id: u32) {
        eprintln!("[CrowBrowser] WebProcess terminated for tab {id}");
        let Some(s) = self.s.as_mut() else { return };
        let Some(i) = s.tab_idx(id) else { return };
        let fullscreen = s.video_fullscreen == Some(id);
        s.video_fullscreen = s.video_fullscreen.filter(|t| *t != id);
        let active = i == s.active;
        let t = &mut s.tabs[i];
        t.loading = false;
        t.fav_tries = 0;
        t.blocked = 0;
        t.tls = "";
        if active {
            t.crashed = true;
            if let Some(v) = t.view {
                self.backend.load_html(v, &crash_page(&s.lang, &t.url));
            }
            if s.find_open {
                s.eval(&self.backend, "findCount(0)");
            }
            s.close_site(&mut self.backend);
        } else {
            t.drop_view(&mut self.backend);
        }
        s.sync(&self.backend, &self.cfg);
        if fullscreen {
            self.resize();
        }
    }

    /// Gamepad popover under the chip, for the active tab: the controllers Crow reads (real names).
    fn gamepad_popover(&mut self) {
        let pads = self.pads.as_ref().map(gamepad::Bridge::pads).unwrap_or_default();
        let Some(s) = self.s.as_mut() else { return };
        if s.site.is_some() {
            return;
        }
        let url = s.cur().map_or("", |t| t.url.as_str());
        let pads: Vec<_> = pads
            .iter()
            .map(|p| json!({ "index": p.index, "id": p.name, "mapping": p.mapping, "buttons": 17, "axes": 4 }))
            .collect();
        let report = json!({ "pads": pads });
        let data = json!({ "host": host_of(url), "spoofed": adblock::PAD_ID, "report": report });
        let html = include_str!("gamepadinfo.html").replace("/*DATA*/", &data.to_string().replace("</", "<\\/"));
        let h = if s.site_h > 0.0 { s.site_h } else { 280.0 };
        let rect = site_rect(self.backend.window(), s.site_x, h);
        s.shield_open = false;
        let view = self.ui_view(UiOrigin::GamepadInfo, &html, rect);
        if let Some(s) = self.s.as_mut() {
            s.site = view;
        }
    }

    /// `PAGE_READ` of a tab: gamepad and video chips, refused WebGL contexts (crow:shields).
    fn page_state(&mut self, tab: u32, data: &str) {
        let Some(s) = self.s.as_mut() else { return };
        let Some(i) = s.tab_idx(tab) else { return };
        let Ok([pad, gl, video]) = serde_json::from_str::<[u32; 3]>(data) else { return };
        let t = &mut s.tabs[i];
        let mut changed = false;
        if pad == 1 && !t.gamepad {
            t.gamepad = true;
            s.stats.pad_pages += 1;
            changed = true;
        }
        if gl > t.webgl_blocks {
            s.stats.webgl += u64::from(gl - t.webgl_blocks);
            t.webgl_blocks = gl;
        }
        if (video == 1) != t.video {
            t.video = video == 1;
            changed = true;
        }
        if changed {
            s.sync(&self.backend, &self.cfg);
        }
    }

    /// The page could not be reached: Crow's error page with a retry link and the offline game,
    /// shown in the tab (no IPC) under `INTERNAL_BASE`; the address bar keeps the failed URL.
    fn net_error(&mut self, id: u32, url: String, reason: &'static str) {
        let Some(s) = self.s.as_mut() else { return };
        let Some(i) = s.tab_idx(id) else { return };
        let t = &mut s.tabs[i];
        t.loading = false;
        t.net_error = true;
        t.tls = "";
        t.icon.clear();
        if !url.is_empty() {
            t.url = url;
        }
        if let Some(v) = t.view {
            self.backend.load_internal_html(v, &game_page(&s.lang, Some((reason, &t.url))), INTERNAL_BASE);
        }
        if i == s.active {
            s.close_site(&mut self.backend);
        }
        s.sync(&self.backend, &self.cfg);
    }

    fn icon(&mut self, id: u32, data: String) {
        let Some(s) = self.s.as_mut() else { return };
        let Some(i) = s.tab_idx(id) else { return };
        if data.is_empty() {
            return; // still loading, polled again
        }
        let t = &mut s.tabs[i];
        t.fav_tries = 0;
        let valid = data
            .strip_prefix("data:image/png;base64,")
            .is_some_and(|b| {
                b.len() <= FAV_MAX
                    && b.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'='))
            });
        let icon = if valid { data } else { String::new() };
        if t.icon != icon {
            t.icon = icon;
            s.sync(&self.backend, &self.cfg);
        }
    }

    fn update_result(&mut self, result: Result<Option<update::Info>, String>, manual: bool) {
        let Some(s) = self.s.as_mut() else { return };
        match result {
            Ok(Some(info)) => {
                s.update = Some(info);
                if !s.update_bar {
                    s.update_bar = true;
                    self.resize();
                }
            }
            Ok(None) if manual => s.note(&self.backend, "up_to_date", &[update::CURRENT]),
            Err(e) if manual => s.note(&self.backend, "update_check_failed", &[&s.tr(&e, &[])]),
            _ => {}
        }
        if let Some(s) = &self.s {
            s.sync(&self.backend, &self.cfg);
            s.refresh_panel(&self.backend, &self.cfg);
        }
    }

    /// UI confirmation after an ad-block change: toolbar, panel, site popover; saved to the vault.
    fn adblock_changed(&mut self) {
        let Some(s) = self.s.as_ref() else { return };
        s.sync(&self.backend, &self.cfg);
        s.refresh_panel(&self.backend, &self.cfg);
        if s.shield_open {
            s.push_shield(&self.backend, &self.cfg);
        } else if s.site.is_some() {
            self.request_site_cookies(false);
        }
        self.persist(SaveFollowUp::Nothing);
    }

    /// Exports live cookies for the logins panel (`revoke`: delete that site's first).
    fn request_sessions(&self, revoke: Option<String>) {
        if self.s.is_none() {
            return;
        }
        let p = self.proxy.clone();
        let revoke = RefCell::new(revoke);
        self.backend.export_cookies(Box::new(move |cookies| {
            let _ = p.send_event(AppEvent::VaultSessions {
                cookies,
                revoke: revoke.borrow_mut().take(),
            });
        }));
    }

    /// Logins panel data: one entry per site with cookies. Sanitized: no cookie names or values
    /// leave Rust. Crow stores no passwords, so there is no username to show.
    fn vault_sessions(&mut self, cookies: Vec<CookieRec>, revoke: Option<String>) {
        let Some(s) = self.s.as_mut() else { return };
        if let Some(site) = revoke {
            s.cookie_epoch += 1;
            let (gone, keep): (Vec<_>, Vec<_>) = cookies
                .into_iter()
                .partition(|c| site_of(&c.domain) == site);
            // Vault first (atomic .vault.tmp -> rename in `save_now`), then WebKit's live store.
            if s.cookies_ok {
                s.data.cookies = keep;
            } else {
                s.data.cookies.retain(|c| site_of(&c.domain) != site);
            }
            s.save_now(&self.cfg);
            s.note(&self.backend, "signed_out", &[&site]);
            s.sync(&self.backend, &self.cfg);
            // Once WebKit has deleted them, trigger a fresh export for the logins panel.
            let p = self.proxy.clone();
            return self.backend.delete_cookies(
                &gone,
                Box::new(move || {
                    let _ = p.send_event(AppEvent::RefreshVaultSessions);
                }),
            );
        }
        let mut last: HashMap<String, u64> = HashMap::new();
        for e in &s.data.history {
            let t = last.entry(site_of(&host_of(&e.url))).or_default();
            *t = (*t).max(e.time);
        }
        let mut sites: Vec<(String, bool, usize)> = Vec::new();
        for c in &cookies {
            let site = site_of(&c.domain);
            match sites.iter_mut().find(|(d, ..)| *d == site) {
                Some(e) => {
                    e.1 |= is_login_cookie(c);
                    e.2 += 1;
                }
                None => sites.push((site, is_login_cookie(c), 1)),
            }
        }
        let mut list: Vec<_> = sites
            .into_iter()
            .filter(|(d, ..)| !d.is_empty())
            .map(|(domain, has_session, count)| {
                let used = last.get(&domain).copied();
                json!({ "domain": domain, "username": null, "has_session": has_session, "cookies": count, "last_used": used })
            })
            .collect();
        list.sort_by_key(|e| {
            (
                !e["has_session"].as_bool().unwrap_or(false),
                std::cmp::Reverse(e["last_used"].as_u64().unwrap_or(0)),
            )
        });
        if let Some(p) = s.panel {
            self.backend.eval(p, &format!("setSessions({})", serde_json::Value::Array(list)));
        }
    }

    fn request_site_cookies(&mut self, clear: bool) {
        if self.s.is_none() {
            return;
        }
        let p = self.proxy.clone();
        self.backend.export_cookies(Box::new(move |cookies| {
            let _ = p.send_event(AppEvent::SiteCookies { cookies, clear });
        }));
    }

    /// Builds (or refreshes) the site-info popover for the active tab.
    fn site_cookies(&mut self, cookies: Vec<CookieRec>, clear: bool) {
        let Some(s) = self.s.as_mut() else { return };
        let url = s.cur().map(|t| t.url.clone()).unwrap_or_default();
        let host = host_of(&url);
        if clear {
            s.cookie_epoch += 1;
            let (site, rest): (Vec<_>, Vec<_>) = cookies
                .into_iter()
                .partition(|c| cookie_for(&host, &c.domain));
            s.dirty = true;
            let p = self.proxy.clone();
            let rest = RefCell::new(Some(rest));
            return self.backend.delete_cookies(
                &site,
                Box::new(move || {
                    if let Some(cookies) = rest.take() {
                        let _ = p.send_event(AppEvent::SiteCookies {
                            cookies,
                            clear: false,
                        });
                    }
                }),
            );
        }
        let (certs, errors) = s
            .view()
            .filter(|_| url.starts_with("https:"))
            .and_then(|v| self.backend.cert_chain(v))
            .map_or((Vec::new(), Vec::new()), |(chain, errors)| {
                (
                    chain.iter().filter_map(|d| cert::summarize(d)).collect(),
                    errors,
                )
            });
        let data = json!({
            "url": url,
            "host": host,
            "scheme": url.split(':').next().unwrap_or(""),
            "certs": certs,
            "errors": errors,
            "cookies": cookies.iter().filter(|c| cookie_for(&host, &c.domain)).count(),
            "adblock": self.cfg.adblock,
            "allowed": self.cfg.allowed(&host),
            "tls": s.cur().map_or("", |t| t.tls),
        });
        if let Some(v) = s.site {
            self.backend.eval(v, &format!("update({data})"));
            return;
        }
        let html = include_str!("siteinfo.html")
            .replace("/*DATA*/", &data.to_string().replace("</", "<\\/"));
        let h = if s.site_h > 0.0 { s.site_h } else { 260.0 };
        let rect = site_rect(self.backend.window(), s.site_x, h);
        let view = self.ui_view(UiOrigin::SiteInfo, &html, rect);
        if let Some(s) = self.s.as_mut() {
            s.site = view;
        }
    }

    fn download_ask(&mut self, key: u32, tab: Option<u32>, url: String, name: &str) {
        let Some(s) = self.s.as_mut() else {
            return self.backend.decide_download(key, false, &url, None);
        };
        let id = self.backend.next_tab_id();
        let name = download::sanitize(name);
        let risk = download::risk(&name);
        s.asks.push(Ask {
            id,
            key,
            tab,
            url,
            name,
            risk,
        });
        if s.asks.len() == 1 {
            self.resize();
        }
        if let Some(s) = &self.s {
            s.sync(&self.backend, &self.cfg);
        }
    }

    fn download_started(&mut self, url: String, path: &Path) {
        let Some(s) = self.s.as_mut() else { return };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        s.data.downloads.push(Download {
            url,
            path: path.to_string_lossy().into_owned(),
            state: "active".into(),
            time: vault::now_ms(),
        });
        // Oldest finished entries go first; running downloads are still looked up by URL.
        while s.data.downloads.len() > MAX_DOWNLOADS {
            let Some(i) = s.data.downloads.iter().position(|d| d.state != "active") else { break };
            s.data.downloads.remove(i);
        }
        s.dirty = true;
        s.note(&self.backend, "downloading_prefix", &[&name]);
        s.sync(&self.backend, &self.cfg);
        s.refresh_panel(&self.backend, &self.cfg);
    }

    fn download_done(&mut self, url: &str, ok: bool) {
        let Some(s) = self.s.as_mut() else { return };
        let Some(d) = s
            .data
            .downloads
            .iter_mut()
            .rev()
            .find(|d| d.url == url && d.state == "active")
        else {
            return;
        };
        d.state = if ok { "done" } else { "failed" }.into();
        if ok {
            download::quarantine(Path::new(&d.path)); // Gatekeeper inspects it on first open
        }
        let name = d.path.rsplit('/').next().unwrap_or("").to_string();
        s.dirty = true;
        s.note(&self.backend, if ok { "download_complete" } else { "download_failed" }, &[&name]);
        s.sync(&self.backend, &self.cfg);
        s.refresh_panel(&self.backend, &self.cfg);
    }

    fn quit(&mut self) {
        if self.s.is_some() {
            self.quit_at = Some(Instant::now() + QUIT_TIMEOUT);
            self.persist(SaveFollowUp::Quit);
        } else {
            self.exit = true;
        }
    }

    /// Exports cookies from WebKit (async), then encrypts everything to disk.
    fn persist(&mut self, after: SaveFollowUp) {
        let Some(s) = self.s.as_mut() else { return };
        if !s.ready {
            // Cookies not restored yet: don't overwrite them with a partial set.
            s.save_now(&self.cfg);
            return self.after_save(after);
        }
        // One export at a time: later requests are queued, so an older cookie list can never
        // arrive after (and overwrite) a newer one.
        if s.saving {
            s.queued = Some(s.queued.unwrap_or(SaveFollowUp::Nothing).stronger(after));
            return;
        }
        s.saving = true;
        let (p, token, epoch) = (self.proxy.clone(), s.token, s.cookie_epoch);
        self.backend.export_cookies(Box::new(move |c| {
            let _ = p.send_event(AppEvent::Cookies(c, after, token, epoch));
        }));
    }

    fn saved(&mut self, cookies: Vec<CookieRec>, after: SaveFollowUp, token: u64, epoch: u64) {
        let Some(s) = self.s.as_mut() else { return };
        if token != s.token {
            // Late export of a session that was locked meanwhile: never written into this one.
            return;
        }
        s.saving = false;
        let queued = s.queued.take();
        if epoch != s.cookie_epoch {
            // Cookies were deleted while this export ran: it may still contain them. Export again.
            return self.persist(after.stronger(queued.unwrap_or(SaveFollowUp::Nothing)));
        }
        if s.cookies_ok {
            s.data.cookies = cookies;
        } else {
            // Import was never confirmed: keep vault cookies WebKit may not have received yet.
            let mut cookies = cookies;
            let missing: Vec<CookieRec> = s
                .data
                .cookies
                .drain(..)
                .filter(|o| {
                    !cookies
                        .iter()
                        .any(|c| c.name == o.name && c.domain == o.domain && c.path == o.path)
                })
                .collect();
            cookies.extend(missing);
            s.data.cookies = cookies;
        }
        s.save_now(&self.cfg);
        match queued {
            // Requested during this export: one more export so nothing set meanwhile is lost.
            Some(q) => self.persist(after.stronger(q)),
            None => self.after_save(after),
        }
    }

    fn after_save(&mut self, after: SaveFollowUp) {
        match after {
            SaveFollowUp::Nothing => {}
            SaveFollowUp::Quit => self.exit = true,
            SaveFollowUp::Lock => {
                self.restore_by = None;
                if let Some(mut s) = self.s.take() {
                    for a in &s.asks {
                        self.backend.decide_download(a.key, false, &a.url, None);
                    }
                    s.close_panel(&mut self.backend);
                    for t in &mut s.tabs {
                        t.drop_view(&mut self.backend);
                    }
                    self.backend.destroy_view(s.toolbar);
                    self.backend.drop_default_store();
                    self.backend.drop_all_containers();
                }
                // Don't reveal the chosen theme (or anything else) while locked.
                self.cfg = Settings::default();
                self.backend.set_theme(None);
                self.show_lock();
            }
        }
    }

    fn set_find(&mut self, open: bool) {
        let Some(s) = self.s.as_mut() else { return };
        let changed = s.find_open != open;
        s.find_open = open;
        if changed {
            self.resize();
        }
        let Some(s) = self.s.as_ref() else { return };
        if open {
            self.backend.focus(s.toolbar);
            s.eval(&self.backend, "openFind()");
        } else {
            s.eval(&self.backend, "closeFind()");
            if let Some(v) = s.view() {
                self.backend.eval(v, "getSelection().removeAllRanges()");
                self.backend.focus(v);
            }
        }
    }

    fn open_panel(&mut self, section: PanelSection) {
        let Some(s) = self.s.as_mut() else { return };
        let sec = section.as_str();
        s.close_site(&mut self.backend);
        if s.panel.is_some() && s.panel_section == sec {
            s.close_panel(&mut self.backend);
            s.sync(&self.backend, &self.cfg);
        } else if let Some(p) = s.panel {
            self.backend.eval(p, &format!("show({})", js(sec)));
            s.panel_section = sec.to_string();
            s.sync(&self.backend, &self.cfg);
        } else {
            let data = s.panel_data(&self.cfg, sec).replace("</", "<\\/");
            let html = include_str!("panel.html").replace("/*DATA*/", &data);
            let rect = content_rect(self.backend.window(), s.top());
            let view = self.ui_view(UiOrigin::Panel, &html, rect);
            if let Some(s) = self.s.as_mut() {
                s.panel = view;
                s.panel_section = sec.to_string();
                s.sync(&self.backend, &self.cfg);
            }
        }
    }

    fn dispatch_session(&mut self, cmd: AppCommand) {
        let Some(s) = self.s.as_mut() else { return };
        match cmd {
            AppCommand::NewTab { container } => {
                if container != Container::Default {
                    s.close_site(&mut self.backend);
                } else if s.site.is_some() {
                    s.close_site(&mut self.backend);
                }
                self.open_tab_in(self.cfg.homepage.clone(), container);
            }
            AppCommand::CloseTab { id } => {
                let idx = id.map_or(Some(s.active), |tid| s.tab_idx(tid));
                if let Some(i) = idx {
                    self.close_tab(i);
                }
            }
            AppCommand::ReopenClosedTab => {
                if let Some(url) = s.closed.pop() {
                    self.open_tab(url);
                }
            }
            AppCommand::MoveTab { id, to } => {
                let Some(from) = s.tab_idx(id) else { return };
                let to = to.min(s.tabs.len() - 1);
                if from != to {
                    let active = s.tabs[s.active].id;
                    let tab = s.tabs.remove(from);
                    s.tabs.insert(to, tab);
                    s.active = s.tab_idx(active).unwrap_or(0);
                    s.dirty = true;
                }
                s.sync(&self.backend, &self.cfg);
            }
            AppCommand::CheckUpdates => update::check(self.proxy.clone(), true),
            AppCommand::ShowUpdatePanel => self.open_panel(PanelSection::Update),
            AppCommand::DismissUpdateBar => {
                s.update_bar = false;
                self.resize();
                if let Some(s) = &self.s {
                    s.sync(&self.backend, &self.cfg);
                }
            }
            // The click is the explicit confirmation; the file is verified and only revealed.
            AppCommand::DownloadUpdate => {
                if s.update_busy {
                    return;
                }
                let Some(asset) = s.update.as_ref().and_then(|u| u.asset.clone()) else {
                    return;
                };
                if asset.sha256.is_none() {
                    return s.note(&self.backend, "installer_no_checksum", &[]);
                }
                s.update_busy = true;
                update::download(self.proxy.clone(), asset);
                s.sync(&self.backend, &self.cfg);
                s.refresh_panel(&self.backend, &self.cfg);
            }
            AppCommand::SelectTab { id } => {
                if let Some(i) = s.tab_idx(id) {
                    self.activate(i);
                }
            }
            AppCommand::SelectTabIndex { index } => {
                let i = if index >= 9 {
                    s.tabs.len().saturating_sub(1)
                } else {
                    index.saturating_sub(1)
                };
                self.activate(i);
            }
            AppCommand::NextTab | AppCommand::PrevTab => {
                let len = s.tabs.len().max(1);
                let i = if matches!(cmd, AppCommand::NextTab) {
                    (s.active + 1) % len
                } else {
                    (s.active + len - 1) % len
                };
                self.activate(i);
            }
            // Reload on the certificate interstitial or the crash page loads the URL itself (a
            // plain reload would only repeat the local page); a built-in page is rendered again.
            AppCommand::Reload
                if s.cur().is_some_and(|t| t.tls_error || t.internal || t.crashed || t.net_error) =>
            {
                let i = s.active;
                let page = s.internal(&self.backend, &s.tabs[i].url, &self.cfg);
                let t = &mut s.tabs[i];
                t.crashed = false;
                if let Some(v) = t.view {
                    match page {
                        Some((_, html)) => self.backend.load_internal_html(v, &html, INTERNAL_BASE),
                        None => self.backend.load_url(v, &t.url),
                    }
                }
            }
            AppCommand::Back | AppCommand::Forward | AppCommand::Reload | AppCommand::StopLoading => {
                if let Some(v) = s.view() {
                    match cmd {
                        AppCommand::Back => self.backend.eval(v, "history.back()"),
                        AppCommand::Forward => self.backend.eval(v, "history.forward()"),
                        AppCommand::Reload => self.backend.reload(v),
                        _ => self.backend.eval(v, "window.stop()"),
                    }
                }
            }
            AppCommand::GoHome => self.navigate(self.cfg.homepage.clone()),
            AppCommand::NavigateInput { input } => {
                let trimmed = input.trim();
                if trimmed.is_empty() {
                    return;
                }
                let url = if is_internal(trimmed) {
                    trimmed.to_string()
                } else {
                    to_url(trimmed, self.cfg.search_prefix())
                };
                self.navigate(url);
            }
            AppCommand::OpenUrl { url, new_tab } => {
                if new_tab {
                    self.open_tab(url);
                } else {
                    self.navigate(url);
                }
            }
            AppCommand::FocusLocation => {
                self.backend.focus(s.toolbar);
                s.eval(&self.backend, "focusUrl()");
            }
            AppCommand::ZoomIn | AppCommand::ZoomOut | AppCommand::ZoomReset => {
                let z = s.zoom;
                s.zoom = match cmd {
                    AppCommand::ZoomIn => ZOOM_STEPS
                        .iter()
                        .copied()
                        .find(|x| *x > z + 0.001)
                        .unwrap_or(z),
                    AppCommand::ZoomOut => ZOOM_STEPS
                        .iter()
                        .rev()
                        .copied()
                        .find(|x| *x < z - 0.001)
                        .unwrap_or(z),
                    _ => self.cfg.zoom,
                };
                for v in s.loaded() {
                    self.backend.zoom(v, s.zoom);
                }
                s.note(&self.backend, "zoom_level", &[&(s.zoom * 100.0).round().to_string()]);
            }
            AppCommand::OpenFind => self.set_find(true),
            AppCommand::FindQuery { q, dir } => {
                let Some(v) = s.view() else { return };
                let p = self.proxy.clone();
                self.backend.eval_with_callback(
                    v,
                    &format!("{FIND_JS}({},{})", js(&q), js(dir.as_str())),
                    Box::new(move |res| {
                        let _ = p.send_event(AppEvent::FindResult(res));
                    }),
                );
            }
            AppCommand::FindNext | AppCommand::FindPrev => {
                if s.find_open {
                    s.eval(&self.backend, &format!("findStep({})", matches!(cmd, AppCommand::FindPrev)));
                } else {
                    self.set_find(true);
                }
            }
            AppCommand::CloseFind => self.set_find(false),
            AppCommand::ToggleBookmark => {
                let Some(t) = s.cur().filter(|t| t.url.starts_with("http")) else {
                    return;
                };
                let (url, title) = (t.url.clone(), t.label());
                let bms = &mut s.data.bookmarks;
                if let Some(i) = bms.iter().position(|b| b.url == url) {
                    bms.remove(i);
                    s.note(&self.backend, "bookmark_removed", &[]);
                } else {
                    bms.push(Bookmark { url, title });
                    s.note(&self.backend, "bookmark_added", &[]);
                }
                s.dirty = true;
                s.sync(&self.backend, &self.cfg);
                s.refresh_panel(&self.backend, &self.cfg);
            }
            AppCommand::DeleteBookmark { url } => {
                s.data.bookmarks.retain(|b| b.url != url);
                s.dirty = true;
                s.sync(&self.backend, &self.cfg);
                s.refresh_panel(&self.backend, &self.cfg);
            }
            AppCommand::DeleteHistoryItem { time } => {
                s.data.history.retain(|e| e.time != time);
                s.dirty = true;
                s.refresh_panel(&self.backend, &self.cfg);
            }
            AppCommand::TogglePanel { section } => self.open_panel(section),
            AppCommand::SwitchPanelSection { section } => {
                s.panel_section = section.as_str().to_string();
                s.sync(&self.backend, &self.cfg);
            }
            AppCommand::ClosePanel => {
                if s.views_stale {
                    let active = s.active;
                    return self.activate(active); // closes the panel too
                }
                s.close_panel(&mut self.backend);
                s.sync(&self.backend, &self.cfg);
            }
            AppCommand::SetSetting { key, value } => {
                if !self.cfg.set(&key, &value) {
                    return;
                }
                s.dirty = true;
                match key.as_str() {
                    "theme" => {
                        self.backend.set_theme(theme_of(&self.cfg.theme));
                        let bg = if self.backend.is_light_theme() { BG_LIGHT } else { BG_DARK };
                        self.backend.set_background_color(s.toolbar, bg);
                        for v in s.loaded().chain(s.panel) {
                            self.backend.set_background_color(v, bg);
                        }
                    }
                    "zoom" => {
                        s.zoom = self.cfg.zoom;
                        for v in s.loaded() {
                            self.backend.zoom(v, s.zoom);
                        }
                    }
                    "adblock" => {
                        self.backend.set_adblock_default(self.cfg.adblock);
                        s.apply_rules_all(&self.backend, &self.cfg);
                    }
                    // Hidden tabs are unloaded now; the visible one is rebuilt when the panel closes.
                    "gamepad_enabled" => {
                        s.sync(&self.backend, &self.cfg);
                        self.persist(SaveFollowUp::Nothing);
                        return self.shim_changed(false);
                    }
                    "adblock_easylist" | "adblock_hosts" => {
                        let (on, hosts) = match key.as_str() {
                            "adblock_hosts" => (self.cfg.adblock_hosts, true),
                            _ => (self.cfg.adblock_easylist, false),
                        };
                        if !on {
                            adblock::remove(hosts);
                        }
                        let fetch = if on {
                            adblock::stale(!hosts, hosts)
                        } else {
                            Vec::new()
                        };
                        refresh_rules(self.proxy.clone(), fetch, true);
                    }
                    _ => {}
                }
                s.sync(&self.backend, &self.cfg);
                self.persist(SaveFollowUp::Nothing);
            }
            AppCommand::UpdateAdblockLists => {
                let (easylist, hosts) = (self.cfg.adblock_easylist, self.cfg.adblock_hosts);
                let all: Vec<_> = adblock::SOURCES
                    .iter()
                    .filter(|s| s.enabled(easylist, hosts))
                    .collect();
                s.note(&self.backend, "adblock_lists_downloading", &[]);
                refresh_rules(self.proxy.clone(), all, true);
            }
            // Global switch; takes effect immediately on all loaded tabs.
            AppCommand::ToggleAdblockGlobal => {
                self.cfg.adblock = !self.cfg.adblock;
                self.backend.set_adblock_default(self.cfg.adblock);
                s.apply_rules_all(&self.backend, &self.cfg);
                s.note(&self.backend, if self.cfg.adblock { "adblock_enabled" } else { "adblock_disabled" }, &[]);
                s.dirty = true;
                self.adblock_changed();
            }
            // Toggles a site on the allowlist (None/empty = current tab's site), then reloads its tabs.
            AppCommand::ToggleAdblockSite { host } => {
                let raw = match host.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
                    Some(h) => h.to_ascii_lowercase(),
                    None => s.cur().map(|t| host_of(&t.url)).unwrap_or_default(),
                };
                let host = raw.trim_start_matches("www.").to_string();
                let valid = host.contains('.') || host == "localhost";
                if !valid
                    || !host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
                {
                    return;
                }
                let list = &mut self.cfg.adblock_allow;
                let allowed = match list.iter().position(|d| *d == host) {
                    Some(i) => {
                        list.remove(i);
                        false
                    }
                    None if list.len() < MAX_ALLOW => {
                        list.push(host.clone());
                        true
                    }
                    None => return s.note(&self.backend, "allowlist_full", &[]),
                };
                s.apply_rules_all(&self.backend, &self.cfg);
                for t in s.tabs.iter().filter(|t| {
                    t.view.is_some()
                        && (host_of(&t.url) == host
                            || host_of(&t.url).ends_with(&format!(".{host}")))
                }) {
                    if let Some(v) = t.view {
                        self.backend.reload(v);
                    }
                }
                s.note(&self.backend, if allowed { "adblock_off_for_host" } else { "adblock_on_for_host" }, &[&host]);
                s.dirty = true;
                self.adblock_changed();
            }
            AppCommand::ClearData { target } => {
                match target {
                    ClearTarget::History => s.data.history.clear(),
                    ClearTarget::Downloads => s.data.downloads.retain(|d| d.state == "active"),
                    ClearTarget::Cookies => {
                        s.cookie_epoch += 1;
                        self.backend.clear_default_store(Box::new(|| {}));
                        s.data.cookies.clear();
                    }
                }
                s.dirty = true;
                s.refresh_panel(&self.backend, &self.cfg);
            }
            // Downloads are never opened/executed, only shown in the file manager.
            AppCommand::RevealDownloadedFile { path } => {
                if s.data
                    .downloads
                    .iter()
                    .any(|d| d.path == path && d.state == "done")
                {
                    self.backend.reveal_file(&path);
                }
            }
            AppCommand::DownloadDecision { id, allow } => {
                let Some(i) = s.asks.iter().position(|a| a.id == id) else {
                    return;
                };
                let a = s.asks.remove(i);
                let view = a
                    .tab
                    .and_then(|t| s.tab_idx(t))
                    .and_then(|i| s.tabs[i].view);
                self.backend.decide_download(a.key, allow, &a.url, view);
                if s.asks.is_empty() {
                    self.resize();
                }
                if let Some(s) = &self.s {
                    s.sync(&self.backend, &self.cfg);
                }
            }
            AppCommand::ChangePassword { old, new } => {
                let (ok, msg) = if !s.vault.verify(old.as_str()) {
                    (false, "pw_wrong_current")
                } else if new.as_str().chars().count() < 8 {
                    (false, "new_pw_too_short")
                } else {
                    // Transactional (`rotate_key`): the new vault must be on disk (tmp + fsync +
                    // rename) before it replaces the in-memory key or the UI reports success.
                    s.snapshot();
                    s.data.settings = Some(self.cfg.clone());
                    match s.vault.rotate_key(new.as_str(), &s.data) {
                        Ok(()) => {
                            s.dirty = false;
                            (true, "pw_changed")
                        }
                        Err(e) => {
                            eprintln!("password change: vault save failed: {e}");
                            (false, "pw_save_failed")
                        }
                    }
                };
                if let Some(p) = s.panel {
                    self.backend.eval(p, &format!("pwResult({ok},{})", js(&s.tr(msg, &[]))));
                }
            }
            AppCommand::OpenSiteInfo { x } => {
                // A click on the lock first blurs (closes) an open popover: treat as toggle.
                if s.close_site(&mut self.backend) || s.site_closed.elapsed() < Duration::from_millis(300) {
                    return;
                }
                s.site_x = x;
                s.shield_open = false;
                self.request_site_cookies(false);
            }
            // Shield popover, per site (vault): gamepad setting reversed / WebGL off. The page shim
            // carries these lists, so the tab is rebuilt (reloaded) at once.
            AppCommand::ToggleSiteGamepad { host } => {
                let Some(host) = site_key(&host) else { return };
                if !toggle_site(&mut self.cfg.gamepad_sites, host) {
                    return s.note(&self.backend, "allowlist_full", &[]);
                }
                s.dirty = true;
                self.persist(SaveFollowUp::Nothing);
                self.shim_changed(true);
            }
            AppCommand::ToggleSiteWebgl { host } => {
                let Some(host) = site_key(&host) else { return };
                if !toggle_site(&mut self.cfg.webgl_off, host) {
                    return s.note(&self.backend, "allowlist_full", &[]);
                }
                s.dirty = true;
                self.persist(SaveFollowUp::Nothing);
                self.shim_changed(true);
            }
            AppCommand::TogglePip => {
                let Some(v) = s.view() else { return };
                let p = self.proxy.clone();
                self.backend.eval_isolated(
                    v,
                    PIP_JS,
                    Box::new(move |r| {
                        let _ = p.send_event(AppEvent::Pip(r));
                    }),
                );
            }
            // Right click on "+": container picker (same toggle rule as site-info).
            AppCommand::OpenContainerMenu { x } => {
                if s.close_site(&mut self.backend) || s.site_closed.elapsed() < Duration::from_millis(300) {
                    return;
                }
                s.site_x = x;
                let h = if s.site_h > 0.0 { s.site_h } else { 240.0 };
                let rect = site_rect(self.backend.window(), s.site_x, h);
                s.shield_open = false;
                let view = self.ui_view(UiOrigin::Containers, include_str!("containers.html"), rect);
                if let Some(s) = self.s.as_mut() {
                    s.site = view;
                }
            }
            // Gamepad chip: what the page asked for and what it got (same toggle rule as site-info).
            AppCommand::OpenGamepadPopover { x } => {
                if s.close_site(&mut self.backend) || s.site_closed.elapsed() < Duration::from_millis(300) {
                    return;
                }
                s.site_x = x;
                self.gamepad_popover();
            }
            AppCommand::OpenGamepadDiagnostics => {
                s.close_site(&mut self.backend);
                self.open_tab(GAMEPAD_URL.into());
            }
            // Shield popover: blocked counts and the per-site switch (same toggle rule as site-info).
            AppCommand::OpenShieldPopover { x } => {
                if s.close_site(&mut self.backend) || s.site_closed.elapsed() < Duration::from_millis(300) {
                    return;
                }
                s.site_x = x;
                let data = s.shield_data(&self.backend, &self.cfg).to_string().replace("</", "<\\/");
                let html = include_str!("shield.html").replace("/*DATA*/", &data);
                let h = if s.site_h > 0.0 { s.site_h } else { 300.0 };
                let rect = site_rect(self.backend.window(), s.site_x, h);
                let view = self.ui_view(UiOrigin::Shield, &html, rect);
                if let Some(s) = self.s.as_mut() {
                    s.site = view;
                    s.shield_open = true;
                }
            }
            AppCommand::GetAdblockStats => s.push_shield(&self.backend, &self.cfg),
            AppCommand::ClearSiteCookies => self.request_site_cookies(true),
            AppCommand::GetVaultSessions => self.request_sessions(None),
            AppCommand::GetDefaultBrowserStatus => default_browser::query(self.proxy.clone(), false),
            AppCommand::SetAsDefaultBrowser => default_browser::query(self.proxy.clone(), true),
            // UI language: vault setting + plain copy for the lock screen, then every open UI
            // view re-renders its text without reloading.
            AppCommand::SetLanguage { code } => {
                if !self.cfg.set("language", &code) {
                    return;
                }
                settings::store_language(&self.cfg.language);
                self.lang.clone_from(&self.cfg.language);
                s.lang.clone_from(&self.cfg.language);
                let script = format!("setLanguage({})", js(&self.cfg.language));
                for v in std::iter::once(s.toolbar).chain(s.panel).chain(s.site) {
                    self.backend.eval(v, &script);
                }
                // Built-in pages have no script: render them again in the new language.
                for t in s.tabs.iter().filter(|t| t.internal) {
                    if let (Some(v), Some((_, html))) = (t.view, s.internal(&self.backend, &t.url, &self.cfg)) {
                        self.backend.load_internal_html(v, &html, INTERNAL_BASE);
                    }
                }
                s.dirty = true;
                self.persist(SaveFollowUp::Nothing);
            }
            AppCommand::RevokeVaultSession { site } => {
                let site = site.trim().to_ascii_lowercase();
                if !site.is_empty()
                    && site
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
                {
                    self.request_sessions(Some(site));
                }
            }
            AppCommand::ClosePopover => {
                if s.close_site(&mut self.backend) {
                    s.site_closed = Instant::now();
                }
            }
            AppCommand::ResizePopover { height } => {
                s.site_h = height.clamp(80.0, 640.0);
                if let Some(v) = s.site {
                    self.backend.set_bounds(v, site_rect(self.backend.window(), s.site_x, s.site_h));
                }
            }
            AppCommand::OpenSettingsFromPopover => {
                s.close_site(&mut self.backend);
                self.open_panel(PanelSection::Settings);
            }
            AppCommand::LockVault => self.persist(SaveFollowUp::Lock),
            AppCommand::PanicWipe => self.panic(),
            // Global / lock commands are handled in `dispatch` above.
            AppCommand::DragWindow
            | AppCommand::MinimizeWindow
            | AppCommand::ToggleMaximizeWindow
            | AppCommand::ToggleFullscreen
            | AppCommand::Quit
            | AppCommand::UnlockVault { .. }
            | AppCommand::CreateVault { .. }
            | AppCommand::ResetVault => {}
        }
    }
}

/// Off the main thread: downloads `fetch`, then for each content-blocker list either reuses
/// WebKit's compiled copy (inputs unchanged) or converts the filter lists again.
fn refresh_rules(
    proxy: EventLoopProxy<AppEvent>,
    fetch: Vec<&'static adblock::Source>,
    manual: bool,
) {
    std::thread::spawn(move || {
        let send = |e| {
            let _ = proxy.send_event(e);
        };
        let errors: Vec<_> = fetch
            .iter()
            .filter_map(|s| adblock::fetch(s).err().map(|k| (k, s.name)))
            .collect();
        if manual && !fetch.is_empty() {
            send(AppEvent::RulesNote(errors));
        }
        for id in adblock::LEGACY {
            send(AppEvent::RulesOff(id));
        }
        for g in adblock::GROUPS {
            let Some(hash) = adblock::input_hash(g) else {
                g.parts.iter().for_each(|p| send(AppEvent::RulesOff(p)));
                continue;
            };
            if let Some(n) = adblock::compiled_parts(g, &hash) {
                for (i, id) in g.parts.iter().enumerate() {
                    send(if i < n {
                        AppEvent::RulesCached {
                            id,
                            hash: hash.clone(),
                        }
                    } else {
                        AppEvent::RulesOff(id)
                    });
                }
            } else if let Some(jsons) = adblock::build(g) {
                let parts = jsons.len();
                let mut jsons = jsons.into_iter();
                for id in g.parts {
                    send(match jsons.next() {
                        Some(json) => AppEvent::RulesBuilt {
                            id,
                            hash: hash.clone(),
                            json,
                            parts,
                        },
                        None => AppEvent::RulesOff(id),
                    });
                }
            }
        }
    });
}

/// Ad blocker wanted for `url`: globally on and the site not allowlisted.
fn blocks(cfg: &Settings, url: &str) -> bool {
    cfg.adblock && !cfg.allowed(&host_of(url))
}

/// Applies the content blocker for `url` to the tab's view; skips no-op updates.
fn apply_rules<B: WebViewBackend>(backend: &B, cfg: &Settings, t: &mut Tab, url: &str) {
    let on = blocks(cfg, url);
    if let Some(v) = t.view
        && t.blocking != Some(on)
    {
        backend.set_content_rules(v, on);
        t.blocking = Some(on);
    }
}

fn js(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

pub fn theme_of(name: &str) -> Option<Theme> {
    match name {
        "dark" => Some(Theme::Dark),
        "light" => Some(Theme::Light),
        _ => None,
    }
}

fn rect(window: &Window, y: f64, h: Option<f64>) -> Rect {
    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
    let h = h.unwrap_or(size.height - y).max(0.0);
    Rect {
        position: dpi::LogicalPosition::new(0.0, y).into(),
        size: dpi::LogicalSize::new(size.width, h).into(),
    }
}

/// Popover under the address bar's lock icon, kept inside the window.
fn site_rect(window: &Window, x: f64, h: f64) -> Rect {
    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
    let w = SITE_W.min(size.width - 16.0).max(0.0);
    let x = (x - 6.0).clamp(8.0, (size.width - w - 8.0).max(8.0));
    let y = TABS_H + NAV_H - 4.0;
    Rect {
        position: dpi::LogicalPosition::new(x, y).into(),
        size: dpi::LogicalSize::new(w, h.min(size.height - y - 8.0).max(0.0)).into(),
    }
}

/// Host part of a URL (no userinfo/port), lowercase.
fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or("", |(_, r)| r);
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let auth = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    let host = if auth.starts_with('[') {
        auth.split_inclusive(']').next().unwrap_or(auth)
    } else {
        auth.split(':').next().unwrap_or(auth)
    };
    host.to_ascii_lowercase()
}

/// Registrable site of a host or cookie domain ("mail.google.com" -> "google.com",
/// "www.bbc.co.uk" -> "bbc.co.uk"); heuristic, no public-suffix list.
fn site_of(domain: &str) -> String {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    let parts: Vec<&str> = d.split('.').collect();
    if parts.len() <= 2 || d.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return d;
    }
    let n = parts.len();
    let second_level = [
        "co", "com", "org", "net", "ac", "gov", "edu", "or", "ne", "go",
    ]
    .contains(&parts[n - 2]);
    let take = if second_level && parts[n - 1].len() == 2 {
        3
    } else {
        2
    };
    parts[n - take..].join(".")
}

/// Cookie name typical for a login session (heuristic; analytics/consent cookies don't match).
fn is_login_cookie(c: &CookieRec) -> bool {
    const KEYS: &[&str] = &[
        "sess", "sid", "auth", "token", "login", "logged", "user", "account", "jwt", "remember",
        "li_at",
    ];
    let n = c.name.to_ascii_lowercase();
    KEYS.iter().any(|k| n.contains(k)) || n.starts_with("__host-") || n.starts_with("__secure-")
}

/// The site of `host` holds a login-like cookie (vault snapshot; refreshed on every save).
fn logged_in(cookies: &[CookieRec], host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    let site = site_of(host);
    cookies
        .iter()
        .any(|c| is_login_cookie(c) && site_of(&c.domain) == site)
}

/// Cookie `domain` applies to `host` (exact or parent domain).
fn cookie_for(host: &str, domain: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
}

fn full_rect(window: &Window) -> Rect {
    rect(window, 0.0, None)
}

fn toolbar_rect(window: &Window, h: f64) -> Rect {
    rect(window, 0.0, Some(h))
}

fn content_rect(window: &Window, top: f64) -> Rect {
    rect(window, top, None)
}

/// Links accepted from the system: longest URL and how many wait for the unlock.
const MAX_EXTERNAL_URL: usize = 8192;
const MAX_INCOMING: usize = 16;

/// Random per-session name for the gamepad shim's event: pages cannot subscribe to it.
fn pad_event_name() -> String {
    use chacha20poly1305::aead::{OsRng, rand_core::RngCore};
    let mut b = [0u8; 12];
    OsRng.fill_bytes(&mut b);
    b.iter().fold(String::from("x"), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

