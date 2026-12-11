//! Central typed protocol shared across all modules (UI bridge, window/menu shortcuts,
//! WebView backends, and background workers). Keeps `app.rs` decoupled from worker modules.

use crate::{default_browser, update, vault::CookieRec};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use zeroize::Zeroizing;

/// Password/secret wrapper that zeroizes on drop and never leaks plaintext via `Debug`.
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(s: String) -> Self {
        Self(Zeroizing::new(s))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("\"[REDACTED]\"")
    }
}

impl Serialize for SecretString {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|s| Self(Zeroizing::new(s)))
    }
}

/// Opaque handle to a WebView owned by `WebViewBackend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewId(pub u64);

/// Monotonic tab identifier (never reused).
pub type TabId = u32;

/// Engine-confirmed connection security of a committed page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsState {
    /// Certificate validated by WebKit, no insecure subresources.
    Secure,
    /// Valid certificate, but HTTP content on the page.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Mixed,
    /// No validated certificate (certificate errors, or not HTTPS).
    Unverified,
}

/// Cookie/storage jar of a tab. `Default` is the vault-backed store; the others each get an
/// in-memory store of their own (separate cookies, logins, storage, cache), never saved and
/// dropped with their last tab. `Isolated` also leaves no history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Container {
    #[default]
    Default,
    Personal,
    Work,
    Isolated,
}

impl Container {
    pub const ALL: [Self; 4] = [Self::Default, Self::Personal, Self::Work, Self::Isolated];

    /// Toolbar / UI key (`""` = default).
    pub fn key(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::Personal => "personal",
            Self::Work => "work",
            Self::Isolated => "isolated",
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Default => "ct_default",
            Self::Personal => "ct_personal",
            Self::Work => "ct_work",
            Self::Isolated => "ct_isolated",
        }
    }

    #[cfg(test)]
    pub fn parse(s: &str) -> Option<Self> {
        if s == "default" {
            return Some(Self::Default);
        }
        Self::ALL.into_iter().find(|c| !c.key().is_empty() && c.key() == s)
    }
}

/// Verified sender origin of an incoming `AppCommand`.
/// Tab webviews have no IPC channel and can never produce any `UiOrigin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiOrigin {
    /// macOS global menu bar, Linux GTK window shortcuts, or native WindowEvents.
    SystemMenu,
    /// `crow://ui/lock`
    Lock,
    /// `crow://ui/toolbar`
    Toolbar,
    /// `crow://ui/panel`
    Panel,
    /// `crow://ui/siteinfo`
    SiteInfo,
    /// `crow://ui/shield`
    Shield,
    /// `crow://ui/containers`
    Containers,
    /// `crow://ui/gamepadinfo`
    GamepadInfo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PanelSection {
    Settings,
    History,
    Bookmarks,
    Downloads,
    Logins,
    About,
    Update,
}

impl PanelSection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::History => "history",
            Self::Bookmarks => "bookmarks",
            Self::Downloads => "downloads",
            Self::Logins => "logins",
            Self::About => "about",
            Self::Update => "update",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "history" => Self::History,
            "bookmarks" => Self::Bookmarks,
            "downloads" => Self::Downloads,
            "logins" => Self::Logins,
            "about" => Self::About,
            "update" => Self::Update,
            _ => Self::Settings,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClearTarget {
    History,
    Cookies,
    Downloads,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindDirection {
    New,
    Next,
    Prev,
}

impl FindDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Next => "next",
            Self::Prev => "prev",
        }
    }
}

/// Follow-up action after an asynchronous vault save completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveFollowUp {
    Nothing,
    Lock,
    Quit,
}

impl SaveFollowUp {
    /// Combined follow-up of two save requests: Quit > Lock > Nothing.
    pub fn stronger(self, other: Self) -> Self {
        let rank = |x: Self| match x {
            Self::Nothing => 0,
            Self::Lock => 1,
            Self::Quit => 2,
        };
        if rank(other) > rank(self) { other } else { self }
    }
}

/// Typed commands dispatched from internal UI (`window.crowBridge.send`) and keyboard/menu shortcuts.
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum AppCommand {
    // --- Window & lifecycle ---
    DragWindow,
    MinimizeWindow,
    ToggleMaximizeWindow,
    ToggleFullscreen,
    Quit,

    // --- Vault (Lock / Panel / Shortcuts) ---
    UnlockVault { password: SecretString },
    CreateVault { password: SecretString },
    ResetVault,
    LockVault,
    PanicWipe,
    ChangePassword {
        old: SecretString,
        new: SecretString,
    },

    // --- Tabs ---
    NewTab {
        #[serde(default)]
        container: Container,
    },
    CloseTab {
        #[serde(default)]
        id: Option<TabId>,
    },
    ReopenClosedTab,
    MoveTab {
        id: TabId,
        to: usize,
    },
    SelectTab {
        id: TabId,
    },
    SelectTabIndex {
        index: usize,
    },
    NextTab,
    PrevTab,

    // --- Navigation ---
    Back,
    Forward,
    Reload,
    StopLoading,
    GoHome,
    NavigateInput {
        input: String,
    },
    OpenUrl {
        url: String,
        #[serde(default)]
        new_tab: bool,
    },
    FocusLocation,

    // --- Zoom, Find & PiP ---
    ZoomIn,
    ZoomOut,
    ZoomReset,
    OpenFind,
    FindQuery {
        q: String,
        dir: FindDirection,
    },
    FindNext,
    FindPrev,
    CloseFind,
    TogglePip,

    // --- Bookmarks, History & Clearing ---
    ToggleBookmark,
    DeleteBookmark {
        url: String,
    },
    DeleteHistoryItem {
        time: u64,
    },
    ClearData {
        target: ClearTarget,
    },

    // --- Panel ---
    TogglePanel {
        section: PanelSection,
    },
    SwitchPanelSection {
        section: PanelSection,
    },
    ClosePanel,

    // --- Settings & Language ---
    SetSetting {
        key: String,
        value: String,
    },
    SetLanguage {
        code: String,
    },
    GetDefaultBrowserStatus,
    SetAsDefaultBrowser,

    // --- Adblock & Per-Site Shields ---
    ToggleAdblockGlobal,
    ToggleAdblockSite {
        #[serde(default)]
        host: Option<String>,
    },
    UpdateAdblockLists,
    GetAdblockStats,
    ToggleSiteGamepad {
        host: String,
    },
    ToggleSiteWebgl {
        host: String,
    },

    // --- Popovers ---
    OpenSiteInfo {
        x: f64,
    },
    OpenShieldPopover {
        x: f64,
    },
    OpenContainerMenu {
        x: f64,
    },
    OpenGamepadPopover {
        x: f64,
    },
    OpenGamepadDiagnostics,
    ClearSiteCookies,
    ClosePopover,
    ResizePopover {
        height: f64,
    },
    OpenSettingsFromPopover,

    // --- Downloads ---
    DownloadDecision {
        id: u32,
        allow: bool,
    },
    RevealDownloadedFile {
        path: String,
    },

    // --- Logged-in Sessions ---
    GetVaultSessions,
    RevokeVaultSession {
        site: String,
    },

    // --- Updates ---
    CheckUpdates,
    ShowUpdatePanel,
    DismissUpdateBar,
    DownloadUpdate,
}

impl UiOrigin {
    /// Route slug under `crow://ui/<route>` for internal UI surfaces.
    pub fn route(self) -> Option<&'static str> {
        Some(match self {
            Self::SystemMenu => return None,
            Self::Lock => "lock",
            Self::Toolbar => "toolbar",
            Self::Panel => "panel",
            Self::SiteInfo => "siteinfo",
            Self::Shield => "shield",
            Self::Containers => "containers",
            Self::GamepadInfo => "gamepadinfo",
        })
    }

    /// Canonical `crow://ui/<route>` URL for this UI origin.
    pub fn url(self) -> Option<String> {
        self.route().map(|r| format!("crow://ui/{r}"))
    }

    /// Strict per-origin command authorization matrix.
    /// Ensures low-privilege popovers (e.g. `Shield`, `Containers`) or the lock screen
    /// can never execute unrelated privileged commands (such as `ChangePassword` or `ClearData`).
    pub fn allows(self, cmd: &AppCommand) -> bool {
        match self {
            Self::SystemMenu => matches!(
                cmd,
                AppCommand::Quit
                    | AppCommand::ToggleFullscreen
                    | AppCommand::LockVault
                    | AppCommand::PanicWipe
                    | AppCommand::NewTab { .. }
                    | AppCommand::CloseTab { .. }
                    | AppCommand::ReopenClosedTab
                    | AppCommand::SelectTabIndex { .. }
                    | AppCommand::NextTab
                    | AppCommand::PrevTab
                    | AppCommand::Back
                    | AppCommand::Forward
                    | AppCommand::Reload
                    | AppCommand::GoHome
                    | AppCommand::FocusLocation
                    | AppCommand::ZoomIn
                    | AppCommand::ZoomOut
                    | AppCommand::ZoomReset
                    | AppCommand::OpenFind
                    | AppCommand::FindNext
                    | AppCommand::FindPrev
                    | AppCommand::ToggleBookmark
                    | AppCommand::TogglePanel { .. }
            ),
            Self::Lock => matches!(
                cmd,
                AppCommand::DragWindow
                    | AppCommand::MinimizeWindow
                    | AppCommand::ToggleMaximizeWindow
                    | AppCommand::Quit
                    | AppCommand::UnlockVault { .. }
                    | AppCommand::CreateVault { .. }
                    | AppCommand::ResetVault
            ),
            Self::Toolbar => matches!(
                cmd,
                AppCommand::DragWindow
                    | AppCommand::MinimizeWindow
                    | AppCommand::ToggleMaximizeWindow
                    | AppCommand::Quit
                    | AppCommand::NewTab { .. }
                    | AppCommand::CloseTab { .. }
                    | AppCommand::MoveTab { .. }
                    | AppCommand::SelectTab { .. }
                    | AppCommand::Back
                    | AppCommand::Forward
                    | AppCommand::Reload
                    | AppCommand::StopLoading
                    | AppCommand::GoHome
                    | AppCommand::NavigateInput { .. }
                    | AppCommand::ToggleBookmark
                    | AppCommand::TogglePanel { .. }
                    | AppCommand::FindQuery { .. }
                    | AppCommand::CloseFind
                    | AppCommand::TogglePip
                    | AppCommand::ToggleAdblockGlobal
                    | AppCommand::OpenSiteInfo { .. }
                    | AppCommand::OpenShieldPopover { .. }
                    | AppCommand::OpenContainerMenu { .. }
                    | AppCommand::OpenGamepadPopover { .. }
                    | AppCommand::DownloadDecision { .. }
                    | AppCommand::ShowUpdatePanel
                    | AppCommand::DismissUpdateBar
                    | AppCommand::DownloadUpdate
            ),
            Self::Panel => matches!(
                cmd,
                AppCommand::OpenUrl { .. }
                    | AppCommand::SwitchPanelSection { .. }
                    | AppCommand::ClosePanel
                    | AppCommand::SetSetting { .. }
                    | AppCommand::SetLanguage { .. }
                    | AppCommand::GetDefaultBrowserStatus
                    | AppCommand::SetAsDefaultBrowser
                    | AppCommand::ToggleAdblockSite { .. }
                    | AppCommand::UpdateAdblockLists
                    | AppCommand::DeleteBookmark { .. }
                    | AppCommand::DeleteHistoryItem { .. }
                    | AppCommand::ClearData { .. }
                    | AppCommand::RevealDownloadedFile { .. }
                    | AppCommand::GetVaultSessions
                    | AppCommand::RevokeVaultSession { .. }
                    | AppCommand::ChangePassword { .. }
                    | AppCommand::LockVault
                    | AppCommand::CheckUpdates
                    | AppCommand::DownloadUpdate
            ),
            Self::SiteInfo => matches!(
                cmd,
                AppCommand::ClearSiteCookies
                    | AppCommand::ToggleAdblockSite { .. }
                    | AppCommand::OpenSettingsFromPopover
                    | AppCommand::ResizePopover { .. }
                    | AppCommand::ClosePopover
            ),
            Self::Shield => matches!(
                cmd,
                AppCommand::ToggleAdblockGlobal
                    | AppCommand::ToggleAdblockSite { .. }
                    | AppCommand::GetAdblockStats
                    | AppCommand::ToggleSiteGamepad { .. }
                    | AppCommand::ToggleSiteWebgl { .. }
                    | AppCommand::OpenSettingsFromPopover
                    | AppCommand::ResizePopover { .. }
                    | AppCommand::ClosePopover
            ),
            Self::Containers => matches!(
                cmd,
                AppCommand::NewTab { .. } | AppCommand::ResizePopover { .. } | AppCommand::ClosePopover
            ),
            Self::GamepadInfo => matches!(
                cmd,
                AppCommand::OpenGamepadDiagnostics
                    | AppCommand::OpenSettingsFromPopover
                    | AppCommand::ResizePopover { .. }
                    | AppCommand::ClosePopover
            ),
        }
    }
}

impl AppCommand {
    /// Maps native menu bar IDs (macOS `muda`) and GTK shortcut strings (Linux) to `AppCommand`.
    pub fn from_shortcut(id: &str) -> Option<Self> {
        let (name, arg) = id.split_once(':').unwrap_or((id, ""));
        Some(match name {
            "quit" => Self::Quit,
            "fullscreen" => Self::ToggleFullscreen,
            "lock" => Self::LockVault,
            "panic" => Self::PanicWipe,
            "new-tab" => Self::NewTab { container: Container::Default },
            "close-tab" => Self::CloseTab { id: arg.parse().ok() },
            "reopen-tab" => Self::ReopenClosedTab,
            "tab" => Self::SelectTabIndex { index: arg.parse().unwrap_or(1) },
            "next-tab" => Self::NextTab,
            "prev-tab" => Self::PrevTab,
            "back" => Self::Back,
            "forward" => Self::Forward,
            "reload" => Self::Reload,
            "home" => Self::GoHome,
            "location" => Self::FocusLocation,
            "zoom-in" => Self::ZoomIn,
            "zoom-out" => Self::ZoomOut,
            "zoom-reset" => Self::ZoomReset,
            "find" => Self::OpenFind,
            "find-next" => Self::FindNext,
            "find-prev" => Self::FindPrev,
            "bookmark" => Self::ToggleBookmark,
            "panel" => Self::TogglePanel { section: PanelSection::parse(arg) },
            _ => return None,
        })
    }
}

/// Asynchronous events arriving on the native `tao` event loop from UI, WebView backends,
/// and background worker threads.
pub enum AppEvent {
    Menu(String),
    Ipc {
        origin: UiOrigin,
        payload: String,
    },
    PageLoad {
        tab: TabId,
        started: bool,
        url: String,
    },
    Title {
        tab: TabId,
        title: String,
    },
    NewTab(String),
    /// Popup `id` opened by tab `opener` becomes a tab (same container as the opener).
    AdoptTab {
        id: TabId,
        opener: TabId,
    },
    /// A download wants to write to disk; held until the user answers the toolbar prompt.
    DownloadAsk {
        key: u32,
        tab: Option<TabId>,
        url: String,
        name: String,
    },
    DownloadStarted {
        url: String,
        path: PathBuf,
    },
    DownloadDone {
        url: String,
        ok: bool,
    },
    FindResult(String),
    /// Exported cookies for a save: session token and cookie epoch at request time.
    Cookies(Vec<CookieRec>, SaveFollowUp, u64, u64),
    /// Fresh cookie list for the site-info popover; `clear` = delete the site's cookies first.
    SiteCookies {
        cookies: Vec<CookieRec>,
        clear: bool,
    },
    CookiesRestored,
    /// Content-blocker list `id` is unchanged since WebKit compiled it: load, don't rebuild.
    RulesCached {
        id: &'static str,
        hash: String,
    },
    /// Freshly converted part `id` of a filter group (`parts` lists in total), for WebKit.
    RulesBuilt {
        id: &'static str,
        hash: String,
        json: String,
        parts: usize,
    },
    /// List has no sources (disabled).
    RulesOff(&'static str),
    RulesReady,
    /// Content blocker blocked loads (collected via backend).
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Blocked,
    /// Live cookies for the logins panel; `revoke` = delete this site's cookies first.
    VaultSessions {
        cookies: Vec<CookieRec>,
        revoke: Option<String>,
    },
    /// Triggers a fresh logins-panel export after revoking a site's cookies.
    RefreshVaultSessions,
    /// A tab's page entered/left element fullscreen (Linux; macOS uses WebKit's own window).
    Fullscreen {
        tab: TabId,
        on: bool,
    },
    /// Navigation refused by WebKit because of the server certificate.
    TlsError {
        tab: TabId,
        url: String,
        reasons: Vec<&'static str>,
    },
    /// Manual list refresh finished: failed lists as (`locales.json` key, list name).
    RulesNote(Vec<(&'static str, &'static str)>),
    /// `PAGE_READ` result of the active page.
    PageState {
        tab: TabId,
        data: String,
    },
    /// Picture-in-picture toggle result (`PIP_JS`).
    Pip(String),
    /// Controller state from `gamepad::Bridge` (JSON list of `GamepadSnapshot`) for the active tab.
    Gamepads(String),
    /// The tab's page could not be loaded (offline, DNS, refused, timeout): reason key.
    NetError {
        tab: TabId,
        url: String,
        reason: &'static str,
    },
    /// Panic wipe of WebKit's store finished: the vault is saved without the session.
    StoreWiped,
    /// The tab's web content process ended (crash, out of memory, WebGL hang).
    WebProcessTerminated {
        tab_id: TabId,
    },
    /// Result of `FAV_READ` in a tab.
    Icon {
        tab: TabId,
        data: String,
    },
    Update {
        result: Result<Option<update::Info>, String>,
        manual: bool,
    },
    UpdateSaved(Option<PathBuf>),
    /// Links handed over by the system (Crow as default browser / command line).
    OpenUrls(Vec<String>),
    /// Default-browser status; `note` = `locales.json` key after a registration attempt.
    DefaultBrowser {
        status: default_browser::Status,
        note: Option<&'static str>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_acl_blocks_cross_context_escalation() {
        let change_pw = AppCommand::ChangePassword {
            old: SecretString::new("oldpass123".into()),
            new: SecretString::new("newpass123".into()),
        };
        assert!(UiOrigin::Panel.allows(&change_pw));
        assert!(!UiOrigin::Toolbar.allows(&change_pw));
        assert!(!UiOrigin::Shield.allows(&change_pw));
        assert!(!UiOrigin::SiteInfo.allows(&change_pw));
        assert!(!UiOrigin::Lock.allows(&change_pw));

        let reset = AppCommand::ResetVault;
        assert!(UiOrigin::Lock.allows(&reset));
        assert!(!UiOrigin::Panel.allows(&reset));
        assert!(!UiOrigin::Toolbar.allows(&reset));
        assert!(!UiOrigin::Shield.allows(&reset));

        let clear = AppCommand::ClearData { target: ClearTarget::Cookies };
        assert!(UiOrigin::Panel.allows(&clear));
        assert!(!UiOrigin::Containers.allows(&clear));
        assert!(!UiOrigin::GamepadInfo.allows(&clear));
    }

    #[test]
    fn app_command_deserializes_typed_json() {
        let cmd: AppCommand = serde_json::from_str(r#"{"cmd":"move-tab","id":7,"to":2}"#).unwrap();
        assert!(matches!(cmd, AppCommand::MoveTab { id: 7, to: 2 }));

        let cmd: AppCommand =
            serde_json::from_str(r#"{"cmd":"find-query","q":"rust","dir":"prev"}"#).unwrap();
        assert!(matches!(
            cmd,
            AppCommand::FindQuery { ref q, dir: FindDirection::Prev } if q == "rust"
        ));

        let cmd: AppCommand = serde_json::from_str(r#"{"cmd":"new-tab"}"#).unwrap();
        assert!(matches!(cmd, AppCommand::NewTab { container: Container::Default }));
    }

    #[test]
    fn ui_origin_routes_and_urls_are_isolated() {
        assert_eq!(UiOrigin::SystemMenu.route(), None);
        assert_eq!(UiOrigin::Lock.url().as_deref(), Some("crow://ui/lock"));
        assert_eq!(UiOrigin::Toolbar.url().as_deref(), Some("crow://ui/toolbar"));
        assert_eq!(UiOrigin::Panel.url().as_deref(), Some("crow://ui/panel"));
        assert_eq!(UiOrigin::SiteInfo.url().as_deref(), Some("crow://ui/siteinfo"));
        assert_eq!(UiOrigin::Shield.url().as_deref(), Some("crow://ui/shield"));
        assert_eq!(UiOrigin::Containers.url().as_deref(), Some("crow://ui/containers"));
        assert_eq!(UiOrigin::GamepadInfo.url().as_deref(), Some("crow://ui/gamepadinfo"));
    }

    #[test]
    fn all_ui_bridge_payloads_deserialize_and_pass_origin_acl() {
        let cases: &[(UiOrigin, &str)] = &[
            (UiOrigin::Lock, r#"{"cmd":"drag-window"}"#),
            (UiOrigin::Lock, r#"{"cmd":"minimize-window"}"#),
            (UiOrigin::Lock, r#"{"cmd":"toggle-maximize-window"}"#),
            (UiOrigin::Lock, r#"{"cmd":"quit"}"#),
            (UiOrigin::Lock, r#"{"cmd":"create-vault","password":"secret123"}"#),
            (UiOrigin::Lock, r#"{"cmd":"unlock-vault","password":"secret123"}"#),
            (UiOrigin::Lock, r#"{"cmd":"reset-vault"}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"new-tab"}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"close-tab","id":3}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"select-tab","id":3}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"move-tab","id":3,"to":0}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"navigate-input","input":"https://example.com"}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"toggle-panel","section":"logins"}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"open-site-info","x":120}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"open-shield-popover","x":400}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"open-container-menu","x":250}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"open-gamepad-popover","x":350}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"download-decision","id":5,"allow":true}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"find-query","q":"crow","dir":"next"}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"close-find"}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"toggle-pip"}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"show-update-panel"}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"dismiss-update-bar"}"#),
            (UiOrigin::Toolbar, r#"{"cmd":"download-update"}"#),
            (UiOrigin::Panel, r#"{"cmd":"open-url","url":"https://example.com","new_tab":true}"#),
            (UiOrigin::Panel, r#"{"cmd":"switch-panel-section","section":"history"}"#),
            (UiOrigin::Panel, r#"{"cmd":"close-panel"}"#),
            (UiOrigin::Panel, r#"{"cmd":"set-setting","key":"theme","value":"dark"}"#),
            (UiOrigin::Panel, r#"{"cmd":"set-language","code":"sk"}"#),
            (UiOrigin::Panel, r#"{"cmd":"get-default-browser-status"}"#),
            (UiOrigin::Panel, r#"{"cmd":"set-as-default-browser"}"#),
            (UiOrigin::Panel, r#"{"cmd":"toggle-adblock-site","host":"example.com"}"#),
            (UiOrigin::Panel, r#"{"cmd":"update-adblock-lists"}"#),
            (UiOrigin::Panel, r#"{"cmd":"delete-bookmark","url":"https://example.com"}"#),
            (UiOrigin::Panel, r#"{"cmd":"delete-history-item","time":12345}"#),
            (UiOrigin::Panel, r#"{"cmd":"clear-data","target":"cookies"}"#),
            (UiOrigin::Panel, r#"{"cmd":"reveal-downloaded-file","path":"/tmp/a.txt"}"#),
            (UiOrigin::Panel, r#"{"cmd":"get-vault-sessions"}"#),
            (UiOrigin::Panel, r#"{"cmd":"revoke-vault-session","site":"example.com"}"#),
            (UiOrigin::Panel, r#"{"cmd":"change-password","old":"oldpass123","new":"newpass123"}"#),
            (UiOrigin::Panel, r#"{"cmd":"lock-vault"}"#),
            (UiOrigin::Panel, r#"{"cmd":"check-updates"}"#),
            (UiOrigin::Panel, r#"{"cmd":"download-update"}"#),
            (UiOrigin::SiteInfo, r#"{"cmd":"clear-site-cookies"}"#),
            (UiOrigin::SiteInfo, r#"{"cmd":"toggle-adblock-site","host":"example.com"}"#),
            (UiOrigin::SiteInfo, r#"{"cmd":"open-settings-from-popover"}"#),
            (UiOrigin::SiteInfo, r#"{"cmd":"resize-popover","height":320}"#),
            (UiOrigin::SiteInfo, r#"{"cmd":"close-popover"}"#),
            (UiOrigin::Shield, r#"{"cmd":"toggle-adblock-global"}"#),
            (UiOrigin::Shield, r#"{"cmd":"toggle-adblock-site","host":"example.com"}"#),
            (UiOrigin::Shield, r#"{"cmd":"toggle-site-gamepad","host":"example.com"}"#),
            (UiOrigin::Shield, r#"{"cmd":"toggle-site-webgl","host":"example.com"}"#),
            (UiOrigin::Shield, r#"{"cmd":"open-settings-from-popover"}"#),
            (UiOrigin::Shield, r#"{"cmd":"resize-popover","height":290}"#),
            (UiOrigin::Shield, r#"{"cmd":"close-popover"}"#),
            (UiOrigin::Containers, r#"{"cmd":"new-tab","container":"work"}"#),
            (UiOrigin::Containers, r#"{"cmd":"resize-popover","height":240}"#),
            (UiOrigin::Containers, r#"{"cmd":"close-popover"}"#),
            (UiOrigin::GamepadInfo, r#"{"cmd":"open-gamepad-diagnostics"}"#),
            (UiOrigin::GamepadInfo, r#"{"cmd":"open-settings-from-popover"}"#),
            (UiOrigin::GamepadInfo, r#"{"cmd":"resize-popover","height":260}"#),
            (UiOrigin::GamepadInfo, r#"{"cmd":"close-popover"}"#),
        ];
        for (origin, raw) in cases {
            let cmd: AppCommand = serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("failed to parse {raw}: {e}"));
            assert!(origin.allows(&cmd), "{origin:?} should allow {cmd:?}");
        }
        assert_eq!(Container::parse("work"), Some(Container::Work));
    }

    #[test]
    fn save_follow_up_precedence() {
        assert_eq!(SaveFollowUp::Nothing.stronger(SaveFollowUp::Lock), SaveFollowUp::Lock);
        assert_eq!(SaveFollowUp::Lock.stronger(SaveFollowUp::Quit), SaveFollowUp::Quit);
        assert_eq!(SaveFollowUp::Quit.stronger(SaveFollowUp::Lock), SaveFollowUp::Quit);
    }
}
