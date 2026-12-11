//! Encapsulated application state (`StateManager`, `SessionState`, `Tab`) and domain helpers.
//!
//! `StateManager` is the single owner of `Settings`, unlocked session state, cookie/site
//! classification, and UI snapshot builders. It NEVER holds decrypted `VaultData`, master keys,
//! or persistent `CookieRec`s in RAM — all secret storage lives inside the isolated
//! `--vault-helper` subprocess accessed via origin-checked `VaultPermit` + `VaultClient`.

use crate::{
    adblock,
    backend::WebViewBackend,
    cert::CertSummary,
    default_browser,
    download::DownloadQueue,
    pages::{
        self, MAX_BLOCKED_HOSTS, SHIELDS_URL, ShieldStats, internal_address, internal_page,
    },
    protocol::{ClearTarget, Container, SaveFollowUp, SecretString, TabId, UiOrigin, ViewId},
    settings::{self, ENGINES, Settings},
    update,
    vault::{CookieRec, UnlockPayload, VaultAccess, VaultClient, VaultPermit},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    time::Instant,
};
use tao::window::Theme;
use zeroize::Zeroize;

pub const TABS_H: f64 = 36.0;
pub const NAV_H: f64 = 40.0;
pub const FIND_H: f64 = 36.0;
pub const ASK_H: f64 = 36.0;
pub const UPD_H: f64 = 36.0;

pub const MAX_ALLOW: usize = 1000;
/// Reopen-closed-tab memory is bounded (oldest entries go first).
pub const MAX_CLOSED_TABS: usize = 50;
/// Shield estimates per blocked load (typical ad/tracker response size and request latency).
pub const BLOCK_BYTES: u64 = 50 * 1024;
pub const BLOCK_MS: u64 = 50;

pub struct Tab {
    pub id: TabId,
    pub url: String,
    pub title: String,
    pub view: Option<ViewId>, // None = unloaded to save memory
    pub hidden_since: Instant,
    pub loading: bool,
    pub icon: String,
    pub fav_tries: u8,
    /// Content blocker state last applied to `view` (None = unknown, apply on next check).
    pub blocking: Option<bool>,
    /// Loads blocked on the current page.
    pub blocked: u32,
    /// Engine-verified security of the committed page: "secure" | "mixed" | "broken" | "http" | "".
    pub tls: &'static str,
    /// Showing the certificate-error interstitial for `url`.
    pub tls_error: bool,
    /// Showing a built-in page (`url` = `crow:…`), rendered in the tab without network or IPC.
    pub internal: bool,
    /// Showing the crash page for `url` (web process ended).
    pub crashed: bool,
    /// Showing the network error page (with the offline game) for `url`.
    pub net_error: bool,
    /// The current page read the gamepads (toolbar chip).
    pub gamepad: bool,
    /// WebGL contexts refused on the current page (site has WebGL off).
    pub webgl_blocks: u32,
    /// The current page has a video (picture-in-picture chip, macOS).
    pub video: bool,
    /// Cookie/storage jar of the tab (`Container::Default` = the vault-backed one).
    pub container: Container,
}

impl Tab {
    pub fn new(id: TabId, url: String, view: Option<ViewId>) -> Self {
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
    pub fn drop_view<B: WebViewBackend>(&mut self, backend: &mut B) {
        if let Some(v) = self.view.take() {
            backend.destroy_view(v);
        }
    }

    pub fn label(&self) -> String {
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

pub struct SessionState {
    /// Isolated `--vault-helper` subprocess client (holds the master key and full `VaultData`).
    vault: Option<VaultClient>,
    /// Lightweight UI cache so toolbar rendering stays synchronous without IPC per frame:
    bookmarked_urls: HashSet<String>,
    /// Registrable domains with a login-like cookie (zero cookie names or values).
    login_sites: HashSet<String>,
    active_downloads: usize,
    blocked_total: u64,
    /// One-shot session URLs from unlock, consumed & zeroized as soon as `restored()` runs.
    startup_session: Vec<String>,
    startup_active: usize,
    pub toolbar: ViewId,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub panel: Option<ViewId>,
    pub panel_section: String,
    pub find_open: bool,
    pub zoom: f64,
    pub dirty: bool,
    pub saving: bool,
    /// Save requested while an export was running (strongest `SaveFollowUp` wins), run afterwards.
    pub queued: Option<SaveFollowUp>,
    /// Bumped whenever cookies are deleted; an export requested before that is stale.
    pub cookie_epoch: u64,
    /// Identifies this unlocked session: async results of a locked (older) session are dropped.
    pub token: u64,
    pub ready: bool,
    /// WebKit confirmed the cookie import (false if the session started on timeout).
    pub cookies_ok: bool,
    pub closed: Vec<String>,
    pub downloads: DownloadQueue,
    /// Popover under the address bar: site info (lock icon) or ad-block shield; left edge, height.
    pub site: Option<ViewId>,
    pub shield_open: bool,
    /// Tab whose page is in element fullscreen (video): its view fills the window, toolbar hidden.
    pub video_fullscreen: Option<TabId>,
    pub site_x: f64,
    pub site_h: f64,
    pub site_closed: Instant,
    pub fav_due: Option<Instant>,
    pub page_due: Option<Instant>,
    /// Page shim settings changed: tab views still carry the old one; rebuilt on next activation.
    pub views_stale: bool,
    /// What the shields did this session (crow:shields).
    pub stats: ShieldStats,
    pub update: Option<update::Info>,
    pub update_bar: bool,
    pub update_busy: bool,
    /// Last known default-browser status (None = not checked yet).
    pub default_browser: Option<default_browser::Status>,
}

impl Drop for SessionState {
    fn drop(&mut self) {
        self.closed.iter_mut().for_each(Zeroize::zeroize);
        self.startup_session.iter_mut().for_each(Zeroize::zeroize);
        for mut u in self.bookmarked_urls.drain() {
            u.zeroize();
        }
        for mut d in self.login_sites.drain() {
            d.zeroize();
        }
    }
}

impl SessionState {
    pub fn top(&self) -> f64 {
        TABS_H
            + NAV_H
            + if self.find_open { FIND_H } else { 0.0 }
            + if self.downloads.is_empty() { 0.0 } else { ASK_H }
            + if self.update_bar { UPD_H } else { 0.0 }
    }

    pub fn cur(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub fn view(&self) -> Option<ViewId> {
        self.cur().and_then(|t| t.view)
    }

    pub fn tab_idx(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    pub fn loaded(&self) -> impl Iterator<Item = ViewId> + '_ {
        self.tabs.iter().filter_map(|t| t.view)
    }

    pub fn close_site<B: WebViewBackend>(&mut self, backend: &mut B) -> bool {
        if let Some(v) = self.site.take() {
            backend.destroy_view(v);
            true
        } else {
            false
        }
    }

    pub fn close_panel<B: WebViewBackend>(&mut self, backend: &mut B) -> bool {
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

    /// Containers without tabs lose their store (and every cookie and cache in it).
    pub fn drop_unused_containers<B: WebViewBackend>(&self, backend: &mut B) {
        for c in Container::ALL {
            if c != Container::Default && !self.tabs.iter().any(|t| t.container == c) {
                backend.drop_container(c);
            }
        }
    }

    /// Re-evaluates the content blocker of every loaded tab (global toggle, allowlist, new rules).
    pub fn apply_rules_all<B: WebViewBackend>(&mut self, backend: &B, cfg: &Settings) {
        for t in &mut self.tabs {
            t.blocking = None;
            let url = t.url.clone();
            apply_tab_rules(backend, cfg, t, &url);
        }
    }

    fn session_snapshot(&self) -> (Vec<String>, usize) {
        let mut urls = Vec::new();
        let mut active = 0;
        for (i, t) in self.tabs.iter().enumerate() {
            if t.url.starts_with("http") && t.container == Container::Default {
                if i == self.active {
                    active = urls.len();
                }
                urls.push(t.url.clone());
            }
        }
        (urls, active)
    }
}

/// Sole owner of `Settings`, UI language, and the unlocked `SessionState`.
pub struct StateManager {
    cfg: Settings,
    lang: String,
    /// Source of `SessionState::token`: unique per unlock, never reused.
    sessions: u64,
    pub session: Option<SessionState>,
}

impl StateManager {
    pub fn new() -> Self {
        Self {
            cfg: Settings::default(), // real settings live in the vault
            lang: settings::stored_language(),
            sessions: 0,
            session: None,
        }
    }

    pub fn cfg(&self) -> &Settings {
        &self.cfg
    }

    pub fn lang(&self) -> &str {
        &self.lang
    }

    pub fn tr(&self, key: &str, args: &[&str]) -> String {
        settings::tr(&self.lang, key, args)
    }

    pub fn is_unlocked(&self) -> bool {
        self.session.is_some()
    }

    pub fn is_ready(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.ready)
    }

    pub fn blocks_url(&self, url: &str) -> bool {
        adblock::blocks_host(&self.cfg, &host_of(url))
    }

    /// Spawns `--vault-helper` and unlocks the vault (origin-checked: `UiOrigin::Lock` only).
    pub fn unlock_vault(
        origin: UiOrigin,
        password: SecretString,
    ) -> Result<(VaultClient, UnlockPayload), &'static str> {
        let permit = VaultPermit::authorize(origin, VaultAccess::Unlock)
            .ok_or("vault_unreadable")?;
        VaultClient::spawn_and_unlock(permit, password)
    }

    /// Spawns `--vault-helper` and creates a brand-new vault (`UiOrigin::Lock` only).
    pub fn create_vault(
        origin: UiOrigin,
        password: SecretString,
    ) -> Result<(VaultClient, UnlockPayload), &'static str> {
        let permit = VaultPermit::authorize(origin, VaultAccess::Unlock)
            .ok_or("vault_save_failed")?;
        VaultClient::spawn_and_create(permit, password)
    }

    /// Deletes the vault file on disk (`UiOrigin::Lock` only).
    pub fn destroy_vault(origin: UiOrigin) {
        if let Some(permit) = VaultPermit::authorize(origin, VaultAccess::Unlock) {
            VaultClient::destroy_on_disk(permit);
        }
    }

    /// Loads decrypted vault settings into `StateManager` before creating the toolbar view.
    pub fn load_vault_settings(&mut self, payload: &UnlockPayload) {
        self.cfg = payload.settings.clone();
        // The vault is authoritative; the plain copy only serves the next lock screen.
        settings::store_language(&self.cfg.language);
        self.lang.clone_from(&self.cfg.language);
    }

    /// Attaches the isolated `VaultClient` and lightweight UI metadata to a fresh `SessionState`.
    /// Returns the transient cookie list to hand straight to WebKit (and drop/zeroize immediately).
    pub fn start_session(
        &mut self,
        client: VaultClient,
        mut payload: UnlockPayload,
        toolbar: ViewId,
    ) -> Vec<CookieRec> {
        let cookies = std::mem::take(&mut payload.cookies);
        let startup_session = std::mem::take(&mut payload.session);
        let bookmarked_urls: HashSet<String> = payload.bookmarked_urls.drain(..).collect();
        let login_sites: HashSet<String> = payload.login_sites.drain(..).collect();
        self.sessions += 1;
        self.session = Some(SessionState {
            token: self.sessions,
            vault: Some(client),
            bookmarked_urls,
            login_sites,
            active_downloads: payload.active_downloads,
            blocked_total: payload.blocked_total,
            startup_session,
            startup_active: payload.active,
            toolbar,
            tabs: Vec::new(),
            active: 0,
            panel: None,
            panel_section: String::new(),
            find_open: false,
            zoom: self.cfg.zoom,
            dirty: payload.legacy_migrated,
            saving: false,
            queued: None,
            cookie_epoch: 0,
            ready: false,
            cookies_ok: false,
            closed: Vec::new(),
            downloads: DownloadQueue::default(),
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
        cookies
    }

    /// Terminates the vault helper cleanly, resets `cfg`, and returns the taken session for view teardown.
    pub fn lock_session(&mut self) -> Option<SessionState> {
        let cfg = std::mem::take(&mut self.cfg);
        let mut s = self.session.take()?;
        let (urls, active) = s.session_snapshot();
        if let (Some(vault), Some(permit)) = (
            s.vault.take(),
            VaultPermit::authorize(UiOrigin::SystemMenu, VaultAccess::Session),
        ) {
            vault.lock_and_exit(permit, &cfg, urls, active, None, s.cookies_ok, s.blocked_total);
        }
        Some(s)
    }

    /// Consumes initial session URLs and active tab index after cookie restore completes.
    pub fn take_startup_tabs(&mut self) -> Option<(Vec<String>, usize)> {
        let s = self.session.as_mut()?;
        let saved = std::mem::take(&mut s.startup_session);
        let restore = self.cfg.startup == "last" && !saved.is_empty();
        let urls = if restore {
            saved
        } else {
            let mut old = saved;
            old.iter_mut().for_each(Zeroize::zeroize);
            vec![self.cfg.homepage.clone()]
        };
        let active = if restore {
            s.startup_active.min(urls.len().saturating_sub(1))
        } else {
            0
        };
        Some((urls, active))
    }

    /// Synchronous vault save without replacing stored cookies (used before `ready` or on OS shutdown).
    pub fn save_now(&mut self) {
        let Some(s) = self.session.as_mut() else { return };
        let Some(permit) = VaultPermit::authorize(UiOrigin::SystemMenu, VaultAccess::Session) else {
            return;
        };
        let (urls, active) = s.session_snapshot();
        if let Some(vault) = s.vault.as_mut()
            && let Some(sites) = vault.save_state(
                permit,
                &self.cfg,
                urls,
                active,
                None,
                s.cookies_ok,
                s.blocked_total,
            )
        {
            s.login_sites = sites.into_iter().collect();
            s.dirty = false;
        }
    }

    /// Sends freshly exported cookies to the helper for atomic persistence, refreshes `login_sites`,
    /// and immediately drops/zeroizes the transient `cookies` vector.
    pub fn commit_saved_cookies(&mut self, cookies: Vec<CookieRec>) {
        let Some(s) = self.session.as_mut() else { return };
        let Some(permit) = VaultPermit::authorize(UiOrigin::SystemMenu, VaultAccess::Session) else {
            return;
        };
        let (urls, active) = s.session_snapshot();
        if let Some(vault) = s.vault.as_mut()
            && let Some(sites) = vault.save_state(
                permit,
                &self.cfg,
                urls,
                active,
                Some(cookies),
                s.cookies_ok,
                s.blocked_total,
            )
        {
            s.login_sites = sites.into_iter().collect();
            s.dirty = false;
        }
    }

    pub fn record_history(&mut self, url: String, title: String) {
        let Some(s) = self.session.as_mut() else { return };
        let Some(permit) = VaultPermit::authorize(UiOrigin::SystemMenu, VaultAccess::Session) else {
            return;
        };
        if let Some(vault) = s.vault.as_mut() {
            vault.record_history(permit, url, title);
            s.dirty = true;
        }
    }

    pub fn update_last_history_title(&mut self, url: &str, title: &str) {
        let Some(s) = self.session.as_mut() else { return };
        let Some(permit) = VaultPermit::authorize(UiOrigin::SystemMenu, VaultAccess::Session) else {
            return;
        };
        if let Some(vault) = s.vault.as_mut() {
            vault.update_last_history_title(permit, url.to_string(), title.to_string());
        }
    }

    /// Adds or removes a bookmark for `(url, title)`. Returns `true` if added, `false` if removed.
    pub fn toggle_bookmark(&mut self, origin: UiOrigin, url: String, title: String) -> bool {
        let Some(s) = self.session.as_mut() else { return false };
        let Some(permit) = VaultPermit::authorize(origin, VaultAccess::Session) else {
            return false;
        };
        let Some(vault) = s.vault.as_mut() else { return false };
        let Some(added) = vault.toggle_bookmark(permit, url.clone(), title) else {
            return false;
        };
        if added {
            s.bookmarked_urls.insert(url);
        } else {
            s.bookmarked_urls.remove(&url);
        }
        s.dirty = true;
        added
    }

    pub fn delete_bookmark(&mut self, origin: UiOrigin, url: &str) {
        let Some(s) = self.session.as_mut() else { return };
        let Some(permit) = VaultPermit::authorize(origin, VaultAccess::Session) else {
            return;
        };
        if let Some(vault) = s.vault.as_mut() {
            vault.delete_bookmark(permit, url.to_string());
            s.bookmarked_urls.remove(url);
            s.dirty = true;
        }
    }

    pub fn delete_history_item(&mut self, origin: UiOrigin, time: u64) {
        let Some(s) = self.session.as_mut() else { return };
        let Some(permit) = VaultPermit::authorize(origin, VaultAccess::Session) else {
            return;
        };
        if let Some(vault) = s.vault.as_mut() {
            vault.delete_history_item(permit, time);
            s.dirty = true;
        }
    }

    pub fn record_download(&mut self, url: String, path: String) {
        let Some(s) = self.session.as_mut() else { return };
        let Some(permit) = VaultPermit::authorize(UiOrigin::SystemMenu, VaultAccess::Session) else {
            return;
        };
        if let Some(vault) = s.vault.as_mut()
            && let Some(active) = vault.record_download(permit, url, path)
        {
            s.active_downloads = active;
            s.dirty = true;
        }
    }

    /// Marks the newest active download matching `url` as done/failed and returns its path.
    pub fn finish_download(&mut self, url: &str, ok: bool) -> Option<String> {
        let s = self.session.as_mut()?;
        let permit = VaultPermit::authorize(UiOrigin::SystemMenu, VaultAccess::Session)?;
        let (path, active) = s.vault.as_mut()?.finish_download(permit, url.to_string(), ok)?;
        s.active_downloads = active;
        if path.is_some() {
            s.dirty = true;
        }
        path
    }

    pub fn has_completed_download(&mut self, origin: UiOrigin, path: &str) -> bool {
        let Some(s) = self.session.as_mut() else { return false };
        let Some(permit) = VaultPermit::authorize(origin, VaultAccess::Session) else {
            return false;
        };
        s.vault
            .as_mut()
            .is_some_and(|v| v.has_completed_download(permit, path.to_string()))
    }

    /// Clears requested data inside the helper (`UiOrigin::Panel` only).
    /// Returns `true` if WebKit's default store must also be cleared.
    pub fn clear_data(&mut self, origin: UiOrigin, target: ClearTarget) -> bool {
        let Some(s) = self.session.as_mut() else { return false };
        let Some(permit) = VaultPermit::authorize(origin, VaultAccess::Manage) else {
            return false;
        };
        let Some(vault) = s.vault.as_mut() else { return false };
        if !vault.clear_data(permit, target) {
            return false;
        }
        s.dirty = true;
        if target == ClearTarget::Cookies {
            s.cookie_epoch += 1;
            s.login_sites.clear();
            true
        } else {
            false
        }
    }

    /// Records adblock hits and returns the active tab's updated blocked count.
    pub fn apply_blocked(&mut self, blocked: Vec<(TabId, u32)>, hosts: Vec<(String, u32)>) -> u32 {
        let Some(s) = self.session.as_mut() else { return 0 };
        for (id, n) in blocked {
            if let Some(i) = s.tab_idx(id) {
                s.tabs[i].blocked += n;
                s.blocked_total += u64::from(n);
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
        s.cur().map_or(0, |t| t.blocked)
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> bool {
        if !self.cfg.set(key, value) {
            return false;
        }
        if let Some(s) = self.session.as_mut() {
            s.dirty = true;
        }
        true
    }

    pub fn set_language(&mut self, code: &str) -> bool {
        if !self.cfg.set("language", code) {
            return false;
        }
        settings::store_language(&self.cfg.language);
        self.lang.clone_from(&self.cfg.language);
        if let Some(s) = self.session.as_mut() {
            s.dirty = true;
        }
        true
    }

    pub fn toggle_adblock_global(&mut self) -> bool {
        self.cfg.adblock = !self.cfg.adblock;
        if let Some(s) = self.session.as_mut() {
            s.dirty = true;
        }
        self.cfg.adblock
    }

    /// Toggles `raw_host` (or current tab's host if None/empty) on the adblock allowlist.
    /// Returns `Ok(Some((host, allowed)))`, `Ok(None)` for invalid host, or `Err("allowlist_full")`.
    pub fn toggle_adblock_site(
        &mut self,
        raw_host: Option<&str>,
    ) -> Result<Option<(String, bool)>, &'static str> {
        let raw = match raw_host.map(str::trim).filter(|h| !h.is_empty()) {
            Some(h) => h.to_ascii_lowercase(),
            None => self
                .session
                .as_ref()
                .and_then(SessionState::cur)
                .map(|t| host_of(&t.url))
                .unwrap_or_default(),
        };
        let Some(host) = site_key(&raw) else {
            return Ok(None);
        };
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
            None => return Err("allowlist_full"),
        };
        if let Some(s) = self.session.as_mut() {
            s.dirty = true;
        }
        Ok(Some((host, allowed)))
    }

    pub fn toggle_site_gamepad(&mut self, raw_host: &str) -> Result<bool, &'static str> {
        let Some(host) = site_key(raw_host) else {
            return Ok(false);
        };
        if !toggle_site(&mut self.cfg.gamepad_sites, host) {
            return Err("allowlist_full");
        }
        if let Some(s) = self.session.as_mut() {
            s.dirty = true;
        }
        Ok(true)
    }

    pub fn toggle_site_webgl(&mut self, raw_host: &str) -> Result<bool, &'static str> {
        let Some(host) = site_key(raw_host) else {
            return Ok(false);
        };
        if !toggle_site(&mut self.cfg.webgl_off, host) {
            return Err("allowlist_full");
        }
        if let Some(s) = self.session.as_mut() {
            s.dirty = true;
        }
        Ok(true)
    }

    /// Transactional master-password rotation inside `--vault-helper` (`UiOrigin::Panel` only).
    pub fn rotate_password(
        &mut self,
        origin: UiOrigin,
        old: SecretString,
        new: SecretString,
    ) -> (bool, &'static str) {
        let Some(s) = self.session.as_mut() else {
            return (false, "pw_save_failed");
        };
        let Some(permit) = VaultPermit::authorize(origin, VaultAccess::Manage) else {
            return (false, "pw_save_failed");
        };
        let (urls, active) = s.session_snapshot();
        let Some(vault) = s.vault.as_mut() else {
            return (false, "pw_save_failed");
        };
        let res = vault.rotate_key(permit, old, new, &self.cfg, urls, active, s.blocked_total);
        if res.0 {
            s.dirty = false;
        }
        res
    }

    /// Removes `site`'s cookies inside `--vault-helper` first (atomic save), returning the
    /// partitioned cookies that the caller must delete from WebKit's live store.
    pub fn revoke_site_cookies(
        &mut self,
        origin: UiOrigin,
        cookies: Vec<CookieRec>,
        site: &str,
    ) -> Vec<CookieRec> {
        let Some(s) = self.session.as_mut() else {
            return Vec::new();
        };
        let Some(permit) = VaultPermit::authorize(origin, VaultAccess::Manage) else {
            return Vec::new();
        };
        s.cookie_epoch += 1;
        let (urls, active) = s.session_snapshot();
        let Some(vault) = s.vault.as_mut() else {
            return Vec::new();
        };
        let Some((gone, login_sites)) = vault.revoke_site_cookies(
            permit,
            site.to_string(),
            cookies,
            s.cookies_ok,
            &self.cfg,
            urls,
            active,
            s.blocked_total,
        ) else {
            return Vec::new();
        };
        s.login_sites = login_sites.into_iter().collect();
        s.dirty = false;
        gone
    }

    /// Sanitized logins-panel list: one entry per site with cookies (no cookie names/values leave Rust).
    pub fn vault_sessions_json(&mut self, cookies: &[CookieRec]) -> Value {
        let Some(s) = self.session.as_mut() else {
            return Value::Array(Vec::new());
        };
        let last = VaultPermit::authorize(UiOrigin::Panel, VaultAccess::Session)
            .and_then(|permit| s.vault.as_mut().map(|v| v.history_site_times(permit)))
            .unwrap_or_default();
        let mut sites: Vec<(String, bool, usize)> = Vec::new();
        for c in cookies {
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
                json!({
                    "domain": domain,
                    "username": null,
                    "has_session": has_session,
                    "cookies": count,
                    "last_used": used,
                })
            })
            .collect();
        list.sort_by_key(|e| {
            (
                !e["has_session"].as_bool().unwrap_or(false),
                std::cmp::Reverse(e["last_used"].as_u64().unwrap_or(0)),
            )
        });
        Value::Array(list)
    }

    /// Zeroizes and clears session URLs, closed tabs, cookies, downloads, and shield stats on panic.
    pub fn panic_wipe_data(&mut self) {
        let Some(s) = self.session.as_mut() else { return };
        s.stats = ShieldStats::default();
        s.closed.iter_mut().for_each(Zeroize::zeroize);
        s.closed.clear();
        for mut d in s.login_sites.drain() {
            d.zeroize();
        }
        s.active_downloads = 0;
        // An export started before the wipe can never write its cookies back.
        s.cookie_epoch += 1;
        s.dirty = true;
        if let (Some(vault), Some(permit)) = (
            s.vault.as_mut(),
            VaultPermit::authorize(UiOrigin::SystemMenu, VaultAccess::Session),
        ) {
            vault.panic_wipe(permit, &self.cfg, s.blocked_total);
        }
    }

    /// Toolbar state payload for `render(state)`.
    pub fn toolbar_state_json(&self, supports_pip: bool) -> Option<Value> {
        let s = self.session.as_ref()?;
        let cur = s.cur();
        let url = cur.map_or("", |t| t.url.as_str());
        let host = host_of(url);
        let site = if host.is_empty() { String::new() } else { site_of(&host) };
        let tabs: Vec<_> = s
            .tabs
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "title": t.label(),
                    "loading": t.loading,
                    "asleep": t.view.is_none(),
                    "icon": t.icon,
                    "c": t.container.key(),
                })
            })
            .collect();
        Some(json!({
            "tabs": tabs,
            "active": s.active,
            "url": url,
            "loading": cur.is_some_and(|t| t.loading),
            "tls": cur.map_or("", |t| t.tls),
            "login": !site.is_empty() && s.login_sites.contains(&site),
            "blocked": cur.map_or(0, |t| t.blocked),
            "gamepad": cur.is_some_and(|t| t.gamepad),
            "video": supports_pip && cur.is_some_and(|t| t.video),
            "bookmarked": s.bookmarked_urls.contains(url),
            "downloads": s.active_downloads,
            "panel": if s.panel.is_some() { s.panel_section.as_str() } else { "" },
            "adblock": self.cfg.adblock,
            "host": if url.starts_with("http") { host.clone() } else { String::new() },
            "siteAllowed": self.cfg.allowed(&host),
            "ask": s.downloads.first_json(),
            "update": s.update.as_ref().filter(|_| s.update_bar).map(|u| json!({
                "version": u.version, "busy": s.update_busy, "asset": u.asset.is_some(),
            })),
        }))
    }

    /// Shield popover payload (`get-adblock-stats`): current site and lifetime counts with estimates.
    pub fn shield_data_json(&self, supports_block_stats: bool) -> Option<Value> {
        let s = self.session.as_ref()?;
        let url = s.cur().map_or("", |t| t.url.as_str());
        let host = if url.starts_with("http") {
            host_of(url)
        } else {
            String::new()
        };
        let tab = u64::from(s.cur().map_or(0, |t| t.blocked));
        let total = s.blocked_total;
        Some(json!({
            "host": host,
            "is_enabled": self.cfg.adblock,
            "allowed": self.cfg.allowed(&host),
            "available": supports_block_stats,
            "tab_blocked": tab,
            "tab_bytes": tab * BLOCK_BYTES,
            "tab_ms": tab * BLOCK_MS,
            "total_blocked": total,
            "total_bytes": total * BLOCK_BYTES,
            "total_ms": total * BLOCK_MS,
            "gamepad_api": self.cfg.gamepad_for(&host),
            "gamepad_global": self.cfg.gamepad_enabled,
            "webgl": !self.cfg.webgl_off_for(&host),
            "pad_read": s.cur().is_some_and(|t| t.gamepad),
            "gl_blocks": s.cur().map_or(0, |t| t.webgl_blocks),
        }))
    }

    /// On-demand panel data payload for `panel.html` (`setData(...)`), fetched from `--vault-helper`
    /// and immediately zeroized when `PanelSnapshot` drops.
    pub fn panel_data_json(&mut self, origin: UiOrigin, section: &str) -> Option<String> {
        let s = self.session.as_mut()?;
        let permit = VaultPermit::authorize(origin, VaultAccess::Session)?;
        let snap = s.vault.as_mut()?.panel_data(permit)?;
        let engines: Vec<[&str; 2]> = ENGINES.iter().map(|e| [e.0, e.1]).collect();
        Some(
            json!({
                "section": section,
                "settings": &self.cfg,
                "engines": engines,
                "history": snap.history,
                "bookmarks": snap.bookmarks,
                "downloads": snap.downloads,
                "allow": self.cfg.adblock_allow,
                "adblockLists": adblock::status(),
                "defaultBrowser": s.default_browser,
                "version": update::CURRENT,
                "update": s.update,
                "updateBusy": s.update_busy,
            })
            .to_string(),
        )
    }

    /// Site-info popover payload for `siteinfo.html`.
    pub fn site_info_json(
        &self,
        url: &str,
        host: &str,
        certs: Vec<CertSummary>,
        errors: Vec<&'static str>,
        cookie_count: usize,
    ) -> Value {
        let tls = self
            .session
            .as_ref()
            .and_then(SessionState::cur)
            .map_or("", |t| t.tls);
        json!({
            "url": url,
            "host": host,
            "scheme": url.split(':').next().unwrap_or(""),
            "certs": certs,
            "errors": errors,
            "cookies": cookie_count,
            "adblock": self.cfg.adblock,
            "allowed": self.cfg.allowed(host),
            "tls": tls,
        })
    }

    /// Built-in page for `url`; `crow:shields` gets this session's numbers rendered in.
    pub fn internal_page(
        &self,
        url: &str,
        supports_block_stats: bool,
    ) -> Option<(&'static str, String)> {
        let address = internal_address(url)?;
        let stats = if address == SHIELDS_URL {
            self.shields_html(supports_block_stats)
        } else {
            String::new()
        };
        internal_page(address, &self.cfg.language, &stats)
    }

    pub fn shields_html(&self, supports_block_stats: bool) -> String {
        let Some(s) = self.session.as_ref() else {
            return String::new();
        };
        let counts = Container::ALL.map(|c| s.tabs.iter().filter(|t| t.container == c).count());
        pages::shields_html(
            &self.cfg,
            &s.stats,
            s.blocked_total,
            supports_block_stats,
            counts,
        )
    }
}

/// Applies the content blocker for `url` to the tab's view; skips no-op updates.
pub fn apply_tab_rules<B: WebViewBackend>(backend: &B, cfg: &Settings, t: &mut Tab, url: &str) {
    let on = adblock::blocks_host(cfg, &host_of(url));
    if let Some(v) = t.view
        && t.blocking != Some(on)
    {
        backend.set_content_rules(v, on);
        t.blocking = Some(on);
    }
}

pub fn theme_of(name: &str) -> Option<Theme> {
    match name {
        "dark" => Some(Theme::Dark),
        "light" => Some(Theme::Light),
        _ => None,
    }
}

/// Site key for per-site lists (`www.` dropped), if `host` is a plain host name.
pub fn site_key(host: &str) -> Option<String> {
    let host = host.trim().to_ascii_lowercase();
    let host = host.trim_start_matches("www.");
    let ok = (host.contains('.') || host == "localhost")
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    ok.then(|| host.to_string())
}

/// Adds `host` to `list` or removes it; false if the list is full.
pub fn toggle_site(list: &mut Vec<String>, host: String) -> bool {
    if let Some(i) = list.iter().position(|d| *d == host) {
        list.remove(i);
    } else if list.len() < MAX_ALLOW {
        list.push(host);
    } else {
        return false;
    }
    true
}

/// Host part of a URL (no userinfo/port), lowercase.
pub fn host_of(url: &str) -> String {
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
pub fn site_of(domain: &str) -> String {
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
pub fn is_login_cookie(c: &CookieRec) -> bool {
    const KEYS: &[&str] = &[
        "sess", "sid", "auth", "token", "login", "logged", "user", "account", "jwt", "remember",
        "li_at",
    ];
    let n = c.name.to_ascii_lowercase();
    KEYS.iter().any(|k| n.contains(k)) || n.starts_with("__host-") || n.starts_with("__secure-")
}

/// Cookie `domain` applies to `host` (exact or parent domain).
pub fn cookie_for(host: &str, domain: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cookie(name: &str, domain: &str) -> CookieRec {
        CookieRec {
            name: name.into(),
            value: "v".into(),
            domain: domain.into(),
            path: "/".into(),
            secure: true,
            http_only: true,
            same_site: None,
            expires: None,
        }
    }

    #[test]
    fn host_of_strips_userinfo_port_and_path() {
        assert_eq!(host_of("https://User:Pass@Example.COM:8443/a?b=1#c"), "example.com");
        assert_eq!(host_of("http://[::1]:8080/test"), "[::1]");
        assert_eq!(host_of("crow:shields"), "");
    }

    #[test]
    fn site_of_extracts_registrable_domain() {
        assert_eq!(site_of("mail.google.com"), "google.com");
        assert_eq!(site_of(".www.bbc.co.uk"), "bbc.co.uk");
        assert_eq!(site_of("127.0.0.1"), "127.0.0.1");
        assert_eq!(site_of("localhost"), "localhost");
    }

    #[test]
    fn site_key_normalizes_and_validates() {
        assert_eq!(site_key("  WWW.Example.COM ").as_deref(), Some("example.com"));
        assert_eq!(site_key("localhost").as_deref(), Some("localhost"));
        assert_eq!(site_key("evil.com/path"), None);
        assert_eq!(site_key(""), None);
    }

    #[test]
    fn cookie_domain_and_login_heuristics_work() {
        assert!(cookie_for("sub.example.com", ".example.com"));
        assert!(cookie_for("example.com", "example.com"));
        assert!(!cookie_for("badexample.com", "example.com"));

        let session = sample_cookie("JSESSIONID", ".example.com");
        let analytics = sample_cookie("_ga", ".example.com");
        assert!(is_login_cookie(&session));
        assert!(!is_login_cookie(&analytics));
    }
}
