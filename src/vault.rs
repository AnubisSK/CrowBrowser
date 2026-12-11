//! Encrypted on-disk store (Argon2id 64 MiB -> XChaCha20-Poly1305) and isolated helper subprocess.
//!
//! Layout: `MAGIC | salt(16) | nonce(24) | ciphertext+tag`. Header is authenticated as AAD.
//!
//! ## Process & Memory Isolation (v0.3)
//! Neither `app.rs` nor `state.rs` ever holds `Vault`, the master key, or decrypted `VaultData`
//! (cookies, history, bookmarks, downloads). All decryption, encryption, and key rotation run inside
//! an on-demand child process (`crow-browser --vault-helper`) launched only when the user unlocks
//! or creates a vault and terminated immediately on lock or quit (0 B RAM while locked).
//!
//! Before starting its stdin/stdout IPC loop, the helper closes all inherited file descriptors
//! other than `stdin`/`stdout`/`stderr` (Linux `/proc/self/fd`, macOS `/dev/fd`, with `sysconf`
//! fallback) and disables core dumps (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`). Every
//! length-prefixed JSON frame buffer is wrapped in `Zeroizing<Vec<u8>>` and wiped immediately.

use crate::{
    protocol::{ClearTarget, SecretString, UiOrigin},
    settings::{Settings, data_dir},
    state::{host_of, is_login_cookie, site_of},
};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    Key, XChaCha20Poly1305, XNonce,
    aead::{Aead, AeadCore, KeyInit, OsRng, Payload, rand_core::RngCore},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, BufReader, BufWriter, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use zeroize::{Zeroize, Zeroizing};

const MAGIC: &[u8; 6] = b"CROWV1";
const HEADER: usize = 6 + 16;
const NONCE: usize = 24;
const MAX_HISTORY: usize = 20_000;
const MAX_DOWNLOADS: usize = 500;
/// Hard ceiling on a single helper IPC frame (64 MiB).
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// CLI flag used to start the isolated vault helper subprocess.
pub const HELPER_ARG: &str = "--vault-helper";

#[derive(Serialize, Deserialize, Clone)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub time: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Download {
    pub url: String,
    pub path: String,
    pub state: String, // "active" | "done" | "failed"
    pub time: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct CookieRec {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: Option<String>,
    pub expires: Option<f64>,
}

// Decrypted vault contents are wiped from RAM when dropped (lock, replacement, trimming), not
// just released to the allocator: browsing data per entry, session tokens per cookie.

impl Drop for HistoryEntry {
    fn drop(&mut self) {
        self.url.zeroize();
        self.title.zeroize();
    }
}

impl Drop for Bookmark {
    fn drop(&mut self) {
        self.url.zeroize();
        self.title.zeroize();
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        self.url.zeroize();
        self.path.zeroize();
    }
}

/// Open-tab URLs of the saved session; wiped on drop like the rest of the vault contents.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(transparent)]
struct Urls(Vec<String>);

impl Drop for Urls {
    fn drop(&mut self) {
        self.0.iter_mut().for_each(Zeroize::zeroize);
    }
}

impl std::ops::Deref for Urls {
    type Target = Vec<String>;
    fn deref(&self) -> &Vec<String> {
        &self.0
    }
}

impl std::ops::DerefMut for Urls {
    fn deref_mut(&mut self) -> &mut Vec<String> {
        &mut self.0
    }
}

/// Session tokens live in `name`/`value`: wiped whenever a cookie list is replaced or dropped
/// (after export, import into WebKit, deletion or locking).
impl Drop for CookieRec {
    fn drop(&mut self) {
        self.name.zeroize();
        self.value.zeroize();
        self.domain.zeroize();
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct VaultData {
    history: Vec<HistoryEntry>,
    bookmarks: Vec<Bookmark>,
    downloads: Vec<Download>,
    cookies: Vec<CookieRec>,
    session: Urls,
    active: usize,
    settings: Option<Settings>,
    /// Lifetime count of loads blocked by the ad blocker.
    blocked_total: u64,
}

struct Vault {
    salt: [u8; 16],
    key: Zeroizing<[u8; 32]>,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn path() -> PathBuf {
    data_dir().join("vault.bin")
}

pub fn exists() -> bool {
    path().exists()
}

fn derive(password: &str, salt: &[u8]) -> Zeroizing<[u8; 32]> {
    let params = Params::new(64 * 1024, 3, 1, Some(32)).expect("argon2 params");
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, key.as_mut())
        .expect("argon2");
    key
}

impl Vault {
    fn create(password: &str) -> Self {
        let mut salt = [0u8; 16];
        OsRng.fill_bytes(&mut salt);
        Self {
            key: derive(password, &salt),
            salt,
        }
    }

    fn unlock(password: &str) -> Result<(Self, VaultData), &'static str> {
        let bytes = fs::read(path()).map_err(|_| "vault_unreadable")?;
        if bytes.len() < HEADER + NONCE + 16 || &bytes[..6] != MAGIC {
            return Err("vault_corrupt");
        }
        let salt: [u8; 16] = bytes[6..HEADER].try_into().unwrap();
        let key = derive(password, &salt);
        let plain = XChaCha20Poly1305::new(Key::from_slice(&*key))
            .decrypt(
                XNonce::from_slice(&bytes[HEADER..HEADER + NONCE]),
                Payload {
                    msg: &bytes[HEADER + NONCE..],
                    aad: &bytes[..HEADER],
                },
            )
            .map_err(|_| "wrong_password")?;
        let plain = Zeroizing::new(plain);
        let data = serde_json::from_slice(&plain).map_err(|_| "vault_corrupt")?;
        Ok((Self { salt, key }, data))
    }

    /// Password change as one transaction: fresh random salt (`OsRng`) and Argon2id key, `data`
    /// encrypted with it and persisted via `.vault.tmp` + `sync_all` + rename (`save`). Only after
    /// that succeeds does `self` switch to the new key (the old one is zeroized on drop); on any
    /// error the vault on disk and in memory both stay on the old password.
    fn rotate_key(&mut self, new_password: &str, data: &VaultData) -> io::Result<()> {
        let next = Self::create(new_password);
        next.save(data)?;
        *self = next;
        Ok(())
    }

    fn verify(&self, password: &str) -> bool {
        *derive(password, &self.salt) == *self.key
    }

    fn save(&self, data: &VaultData) -> io::Result<()> {
        let plain = Zeroizing::new(serde_json::to_vec(data)?);
        let mut out = Vec::with_capacity(HEADER + NONCE + plain.len() + 16);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.salt);
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let ct = XChaCha20Poly1305::new(Key::from_slice(&*self.key))
            .encrypt(
                &nonce,
                Payload {
                    msg: &plain,
                    aad: &out[..HEADER],
                },
            )
            .map_err(|_| io::Error::other("encrypt"))?;
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);

        // Transactional: full write + fsync to .vault.tmp, then atomic rename over vault.bin.
        // On any error the previous vault.bin stays intact.
        let dir = data_dir();
        fs::create_dir_all(&dir)?;
        let tmp = dir.join(".vault.tmp");
        let res = (|| {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&out)?;
            f.sync_all()?;
            fs::rename(&tmp, path())?;
            // Persist the rename itself.
            fs::File::open(&dir)?.sync_all()
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    fn destroy() {
        let _ = fs::remove_file(path());
    }
}

// ============================================================================
// Origin-Verified Access Permits
// ============================================================================

/// Privilege level required for a vault operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultAccess {
    /// Unlock, create, or destroy the vault on disk (`UiOrigin::Lock` only).
    Unlock,
    /// Password rotation, clearing data, revoking login sessions (`UiOrigin::Panel` only).
    Manage,
    /// Session persistence, history/bookmark/download updates, panel read, lock, panic wipe
    /// (trusted internal UI origins only; web pages and `defuser.js` have no `UiOrigin`).
    Session,
}

/// Unforgeable proof that a vault call was authorized from an allowed `UiOrigin`.
#[derive(Debug, Clone, Copy)]
pub struct VaultPermit(VaultAccess);

impl VaultPermit {
    pub fn authorize(origin: UiOrigin, access: VaultAccess) -> Option<Self> {
        let allowed = match access {
            VaultAccess::Unlock => origin == UiOrigin::Lock,
            VaultAccess::Manage => origin == UiOrigin::Panel,
            VaultAccess::Session => matches!(
                origin,
                UiOrigin::SystemMenu
                    | UiOrigin::Toolbar
                    | UiOrigin::Panel
                    | UiOrigin::SiteInfo
                    | UiOrigin::Shield
                    | UiOrigin::Lock
            ),
        };
        allowed.then_some(Self(access))
    }

    fn requires(self, needed: VaultAccess) -> bool {
        self.0 == needed
    }
}

// ============================================================================
// Helper Subprocess Protocol & Payloads
// ============================================================================

/// Transient data returned once when unlocking or creating a vault.
/// `cookies` are immediately handed to WebKit and dropped (zeroized).
#[derive(Serialize, Deserialize)]
pub struct UnlockPayload {
    pub settings: Settings,
    pub legacy_migrated: bool,
    pub session: Vec<String>,
    pub active: usize,
    pub cookies: Vec<CookieRec>,
    pub bookmarked_urls: Vec<String>,
    pub login_sites: Vec<String>,
    pub active_downloads: usize,
    pub blocked_total: u64,
}

impl Drop for UnlockPayload {
    fn drop(&mut self) {
        self.session.iter_mut().for_each(Zeroize::zeroize);
        self.bookmarked_urls.iter_mut().for_each(Zeroize::zeroize);
        self.login_sites.iter_mut().for_each(Zeroize::zeroize);
    }
}

/// On-demand snapshot for rendering `panel.html`, dropped immediately after JSON serialization.
#[derive(Serialize, Deserialize)]
pub struct PanelSnapshot {
    pub history: Vec<HistoryEntry>,
    pub bookmarks: Vec<Bookmark>,
    pub downloads: Vec<Download>,
}

#[derive(Serialize, Deserialize)]
enum HelperRequest {
    Create {
        password: SecretString,
    },
    Unlock {
        password: SecretString,
    },
    SaveState {
        settings: Settings,
        session: Vec<String>,
        active: usize,
        cookies: Option<Vec<CookieRec>>,
        cookies_ok: bool,
        blocked_total: u64,
    },
    RotateKey {
        old: SecretString,
        new: SecretString,
        settings: Settings,
        session: Vec<String>,
        active: usize,
        blocked_total: u64,
    },
    GetPanelData,
    GetHistorySiteTimes,
    RecordHistory {
        url: String,
        title: String,
        time: u64,
    },
    UpdateLastHistoryTitle {
        url: String,
        title: String,
    },
    ToggleBookmark {
        url: String,
        title: String,
    },
    DeleteBookmark {
        url: String,
    },
    DeleteHistoryItem {
        time: u64,
    },
    RecordDownload {
        url: String,
        path: String,
        time: u64,
    },
    FinishDownload {
        url: String,
        ok: bool,
    },
    HasCompletedDownload {
        path: String,
    },
    ClearData {
        target: ClearTarget,
    },
    RevokeSiteCookies {
        site: String,
        live_cookies: Vec<CookieRec>,
        cookies_ok: bool,
        settings: Settings,
        session: Vec<String>,
        active: usize,
        blocked_total: u64,
    },
    PanicWipe {
        settings: Settings,
        blocked_total: u64,
    },
    Lock {
        settings: Settings,
        session: Vec<String>,
        active: usize,
        cookies: Option<Vec<CookieRec>>,
        cookies_ok: bool,
        blocked_total: u64,
    },
}

#[derive(Serialize, Deserialize)]
enum HelperResponse {
    Unlocked(UnlockPayload),
    Saved {
        login_sites: Vec<String>,
    },
    PanelData(PanelSnapshot),
    HistorySiteTimes(HashMap<String, u64>),
    Bool(bool),
    Count(usize),
    FinishedDownload {
        path: Option<String>,
        active_downloads: usize,
    },
    Revoked {
        gone: Vec<CookieRec>,
        login_sites: Vec<String>,
    },
    Ok,
    Err(String),
}

fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let plain = Zeroizing::new(serde_json::to_vec(msg)?);
    if plain.len() > MAX_FRAME_BYTES {
        return Err(io::Error::other("vault IPC frame exceeds limit"));
    }
    let len = u32::try_from(plain.len()).map_err(|_| io::Error::other("frame too large"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&plain)?;
    w.flush()
}

fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R) -> io::Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut len_buf[got..])? {
            0 if got == 0 => return Ok(None), // clean EOF between messages
            0 => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated frame length")),
            n => got += n,
        }
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "vault IPC frame too large"));
    }
    let mut buf = Zeroizing::new(vec![0u8; len]);
    r.read_exact(&mut buf)?;
    let val = serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

fn login_sites_of(cookies: &[CookieRec]) -> Vec<String> {
    let mut sites = HashSet::new();
    for c in cookies {
        if is_login_cookie(c) {
            let site = site_of(&c.domain);
            if !site.is_empty() {
                sites.insert(site);
            }
        }
    }
    sites.into_iter().collect()
}

fn apply_state_update(
    data: &mut VaultData,
    settings: Settings,
    session: Vec<String>,
    active: usize,
    cookies: Option<Vec<CookieRec>>,
    cookies_ok: bool,
    blocked_total: u64,
) {
    data.session = Urls(session);
    data.active = active;
    data.settings = Some(settings);
    data.blocked_total = blocked_total;
    if let Some(mut incoming) = cookies {
        if cookies_ok {
            data.cookies = incoming;
        } else {
            let missing: Vec<CookieRec> = data
                .cookies
                .drain(..)
                .filter(|o| {
                    !incoming
                        .iter()
                        .any(|c| c.name == o.name && c.domain == o.domain && c.path == o.path)
                })
                .collect();
            incoming.extend(missing);
            data.cookies = incoming;
        }
    }
}

fn build_unlock_payload(data: &mut VaultData) -> UnlockPayload {
    let legacy_migrated = data.settings.is_none();
    let settings = data
        .settings
        .take()
        .or_else(Settings::take_legacy)
        .unwrap_or_default();
    data.settings = Some(settings.clone());
    UnlockPayload {
        settings,
        legacy_migrated,
        session: data.session.to_vec(),
        active: data.active,
        cookies: data.cookies.clone(),
        bookmarked_urls: data.bookmarks.iter().map(|b| b.url.clone()).collect(),
        login_sites: login_sites_of(&data.cookies),
        active_downloads: data.downloads.iter().filter(|d| d.state == "active").count(),
        blocked_total: data.blocked_total,
    }
}

// ============================================================================
// Helper Subprocess Entrypoint & Hardening (Linux + macOS)
// ============================================================================

#[cfg(unix)]
#[repr(C)]
struct RLimit {
    rlim_cur: u64,
    rlim_max: u64,
}

#[cfg(unix)]
unsafe extern "C" {
    fn close(fd: std::ffi::c_int) -> std::ffi::c_int;
    fn sysconf(name: std::ffi::c_int) -> std::ffi::c_long;
    fn setrlimit(resource: std::ffi::c_int, rlim: *const RLimit) -> std::ffi::c_int;
    #[cfg(target_os = "linux")]
    fn prctl(
        option: std::ffi::c_int,
        arg2: std::ffi::c_ulong,
        arg3: std::ffi::c_ulong,
        arg4: std::ffi::c_ulong,
        arg5: std::ffi::c_ulong,
    ) -> std::ffi::c_int;
}

#[cfg(target_os = "linux")]
const SC_OPEN_MAX: std::ffi::c_int = 4;
#[cfg(target_os = "macos")]
const SC_OPEN_MAX: std::ffi::c_int = 5;
#[cfg(unix)]
const RLIMIT_CORE: std::ffi::c_int = 4;
#[cfg(target_os = "linux")]
const PR_SET_DUMPABLE: std::ffi::c_int = 4;

/// Enumerates open file descriptors `> 2` before dropping the directory handle so the caller
/// can safely close every inherited FD (GTK/X11/Wayland/AppKit sockets, pipes, etc.).
#[cfg(unix)]
fn list_inherited_fds() -> Option<Vec<i32>> {
    #[cfg(target_os = "linux")]
    const FD_DIR: &str = "/proc/self/fd";
    #[cfg(target_os = "macos")]
    const FD_DIR: &str = "/dev/fd";

    let entries = fs::read_dir(FD_DIR).ok()?;
    let mut fds = Vec::new();
    for entry in entries.flatten() {
        if let Ok(name) = entry.file_name().into_string()
            && let Ok(fd) = name.parse::<i32>()
            && fd > 2
        {
            fds.push(fd);
        }
    }
    // `entries` drops here before returning, closing the directory FD itself.
    Some(fds)
}

/// Closes all inherited file descriptors except `stdin` (0), `stdout` (1), and `stderr` (2).
#[cfg(unix)]
fn close_inherited_fds() {
    if let Some(fds) = list_inherited_fds() {
        for fd in fds {
            unsafe { close(fd) };
        }
        return;
    }
    let limit = unsafe { sysconf(SC_OPEN_MAX) };
    let max_fd = i32::try_from(limit.clamp(4096, 65_536)).unwrap_or(4096);
    for fd in 3..max_fd {
        unsafe { close(fd) };
    }
}

/// Hardens the helper process before any secret is read or decrypted:
/// 1. Closes all inherited FDs > 2 so no GUI/X11/Wayland/AppKit handles hang on browser exit.
/// 2. Disables core dumps (`RLIMIT_CORE = 0`) and Linux `PR_SET_DUMPABLE = 0`.
#[cfg(unix)]
fn harden_helper_process() {
    close_inherited_fds();
    let zero = RLimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe {
        setrlimit(RLIMIT_CORE, &zero);
        #[cfg(target_os = "linux")]
        prctl(PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

/// Entrypoint for `crow-browser --vault-helper`. Runs before any GUI/WebKit initialization.
pub fn run_helper() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(unix)]
    harden_helper_process();

    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_loop(BufReader::new(stdin.lock()), BufWriter::new(stdout.lock()))?;
    Ok(())
}

/// Synchronous request/response loop for the helper process (also directly testable in-process).
fn serve_loop<R: Read, W: Write>(mut reader: R, mut writer: W) -> io::Result<()> {
    let Some(first) = read_frame::<_, HelperRequest>(&mut reader)? else {
        return Ok(());
    };

    let (mut vault, mut data) = match first {
        HelperRequest::Unlock { password } => match Vault::unlock(password.as_str()) {
            Ok((v, mut d)) => {
                let payload = build_unlock_payload(&mut d);
                write_frame(&mut writer, &HelperResponse::Unlocked(payload))?;
                (v, d)
            }
            Err(e) => {
                write_frame(&mut writer, &HelperResponse::Err(e.to_string()))?;
                return Ok(());
            }
        },
        HelperRequest::Create { password } => {
            if password.as_str().chars().count() < 8 {
                write_frame(&mut writer, &HelperResponse::Err("pw_too_short".into()))?;
                return Ok(());
            }
            let v = Vault::create(password.as_str());
            let mut d = VaultData::default();
            if v.save(&d).is_err() {
                write_frame(&mut writer, &HelperResponse::Err("vault_save_failed".into()))?;
                return Ok(());
            }
            let payload = build_unlock_payload(&mut d);
            write_frame(&mut writer, &HelperResponse::Unlocked(payload))?;
            (v, d)
        }
        _ => {
            write_frame(&mut writer, &HelperResponse::Err("vault_locked".into()))?;
            return Ok(());
        }
    };

    while let Some(req) = read_frame::<_, HelperRequest>(&mut reader)? {
        match req {
            HelperRequest::SaveState {
                settings,
                session,
                active,
                cookies,
                cookies_ok,
                blocked_total,
            } => {
                apply_state_update(&mut data, settings, session, active, cookies, cookies_ok, blocked_total);
                match vault.save(&data) {
                    Ok(()) => {
                        let login_sites = login_sites_of(&data.cookies);
                        write_frame(&mut writer, &HelperResponse::Saved { login_sites })?;
                    }
                    Err(e) => {
                        eprintln!("vault save failed: {e}");
                        write_frame(&mut writer, &HelperResponse::Err("vault_save_failed".into()))?;
                    }
                }
            }
            HelperRequest::RotateKey {
                old,
                new,
                settings,
                session,
                active,
                blocked_total,
            } => {
                if !vault.verify(old.as_str()) {
                    write_frame(&mut writer, &HelperResponse::Err("pw_wrong_current".into()))?;
                } else if new.as_str().chars().count() < 8 {
                    write_frame(&mut writer, &HelperResponse::Err("new_pw_too_short".into()))?;
                } else {
                    data.session = Urls(session);
                    data.active = active;
                    data.settings = Some(settings);
                    data.blocked_total = blocked_total;
                    match vault.rotate_key(new.as_str(), &data) {
                        Ok(()) => write_frame(&mut writer, &HelperResponse::Ok)?,
                        Err(e) => {
                            eprintln!("password change: vault save failed: {e}");
                            write_frame(&mut writer, &HelperResponse::Err("pw_save_failed".into()))?;
                        }
                    }
                }
            }
            HelperRequest::GetPanelData => {
                let snap = PanelSnapshot {
                    history: data.history.iter().rev().take(3000).cloned().collect(),
                    bookmarks: data.bookmarks.clone(),
                    downloads: data.downloads.iter().rev().cloned().collect(),
                };
                write_frame(&mut writer, &HelperResponse::PanelData(snap))?;
            }
            HelperRequest::GetHistorySiteTimes => {
                let mut last: HashMap<String, u64> = HashMap::new();
                for e in &data.history {
                    let t = last.entry(site_of(&host_of(&e.url))).or_default();
                    *t = (*t).max(e.time);
                }
                write_frame(&mut writer, &HelperResponse::HistorySiteTimes(last))?;
            }
            HelperRequest::RecordHistory { url, title, time } => {
                let h = &mut data.history;
                if h.last().is_none_or(|e| e.url != url) {
                    h.push(HistoryEntry { url, title, time });
                    if h.len() > MAX_HISTORY {
                        h.drain(..h.len() - MAX_HISTORY);
                    }
                }
                write_frame(&mut writer, &HelperResponse::Ok)?;
            }
            HelperRequest::UpdateLastHistoryTitle { url, title } => {
                if let Some(e) = data.history.last_mut().filter(|e| e.url == url) {
                    e.title = title;
                }
                write_frame(&mut writer, &HelperResponse::Ok)?;
            }
            HelperRequest::ToggleBookmark { url, title } => {
                let added = if let Some(i) = data.bookmarks.iter().position(|b| b.url == url) {
                    data.bookmarks.remove(i);
                    false
                } else {
                    data.bookmarks.push(Bookmark { url, title });
                    true
                };
                write_frame(&mut writer, &HelperResponse::Bool(added))?;
            }
            HelperRequest::DeleteBookmark { url } => {
                data.bookmarks.retain(|b| b.url != url);
                write_frame(&mut writer, &HelperResponse::Ok)?;
            }
            HelperRequest::DeleteHistoryItem { time } => {
                data.history.retain(|e| e.time != time);
                write_frame(&mut writer, &HelperResponse::Ok)?;
            }
            HelperRequest::RecordDownload { url, path, time } => {
                data.downloads.push(Download {
                    url,
                    path,
                    state: "active".into(),
                    time,
                });
                while data.downloads.len() > MAX_DOWNLOADS {
                    let Some(i) = data.downloads.iter().position(|d| d.state != "active") else {
                        break;
                    };
                    data.downloads.remove(i);
                }
                let active_count = data.downloads.iter().filter(|d| d.state == "active").count();
                write_frame(&mut writer, &HelperResponse::Count(active_count))?;
            }
            HelperRequest::FinishDownload { url, ok } => {
                let matched_path = if let Some(d) = data
                    .downloads
                    .iter_mut()
                    .rev()
                    .find(|d| d.url == url && d.state == "active")
                {
                    d.state = if ok { "done" } else { "failed" }.into();
                    Some(d.path.clone())
                } else {
                    None
                };
                let active_downloads = data.downloads.iter().filter(|d| d.state == "active").count();
                write_frame(
                    &mut writer,
                    &HelperResponse::FinishedDownload {
                        path: matched_path,
                        active_downloads,
                    },
                )?;
            }
            HelperRequest::HasCompletedDownload { path } => {
                let found = data
                    .downloads
                    .iter()
                    .any(|d| d.path == path && d.state == "done");
                write_frame(&mut writer, &HelperResponse::Bool(found))?;
            }
            HelperRequest::ClearData { target } => {
                match target {
                    ClearTarget::History => data.history.clear(),
                    ClearTarget::Downloads => data.downloads.retain(|d| d.state == "active"),
                    ClearTarget::Cookies => data.cookies.clear(),
                }
                write_frame(&mut writer, &HelperResponse::Ok)?;
            }
            HelperRequest::RevokeSiteCookies {
                site,
                live_cookies,
                cookies_ok,
                settings,
                session,
                active,
                blocked_total,
            } => {
                let (gone, keep): (Vec<_>, Vec<_>) = live_cookies
                    .into_iter()
                    .partition(|c| site_of(&c.domain) == site);
                if cookies_ok {
                    data.cookies = keep;
                } else {
                    data.cookies.retain(|c| site_of(&c.domain) != site);
                }
                data.session = Urls(session);
                data.active = active;
                data.settings = Some(settings);
                data.blocked_total = blocked_total;
                if let Err(e) = vault.save(&data) {
                    eprintln!("vault save failed during revoke: {e}");
                }
                let login_sites = login_sites_of(&data.cookies);
                write_frame(&mut writer, &HelperResponse::Revoked { gone, login_sites })?;
            }
            HelperRequest::PanicWipe {
                settings,
                blocked_total,
            } => {
                data.session.iter_mut().for_each(Zeroize::zeroize);
                data.session.clear();
                data.active = 0;
                data.cookies.clear();
                data.downloads.clear();
                data.settings = Some(settings);
                data.blocked_total = blocked_total;
                write_frame(&mut writer, &HelperResponse::Ok)?;
            }
            HelperRequest::Lock {
                settings,
                session,
                active,
                cookies,
                cookies_ok,
                blocked_total,
            } => {
                apply_state_update(&mut data, settings, session, active, cookies, cookies_ok, blocked_total);
                if let Err(e) = vault.save(&data) {
                    eprintln!("vault save failed on lock: {e}");
                }
                let _ = write_frame(&mut writer, &HelperResponse::Ok);
                break; // drops & zeroizes `vault` and `data`, exiting helper immediately
            }
            HelperRequest::Create { .. } | HelperRequest::Unlock { .. } => {
                write_frame(&mut writer, &HelperResponse::Err("already_unlocked".into()))?;
            }
        }
    }
    Ok(())
}

// ============================================================================
// Main-Process Client (`VaultClient`)
// ============================================================================

/// Handle to the isolated `--vault-helper` subprocess. Held ONLY by `StateManager` while unlocked.
pub struct VaultClient {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
}

fn map_error_key(err: &str) -> &'static str {
    match err {
        "wrong_password" => "wrong_password",
        "vault_unreadable" => "vault_unreadable",
        "vault_corrupt" => "vault_corrupt",
        "pw_too_short" => "pw_too_short",
        "pw_wrong_current" => "pw_wrong_current",
        "new_pw_too_short" => "new_pw_too_short",
        "pw_save_failed" => "pw_save_failed",
        _ => "vault_save_failed",
    }
}

impl VaultClient {
    fn spawn() -> io::Result<Self> {
        let exe = std::env::current_exe()?;
        let mut child = Command::new(exe)
            .arg(HELPER_ARG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| io::Error::other("missing helper stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| io::Error::other("missing helper stdout"))?;
        Ok(Self {
            child,
            stdin: Some(BufWriter::new(stdin)),
            stdout: BufReader::new(stdout),
        })
    }

    fn call(&mut self, req: &HelperRequest) -> io::Result<HelperResponse> {
        let stdin = self.stdin.as_mut().ok_or_else(|| io::Error::other("helper closed"))?;
        write_frame(stdin, req)?;
        read_frame(&mut self.stdout)?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "helper exited"))
    }

    pub fn spawn_and_unlock(
        permit: VaultPermit,
        password: SecretString,
    ) -> Result<(Self, UnlockPayload), &'static str> {
        if !permit.requires(VaultAccess::Unlock) {
            return Err("vault_unreadable");
        }
        let mut client = Self::spawn().map_err(|_| "vault_unreadable")?;
        match client.call(&HelperRequest::Unlock { password }) {
            Ok(HelperResponse::Unlocked(payload)) => Ok((client, payload)),
            Ok(HelperResponse::Err(e)) => Err(map_error_key(&e)),
            _ => Err("vault_unreadable"),
        }
    }

    pub fn spawn_and_create(
        permit: VaultPermit,
        password: SecretString,
    ) -> Result<(Self, UnlockPayload), &'static str> {
        if !permit.requires(VaultAccess::Unlock) {
            return Err("vault_save_failed");
        }
        if password.as_str().chars().count() < 8 {
            return Err("pw_too_short");
        }
        let mut client = Self::spawn().map_err(|_| "vault_save_failed")?;
        match client.call(&HelperRequest::Create { password }) {
            Ok(HelperResponse::Unlocked(payload)) => Ok((client, payload)),
            Ok(HelperResponse::Err(e)) => Err(map_error_key(&e)),
            _ => Err("vault_save_failed"),
        }
    }

    pub fn destroy_on_disk(permit: VaultPermit) {
        if permit.requires(VaultAccess::Unlock) {
            Vault::destroy();
        }
    }

    pub fn save_state(
        &mut self,
        permit: VaultPermit,
        settings: &Settings,
        session: Vec<String>,
        active: usize,
        cookies: Option<Vec<CookieRec>>,
        cookies_ok: bool,
        blocked_total: u64,
    ) -> Option<Vec<String>> {
        if !permit.requires(VaultAccess::Session) {
            return None;
        }
        match self.call(&HelperRequest::SaveState {
            settings: settings.clone(),
            session,
            active,
            cookies,
            cookies_ok,
            blocked_total,
        }) {
            Ok(HelperResponse::Saved { login_sites }) => Some(login_sites),
            _ => None,
        }
    }

    pub fn rotate_key(
        &mut self,
        permit: VaultPermit,
        old: SecretString,
        new: SecretString,
        settings: &Settings,
        session: Vec<String>,
        active: usize,
        blocked_total: u64,
    ) -> (bool, &'static str) {
        if !permit.requires(VaultAccess::Manage) {
            return (false, "pw_save_failed");
        }
        match self.call(&HelperRequest::RotateKey {
            old,
            new,
            settings: settings.clone(),
            session,
            active,
            blocked_total,
        }) {
            Ok(HelperResponse::Ok) => (true, "pw_changed"),
            Ok(HelperResponse::Err(e)) => (false, map_error_key(&e)),
            _ => (false, "pw_save_failed"),
        }
    }

    pub fn panel_data(&mut self, permit: VaultPermit) -> Option<PanelSnapshot> {
        if !permit.requires(VaultAccess::Session) {
            return None;
        }
        match self.call(&HelperRequest::GetPanelData) {
            Ok(HelperResponse::PanelData(snap)) => Some(snap),
            _ => None,
        }
    }

    pub fn history_site_times(&mut self, permit: VaultPermit) -> HashMap<String, u64> {
        if !permit.requires(VaultAccess::Session) {
            return HashMap::new();
        }
        match self.call(&HelperRequest::GetHistorySiteTimes) {
            Ok(HelperResponse::HistorySiteTimes(m)) => m,
            _ => HashMap::new(),
        }
    }

    pub fn record_history(&mut self, permit: VaultPermit, url: String, title: String) {
        if !permit.requires(VaultAccess::Session) {
            return;
        }
        let _ = self.call(&HelperRequest::RecordHistory {
            url,
            title,
            time: now_ms(),
        });
    }

    pub fn update_last_history_title(&mut self, permit: VaultPermit, url: String, title: String) {
        if !permit.requires(VaultAccess::Session) {
            return;
        }
        let _ = self.call(&HelperRequest::UpdateLastHistoryTitle { url, title });
    }

    pub fn toggle_bookmark(&mut self, permit: VaultPermit, url: String, title: String) -> Option<bool> {
        if !permit.requires(VaultAccess::Session) {
            return None;
        }
        match self.call(&HelperRequest::ToggleBookmark { url, title }) {
            Ok(HelperResponse::Bool(added)) => Some(added),
            _ => None,
        }
    }

    pub fn delete_bookmark(&mut self, permit: VaultPermit, url: String) {
        if !permit.requires(VaultAccess::Session) {
            return;
        }
        let _ = self.call(&HelperRequest::DeleteBookmark { url });
    }

    pub fn delete_history_item(&mut self, permit: VaultPermit, time: u64) {
        if !permit.requires(VaultAccess::Session) {
            return;
        }
        let _ = self.call(&HelperRequest::DeleteHistoryItem { time });
    }

    pub fn record_download(&mut self, permit: VaultPermit, url: String, path: String) -> Option<usize> {
        if !permit.requires(VaultAccess::Session) {
            return None;
        }
        match self.call(&HelperRequest::RecordDownload {
            url,
            path,
            time: now_ms(),
        }) {
            Ok(HelperResponse::Count(n)) => Some(n),
            _ => None,
        }
    }

    pub fn finish_download(
        &mut self,
        permit: VaultPermit,
        url: String,
        ok: bool,
    ) -> Option<(Option<String>, usize)> {
        if !permit.requires(VaultAccess::Session) {
            return None;
        }
        match self.call(&HelperRequest::FinishDownload { url, ok }) {
            Ok(HelperResponse::FinishedDownload {
                path,
                active_downloads,
            }) => Some((path, active_downloads)),
            _ => None,
        }
    }

    pub fn has_completed_download(&mut self, permit: VaultPermit, path: String) -> bool {
        if !permit.requires(VaultAccess::Session) {
            return false;
        }
        matches!(
            self.call(&HelperRequest::HasCompletedDownload { path }),
            Ok(HelperResponse::Bool(true))
        )
    }

    pub fn clear_data(&mut self, permit: VaultPermit, target: ClearTarget) -> bool {
        if !permit.requires(VaultAccess::Manage) {
            return false;
        }
        matches!(self.call(&HelperRequest::ClearData { target }), Ok(HelperResponse::Ok))
    }

    pub fn revoke_site_cookies(
        &mut self,
        permit: VaultPermit,
        site: String,
        live_cookies: Vec<CookieRec>,
        cookies_ok: bool,
        settings: &Settings,
        session: Vec<String>,
        active: usize,
        blocked_total: u64,
    ) -> Option<(Vec<CookieRec>, Vec<String>)> {
        if !permit.requires(VaultAccess::Manage) {
            return None;
        }
        match self.call(&HelperRequest::RevokeSiteCookies {
            site,
            live_cookies,
            cookies_ok,
            settings: settings.clone(),
            session,
            active,
            blocked_total,
        }) {
            Ok(HelperResponse::Revoked { gone, login_sites }) => Some((gone, login_sites)),
            _ => None,
        }
    }

    pub fn panic_wipe(&mut self, permit: VaultPermit, settings: &Settings, blocked_total: u64) {
        if !permit.requires(VaultAccess::Session) {
            return;
        }
        let _ = self.call(&HelperRequest::PanicWipe {
            settings: settings.clone(),
            blocked_total,
        });
    }

    /// Saves the vault, instructs the helper to zeroize its memory and exit, and reaps the child.
    pub fn lock_and_exit(
        mut self,
        permit: VaultPermit,
        settings: &Settings,
        session: Vec<String>,
        active: usize,
        cookies: Option<Vec<CookieRec>>,
        cookies_ok: bool,
        blocked_total: u64,
    ) {
        if permit.requires(VaultAccess::Session) {
            let _ = self.call(&HelperRequest::Lock {
                settings: settings.clone(),
                session,
                active,
                cookies,
                cookies_ok,
                blocked_total,
            });
        }
        // `Drop` closes stdin and reaps `self.child`.
    }
}

impl Drop for VaultClient {
    fn drop(&mut self) {
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::Mutex;

    /// All tests share the one vault file in the test data dir.
    static LOCK: Mutex<()> = Mutex::new(());

    fn sample() -> VaultData {
        let mut data = VaultData::default();
        data.bookmarks.push(Bookmark {
            url: "https://example.com".into(),
            title: "Example".into(),
        });
        data.session.push("https://example.org".into());
        data.blocked_total = 42;
        data
    }

    fn assert_sample(data: &VaultData) {
        assert_eq!(data.bookmarks.len(), 1);
        assert_eq!(data.bookmarks[0].url, "https://example.com");
        assert_eq!(data.bookmarks[0].title, "Example");
        assert_eq!(data.session.as_slice(), ["https://example.org"]);
        assert_eq!(data.blocked_total, 42);
    }

    #[test]
    fn roundtrip_with_correct_password() {
        let _g = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let v = Vault::create("correct horse");
        v.save(&sample()).unwrap();
        assert!(exists());
        let bytes = fs::read(path()).unwrap();
        assert_eq!(&bytes[..6], MAGIC);
        assert!(!bytes.windows(11).any(|w| w == b"example.com"), "plaintext leaked");
        let (v2, data) = Vault::unlock("correct horse").unwrap();
        assert_sample(&data);
        assert!(v2.verify("correct horse"));
        Vault::destroy();
    }

    #[test]
    fn wrong_password_fails() {
        let _g = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let v = Vault::create("right");
        v.save(&sample()).unwrap();
        assert!(!v.verify("wrong"));
        assert_eq!(Vault::unlock("wrong").err(), Some("wrong_password"));
        Vault::destroy();
    }

    #[test]
    fn rotate_key_reencrypts_under_new_password() {
        let _g = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut v = Vault::create("old");
        v.save(&sample()).unwrap();
        let old_salt = v.salt;
        v.rotate_key("new", &sample()).unwrap();
        assert_ne!(v.salt, old_salt);
        assert!(v.verify("new"));
        assert!(!v.verify("old"));
        assert!(!data_dir().join(".vault.tmp").exists());
        assert_eq!(Vault::unlock("old").err(), Some("wrong_password"));
        let (_, data) = Vault::unlock("new").unwrap();
        assert_sample(&data);
        Vault::destroy();
    }

    #[test]
    fn vault_permit_enforces_strict_origin_matrix() {
        assert!(VaultPermit::authorize(UiOrigin::Lock, VaultAccess::Unlock).is_some());
        assert!(VaultPermit::authorize(UiOrigin::Panel, VaultAccess::Unlock).is_none());
        assert!(VaultPermit::authorize(UiOrigin::Toolbar, VaultAccess::Unlock).is_none());
        assert!(VaultPermit::authorize(UiOrigin::Shield, VaultAccess::Unlock).is_none());

        assert!(VaultPermit::authorize(UiOrigin::Panel, VaultAccess::Manage).is_some());
        assert!(VaultPermit::authorize(UiOrigin::Toolbar, VaultAccess::Manage).is_none());
        assert!(VaultPermit::authorize(UiOrigin::Lock, VaultAccess::Manage).is_none());
        assert!(VaultPermit::authorize(UiOrigin::SiteInfo, VaultAccess::Manage).is_none());

        assert!(VaultPermit::authorize(UiOrigin::Toolbar, VaultAccess::Session).is_some());
        assert!(VaultPermit::authorize(UiOrigin::SystemMenu, VaultAccess::Session).is_some());
        assert!(VaultPermit::authorize(UiOrigin::Containers, VaultAccess::Session).is_none());
        assert!(VaultPermit::authorize(UiOrigin::GamepadInfo, VaultAccess::Session).is_none());
    }

    #[test]
    fn helper_serve_loop_handles_full_lifecycle() {
        let _g = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Vault::destroy();

        // Feed Create -> RecordHistory -> ToggleBookmark -> RotateKey -> GetPanelData -> Lock
        let mut input = Vec::new();
        write_frame(
            &mut input,
            &HelperRequest::Create {
                password: SecretString::new("initial-pass".into()),
            },
        )
        .unwrap();
        write_frame(
            &mut input,
            &HelperRequest::RecordHistory {
                url: "https://example.org".into(),
                title: "Example Org".into(),
                time: 1000,
            },
        )
        .unwrap();
        write_frame(
            &mut input,
            &HelperRequest::ToggleBookmark {
                url: "https://example.org".into(),
                title: "Example Org".into(),
            },
        )
        .unwrap();
        write_frame(
            &mut input,
            &HelperRequest::RotateKey {
                old: SecretString::new("initial-pass".into()),
                new: SecretString::new("rotated-pass".into()),
                settings: Settings::default(),
                session: vec!["https://example.org".into()],
                active: 0,
                blocked_total: 7,
            },
        )
        .unwrap();
        write_frame(&mut input, &HelperRequest::GetPanelData).unwrap();
        write_frame(
            &mut input,
            &HelperRequest::Lock {
                settings: Settings::default(),
                session: vec!["https://example.org".into()],
                active: 0,
                cookies: None,
                cookies_ok: false,
                blocked_total: 7,
            },
        )
        .unwrap();

        let mut output = Vec::new();
        serve_loop(Cursor::new(input), &mut output).unwrap();

        let mut out_cur = Cursor::new(output);
        assert!(matches!(
            read_frame::<_, HelperResponse>(&mut out_cur).unwrap(),
            Some(HelperResponse::Unlocked(_))
        ));
        assert!(matches!(
            read_frame::<_, HelperResponse>(&mut out_cur).unwrap(),
            Some(HelperResponse::Ok)
        ));
        assert!(matches!(
            read_frame::<_, HelperResponse>(&mut out_cur).unwrap(),
            Some(HelperResponse::Bool(true))
        ));
        assert!(matches!(
            read_frame::<_, HelperResponse>(&mut out_cur).unwrap(),
            Some(HelperResponse::Ok)
        ));
        match read_frame::<_, HelperResponse>(&mut out_cur).unwrap() {
            Some(HelperResponse::PanelData(snap)) => {
                assert_eq!(snap.history.len(), 1);
                assert_eq!(snap.bookmarks.len(), 1);
            }
            _ => panic!("expected PanelData response"),
        }
        assert!(matches!(
            read_frame::<_, HelperResponse>(&mut out_cur).unwrap(),
            Some(HelperResponse::Ok)
        ));

        // Verify disk vault is encrypted under rotated password and rejects old password.
        assert_eq!(Vault::unlock("initial-pass").err(), Some("wrong_password"));
        let (_, persisted) = Vault::unlock("rotated-pass").unwrap();
        assert_eq!(persisted.blocked_total, 7);
        assert_eq!(persisted.bookmarks.len(), 1);
        Vault::destroy();
    }

    #[cfg(unix)]
    #[test]
    fn list_inherited_fds_excludes_stdio_and_detects_extra_fd() {
        use std::os::fd::AsRawFd;
        let tmp = fs::File::open("/dev/null").unwrap();
        let raw = tmp.as_raw_fd();
        let fds = list_inherited_fds().expect("fd dir readable");
        assert!(fds.iter().all(|&fd| fd > 2));
        assert!(fds.contains(&raw));
        drop(tmp);
    }
}
