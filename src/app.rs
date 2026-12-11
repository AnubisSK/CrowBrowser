//! Thin router / dispatcher for CrowBrowser.
//!
//! Coordinates `WebViewBackend` (platform WebViews), `StateManager` (encapsulated settings,
//! session state, UI snapshots), `GamepadManager`, and background workers via `AppCommand`
//! and `AppEvent`. Contains zero platform-specific `#[cfg(target_os = ...)]` branches and
//! never holds decrypted vault data or encryption keys.

use crate::{
    adblock,
    backend::{TabViewSpec, UiViewSpec, WebViewBackend},
    cert, default_browser, download,
    gamepad::GamepadManager,
    pages::{
        GAMEPAD_URL, INTERNAL_BASE, crash_page, game_page, gamepad_diag_js, interstitial,
        is_internal, to_url,
    },
    protocol::{
        AppCommand, AppEvent, Container, PanelSection, SaveFollowUp, TabId, TlsState, UiOrigin,
        ViewId,
    },
    state::{
        MAX_CLOSED_TABS, NAV_H, SessionState, StateManager, TABS_H, Tab, apply_tab_rules,
        cookie_for, host_of, theme_of,
    },
    update,
    vault::{self, CookieRec, UnlockPayload, VaultClient},
};
use serde_json::json;
use std::{
    cell::RefCell,
    fmt::Write as _,
    path::Path,
    time::{Duration, Instant},
};
use tao::{
    event_loop::EventLoopProxy,
    window::{Fullscreen, Window},
};
use wry::{RGBA, Rect, dpi};
use zeroize::Zeroize;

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
/// Read in Crow's isolated JS world (`eval_isolated`), never the page's.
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

/// Links accepted from the system: longest URL and how many wait for the unlock.
const MAX_EXTERNAL_URL: usize = 8192;
const MAX_INCOMING: usize = 16;

pub struct App<B: WebViewBackend> {
    backend: B,
    proxy: EventLoopProxy<AppEvent>,
    state: StateManager,
    gamepads: GamepadManager,
    pad_event: String,
    lock: Option<ViewId>,
    pub exit: bool,
    next_tick: Instant,
    quit_at: Option<Instant>,
    restore_by: Option<Instant>,
    update_checked: bool,
    /// Links received while locked or before the session restored, opened afterwards.
    incoming: Vec<String>,
    focused: bool,
}

impl<B: WebViewBackend> App<B> {
    pub fn new(mut backend: B, proxy: EventLoopProxy<AppEvent>) -> Self {
        adblock::refresh_rules(proxy.clone(), Vec::new(), false);
        let pad_event = pad_event_name();
        backend.set_isolated_script(PAGE_LISTEN_JS.replace("/*EVENT*/''", &js(&pad_event)));
        let mut app = Self {
            backend,
            proxy,
            state: StateManager::new(),
            gamepads: GamepadManager::default(),
            pad_event,
            lock: None,
            exit: false,
            next_tick: Instant::now() + TICK,
            quit_at: None,
            restore_by: None,
            update_checked: false,
            incoming: Vec::new(),
            focused: true,
        };
        app.show_lock();
        app
    }

    // ---- UI View Helpers ----

    fn bg(&self) -> RGBA {
        if self.backend.is_light_theme() { BG_LIGHT } else { BG_DARK }
    }

    fn ui_view(&mut self, origin: UiOrigin, html: &str, rect: Rect) -> Option<ViewId> {
        let i18n = include_str!("i18n.js")
            .replace("/*LOCALES*/", include_str!("locales.json"))
            .replace("/*LANG*/", &js(self.state.lang()))
            .replace("</", "<\\/");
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
        let mode = if vault::exists() { "unlock" } else { "create" };
        let html = include_str!("lock.html")
            .replace("/*MODE*/", &js(mode))
            .replace("/*LOGO*/", include_str!("../assets/logo.svg"));
        let rect = full_rect(self.backend.window());
        let view = self.ui_view(UiOrigin::Lock, &html, rect);
        self.set_lock(view);
    }

    fn lock_fail(&self, key: &str) {
        if let Some(l) = self.lock {
            self.backend.eval(l, &format!("fail(t({}))", js(key)));
        }
    }

    fn eval_toolbar(&self, script: &str) {
        if let Some(s) = &self.state.session {
            self.backend.eval(s.toolbar, script);
        }
    }

    fn toast(&self, msg: &str) {
        self.eval_toolbar(&format!("toast({})", js(msg)));
    }

    fn note(&self, key: &str, args: &[&str]) {
        self.toast(&self.state.tr(key, args));
    }

    fn sync_ui(&self) {
        if let Some(payload) = self.state.toolbar_state_json(self.backend.supports_pip()) {
            self.eval_toolbar(&format!("render({payload})"));
        }
    }

    fn refresh_panel(&mut self) {
        let Some(p) = self.state.session.as_ref().and_then(|s| s.panel) else {
            return;
        };
        if let Some(data) = self.state.panel_data_json(UiOrigin::Panel, "") {
            self.backend.eval(p, &format!("setData({data})"));
        }
    }

    fn push_shield(&self) {
        let Some(s) = &self.state.session else { return };
        if let (Some(v), true) = (s.site, s.shield_open)
            && let Some(data) = self.state.shield_data_json(self.backend.supports_block_stats())
        {
            self.backend.eval(v, &format!("update({data})"));
        }
    }

    fn apply_rules_all(&mut self) {
        let cfg = self.state.cfg().clone();
        if let Some(s) = self.state.session.as_mut() {
            s.apply_rules_all(&self.backend, &cfg);
        }
    }

    // ---- Event Loop Entry Points ----

    pub fn wake(&self) -> Instant {
        let fav = self.state.session.as_ref().and_then(|s| s.fav_due);
        let page = self
            .state
            .session
            .as_ref()
            .map(|s| s.page_due.unwrap_or_else(|| Instant::now() + PAGE_POLL));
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
        if let Some(s) = &self.state.session {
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
        for v in self.lock.into_iter().chain(self.state.session.as_ref().map(|s| s.toolbar)) {
            self.backend.eval(v, &script);
        }
        if on && self.state.session.as_ref().is_some_and(|s| s.panel.is_some() && s.panel_section == "settings") {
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
                if let Some(s) = self.state.session.as_mut() {
                    s.default_browser = Some(status);
                    if let Some(p) = s.panel {
                        self.backend.eval(p, &format!("setDefaultBrowser({})", json!(status)));
                    }
                }
                if let Some(key) = note {
                    self.note(key, &[]);
                }
            }
            AppEvent::AdoptTab { id, opener } => self.adopt(id, opener),
            AppEvent::DownloadAsk { key, tab, url, name } => self.download_ask(key, tab, url, &name),
            AppEvent::DownloadStarted { url, path } => self.download_started(url, &path),
            AppEvent::DownloadDone { url, ok } => self.download_done(&url, ok),
            AppEvent::FindResult(r) => {
                self.eval_toolbar(&format!("findCount({})", r.trim().parse::<u32>().unwrap_or(0)));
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
                // WebKit lost its compiled copy: rebuild this part off the main thread.
                let fail = move || {
                    adblock::rebuild_part_async(p2.clone(), id, hash.clone());
                };
                self.backend.load_rules(id, Box::new(ok), Box::new(fail));
            }
            AppEvent::RulesBuilt { id, hash, json, parts } => {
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
                if !self.state.is_unlocked() {
                    return;
                }
                let n = self.state.apply_blocked(blocked, hosts);
                self.eval_toolbar(&format!("setBlocked({n})"));
                self.push_shield();
            }
            AppEvent::TlsError { tab, url, reasons } => self.tls_error(tab, url, &reasons),
            AppEvent::WebProcessTerminated { tab_id } => self.web_process_terminated(tab_id),
            AppEvent::NetError { tab, url, reason } => self.net_error(tab, url, reason),
            AppEvent::StoreWiped => {
                if let Some(s) = self.state.session.as_mut() {
                    s.dirty = true;
                    self.persist(SaveFollowUp::Nothing);
                }
            }
            AppEvent::Fullscreen { tab, on } => {
                let Some(s) = self.state.session.as_mut() else { return };
                s.video_fullscreen = if on {
                    Some(tab)
                } else {
                    s.video_fullscreen.filter(|t| *t != tab)
                };
                if on {
                    s.close_site(&mut self.backend);
                }
                self.resize();
            }
            AppEvent::RulesNote(errors) => {
                if self.state.is_unlocked() {
                    if errors.is_empty() {
                        self.note("adblock_lists_updated", &[]);
                    } else {
                        let msg: Vec<_> = errors
                            .iter()
                            .map(|&(k, name)| self.state.tr(k, &[name]))
                            .collect();
                        self.toast(&msg.join(", "));
                    }
                }
            }
            AppEvent::RulesReady => {
                self.apply_rules_all();
                self.refresh_panel();
            }
            AppEvent::Icon { tab, data } => self.icon(tab, data),
            AppEvent::PageState { tab, data } => self.page_state(tab, &data),
            AppEvent::Pip(r) => {
                if self.state.is_unlocked() && r == "none" {
                    self.note("pip_none", &[]);
                }
            }
            AppEvent::Gamepads(state) => self.push_pads(&state),
            AppEvent::Update { result, manual } => self.update_result(result, manual),
            AppEvent::UpdateSaved(path) => {
                let Some(s) = self.state.session.as_mut() else { return };
                s.update_busy = false;
                let failed = match path {
                    Some(p) => {
                        self.backend.reveal_file(&p.to_string_lossy());
                        s.update_bar = false;
                        self.resize();
                        false
                    }
                    None => true,
                };
                if failed {
                    self.note("update_download_failed", &[]);
                }
                self.sync_ui();
                self.refresh_panel();
            }
        }
    }

    pub fn timer(&mut self) {
        let now = Instant::now();
        if self.quit_at.is_some_and(|q| now >= q) {
            self.state.save_now();
            self.exit = true;
            return;
        }
        if self.restore_by.is_some_and(|r| now >= r) {
            eprintln!("cookie restore timed out; starting session without waiting");
            self.restored(false);
        }
        if self
            .state
            .session
            .as_ref()
            .is_some_and(|s| s.fav_due.is_some_and(|d| now >= d))
        {
            self.poll_icons();
        }
        if self
            .state
            .session
            .as_ref()
            .is_some_and(|s| s.page_due.is_none_or(|d| now >= d))
        {
            if let Some(s) = self.state.session.as_mut() {
                s.page_due = Some(now + PAGE_POLL);
            }
            self.poll_page();
        }
        self.sync_pads();
        if now < self.next_tick {
            return;
        }
        self.next_tick = now + TICK;
        let unload_mins = self.state.cfg().unload;
        let mut changed = false;
        let should_persist = if let Some(s) = self.state.session.as_mut() {
            if unload_mins > 0 {
                let limit = Duration::from_secs(u64::from(unload_mins) * 60);
                for (i, t) in s.tabs.iter_mut().enumerate() {
                    if i != s.active && t.view.is_some() && t.hidden_since.elapsed() >= limit {
                        t.drop_view(&mut self.backend);
                        t.loading = false;
                        changed = true;
                    }
                }
            }
            s.dirty && !s.saving && s.ready
        } else {
            false
        };
        if changed {
            self.sync_ui();
        }
        if should_persist {
            self.persist(SaveFollowUp::Nothing);
        }
    }

    /// Clean exit (normal quit, Dock, logout): saves vault, terminates `--vault-helper`, stops gamepad worker.
    pub fn shutdown(&mut self) {
        let _ = self.state.lock_session();
        self.gamepads.shutdown();
    }

    // ---- Background Polling & Gamepads ----

    fn poll_icons(&mut self) {
        let Some(s) = self.state.session.as_mut() else { return };
        s.fav_due = None;
        for t in &mut s.tabs {
            if t.fav_tries == 0 {
                continue;
            }
            let Some(v) = t.view else {
                t.fav_tries = 0;
                continue;
            };
            t.fav_tries -= 1;
            let (p, tab) = (self.proxy.clone(), t.id);
            self.backend.eval_isolated(
                v,
                FAV_READ,
                Box::new(move |data| {
                    let _ = p.send_event(AppEvent::Icon { tab, data });
                }),
            );
            if t.fav_tries > 0 {
                s.fav_due = Some(Instant::now() + FAV_POLL);
            }
        }
    }

    fn poll_page(&self) {
        let Some(t) = self.state.session.as_ref().and_then(SessionState::cur) else {
            return;
        };
        let Some(v) = t.view else { return };
        if t.internal && t.url == GAMEPAD_URL {
            let pads = self.gamepads.pads();
            let list = json!(pads);
            return self.backend.eval_isolated(
                v,
                &format!("window.__crowSys && window.__crowSys({list})"),
                Box::new(|_| {}),
            );
        }
        if !t.url.starts_with("http") {
            return;
        }
        let (p, tab) = (self.proxy.clone(), t.id);
        self.backend.eval_isolated(
            v,
            PAGE_READ,
            Box::new(move |data| {
                let _ = p.send_event(AppEvent::PageState { tab, data });
            }),
        );
    }

    fn sync_pads(&mut self) {
        let ready = self.state.is_ready();
        let active_info = self
            .state
            .session
            .as_ref()
            .and_then(SessionState::cur)
            .filter(|t| t.view.is_some())
            .map(|t| (t.id, t.url.clone(), host_of(&t.url), t.internal, t.loading));
        let active_ref = active_info
            .as_ref()
            .map(|(id, url, host, internal, loading)| (*id, url.as_str(), host.as_str(), *internal, *loading));
        self.gamepads
            .sync(&self.proxy, self.state.cfg(), self.focused, ready, active_ref);
    }

    fn push_pads(&self, state: &str) {
        let Some(t) = self.state.session.as_ref().and_then(SessionState::cur) else {
            return;
        };
        let Some(v) = t.view else { return };
        if !self.gamepads.targets(t.id) {
            return;
        }
        if t.internal {
            self.backend.eval_isolated(
                v,
                &format!("window.__crowPads && window.__crowPads({state})"),
                Box::new(|_| {}),
            );
        } else {
            let name = js(&format!("{}p", self.pad_event));
            self.backend.eval(
                v,
                &format!("document.dispatchEvent(new CustomEvent({name}, {{ detail: {} }}))", js(state)),
            );
        }
    }

    // ---- Command Router ----

    fn dispatch(&mut self, origin: UiOrigin, cmd: AppCommand) {
        if !origin.allows(&cmd) {
            eprintln!("[CrowBrowser] denied command {cmd:?} from unauthorized origin {origin:?}");
            return;
        }
        match cmd {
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
            AppCommand::UnlockVault { password } if !self.state.is_unlocked() => {
                match StateManager::unlock_vault(origin, password) {
                    Ok((client, payload)) => self.start(client, payload),
                    Err(e) => self.lock_fail(e),
                }
            }
            AppCommand::CreateVault { password } if !self.state.is_unlocked() && !vault::exists() => {
                match StateManager::create_vault(origin, password) {
                    Ok((client, payload)) => self.start(client, payload),
                    Err(e) => self.lock_fail(e),
                }
            }
            AppCommand::ResetVault if !self.state.is_unlocked() => {
                StateManager::destroy_vault(origin);
                self.show_lock();
            }
            other if self.state.is_ready() => self.dispatch_session(origin, other),
            _ => {}
        }
    }

    fn dispatch_session(&mut self, origin: UiOrigin, cmd: AppCommand) {
        match cmd {
            AppCommand::NewTab { container } => {
                if let Some(s) = self.state.session.as_mut() {
                    s.close_site(&mut self.backend);
                }
                let home = self.state.cfg().homepage.clone();
                self.open_tab_in(home, container);
            }
            AppCommand::CloseTab { id } => {
                let idx = self
                    .state
                    .session
                    .as_ref()
                    .and_then(|s| id.map_or(Some(s.active), |tid| s.tab_idx(tid)));
                if let Some(i) = idx {
                    self.close_tab(i);
                }
            }
            AppCommand::ReopenClosedTab => {
                if let Some(url) = self.state.session.as_mut().and_then(|s| s.closed.pop()) {
                    self.open_tab(url);
                }
            }
            AppCommand::MoveTab { id, to } => {
                if let Some(s) = self.state.session.as_mut()
                    && let Some(from) = s.tab_idx(id)
                {
                    let to = to.min(s.tabs.len().saturating_sub(1));
                    if from != to {
                        let active = s.tabs[s.active].id;
                        let tab = s.tabs.remove(from);
                        s.tabs.insert(to, tab);
                        s.active = s.tab_idx(active).unwrap_or(0);
                        s.dirty = true;
                    }
                }
                self.sync_ui();
            }
            AppCommand::CheckUpdates => update::check(self.proxy.clone(), true),
            AppCommand::ShowUpdatePanel => self.open_panel(PanelSection::Update),
            AppCommand::DismissUpdateBar => {
                if let Some(s) = self.state.session.as_mut() {
                    s.update_bar = false;
                }
                self.resize();
                self.sync_ui();
            }
            AppCommand::DownloadUpdate => {
                let asset = {
                    let Some(s) = self.state.session.as_mut() else { return };
                    if s.update_busy {
                        return;
                    }
                    let Some(asset) = s.update.as_ref().and_then(|u| u.asset.clone()) else {
                        return;
                    };
                    if asset.sha256.is_none() {
                        self.note("installer_no_checksum", &[]);
                        return;
                    }
                    s.update_busy = true;
                    asset
                };
                update::download(self.proxy.clone(), asset);
                self.sync_ui();
                self.refresh_panel();
            }
            AppCommand::SelectTab { id } => {
                if let Some(i) = self.state.session.as_ref().and_then(|s| s.tab_idx(id)) {
                    self.activate(i);
                }
            }
            AppCommand::SelectTabIndex { index } => {
                let len = self.state.session.as_ref().map_or(0, |s| s.tabs.len());
                let i = if index >= 9 {
                    len.saturating_sub(1)
                } else {
                    index.saturating_sub(1)
                };
                self.activate(i);
            }
            AppCommand::NextTab | AppCommand::PrevTab => {
                let Some(s) = &self.state.session else { return };
                let len = s.tabs.len().max(1);
                let i = if matches!(cmd, AppCommand::NextTab) {
                    (s.active + 1) % len
                } else {
                    (s.active + len - 1) % len
                };
                self.activate(i);
            }
            AppCommand::Reload
                if self
                    .state
                    .session
                    .as_ref()
                    .and_then(SessionState::cur)
                    .is_some_and(|t| t.tls_error || t.internal || t.crashed || t.net_error) =>
            {
                let url = self
                    .state
                    .session
                    .as_ref()
                    .and_then(SessionState::cur)
                    .map(|t| t.url.clone())
                    .unwrap_or_default();
                let page = self.state.internal_page(&url, self.backend.supports_block_stats());
                if let Some(s) = self.state.session.as_mut()
                    && let Some(t) = s.tabs.get_mut(s.active)
                {
                    t.crashed = false;
                    if let Some(v) = t.view {
                        match page {
                            Some((_, html)) => self.backend.load_internal_html(v, &html, INTERNAL_BASE),
                            None => self.backend.load_url(v, &t.url),
                        }
                    }
                }
            }
            AppCommand::Back | AppCommand::Forward | AppCommand::Reload | AppCommand::StopLoading => {
                if let Some(v) = self.state.session.as_ref().and_then(SessionState::view) {
                    match cmd {
                        AppCommand::Back => self.backend.eval(v, "history.back()"),
                        AppCommand::Forward => self.backend.eval(v, "history.forward()"),
                        AppCommand::Reload => self.backend.reload(v),
                        _ => self.backend.eval(v, "window.stop()"),
                    }
                }
            }
            AppCommand::GoHome => {
                let home = self.state.cfg().homepage.clone();
                self.navigate(home);
            }
            AppCommand::NavigateInput { input } => {
                let trimmed = input.trim();
                if trimmed.is_empty() {
                    return;
                }
                let url = if is_internal(trimmed) {
                    trimmed.to_string()
                } else {
                    to_url(trimmed, self.state.cfg().search_prefix())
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
                if let Some(s) = &self.state.session {
                    self.backend.focus(s.toolbar);
                    self.backend.eval(s.toolbar, "focusUrl()");
                }
            }
            AppCommand::ZoomIn | AppCommand::ZoomOut | AppCommand::ZoomReset => {
                let default_zoom = self.state.cfg().zoom;
                let zoom = {
                    let Some(s) = self.state.session.as_mut() else { return };
                    let z = s.zoom;
                    s.zoom = match cmd {
                        AppCommand::ZoomIn => ZOOM_STEPS.iter().copied().find(|x| *x > z + 0.001).unwrap_or(z),
                        AppCommand::ZoomOut => ZOOM_STEPS.iter().rev().copied().find(|x| *x < z - 0.001).unwrap_or(z),
                        _ => default_zoom,
                    };
                    for v in s.loaded() {
                        self.backend.zoom(v, s.zoom);
                    }
                    s.zoom
                };
                self.note("zoom_level", &[&(zoom * 100.0).round().to_string()]);
            }
            AppCommand::OpenFind => self.set_find(true),
            AppCommand::FindQuery { q, dir } => {
                let Some(v) = self.state.session.as_ref().and_then(SessionState::view) else {
                    return;
                };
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
                if self.state.session.as_ref().is_some_and(|s| s.find_open) {
                    self.eval_toolbar(&format!("findStep({})", matches!(cmd, AppCommand::FindPrev)));
                } else {
                    self.set_find(true);
                }
            }
            AppCommand::CloseFind => self.set_find(false),
            AppCommand::ToggleBookmark => {
                let Some((url, title)) = self
                    .state
                    .session
                    .as_ref()
                    .and_then(SessionState::cur)
                    .filter(|t| t.url.starts_with("http"))
                    .map(|t| (t.url.clone(), t.label()))
                else {
                    return;
                };
                let added = self.state.toggle_bookmark(origin, url, title);
                self.note(if added { "bookmark_added" } else { "bookmark_removed" }, &[]);
                self.sync_ui();
                self.refresh_panel();
            }
            AppCommand::DeleteBookmark { url } => {
                self.state.delete_bookmark(origin, &url);
                self.sync_ui();
                self.refresh_panel();
            }
            AppCommand::DeleteHistoryItem { time } => {
                self.state.delete_history_item(origin, time);
                self.refresh_panel();
            }
            AppCommand::TogglePanel { section } => self.open_panel(section),
            AppCommand::SwitchPanelSection { section } => {
                if let Some(s) = self.state.session.as_mut() {
                    s.panel_section = section.as_str().to_string();
                }
                self.sync_ui();
            }
            AppCommand::ClosePanel => {
                if let Some(s) = self.state.session.as_mut() {
                    if s.views_stale {
                        let active = s.active;
                        return self.activate(active);
                    }
                    s.close_panel(&mut self.backend);
                }
                self.sync_ui();
            }
            AppCommand::SetSetting { key, value } => {
                if !self.state.set_setting(&key, &value) {
                    return;
                }
                match key.as_str() {
                    "theme" => {
                        self.backend.set_theme(theme_of(&self.state.cfg().theme));
                        let bg = self.bg();
                        if let Some(s) = &self.state.session {
                            self.backend.set_background_color(s.toolbar, bg);
                            for v in s.loaded().chain(s.panel) {
                                self.backend.set_background_color(v, bg);
                            }
                        }
                    }
                    "zoom" => {
                        let z = self.state.cfg().zoom;
                        if let Some(s) = self.state.session.as_mut() {
                            s.zoom = z;
                            for v in s.loaded() {
                                self.backend.zoom(v, z);
                            }
                        }
                    }
                    "adblock" => {
                        self.backend.set_adblock_default(self.state.cfg().adblock);
                        self.apply_rules_all();
                    }
                    "gamepad_enabled" => {
                        self.sync_ui();
                        self.persist(SaveFollowUp::Nothing);
                        return self.shim_changed(false);
                    }
                    "adblock_easylist" | "adblock_hosts" => {
                        let (on, hosts) = match key.as_str() {
                            "adblock_hosts" => (self.state.cfg().adblock_hosts, true),
                            _ => (self.state.cfg().adblock_easylist, false),
                        };
                        if !on {
                            adblock::remove(hosts);
                        }
                        let fetch = if on {
                            adblock::stale(!hosts, hosts)
                        } else {
                            Vec::new()
                        };
                        adblock::refresh_rules(self.proxy.clone(), fetch, true);
                    }
                    _ => {}
                }
                self.sync_ui();
                self.persist(SaveFollowUp::Nothing);
            }
            AppCommand::UpdateAdblockLists => {
                let (easylist, hosts) = (
                    self.state.cfg().adblock_easylist,
                    self.state.cfg().adblock_hosts,
                );
                let all: Vec<_> = adblock::SOURCES
                    .iter()
                    .filter(|s| s.enabled(easylist, hosts))
                    .collect();
                self.note("adblock_lists_downloading", &[]);
                adblock::refresh_rules(self.proxy.clone(), all, true);
            }
            AppCommand::ToggleAdblockGlobal => {
                let enabled = self.state.toggle_adblock_global();
                self.backend.set_adblock_default(enabled);
                self.apply_rules_all();
                self.note(if enabled { "adblock_enabled" } else { "adblock_disabled" }, &[]);
                self.adblock_changed();
            }
            AppCommand::ToggleAdblockSite { host } => {
                let (host, allowed) = match self.state.toggle_adblock_site(host.as_deref()) {
                    Ok(Some(res)) => res,
                    Ok(None) => return,
                    Err(msg) => return self.note(msg, &[]),
                };
                self.apply_rules_all();
                if let Some(s) = &self.state.session {
                    for t in s.tabs.iter().filter(|t| {
                        t.view.is_some()
                            && (host_of(&t.url) == host
                                || host_of(&t.url).ends_with(&format!(".{host}")))
                    }) {
                        if let Some(v) = t.view {
                            self.backend.reload(v);
                        }
                    }
                }
                self.note(
                    if allowed { "adblock_off_for_host" } else { "adblock_on_for_host" },
                    &[&host],
                );
                self.adblock_changed();
            }
            AppCommand::ClearData { target } => {
                if self.state.clear_data(origin, target) {
                    self.backend.clear_default_store(Box::new(|| {}));
                }
                self.refresh_panel();
            }
            AppCommand::RevealDownloadedFile { path } => {
                if self.state.has_completed_download(origin, &path) {
                    self.backend.reveal_file(&path);
                }
            }
            AppCommand::DownloadDecision { id, allow } => {
                let Some(s) = self.state.session.as_mut() else { return };
                let Some(a) = s.downloads.take(id) else { return };
                let view = a
                    .tab
                    .and_then(|t| s.tab_idx(t))
                    .and_then(|i| s.tabs[i].view);
                self.backend.decide_download(a.key, allow, &a.url, view);
                if s.downloads.is_empty() {
                    self.resize();
                }
                self.sync_ui();
            }
            AppCommand::ChangePassword { old, new } => {
                let (ok, msg) = self.state.rotate_password(origin, old, new);
                if let Some(p) = self.state.session.as_ref().and_then(|s| s.panel) {
                    self.backend.eval(p, &format!("pwResult({ok},{})", js(&self.state.tr(msg, &[]))));
                }
            }
            AppCommand::OpenSiteInfo { x } => {
                let Some(s) = self.state.session.as_mut() else { return };
                if s.close_site(&mut self.backend) || s.site_closed.elapsed() < Duration::from_millis(300) {
                    return;
                }
                s.site_x = x;
                s.shield_open = false;
                self.request_site_cookies(false);
            }
            AppCommand::ToggleSiteGamepad { host } => {
                match self.state.toggle_site_gamepad(&host) {
                    Ok(true) => {
                        self.persist(SaveFollowUp::Nothing);
                        self.shim_changed(true);
                    }
                    Ok(false) => {}
                    Err(msg) => self.note(msg, &[]),
                }
            }
            AppCommand::ToggleSiteWebgl { host } => {
                match self.state.toggle_site_webgl(&host) {
                    Ok(true) => {
                        self.persist(SaveFollowUp::Nothing);
                        self.shim_changed(true);
                    }
                    Ok(false) => {}
                    Err(msg) => self.note(msg, &[]),
                }
            }
            AppCommand::TogglePip => {
                let Some(v) = self.state.session.as_ref().and_then(SessionState::view) else {
                    return;
                };
                let p = self.proxy.clone();
                self.backend.eval_isolated(
                    v,
                    PIP_JS,
                    Box::new(move |r| {
                        let _ = p.send_event(AppEvent::Pip(r));
                    }),
                );
            }
            AppCommand::OpenContainerMenu { x } => {
                let h = {
                    let Some(s) = self.state.session.as_mut() else { return };
                    if s.close_site(&mut self.backend) || s.site_closed.elapsed() < Duration::from_millis(300) {
                        return;
                    }
                    s.site_x = x;
                    s.shield_open = false;
                    if s.site_h > 0.0 { s.site_h } else { 240.0 }
                };
                let rect = site_rect(self.backend.window(), x, h);
                let view = self.ui_view(UiOrigin::Containers, include_str!("containers.html"), rect);
                if let Some(s) = self.state.session.as_mut() {
                    s.site = view;
                }
            }
            AppCommand::OpenGamepadPopover { x } => {
                {
                    let Some(s) = self.state.session.as_mut() else { return };
                    if s.close_site(&mut self.backend) || s.site_closed.elapsed() < Duration::from_millis(300) {
                        return;
                    }
                    s.site_x = x;
                }
                self.gamepad_popover();
            }
            AppCommand::OpenGamepadDiagnostics => {
                if let Some(s) = self.state.session.as_mut() {
                    s.close_site(&mut self.backend);
                }
                self.open_tab(GAMEPAD_URL.into());
            }
            AppCommand::OpenShieldPopover { x } => {
                let h = {
                    let Some(s) = self.state.session.as_mut() else { return };
                    if s.close_site(&mut self.backend) || s.site_closed.elapsed() < Duration::from_millis(300) {
                        return;
                    }
                    s.site_x = x;
                    if s.site_h > 0.0 { s.site_h } else { 300.0 }
                };
                let Some(data) = self.state.shield_data_json(self.backend.supports_block_stats()) else {
                    return;
                };
                let html = include_str!("shield.html")
                    .replace("/*DATA*/", &data.to_string().replace("</", "<\\/"));
                let rect = site_rect(self.backend.window(), x, h);
                let view = self.ui_view(UiOrigin::Shield, &html, rect);
                if let Some(s) = self.state.session.as_mut() {
                    s.site = view;
                    s.shield_open = true;
                }
            }
            AppCommand::GetAdblockStats => self.push_shield(),
            AppCommand::ClearSiteCookies => self.request_site_cookies(true),
            AppCommand::GetVaultSessions => self.request_sessions(None),
            AppCommand::GetDefaultBrowserStatus => default_browser::query(self.proxy.clone(), false),
            AppCommand::SetAsDefaultBrowser => default_browser::query(self.proxy.clone(), true),
            AppCommand::SetLanguage { code } => {
                if !self.state.set_language(&code) {
                    return;
                }
                let script = format!("setLanguage({})", js(self.state.lang()));
                if let Some(s) = &self.state.session {
                    for v in std::iter::once(s.toolbar).chain(s.panel).chain(s.site) {
                        self.backend.eval(v, &script);
                    }
                    let stats_ok = self.backend.supports_block_stats();
                    for t in s.tabs.iter().filter(|t| t.internal) {
                        if let (Some(v), Some((_, html))) = (t.view, self.state.internal_page(&t.url, stats_ok)) {
                            self.backend.load_internal_html(v, &html, INTERNAL_BASE);
                        }
                    }
                }
                self.persist(SaveFollowUp::Nothing);
            }
            AppCommand::RevokeVaultSession { site } => {
                let site = site.trim().to_ascii_lowercase();
                if !site.is_empty()
                    && site.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
                {
                    self.request_sessions(Some(site));
                }
            }
            AppCommand::ClosePopover => {
                if let Some(s) = self.state.session.as_mut()
                    && s.close_site(&mut self.backend)
                {
                    s.site_closed = Instant::now();
                }
            }
            AppCommand::ResizePopover { height } => {
                if let Some(s) = self.state.session.as_mut() {
                    s.site_h = height.clamp(80.0, 640.0);
                    if let Some(v) = s.site {
                        self.backend.set_bounds(v, site_rect(self.backend.window(), s.site_x, s.site_h));
                    }
                }
            }
            AppCommand::OpenSettingsFromPopover => {
                if let Some(s) = self.state.session.as_mut() {
                    s.close_site(&mut self.backend);
                }
                self.open_panel(PanelSection::Settings);
            }
            AppCommand::LockVault => self.persist(SaveFollowUp::Lock),
            AppCommand::PanicWipe => self.panic(),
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

    // ---- Session Lifecycle ----

    fn start(&mut self, client: VaultClient, payload: UnlockPayload) {
        self.state.load_vault_settings(&payload);
        {
            let cfg = self.state.cfg();
            self.backend.set_adblock_default(cfg.adblock);
            self.backend.set_defuser_script(adblock::defuser(
                cfg.gamepad_enabled,
                &cfg.gamepad_sites,
                &cfg.webgl_off,
                &self.pad_event,
            ));
            self.backend.set_theme(theme_of(&cfg.theme));
        }
        let rect = toolbar_rect(self.backend.window(), TABS_H + NAV_H);
        let Some(toolbar) = self.ui_view(UiOrigin::Toolbar, include_str!("toolbar.html"), rect) else {
            drop(client); // closes helper stdin and terminates subprocess cleanly
            self.state.lock_session();
            self.backend.set_theme(None);
            return self.lock_fail("window_failed");
        };
        self.set_lock(None);
        self.backend.init_default_store();
        // Transient cookies are immediately handed to WebKit and zeroized on drop.
        let cookies = self.state.start_session(client, payload, toolbar);
        let p = self.proxy.clone();
        self.backend.import_cookies(
            &cookies,
            Box::new(move || {
                let _ = p.send_event(AppEvent::CookiesRestored);
            }),
        );
        self.restore_by = Some(Instant::now() + RESTORE_TIMEOUT);
    }

    fn restored(&mut self, confirmed: bool) {
        self.restore_by = None;
        {
            let Some(s) = self.state.session.as_mut() else { return };
            s.cookies_ok |= confirmed;
            if s.ready {
                return;
            }
            s.ready = true;
        }
        let Some((urls, active)) = self.state.take_startup_tabs() else { return };
        if let Some(s) = self.state.session.as_mut() {
            for url in urls {
                s.tabs.push(Tab::new(self.backend.next_tab_id(), url, None));
            }
            s.active = active;
        }
        self.activate(active);
        for url in std::mem::take(&mut self.incoming) {
            self.open_tab(url);
        }
        if self.state.cfg().updates && !self.update_checked {
            self.update_checked = true;
            update::check(self.proxy.clone(), false);
            let stale = adblock::stale(
                self.state.cfg().adblock_easylist,
                self.state.cfg().adblock_hosts,
            );
            if !stale.is_empty() {
                adblock::refresh_rules(self.proxy.clone(), stale, false);
            }
        }
    }

    fn activate(&mut self, idx: usize) {
        let stats_ok = self.backend.supports_block_stats();
        let (tab_url, needs_view) = {
            let Some(s) = self.state.session.as_mut() else { return };
            if idx >= s.tabs.len() {
                return;
            }
            s.close_panel(&mut self.backend);
            if std::mem::take(&mut s.views_stale) {
                for t in &mut s.tabs {
                    t.drop_view(&mut self.backend);
                    t.loading = false;
                }
            }
            if let Some(v) = s
                .video_fullscreen
                .take()
                .and_then(|id| s.tab_idx(id))
                .and_then(|i| s.tabs[i].view)
            {
                self.backend.eval(v, "document.webkitExitFullscreen && document.webkitExitFullscreen()");
            }
            if s.active != idx
                && let Some(t) = s.tabs.get_mut(s.active)
            {
                t.hidden_since = Instant::now();
                if let Some(v) = t.view {
                    self.backend.set_visible(v, false);
                }
            }
            s.active = idx;
            (s.tabs[idx].url.clone(), s.tabs[idx].view.is_none())
        };
        let page = if needs_view {
            self.state.internal_page(&tab_url, stats_ok)
        } else {
            None
        };
        let on = self.state.blocks_url(&tab_url);
        let bg = self.bg();
        if let Some(s) = self.state.session.as_mut() {
            let rect = content_rect(self.backend.window(), s.top());
            let zoom = s.zoom;
            let tab = &mut s.tabs[idx];
            if tab.view.is_none() {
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
                    self.backend.zoom(v, zoom);
                }
            }
            if let Some(v) = tab.view {
                self.backend.set_bounds(v, rect);
                self.backend.set_visible(v, true);
                self.backend.focus(v);
            }
        }
        self.sync_ui();
    }

    fn open_tab(&mut self, url: String) {
        self.open_tab_in(url, Container::Default);
    }

    fn open_tab_in(&mut self, url: String, container: Container) {
        let at = {
            let Some(s) = self.state.session.as_mut() else { return };
            let at = (s.active + 1).min(s.tabs.len());
            let mut tab = Tab::new(self.backend.next_tab_id(), url, None);
            tab.container = container;
            s.tabs.insert(at, tab);
            s.dirty = true;
            at
        };
        self.activate(at);
    }

    fn shim_changed(&mut self, now: bool) {
        {
            let cfg = self.state.cfg();
            self.backend.set_defuser_script(adblock::defuser(
                cfg.gamepad_enabled,
                &cfg.gamepad_sites,
                &cfg.webgl_off,
                &self.pad_event,
            ));
        }
        let active = {
            let Some(s) = self.state.session.as_mut() else { return };
            s.views_stale = true;
            let active = s.active;
            for (i, t) in s.tabs.iter_mut().enumerate() {
                if i != active {
                    t.drop_view(&mut self.backend);
                    t.loading = false;
                }
            }
            active
        };
        if now {
            self.activate(active);
        }
    }

    fn open_external(&mut self, urls: Vec<String>) {
        let urls = urls.into_iter().filter_map(|u| {
            let u = u.trim();
            let l = u.to_ascii_lowercase();
            ((l.starts_with("http://") || l.starts_with("https://"))
                && u.len() <= MAX_EXTERNAL_URL
                && !u.chars().any(char::is_control))
            .then(|| u.to_string())
        });
        if self.state.is_ready() {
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

    fn adopt(&mut self, id: TabId, opener: TabId) {
        let view = self.backend.adopt_popup(id);
        let cfg = self.state.cfg().clone();
        let at = {
            let (Some(view), Some(s)) = (view, self.state.session.as_mut()) else {
                if let Some(v) = view {
                    self.backend.destroy_view(v);
                }
                return;
            };
            self.backend.zoom(view, s.zoom);
            let mut tab = Tab::new(id, String::new(), Some(view));
            tab.container = s.tab_idx(opener).map_or(Container::Default, |i| s.tabs[i].container);
            apply_tab_rules(&self.backend, &cfg, &mut tab, "");
            let at = (s.active + 1).min(s.tabs.len());
            s.tabs.insert(at, tab);
            at
        };
        self.activate(at);
    }

    fn close_tab(&mut self, idx: usize) {
        let next = {
            let Some(s) = self.state.session.as_mut() else { return };
            if idx >= s.tabs.len() {
                return;
            }
            let mut tab = s.tabs.remove(idx);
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
                None
            } else {
                s.active = match idx.cmp(&s.active) {
                    std::cmp::Ordering::Less => s.active - 1,
                    std::cmp::Ordering::Equal => idx.min(s.tabs.len() - 1),
                    std::cmp::Ordering::Greater => s.active,
                };
                Some(s.active)
            }
        };
        match next {
            Some(active) => self.activate(active),
            None => {
                let home = self.state.cfg().homepage.clone();
                self.open_tab(home);
            }
        }
    }

    fn navigate(&mut self, url: String) {
        if let Some(s) = self.state.session.as_mut() {
            s.close_panel(&mut self.backend);
        }
        let page = self.state.internal_page(&url, self.backend.supports_block_stats());
        if let Some(s) = self.state.session.as_mut()
            && let Some(t) = s.tabs.get_mut(s.active)
        {
            if let Some((address, html)) = page {
                t.url = address.into();
                t.internal = true;
                t.tls = "";
                t.icon.clear();
                if let Some(v) = t.view {
                    self.backend.load_internal_html(v, &html, INTERNAL_BASE);
                    self.backend.focus(v);
                }
            } else {
                match t.view {
                    Some(v) => {
                        self.backend.load_url(v, &url);
                        self.backend.focus(v);
                    }
                    None => t.url = url,
                }
            }
        }
        self.sync_ui();
    }

    // ---- WebView Events ----

    fn page_load(&mut self, id: TabId, started: bool, url: String) {
        let cfg = self.state.cfg().clone();
        let mut history_entry: Option<(String, String)> = None;
        let mut started_active_shield = false;
        let mut started_toolbar_only = false;
        let mut sync_after = false;

        if let Some(s) = self.state.session.as_mut()
            && let Some(i) = s.tab_idx(id)
        {
            let active = i == s.active;
            let shield_open = s.shield_open;
            let t = &mut s.tabs[i];
            let local = url.is_empty() || url == "about:blank" || url.starts_with(INTERNAL_BASE);
            let interstitial = (t.tls_error || t.internal || t.crashed || t.net_error) && local;
            if !url.is_empty() && !interstitial {
                apply_tab_rules(&self.backend, &cfg, t, &url);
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
                    self.backend.eval_isolated(v, &gamepad_diag_js(cfg.gamepad_enabled), Box::new(|_| {}));
                }
                sync_after = true;
            } else if started {
                t.loading = true;
                t.blocked = 0;
                if active {
                    if shield_open {
                        started_active_shield = true;
                    } else {
                        s.close_site(&mut self.backend);
                    }
                }
                started_toolbar_only = true;
            } else {
                t.loading = false;
                if !url.is_empty() {
                    t.url.clone_from(&url);
                }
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
                if url.starts_with("http") && t.container != Container::Isolated {
                    history_entry = Some((url, t.title.clone()));
                }
                sync_after = true;
            }
        }

        if started_toolbar_only {
            if started_active_shield {
                self.push_shield();
            }
            if self.state.session.as_ref().is_some_and(|s| s.tab_idx(id) == Some(s.active)) {
                self.eval_toolbar("setBlocked(0)");
            }
            self.eval_toolbar(&format!("setLoading({id},true)"));
            return;
        }
        if let Some((u, title)) = history_entry {
            self.state.record_history(u, title);
        }
        if sync_after {
            self.sync_ui();
        }
    }

    fn title(&mut self, id: TabId, title: String) {
        let updated_url = {
            let Some(s) = self.state.session.as_mut() else { return };
            let Some(i) = s.tab_idx(id) else { return };
            s.tabs[i].title.clone_from(&title);
            s.tabs[i].url.clone()
        };
        self.state.update_last_history_title(&updated_url, &title);
        self.sync_ui();
    }

    fn tls_error(&mut self, id: TabId, url: String, reasons: &[&'static str]) {
        let lang = self.state.lang().to_string();
        if let Some(s) = self.state.session.as_mut()
            && let Some(i) = s.tab_idx(id)
        {
            let active = i == s.active;
            let t = &mut s.tabs[i];
            t.loading = false;
            t.tls_error = true;
            t.tls = "broken";
            t.icon.clear();
            if !url.is_empty() {
                t.url = url;
            }
            if let Some(v) = t.view {
                self.backend.load_html(v, &interstitial(&lang, &host_of(&t.url), reasons));
            }
            if active {
                s.close_site(&mut self.backend);
            }
        }
        self.sync_ui();
    }

    fn panic(&mut self) {
        if !self.state.is_unlocked() {
            return;
        }
        eprintln!("[CrowBrowser] panic: wiping the session");
        if let Some(s) = self.state.session.as_mut() {
            s.close_panel(&mut self.backend);
            s.video_fullscreen = None;
            s.downloads.cancel_all(|key, url| {
                self.backend.decide_download(key, false, url, None);
            });
            for t in &mut s.tabs {
                t.drop_view(&mut self.backend);
                t.url.zeroize();
                t.title.zeroize();
                t.icon.zeroize();
            }
            s.tabs.clear();
            s.tabs.push(Tab::new(self.backend.next_tab_id(), "about:blank".into(), None));
            s.active = 0;
        }
        self.backend.drop_all_containers();
        self.state.panic_wipe_data();
        let p = self.proxy.clone();
        self.backend.clear_default_store(Box::new(move || {
            let _ = p.send_event(AppEvent::StoreWiped);
        }));
        self.set_find(false);
        self.resize();
        self.activate(0);
        self.note("panic_done", &[]);
    }

    fn web_process_terminated(&mut self, id: TabId) {
        eprintln!("[CrowBrowser] WebProcess terminated for tab {id}");
        let lang = self.state.lang().to_string();
        let (fullscreen, reset_find) = {
            let Some(s) = self.state.session.as_mut() else { return };
            let Some(i) = s.tab_idx(id) else { return };
            let fullscreen = s.video_fullscreen == Some(id);
            s.video_fullscreen = s.video_fullscreen.filter(|t| *t != id);
            let active = i == s.active;
            let find_open = s.find_open;
            let t = &mut s.tabs[i];
            t.loading = false;
            t.fav_tries = 0;
            t.blocked = 0;
            t.tls = "";
            if active {
                t.crashed = true;
                if let Some(v) = t.view {
                    self.backend.load_html(v, &crash_page(&lang, &t.url));
                }
                s.close_site(&mut self.backend);
            } else {
                t.drop_view(&mut self.backend);
            }
            (fullscreen, active && find_open)
        };
        if reset_find {
            self.eval_toolbar("findCount(0)");
        }
        self.sync_ui();
        if fullscreen {
            self.resize();
        }
    }

    fn gamepad_popover(&mut self) {
        let pads = self.gamepads.pads().unwrap_or_default();
        let (url, x, h) = {
            let Some(s) = self.state.session.as_mut() else { return };
            if s.site.is_some() {
                return;
            }
            s.shield_open = false;
            let url = s.cur().map_or("", |t| t.url.as_str()).to_string();
            let h = if s.site_h > 0.0 { s.site_h } else { 280.0 };
            (url, s.site_x, h)
        };
        let pads: Vec<_> = pads
            .iter()
            .map(|p| json!({ "index": p.index, "id": p.name, "mapping": p.mapping, "buttons": 17, "axes": 4 }))
            .collect();
        let data = json!({ "host": host_of(&url), "spoofed": adblock::PAD_ID, "report": { "pads": pads } });
        let html = include_str!("gamepadinfo.html")
            .replace("/*DATA*/", &data.to_string().replace("</", "<\\/"));
        let rect = site_rect(self.backend.window(), x, h);
        let view = self.ui_view(UiOrigin::GamepadInfo, &html, rect);
        if let Some(s) = self.state.session.as_mut() {
            s.site = view;
        }
    }

    fn page_state(&mut self, tab: TabId, data: &str) {
        let Ok([pad, gl, video]) = serde_json::from_str::<[u32; 3]>(data) else {
            return;
        };
        let changed = {
            let Some(s) = self.state.session.as_mut() else { return };
            let Some(i) = s.tab_idx(tab) else { return };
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
            changed
        };
        if changed {
            self.sync_ui();
        }
    }

    fn net_error(&mut self, id: TabId, url: String, reason: &'static str) {
        let lang = self.state.lang().to_string();
        if let Some(s) = self.state.session.as_mut()
            && let Some(i) = s.tab_idx(id)
        {
            let active = i == s.active;
            let t = &mut s.tabs[i];
            t.loading = false;
            t.net_error = true;
            t.tls = "";
            t.icon.clear();
            if !url.is_empty() {
                t.url = url;
            }
            if let Some(v) = t.view {
                self.backend
                    .load_internal_html(v, &game_page(&lang, Some((reason, &t.url))), INTERNAL_BASE);
            }
            if active {
                s.close_site(&mut self.backend);
            }
        }
        self.sync_ui();
    }

    fn icon(&mut self, id: TabId, data: String) {
        if data.is_empty() {
            return;
        }
        let changed = {
            let Some(s) = self.state.session.as_mut() else { return };
            let Some(i) = s.tab_idx(id) else { return };
            let t = &mut s.tabs[i];
            t.fav_tries = 0;
            let valid = data.strip_prefix("data:image/png;base64,").is_some_and(|b| {
                b.len() <= FAV_MAX
                    && b.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'='))
            });
            let icon = if valid { data } else { String::new() };
            if t.icon != icon {
                t.icon = icon;
                true
            } else {
                false
            }
        };
        if changed {
            self.sync_ui();
        }
    }

    fn update_result(&mut self, result: Result<Option<update::Info>, String>, manual: bool) {
        if !self.state.is_unlocked() {
            return;
        }
        match result {
            Ok(Some(info)) => {
                let resize = if let Some(s) = self.state.session.as_mut() {
                    s.update = Some(info);
                    if !s.update_bar {
                        s.update_bar = true;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if resize {
                    self.resize();
                }
            }
            Ok(None) if manual => self.note("up_to_date", &[update::CURRENT]),
            Err(e) if manual => {
                let translated = self.state.tr(&e, &[]);
                self.note("update_check_failed", &[&translated]);
            }
            _ => {}
        }
        self.sync_ui();
        self.refresh_panel();
    }

    fn adblock_changed(&mut self) {
        let Some(s) = &self.state.session else { return };
        let (shield_open, has_site) = (s.shield_open, s.site.is_some());
        self.sync_ui();
        self.refresh_panel();
        if shield_open {
            self.push_shield();
        } else if has_site {
            self.request_site_cookies(false);
        }
        self.persist(SaveFollowUp::Nothing);
    }

    // ---- Cookies, Sessions, Site Info ----

    fn request_sessions(&self, revoke: Option<String>) {
        if !self.state.is_unlocked() {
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

    fn vault_sessions(&mut self, cookies: Vec<CookieRec>, revoke: Option<String>) {
        if !self.state.is_unlocked() {
            return;
        }
        if let Some(site) = revoke {
            let gone = self.state.revoke_site_cookies(UiOrigin::Panel, cookies, &site);
            self.note("signed_out", &[&site]);
            self.sync_ui();
            let p = self.proxy.clone();
            return self.backend.delete_cookies(
                &gone,
                Box::new(move || {
                    let _ = p.send_event(AppEvent::RefreshVaultSessions);
                }),
            );
        }
        let list = self.state.vault_sessions_json(&cookies);
        if let Some(p) = self.state.session.as_ref().and_then(|s| s.panel) {
            self.backend.eval(p, &format!("setSessions({list})"));
        }
    }

    fn request_site_cookies(&mut self, clear: bool) {
        if !self.state.is_unlocked() {
            return;
        }
        let p = self.proxy.clone();
        self.backend.export_cookies(Box::new(move |cookies| {
            let _ = p.send_event(AppEvent::SiteCookies { cookies, clear });
        }));
    }

    fn site_cookies(&mut self, cookies: Vec<CookieRec>, clear: bool) {
        let Some((url, active_view, existing_site, site_x, site_h)) = self.state.session.as_ref().map(|s| {
            (
                s.cur().map(|t| t.url.clone()).unwrap_or_default(),
                s.view(),
                s.site,
                s.site_x,
                s.site_h,
            )
        }) else {
            return;
        };
        let host = host_of(&url);
        if clear {
            if let Some(s) = self.state.session.as_mut() {
                s.cookie_epoch += 1;
                s.dirty = true;
            }
            let (site, rest): (Vec<_>, Vec<_>) = cookies
                .into_iter()
                .partition(|c| cookie_for(&host, &c.domain));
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
        let (certs, errors) = active_view
            .filter(|_| url.starts_with("https:"))
            .and_then(|v| self.backend.cert_chain(v))
            .map_or((Vec::new(), Vec::new()), |(chain, errors)| {
                (cert::summarize_chain(&chain), errors)
            });
        let count = cookies.iter().filter(|c| cookie_for(&host, &c.domain)).count();
        let data = self.state.site_info_json(&url, &host, certs, errors, count);
        if let Some(v) = existing_site {
            self.backend.eval(v, &format!("update({data})"));
            return;
        }
        let html = include_str!("siteinfo.html")
            .replace("/*DATA*/", &data.to_string().replace("</", "<\\/"));
        let h = if site_h > 0.0 { site_h } else { 260.0 };
        let rect = site_rect(self.backend.window(), site_x, h);
        let view = self.ui_view(UiOrigin::SiteInfo, &html, rect);
        if let Some(s) = self.state.session.as_mut() {
            s.site = view;
        }
    }

    // ---- Downloads ----

    fn download_ask(&mut self, key: u32, tab: Option<TabId>, url: String, name: &str) {
        let Some(s) = self.state.session.as_mut() else {
            return self.backend.decide_download(key, false, &url, None);
        };
        let id = self.backend.next_tab_id();
        let first = s.downloads.push(id, key, tab, url, name);
        if first {
            self.resize();
        }
        self.sync_ui();
    }

    fn download_started(&mut self, url: String, path: &Path) {
        if !self.state.is_unlocked() {
            return;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.state.record_download(url, path.to_string_lossy().into_owned());
        self.note("downloading_prefix", &[&name]);
        self.sync_ui();
        self.refresh_panel();
    }

    fn download_done(&mut self, url: &str, ok: bool) {
        let Some(path) = self.state.finish_download(url, ok) else {
            return;
        };
        if ok {
            download::quarantine(Path::new(&path)); // Gatekeeper inspects it on first open
        }
        let name = path.rsplit('/').next().unwrap_or("");
        self.note(if ok { "download_complete" } else { "download_failed" }, &[name]);
        self.sync_ui();
        self.refresh_panel();
    }

    // ---- Persistence, Lock & Quit ----

    fn quit(&mut self) {
        if self.state.is_unlocked() {
            self.quit_at = Some(Instant::now() + QUIT_TIMEOUT);
            self.persist(SaveFollowUp::Quit);
        } else {
            self.exit = true;
        }
    }

    fn persist(&mut self, after: SaveFollowUp) {
        let (token, epoch) = {
            let Some(s) = self.state.session.as_mut() else { return };
            if !s.ready {
                self.state.save_now();
                return self.after_save(after);
            }
            if s.saving {
                s.queued = Some(s.queued.unwrap_or(SaveFollowUp::Nothing).stronger(after));
                return;
            }
            s.saving = true;
            (s.token, s.cookie_epoch)
        };
        let p = self.proxy.clone();
        self.backend.export_cookies(Box::new(move |c| {
            let _ = p.send_event(AppEvent::Cookies(c, after, token, epoch));
        }));
    }

    fn saved(&mut self, cookies: Vec<CookieRec>, after: SaveFollowUp, token: u64, epoch: u64) {
        let (stale_epoch, queued) = {
            let Some(s) = self.state.session.as_mut() else { return };
            if token != s.token {
                return;
            }
            s.saving = false;
            (epoch != s.cookie_epoch, s.queued.take())
        };
        if stale_epoch {
            return self.persist(after.stronger(queued.unwrap_or(SaveFollowUp::Nothing)));
        }
        self.state.commit_saved_cookies(cookies);
        match queued {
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
                if let Some(mut s) = self.state.lock_session() {
                    s.downloads.cancel_all(|key, url| {
                        self.backend.decide_download(key, false, url, None);
                    });
                    s.close_panel(&mut self.backend);
                    for t in &mut s.tabs {
                        t.drop_view(&mut self.backend);
                    }
                    self.backend.destroy_view(s.toolbar);
                    self.backend.drop_default_store();
                    self.backend.drop_all_containers();
                }
                self.backend.set_theme(None);
                self.show_lock();
            }
        }
    }

    // ---- Find & Panel Overlays ----

    fn set_find(&mut self, open: bool) {
        let changed = {
            let Some(s) = self.state.session.as_mut() else { return };
            let changed = s.find_open != open;
            s.find_open = open;
            changed
        };
        if changed {
            self.resize();
        }
        let Some(s) = &self.state.session else { return };
        if open {
            self.backend.focus(s.toolbar);
            self.backend.eval(s.toolbar, "openFind()");
        } else {
            self.backend.eval(s.toolbar, "closeFind()");
            if let Some(v) = s.view() {
                self.backend.eval(v, "getSelection().removeAllRanges()");
                self.backend.focus(v);
            }
        }
    }

    fn open_panel(&mut self, section: PanelSection) {
        let sec = section.as_str();
        let action = {
            let Some(s) = self.state.session.as_mut() else { return };
            s.close_site(&mut self.backend);
            if s.panel.is_some() && s.panel_section == sec {
                s.close_panel(&mut self.backend);
                None
            } else if let Some(p) = s.panel {
                self.backend.eval(p, &format!("show({})", js(sec)));
                s.panel_section = sec.to_string();
                None
            } else {
                Some(s.top())
            }
        };
        if let Some(top) = action
            && let Some(data) = self.state.panel_data_json(UiOrigin::Panel, sec)
        {
            let html = include_str!("panel.html").replace("/*DATA*/", &data.replace("</", "<\\/"));
            let rect = content_rect(self.backend.window(), top);
            let view = self.ui_view(UiOrigin::Panel, &html, rect);
            if let Some(s) = self.state.session.as_mut() {
                s.panel = view;
                s.panel_section = sec.to_string();
            }
        }
        self.sync_ui();
    }
}

fn js(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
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

fn full_rect(window: &Window) -> Rect {
    rect(window, 0.0, None)
}

fn toolbar_rect(window: &Window, h: f64) -> Rect {
    rect(window, 0.0, Some(h))
}

fn content_rect(window: &Window, top: f64) -> Rect {
    rect(window, top, None)
}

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
