//! Direct WebKit glue (macOS): shared in-memory data store, cookie export/import, content blockers,
//! plus the small platform surface `app.rs` needs (view attach, theme, file actions).
//! Linux counterpart: `wk_gtk.rs` (same API).

use crate::{
    backend::{
        BackendError, TabViewSpec, UI_CSP_HEADER, UiViewSpec, WebViewBackend, is_allowed_tab_url,
        is_allowed_ui_url, prepare_ui_html,
    },
    download,
    protocol::{AppEvent, Container, TabId, TlsState, ViewId},
    vault::CookieRec,
};
use std::path::Path;
use tao::event_loop::EventLoopProxy;
use wry::{PageLoadEvent, RGBA, dpi};
use block2::RcBlock;
use objc2::{MainThreadMarker, rc::Retained, runtime::AnyObject};
use objc2_foundation::{
    NSArray, NSDate, NSError, NSHTTPCookie, NSHTTPCookieDomain, NSHTTPCookieExpires,
    NSHTTPCookieName, NSHTTPCookiePath, NSHTTPCookiePropertyKey, NSHTTPCookieSecure,
    NSHTTPCookieValue, NSMutableDictionary, NSString, ns_string,
};
#[allow(deprecated)]
use objc2_web_kit::WKProcessPool;
use objc2_web_kit::{
    WKContentRuleList, WKContentRuleListStore, WKContentWorld, WKUserContentController,
    WKUserScript, WKUserScriptInjectionTime, WKWebViewConfiguration, WKWebsiteDataStore,
};
use objc2::{
    encode::{Encoding, RefEncode},
    msg_send,
    runtime::{AnyClass, Bool, Imp, Sel},
    sel,
};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    ptr::NonNull,
    rc::Rc,
    sync::Arc,
};
use tao::window::{Theme, Window};
use wry::{
    NewWindowFeatures, NewWindowResponse, Rect, WebView, WebViewBuilder, WebViewBuilderExtMacos,
    WebViewExtMacOS,
};

type Store = Retained<WKWebsiteDataStore>;
/// Certificate failure callback: tab, refused URL, reasons.
type TlsHandler = dyn Fn(u32, String, Vec<&'static str>);
/// Web process crash callback: tab.
type CrashHandler = dyn Fn(u32);
/// Network failure callback: tab, URL, reason (`locales.json` key).
type NetHandler = dyn Fn(u32, String, &'static str);

struct Config(Retained<WKWebViewConfiguration>);

thread_local! {
    /// Compiled content-blocker lists by id (see `adblock::LISTS`).
    static RULES: RefCell<Vec<(&'static str, Retained<WKContentRuleList>)>> = const { RefCell::new(Vec::new()) };
    /// Loads blocked per tab since the last `take_blocked`.
    static BLOCKED: RefCell<HashMap<u32, u32>> = RefCell::new(HashMap::new());
    static ON_BLOCKED: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    static ON_TLS: RefCell<Option<Box<TlsHandler>>> = const { RefCell::new(None) };
    static ON_CRASH: RefCell<Option<Box<CrashHandler>>> = const { RefCell::new(None) };
    static ON_NET_ERROR: RefCell<Option<Box<NetHandler>>> = const { RefCell::new(None) };
    /// Blocked loads per domain since the last `take_blocked_hosts`.
    static BLOCKED_HOSTS: RefCell<HashMap<String, u32>> = RefCell::new(HashMap::new());
    /// URLs the user confirmed in the download prompt; consumed by the next download of that URL.
    static APPROVED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("main thread")
}

/// Nothing written to disk by WebKit; persistence goes through the encrypted vault.
fn new_store() -> Store {
    unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm()) }
}

/// Separate in-memory store of a container: every `nonPersistentDataStore` call is a new,
/// isolated one (own cookies, storage, cache), freed when its last view and owner drop it.
fn new_container_store() -> Store {
    new_store()
}

/// The store's last owner lets go of it (macOS frees it with its views).
fn drop_container_store(_store: &Store) {}

/// Native picture-in-picture for page videos (`PIP_JS`).
const PIP: bool = true;

/// Picture-in-picture is off in WKWebView by default; the private preference (guarded) turns on
/// the system's floating player for `<video>` (also MSE / blob streams).
#[cfg(target_os = "macos")]
fn pip_prefs(c: &WKWebViewConfiguration) {
    unsafe {
        let prefs: *mut AnyObject = msg_send![c, preferences];
        let Some(prefs) = prefs.as_ref() else { return };
        let ok: Bool = msg_send![prefs, respondsToSelector: sel!(_setAllowsPictureInPictureMediaPlayback:)];
        if ok.as_bool() {
            let _: () = msg_send![prefs, _setAllowsPictureInPictureMediaPlayback: true];
        }
    }
}

/// Media playback of tab views: AirPlay routing allowed (`allowsAirPlayForMediaPlayback`) and no
/// media type gated behind a user gesture (`WKAudiovisualMediaTypeNone` = 0), so a started video
/// can be sent to an AirPlay device. Both are WebKit's macOS defaults; set explicitly so a changed
/// default cannot silently disable them. Storage settings are untouched.
///
/// Element fullscreen (`requestFullscreen` / `webkitRequestFullscreen`, e.g. YouTube): public
/// `elementFullscreenEnabled` (macOS 12.3+), private `fullScreenEnabled` key before that. wry sets
/// it too; explicit here because tab configurations are built by Crow. WebKit then shows the
/// element in its own fullscreen window and puts the view back afterwards.
#[cfg(target_os = "macos")]
fn media_prefs(c: &WKWebViewConfiguration) {
    unsafe {
        let _: () = msg_send![c, setAllowsAirPlayForMediaPlayback: true];
        let _: () = msg_send![c, setMediaTypesRequiringUserActionForPlayback: 0usize];
        let prefs: *mut AnyObject = msg_send![c, preferences];
        let Some(prefs) = prefs.as_ref() else { return };
        let public: Bool = msg_send![prefs, respondsToSelector: sel!(setElementFullscreenEnabled:)];
        if public.as_bool() {
            let _: () = msg_send![prefs, setElementFullscreenEnabled: true];
        } else {
            let yes = objc2_foundation::NSNumber::new_bool(true);
            let _: () = msg_send![prefs, setValue: &*yes, forKey: ns_string!("fullScreenEnabled")];
        }
    }
}

/// Web storage of tab views: localStorage lives in memory in the non-persistent store
/// (IndexedDB and service workers have no switch and are on). WebKit's default; set explicitly
/// via the private `_localStorageEnabled` key (guarded) so a changed default cannot break sites
/// that hydrate from storage.
#[cfg(target_os = "macos")]
fn storage_prefs(c: &WKWebViewConfiguration) {
    unsafe {
        let prefs: *mut AnyObject = msg_send![c, preferences];
        let Some(prefs) = prefs.as_ref() else { return };
        let ok: Bool = msg_send![prefs, respondsToSelector: sel!(_setLocalStorageEnabled:)];
        if ok.as_bool() {
            let _: () = msg_send![prefs, _setLocalStorageEnabled: true];
        }
    }
}

/// Local files: a `file:` page may read neither other files nor other origins. WebKit's defaults;
/// set explicitly via the private keys (guarded; the public-looking setters do not exist) so a
/// changed default cannot open them up.
#[cfg(target_os = "macos")]
fn file_prefs(c: &WKWebViewConfiguration) {
    unsafe {
        let ok: Bool = msg_send![c, respondsToSelector: sel!(_setAllowUniversalAccessFromFileURLs:)];
        if ok.as_bool() {
            let _: () = msg_send![c, _setAllowUniversalAccessFromFileURLs: false];
        }
        let prefs: *mut AnyObject = msg_send![c, preferences];
        let Some(prefs) = prefs.as_ref() else { return };
        let ok: Bool = msg_send![prefs, respondsToSelector: sel!(_setAllowFileAccessFromFileURLs:)];
        if ok.as_bool() {
            let _: () = msg_send![prefs, _setAllowFileAccessFromFileURLs: false];
        }
    }
}

/// WebKit's Gamepad API off: pages get controllers from Crow's own bridge (`gamepad.rs`, page
/// shim in `defuser.js`), so WebKit never opens them. WKWebView enables it by default; the only
/// switch is the private feature list (`_features` / `_setEnabled:forFeature:`, guarded). There
/// is no `gamepadEnabled` preference key: KVC on it would throw. Without the SPI the page-side
/// shim still drops WebKit's gamepad events.
#[cfg(target_os = "macos")]
fn gamepad_prefs(c: &WKWebViewConfiguration) {
    unsafe {
        let Some(cls) = AnyClass::get(c"WKPreferences") else { return };
        let prefs: *mut AnyObject = msg_send![c, preferences];
        let Some(prefs) = prefs.as_ref() else { return };
        let list: Bool = msg_send![cls, respondsToSelector: sel!(_features)];
        let set: Bool = msg_send![prefs, respondsToSelector: sel!(_setEnabled:forFeature:)];
        if !list.as_bool() || !set.as_bool() {
            return;
        }
        let features: *mut NSArray<AnyObject> = msg_send![cls, _features];
        let Some(features) = features.as_ref() else { return };
        for f in features {
            let key: *mut NSString = msg_send![&*f, key];
            if key.as_ref().is_some_and(|k| k.to_string() == "GamepadsEnabled") {
                let _: () = msg_send![prefs, _setEnabled: false, forFeature: &*f];
            }
        }
    }
}

/// Built-in page `html` under the document address `base` (see `app::INTERNAL_BASE`).
fn load_internal(v: &WebView, html: &str, base: &str) {
    unsafe {
        let url = objc2_foundation::NSURL::URLWithString(&NSString::from_str(base));
        let _: *mut AnyObject = msg_send![&*v.webview(), loadHTMLString: &*NSString::from_str(html), baseURL: url.as_deref()];
    }
}

/// Runs `js` at document start in every frame of `v`, in Crow's isolated JS world (see
/// `eval_isolated`). Called before the view's first load.
fn add_isolated_script(v: &WebView, js: &str) {
    unsafe {
        let world = WKContentWorld::worldWithName(ns_string!("crow"), mtm());
        let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            mtm().alloc::<WKUserScript>(),
            &NSString::from_str(js),
            WKUserScriptInjectionTime::AtDocumentStart,
            false,
            &world,
        );
        v.webview().configuration().userContentController().addUserScript(&script);
    }
}


#[allow(deprecated)]
fn config(store: &Store, pool: &WKProcessPool, adblock: bool) -> Config {
    unsafe {
        let c = WKWebViewConfiguration::new(mtm());
        c.setWebsiteDataStore(store);
        c.setProcessPool(pool);
        if adblock {
            set_manager_rules(&c.userContentController(), true);
        }
        media_prefs(&c);
        storage_prefs(&c);
        file_prefs(&c);
        gamepad_prefs(&c);
        pip_prefs(&c);
        Config(c)
    }
}

/// window.open target: WebKit's own configuration keeps `window.opener` working.
fn popup_config(features: NewWindowFeatures) -> Config {
    let c = features.opener.target_configuration;
    media_prefs(&c);
    storage_prefs(&c);
    file_prefs(&c);
    gamepad_prefs(&c);
    Config(c)
}

/// Monterey's WebKit reports an old Safari version, so sites (e.g. Google) serve legacy layouts.
/// Native Safari identity only: a Chrome UA makes Google serve Blink-only layouts that break in WebKit.
/// `customUserAgent` covers the request header and `navigator.userAgent` alike.
#[cfg(target_os = "macos")]
const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";

/// Tab views (including adopted popups); the browser UI uses `ui_builder`.
/// `page_js`: the page-world shim (`adblock::defuser`), injected into every frame.
fn builder<'a>(config: Config, page_js: String) -> WebViewBuilder<'a> {
    WebViewBuilder::new()
        .with_webview_configuration(config.0)
        .with_user_agent(USER_AGENT)
        .with_initialization_script_for_main_only(page_js, false)
}

/// Browser UI (toolbar, panel, lock screen, popovers): its own non-persistent data store
/// (`incognito` = `nonPersistentDataStore`), so no UI cache or storage ever reaches the disk.
fn ui_builder<'a>() -> WebViewBuilder<'a> {
    WebViewBuilder::new().with_incognito(true)
}

fn attach(b: WebViewBuilder, rect: Rect, window: &Window) -> wry::Result<WebView> {
    b.with_bounds(rect).build_as_child(window)
}

/// Runs `js` in the main frame in Crow's own JS world: same DOM, but globals set there are
/// invisible to the page's scripts. `done` gets the result if it is a string, else "".
fn eval_isolated(v: &WebView, js: &str, done: impl FnOnce(String) + 'static) {
    let done = Cell::new(Some(done));
    let block = RcBlock::new(move |res: *mut AnyObject, _err: *mut NSError| {
        let s = unsafe { res.as_ref() }
            .and_then(|o| o.downcast_ref::<NSString>())
            .map(ToString::to_string)
            .unwrap_or_default();
        if let Some(f) = done.take() {
            f(s);
        }
    });
    unsafe {
        let world = WKContentWorld::worldWithName(ns_string!("crow"), mtm());
        v.webview().evaluateJavaScript_inFrame_inContentWorld_completionHandler(
            &NSString::from_str(js),
            None,
            &world,
            Some(&block),
        );
    }
}

/// Left mouse button is held right now. `drag_window` replays AppKit's current event; started
/// after the button was released, AppKit logs "Window move completed without beginning".
fn left_button_down() -> bool {
    let pressed: usize = unsafe { msg_send![objc2::class!(NSEvent), pressedMouseButtons] };
    pressed & 1 != 0
}

fn set_bounds(v: &WebView, rect: Rect) {
    let _ = v.set_bounds(rect);
}

fn popup_response(v: &WebView) -> NewWindowResponse {
    NewWindowResponse::Create { webview: Retained::into_super(v.webview()) }
}

fn set_rules(v: &WebView, on: bool) {
    set_manager_rules(&v.manager(), on);
}

fn set_manager_rules(manager: &WKUserContentController, on: bool) {
    unsafe {
        manager.removeAllContentRuleLists();
        if on {
            RULES.with(|r| {
                for (_, list) in &*r.borrow() {
                    manager.addContentRuleList(list);
                }
            });
        }
    }
}

fn store() -> Option<Retained<WKContentRuleListStore>> {
    unsafe { WKContentRuleListStore::defaultStore(mtm()) }
}

fn keep_rules(id: &'static str, list: Retained<WKContentRuleList>) {
    RULES.with(|r| {
        let mut r = r.borrow_mut();
        r.retain(|(i, _)| *i != id);
        r.push((id, list));
    });
}

/// Compiles rule list `id` (stored by WebKit, reused via `load_rules`).
/// Takes `json` by value to match the Linux backend, which hands it to GLib without copying.
#[allow(clippy::needless_pass_by_value)]
fn compile_rules(id: &'static str, json: String, done: impl Fn() + 'static) {
    let Some(store) = store() else { return };
    let block = RcBlock::new(move |list: *mut WKContentRuleList, err: *mut NSError| {
        if let Some(list) = unsafe { Retained::retain(list) } {
            keep_rules(id, list);
            done();
        } else if let Some(err) = unsafe { err.as_ref() } {
            eprintln!("adblock: {}", err.localizedDescription());
        }
    });
    unsafe {
        store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
            Some(&NSString::from_str(id)),
            Some(&NSString::from_str(&json)),
            Some(&block),
        );
    }
}

/// Loads the previously compiled list `id`; `fail` if WebKit no longer has it.
fn load_rules(id: &'static str, ok: impl Fn() + 'static, fail: impl Fn() + 'static) {
    let Some(store) = store() else { return };
    let block = RcBlock::new(move |list: *mut WKContentRuleList, _err: *mut NSError| {
        match unsafe { Retained::retain(list) } {
            Some(list) => {
                keep_rules(id, list);
                ok();
            }
            None => fail(),
        }
    });
    unsafe { store.lookUpContentRuleListForIdentifier_completionHandler(Some(&NSString::from_str(id)), Some(&block)) };
}

/// Disabled list: forgotten here and removed from WebKit's store.
fn drop_rules(id: &'static str) {
    RULES.with(|r| r.borrow_mut().retain(|(i, _)| *i != id));
    if let Some(store) = store() {
        unsafe { store.removeContentRuleListForIdentifier_completionHandler(Some(&NSString::from_str(id)), Some(&RcBlock::new(|_: *mut NSError| {}))) };
    }
}

/// Blocked loads are reported (and counted) on this platform.
const BLOCK_STATS: bool = true;

/// Called once per batch of blocked loads (collect them with `take_blocked`).
fn on_blocked(f: impl Fn() + 'static) {
    ON_BLOCKED.with(|o| *o.borrow_mut() = Some(Box::new(f)));
}

/// WebKit SPI (macOS 10.15.4+, `WKNavigationDelegatePrivate`): called for every content-blocker
/// action. Content blockers have no public reporting API.
fn rule_action_sel() -> Sel {
    sel!(_webView:contentRuleListWithIdentifier:performedAction:forURL:)
}

unsafe extern "C-unwind" fn rule_action(
    _this: *mut AnyObject,
    _cmd: Sel,
    web_view: *mut AnyObject,
    _id: *mut AnyObject,
    action: *mut AnyObject,
    url: *mut AnyObject,
) {
    let Some(action) = (unsafe { action.as_ref() }) else { return };
    let blocked = unsafe {
        let known: Bool = msg_send![action, respondsToSelector: sel!(blockedLoad)];
        known.as_bool() && msg_send![action, blockedLoad]
    };
    let (true, Some(tab)) = (blocked, tab_of(web_view)) else { return };
    let host: Option<String> = unsafe { url.as_ref() }.and_then(|u| {
        let h: *mut NSString = unsafe { msg_send![u, host] };
        unsafe { h.as_ref() }.map(|h| h.to_string().to_ascii_lowercase())
    });
    if let Some(host) = host.filter(|h| !h.is_empty()) {
        BLOCKED_HOSTS.with(|b| *b.borrow_mut().entry(host).or_default() += 1);
    }
    let first = BLOCKED.with(|b| {
        let mut b = b.borrow_mut();
        let first = b.is_empty();
        *b.entry(tab).or_default() += 1;
        first
    });
    if first {
        ON_BLOCKED.with(|f| {
            if let Some(f) = &*f.borrow() {
                f();
            }
        });
    }
}

/// Called when a navigation is refused because of the server certificate (tab, URL, reasons).
fn on_tls_error(f: impl Fn(u32, String, Vec<&'static str>) + 'static) {
    ON_TLS.with(|o| *o.borrow_mut() = Some(Box::new(f)));
}

/// NSURLErrorDomain TLS codes. wry answers no authentication challenge, so WebKit's default
/// trust evaluation rejects bad certificates; this only tells the user why the page did not load.
fn tls_reason(code: isize) -> Option<&'static str> {
    Some(match code {
        -1201 => "cert_err_bad_date",
        -1202 => "cert_err_untrusted",
        -1203 => "cert_err_unknown_ca",
        -1204 => "cert_err_not_activated",
        -1200 => "cert_err_tls_failed",
        -1205 | -1206 => "cert_err_client_cert",
        _ => return None,
    })
}

/// NSURLErrorDomain codes of a page that could not be reached (offline, DNS, refused, timeout).
/// Cancelled loads (-999) and downloads (WebKitErrorDomain) are not errors to show.
fn net_reason(code: isize) -> Option<&'static str> {
    Some(match code {
        -1009 | -1020 => "net_offline",
        -1003 | -1006 => "net_dns",
        -1004 => "net_refused",
        -1001 => "net_timeout",
        -1005 => "net_lost",
        -1000 | -1002 | -1008 | -1011 | -1017 | -1018 | -1019 => "net_generic",
        _ => return None,
    })
}

/// The main page of a tab could not be loaded (network): `f` gets tab, URL and reason.
fn on_net_error(f: impl Fn(u32, String, &'static str) + 'static) {
    ON_NET_ERROR.with(|o| *o.borrow_mut() = Some(Box::new(f)));
}

/// Web content process of a tab ended (crash, out of memory, WebGL hang): `f` gets the tab.
fn on_crash(f: impl Fn(u32) + 'static) {
    ON_CRASH.with(|o| *o.borrow_mut() = Some(Box::new(f)));
}

/// `webViewWebContentProcessDidTerminate:` (WKNavigationDelegate; wry does not implement it).
unsafe extern "C-unwind" fn web_process_terminated(_this: *mut AnyObject, _cmd: Sel, web_view: *mut AnyObject) {
    let Some(tab) = tab_of(web_view) else { return };
    ON_CRASH.with(|f| {
        if let Some(f) = &*f.borrow() {
            f(tab);
        }
    });
}

unsafe extern "C-unwind" fn nav_failed(
    _this: *mut AnyObject,
    _cmd: Sel,
    web_view: *mut AnyObject,
    _nav: *mut AnyObject,
    error: *mut AnyObject,
) {
    let Some(error) = (unsafe { error.as_ref() }) else { return };
    let (domain, code, url) = unsafe {
        let domain: *mut NSString = msg_send![error, domain];
        let code: isize = msg_send![error, code];
        let info: *mut AnyObject = msg_send![error, userInfo];
        let url: *mut AnyObject = match info.as_ref() {
            Some(info) => msg_send![info, objectForKey: ns_string!("NSErrorFailingURLStringKey")],
            None => std::ptr::null_mut(),
        };
        let url = url.cast::<NSString>().as_ref().map(std::string::ToString::to_string).unwrap_or_default();
        (domain.as_ref().map(std::string::ToString::to_string).unwrap_or_default(), code, url)
    };
    let (Some(tab), true) = (tab_of(web_view), domain == "NSURLErrorDomain") else { return };
    if let Some(reason) = tls_reason(code) {
        ON_TLS.with(|f| {
            if let Some(f) = &*f.borrow() {
                f(tab, url, vec![reason]);
            }
        });
    } else if let Some(reason) = net_reason(code) {
        ON_NET_ERROR.with(|f| {
            if let Some(f) = &*f.borrow() {
                f(tab, url, reason);
            }
        });
    }
}

/// Key of the tab id associated with a WKWebView (address of this static, never dereferenced).
static TAB_KEY: u8 = 0;

/// Tags the view itself with its tab id (associated object): the tag lives and dies with that
/// exact WKWebView, so a recycled address can never map callbacks to another tab (no ABA, no
/// global pointer map). Tab ids are monotonic and never reused.
fn set_tab(web_view: *mut AnyObject, tab: Option<u32>) {
    let value = tab.map(|t| NSString::from_str(&t.to_string()));
    let ptr = value.as_ref().map_or(std::ptr::null_mut(), |v| Retained::as_ptr(v) as *mut AnyObject);
    unsafe {
        objc2::ffi::objc_setAssociatedObject(
            web_view,
            (&raw const TAB_KEY).cast::<c_void>(),
            ptr,
            objc2::ffi::OBJC_ASSOCIATION_RETAIN_NONATOMIC,
        );
    };
}

fn tab_of(web_view: *mut AnyObject) -> Option<u32> {
    if web_view.is_null() {
        return None;
    }
    let v = unsafe { objc2::ffi::objc_getAssociatedObject(web_view, (&raw const TAB_KEY).cast::<c_void>()) };
    unsafe { v.cast::<NSString>().as_ref() }?.to_string().parse().ok()
}

/// Adds `imp` for `sel` to the delegate's class unless the class already implements it.
unsafe fn add_method(cls: &AnyClass, sel: Sel, imp: Imp, types: &std::ffi::CStr) {
    if cls.instance_method(sel).is_none() {
        unsafe { objc2::ffi::class_addMethod(std::ptr::from_ref::<AnyClass>(cls).cast_mut(), sel, imp, types.as_ptr()) };
    }
}

/// Reports blocked loads, certificate failures and web process crashes of `v` as tab `tab`: adds
/// the methods to wry's navigation delegate class and re-sets the delegate, so WebKit re-reads
/// which methods exist.
fn watch(v: &WebView, tab: u32) {
    let wv = v.webview();
    set_tab(Retained::as_ptr(&wv) as *mut AnyObject, Some(tab));
    unsafe {
        let d: *mut AnyObject = msg_send![&*wv, navigationDelegate];
        let Some(d) = d.as_ref() else { return };
        let cls = d.class();
        let imp: Imp = std::mem::transmute(rule_action as unsafe extern "C-unwind" fn(_, _, _, _, _, _));
        add_method(cls, rule_action_sel(), imp, c"v@:@@@@");
        let imp: Imp = std::mem::transmute(nav_failed as unsafe extern "C-unwind" fn(_, _, _, _, _));
        add_method(cls, sel!(webView:didFailProvisionalNavigation:withError:), imp, c"v@:@@@");
        let imp: Imp = std::mem::transmute(web_process_terminated as unsafe extern "C-unwind" fn(_, _, _));
        add_method(cls, sel!(webViewWebContentProcessDidTerminate:), imp, c"v@:@");
        let _: () = msg_send![&*wv, setNavigationDelegate: d];
    }
}

/// TLS state of the committed page as verified by WebKit (never inferred from the URL).
fn tls(v: &WebView) -> TlsState {
    let wv = v.webview();
    let trust: *const SecTrust = unsafe { msg_send![&*wv, serverTrust] };
    if trust.is_null() {
        return TlsState::Unverified;
    }
    let secure_only: bool = unsafe { msg_send![&*wv, hasOnlySecureContent] };
    if secure_only { TlsState::Secure } else { TlsState::Mixed }
}

/// Tab is closing/unloading: late callbacks from this view (teardown) are ignored.
fn forget(v: &WebView) {
    set_tab(Retained::as_ptr(&v.webview()) as *mut AnyObject, None);
}

/// Blocked loads per tab since the last call.
fn take_blocked() -> Vec<(u32, u32)> {
    BLOCKED.with(|b| b.borrow_mut().drain().collect())
}

/// Blocked loads per domain since the last call.
fn take_blocked_hosts() -> Vec<(String, u32)> {
    BLOCKED_HOSTS.with(|b| b.borrow_mut().drain().collect())
}

fn export_cookies(store: &Store, done: impl Fn(Vec<CookieRec>) + 'static) {
    let block = RcBlock::new(move |arr: NonNull<NSArray<NSHTTPCookie>>| {
        let cookies = unsafe { arr.as_ref() }
            .to_vec()
            .iter()
            .map(|c| CookieRec {
                name: c.name().to_string(),
                value: c.value().to_string(),
                domain: c.domain().to_string(),
                path: c.path().to_string(),
                secure: c.isSecure(),
                http_only: c.isHTTPOnly(),
                same_site: c.sameSitePolicy().map(|s| s.to_string()),
                expires: c.expiresDate().map(|d| d.timeIntervalSince1970()),
            })
            .collect();
        done(cookies);
    });
    unsafe { store.httpCookieStore().getAllCookies(&block) };
}

fn import_cookies(store: &Store, cookies: &[CookieRec], done: impl Fn() + 'static) {
    let now = crate::vault::now_ms() as f64 / 1000.0;
    let list: Vec<_> = cookies
        .iter()
        .filter(|c| c.expires.is_none_or(|e| e > now))
        .filter_map(to_ns_cookie)
        .collect();
    if list.is_empty() {
        done();
        return;
    }
    let left = Rc::new(Cell::new(list.len()));
    let done = Rc::new(done);
    let cs = unsafe { store.httpCookieStore() };
    for c in list {
        let (left, done) = (left.clone(), done.clone());
        let block = RcBlock::new(move || {
            left.set(left.get() - 1);
            if left.get() == 0 {
                done();
            }
        });
        unsafe { cs.setCookie_completionHandler(&c, Some(&block)) };
    }
}

fn to_ns_cookie(c: &CookieRec) -> Option<Retained<NSHTTPCookie>> {
    unsafe {
        let p: Retained<NSMutableDictionary<NSHTTPCookiePropertyKey, AnyObject>> =
            NSMutableDictionary::new();
        p.insert(NSHTTPCookieName, &*NSString::from_str(&c.name));
        p.insert(NSHTTPCookieValue, &*NSString::from_str(&c.value));
        p.insert(NSHTTPCookieDomain, &*NSString::from_str(&c.domain));
        p.insert(NSHTTPCookiePath, &*NSString::from_str(&c.path));
        if let Some(e) = c.expires {
            p.insert(NSHTTPCookieExpires, &*NSDate::dateWithTimeIntervalSince1970(e));
        }
        if c.secure {
            p.insert(NSHTTPCookieSecure, ns_string!("TRUE"));
        }
        if c.http_only {
            p.insert(ns_string!("HttpOnly"), ns_string!("TRUE"));
        }
        if let Some(s) = &c.same_site {
            p.insert(ns_string!("SameSite"), &*NSString::from_str(s));
        }
        NSHTTPCookie::cookieWithProperties(&p)
    }
}

/// Removes the given cookies from WebKit (site-info "clear cookies").
fn delete_cookies(store: &Store, cookies: &[CookieRec], done: impl Fn() + 'static) {
    let list: Vec<_> = cookies.iter().filter_map(to_ns_cookie).collect();
    if list.is_empty() {
        done();
        return;
    }
    let left = Rc::new(Cell::new(list.len()));
    let done = Rc::new(done);
    let cs = unsafe { store.httpCookieStore() };
    for c in list {
        let (left, done) = (left.clone(), done.clone());
        let block = RcBlock::new(move || {
            left.set(left.get() - 1);
            if left.get() == 0 {
                done();
            }
        });
        unsafe { cs.deleteCookie_completionHandler(&c, Some(&block)) };
    }
}

#[repr(C)]
struct SecTrust {
    _p: [u8; 0],
}

unsafe impl RefEncode for SecTrust {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__SecTrust", &[]));
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecTrustGetCertificateCount(trust: *const SecTrust) -> isize;
    fn SecTrustGetCertificateAtIndex(trust: *const SecTrust, i: isize) -> *const c_void;
    fn SecCertificateCopyData(cert: *const c_void) -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataGetLength(data: *const c_void) -> isize;
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFRelease(obj: *const c_void);
}

/// Server certificate chain (DER, leaf first) and problems of the committed page.
/// WebKit refuses untrusted certificates, so a loaded page has a valid chain.
fn cert_chain(v: &WebView) -> Option<(Vec<Vec<u8>>, Vec<&'static str>)> {
    let wv = v.webview();
    let trust: *const SecTrust = unsafe { msg_send![&*wv, serverTrust] };
    if trust.is_null() {
        return None;
    }
    let mut chain = Vec::new();
    unsafe {
        for i in 0..SecTrustGetCertificateCount(trust).min(8) {
            let cert = SecTrustGetCertificateAtIndex(trust, i);
            if cert.is_null() {
                continue;
            }
            let data = SecCertificateCopyData(cert);
            if data.is_null() {
                continue;
            }
            let bytes = std::slice::from_raw_parts(CFDataGetBytePtr(data), CFDataGetLength(data) as usize);
            chain.push(bytes.to_vec());
            CFRelease(data);
        }
    }
    let secure_only: bool = unsafe { msg_send![&*wv, hasOnlySecureContent] };
    let errors = if secure_only { Vec::new() } else { vec!["cert_err_mixed"] };
    Some((chain, errors))
}

/// Wipes cookies, cache, storage and credentials from the in-memory store; `done` runs after.
fn clear_store(store: &Store, done: impl FnOnce() + 'static) {
    let done = Cell::new(Some(done));
    let block = RcBlock::new(move || {
        if let Some(f) = done.take() {
            f();
        }
    });
    unsafe {
        store.removeDataOfTypes_modifiedSince_completionHandler(
            &WKWebsiteDataStore::allWebsiteDataTypes(mtm()),
            &NSDate::distantPast(),
            &block,
        );
    }
}

fn set_theme(window: &Window, theme: Option<Theme>) {
    window.set_theme(theme);
}

fn is_light(window: &Window) -> bool {
    window.theme() == Theme::Light
}

/// Download handler gate: true only once per user-approved URL.
fn take_approved(url: &str) -> bool {
    APPROVED.with(|a| {
        let mut a = a.borrow_mut();
        let i = a.iter().position(|u| u == url);
        i.map(|i| a.remove(i)).is_some()
    })
}

/// Answer to the download prompt. wry's handler is synchronous, so the first attempt was
/// cancelled; on approval the URL is whitelisted once and re-requested in its tab.
fn decide_download(_key: u32, allow: bool, url: &str, view: Option<&WebView>) {
    if !allow {
        return;
    }
    if let Some(v) = view {
        APPROVED.with(|a| a.borrow_mut().push(url.to_string()));
        let _ = v.load_url(url);
    }
}

/// Never opens/executes a downloaded file, only highlights it in Finder.
fn reveal(path: &str) {
    let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
}

struct MacShared {
    window: Window,
    proxy: EventLoopProxy<AppEvent>,
    next_tab_id: Cell<TabId>,
    adblock_default: Cell<bool>,
    page_js: RefCell<String>,
    isolated_js: RefCell<String>,
    pending_popups: RefCell<Vec<(TabId, WebView)>>,
    /// Shared across tab WebViews to avoid spawning redundant WebContent processes on 4 GB Macs.
    #[allow(deprecated)]
    process_pool: Retained<WKProcessPool>,
}

impl MacShared {
    fn next_tab(&self) -> TabId {
        let id = self.next_tab_id.get();
        self.next_tab_id.set(id + 1);
        id
    }

    fn default_bg(&self) -> RGBA {
        if is_light(&self.window) {
            (0xf4, 0xf4, 0xf6, 0xff)
        } else {
            (0x1f, 0x1f, 0x23, 0xff)
        }
    }

    fn popup_rect(&self) -> Rect {
        let size = self
            .window
            .inner_size()
            .to_logical::<f64>(self.window.scale_factor());
        let top = 76.0;
        Rect {
            position: dpi::LogicalPosition::new(0.0, top).into(),
            size: dpi::LogicalSize::new(size.width, (size.height - top).max(0.0)).into(),
        }
    }

    fn build_tab_view(
        self: &Rc<Self>,
        id: TabId,
        url: Option<&str>,
        cfg: Config,
        rect: Rect,
        bg: RGBA,
        blocking: bool,
    ) -> wry::Result<WebView> {
        let (p1, p2, p3, p4) = (
            self.proxy.clone(),
            self.proxy.clone(),
            self.proxy.clone(),
            self.proxy.clone(),
        );
        let shared = Rc::clone(self);
        let b = builder(cfg, self.page_js.borrow().clone())
            .with_background_color(bg)
            .with_navigation_handler(|url| is_allowed_tab_url(&url))
            .with_on_page_load_handler(move |ev, url| {
                let started = matches!(ev, PageLoadEvent::Started);
                let _ = p1.send_event(AppEvent::PageLoad { tab: id, started, url });
            })
            .with_document_title_changed_handler(move |title| {
                let _ = p2.send_event(AppEvent::Title { tab: id, title });
            })
            .with_new_window_req_handler(move |url, features| shared.handle_popup(id, url, features))
            .with_download_started_handler(move |url, path| {
                // WebKit's suggested name goes through the same sanitizing as on Linux.
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let name = download::sanitize(&name);
                if take_approved(&url) {
                    if let Some(dir) = path.parent().map(Path::to_path_buf) {
                        *path = download::unique_path(&dir, &name);
                    }
                    let _ = p3.send_event(AppEvent::DownloadStarted {
                        url,
                        path: path.clone(),
                    });
                    return true;
                }
                // No drive-by downloads: cancel, ask the user, retry on approval.
                let _ = p3.send_event(AppEvent::DownloadAsk {
                    key: 0,
                    tab: Some(id),
                    url,
                    name,
                });
                false
            })
            .with_download_completed_handler(move |url, _, ok| {
                let _ = p4.send_event(AppEvent::DownloadDone { url, ok });
            });
        let view = attach(b, rect, &self.window)?;
        set_rules(&view, blocking);
        watch(&view, id);
        let iso = self.isolated_js.borrow();
        if !iso.is_empty() {
            add_isolated_script(&view, &iso);
        }
        drop(iso);
        if let Some(url) = url {
            view.load_url(url)?;
        }
        Ok(view)
    }

    fn handle_popup(
        self: &Rc<Self>,
        opener: TabId,
        url: String,
        features: NewWindowFeatures,
    ) -> NewWindowResponse {
        let id = self.next_tab();
        let rect = self.popup_rect();
        let bg = self.default_bg();
        if let Ok(view) = self.build_tab_view(
            id,
            None,
            popup_config(features),
            rect,
            bg,
            self.adblock_default.get(),
        ) {
            let response = popup_response(&view);
            self.pending_popups.borrow_mut().push((id, view));
            let _ = self.proxy.send_event(AppEvent::AdoptTab { id, opener });
            response
        } else {
            let _ = self.proxy.send_event(AppEvent::NewTab(url));
            NewWindowResponse::Deny
        }
    }
}

/// WKWebView implementation of `WebViewBackend` (macOS).
pub struct MacOsBackend {
    shared: Rc<MacShared>,
    next_view_id: u64,
    views: HashMap<ViewId, WebView>,
    default_store: Option<Store>,
    containers: HashMap<Container, Store>,
}

impl MacOsBackend {
    pub fn new(window: Window, proxy: EventLoopProxy<AppEvent>) -> Self {
        let p = proxy.clone();
        on_blocked(move || {
            let _ = p.send_event(AppEvent::Blocked);
        });
        let p = proxy.clone();
        on_tls_error(move |tab, url, reasons| {
            let _ = p.send_event(AppEvent::TlsError { tab, url, reasons });
        });
        let p = proxy.clone();
        on_net_error(move |tab, url, reason| {
            let _ = p.send_event(AppEvent::NetError { tab, url, reason });
        });
        let p = proxy.clone();
        on_crash(move |tab_id| {
            let _ = p.send_event(AppEvent::WebProcessTerminated { tab_id });
        });
        #[allow(deprecated)]
        let process_pool = unsafe { WKProcessPool::new(mtm()) };
        Self {
            shared: Rc::new(MacShared {
                window,
                proxy,
                next_tab_id: Cell::new(1),
                adblock_default: Cell::new(true),
                page_js: RefCell::new(String::new()),
                isolated_js: RefCell::new(String::new()),
                pending_popups: RefCell::new(Vec::new()),
                process_pool,
            }),
            next_view_id: 1,
            views: HashMap::new(),
            default_store: None,
            containers: HashMap::new(),
        }
    }

    fn alloc_view_id(&mut self) -> ViewId {
        let id = ViewId(self.next_view_id);
        self.next_view_id += 1;
        id
    }

    fn store_for(&mut self, container: Container) -> Store {
        if container == Container::Default {
            return self.default_store.get_or_insert_with(new_store).clone();
        }
        self.containers
            .entry(container)
            .or_insert_with(new_container_store)
            .clone()
    }
}

impl Drop for MacOsBackend {
    fn drop(&mut self) {
        for (_, v) in self.views.drain() {
            forget(&v);
        }
        for (_, store) in self.containers.drain() {
            drop_container_store(&store);
        }
    }
}

impl WebViewBackend for MacOsBackend {
    fn supports_pip(&self) -> bool {
        PIP
    }

    fn supports_block_stats(&self) -> bool {
        BLOCK_STATS
    }

    fn window(&self) -> &Window {
        &self.shared.window
    }

    fn set_theme(&self, theme: Option<Theme>) {
        set_theme(&self.shared.window, theme);
    }

    fn is_light_theme(&self) -> bool {
        is_light(&self.shared.window)
    }

    fn left_button_down(&self) -> bool {
        left_button_down()
    }

    fn reveal_file(&self, path: &str) {
        reveal(path);
    }

    fn next_tab_id(&self) -> TabId {
        self.shared.next_tab()
    }

    fn set_defuser_script(&mut self, page_js: String) {
        *self.shared.page_js.borrow_mut() = page_js;
    }

    fn set_isolated_script(&mut self, isolated_js: String) {
        *self.shared.isolated_js.borrow_mut() = isolated_js;
    }

    fn set_adblock_default(&self, enabled: bool) {
        self.shared.adblock_default.set(enabled);
    }

    fn create_tab_view(&mut self, spec: TabViewSpec) -> Result<ViewId, BackendError> {
        let store = self.store_for(spec.container);
        #[allow(deprecated)]
        let cfg = config(&store, &self.shared.process_pool, spec.adblock);
        let view = self.shared.build_tab_view(
            spec.tab_id,
            spec.url.as_deref(),
            cfg,
            spec.rect,
            spec.background,
            spec.adblock,
        )?;
        let id = self.alloc_view_id();
        self.views.insert(id, view);
        Ok(id)
    }

    fn adopt_popup(&mut self, tab_id: TabId) -> Option<ViewId> {
        let view = {
            let mut pending = self.shared.pending_popups.borrow_mut();
            let i = pending.iter().position(|(pid, _)| *pid == tab_id)?;
            pending.remove(i).1
        };
        let id = self.alloc_view_id();
        self.views.insert(id, view);
        Some(id)
    }

    fn create_ui_view(&mut self, spec: UiViewSpec) -> Result<ViewId, BackendError> {
        let p = self.shared.proxy.clone();
        let origin = spec.origin;
        let route = origin.route().expect("UI origin must have a crow://ui route");
        let expected_url = origin.url().expect("UI origin must have a crow://ui URL");
        let expected_nav = expected_url.clone();
        let doc = Arc::new(prepare_ui_html(&spec.html, "macos", false).into_bytes());
        let b = ui_builder()
            .with_custom_protocol("crow".into(), move |_id, req| {
                let ok = req.uri().host() == Some("ui")
                    && req.uri().path().trim_matches('/') == route;
                if ok {
                    wry::http::Response::builder()
                        .status(200)
                        .header("Content-Type", "text/html; charset=utf-8")
                        .header("Content-Security-Policy", UI_CSP_HEADER)
                        .header("X-Content-Type-Options", "nosniff")
                        .header("Cache-Control", "no-store")
                        .body(Cow::Owned((*doc).clone()))
                        .unwrap_or_else(|_| wry::http::Response::new(Cow::Borrowed(b"")))
                } else {
                    wry::http::Response::builder()
                        .status(404)
                        .header("Content-Type", "text/plain; charset=utf-8")
                        .body(Cow::Borrowed(&b"Not Found"[..]))
                        .unwrap_or_else(|_| wry::http::Response::new(Cow::Borrowed(b"")))
                }
            })
            .with_url(&expected_url)
            .with_background_color(spec.background)
            .with_focused(spec.focused)
            .with_navigation_handler(move |url| is_allowed_ui_url(&url, &expected_nav))
            .with_ipc_handler(move |req| {
                let _ = p.send_event(AppEvent::Ipc {
                    origin,
                    payload: req.into_body(),
                });
            });
        let view = attach(b, spec.rect, &self.shared.window)?;
        let id = self.alloc_view_id();
        self.views.insert(id, view);
        Ok(id)
    }

    fn destroy_view(&mut self, id: ViewId) {
        if let Some(v) = self.views.remove(&id) {
            forget(&v);
        }
    }

    fn set_bounds(&self, id: ViewId, rect: Rect) {
        if let Some(v) = self.views.get(&id) {
            set_bounds(v, rect);
        }
    }

    fn set_visible(&self, id: ViewId, visible: bool) {
        if let Some(v) = self.views.get(&id) {
            let _ = v.set_visible(visible);
        }
    }

    fn focus(&self, id: ViewId) {
        if let Some(v) = self.views.get(&id) {
            let _ = v.focus();
        }
    }

    fn set_background_color(&self, id: ViewId, color: RGBA) {
        if let Some(v) = self.views.get(&id) {
            let _ = v.set_background_color(color);
        }
    }

    fn zoom(&self, id: ViewId, factor: f64) {
        if let Some(v) = self.views.get(&id) {
            let _ = v.zoom(factor);
        }
    }

    fn load_url(&self, id: ViewId, url: &str) {
        if let Some(v) = self.views.get(&id) {
            let _ = v.load_url(url);
        }
    }

    fn load_html(&self, id: ViewId, html: &str) {
        if let Some(v) = self.views.get(&id) {
            let _ = v.load_html(html);
        }
    }

    fn load_internal_html(&self, id: ViewId, html: &str, base_url: &str) {
        if let Some(v) = self.views.get(&id) {
            load_internal(v, html, base_url);
        }
    }

    fn reload(&self, id: ViewId) {
        if let Some(v) = self.views.get(&id) {
            let _ = v.reload();
        }
    }

    fn eval(&self, id: ViewId, script: &str) {
        if let Some(v) = self.views.get(&id) {
            let _ = v.evaluate_script(script);
        }
    }

    fn eval_with_callback(
        &self,
        id: ViewId,
        script: &str,
        done: Box<dyn Fn(String) + Send + 'static>,
    ) {
        if let Some(v) = self.views.get(&id) {
            let _ = v.evaluate_script_with_callback(script, move |res| done(res));
        }
    }

    fn eval_isolated(&self, id: ViewId, script: &str, done: Box<dyn FnOnce(String) + 'static>) {
        if let Some(v) = self.views.get(&id) {
            eval_isolated(v, script, done);
        }
    }

    fn tls_state(&self, id: ViewId) -> TlsState {
        self.views.get(&id).map_or(TlsState::Unverified, tls)
    }

    fn cert_chain(&self, id: ViewId) -> Option<(Vec<Vec<u8>>, Vec<&'static str>)> {
        self.views.get(&id).and_then(cert_chain)
    }

    fn set_content_rules(&self, id: ViewId, enabled: bool) {
        if let Some(v) = self.views.get(&id) {
            set_rules(v, enabled);
        }
    }

    fn compile_rules(&self, list_id: &'static str, json: String, done: Box<dyn Fn() + 'static>) {
        compile_rules(list_id, json, move || done());
    }

    fn load_rules(
        &self,
        list_id: &'static str,
        ok: Box<dyn Fn() + 'static>,
        fail: Box<dyn Fn() + 'static>,
    ) {
        load_rules(list_id, move || ok(), move || fail());
    }

    fn drop_rules(&self, list_id: &'static str) {
        drop_rules(list_id);
    }

    fn take_blocked(&self) -> (Vec<(TabId, u32)>, Vec<(String, u32)>) {
        (take_blocked(), take_blocked_hosts())
    }

    fn init_default_store(&mut self) {
        self.default_store = Some(new_store());
    }

    fn drop_default_store(&mut self) {
        if let Some(store) = self.default_store.take() {
            clear_store(&store, || {});
        }
    }

    fn drop_container(&mut self, container: Container) {
        if let Some(store) = self.containers.remove(&container) {
            clear_store(&store, || {});
            drop_container_store(&store);
        }
    }

    fn drop_all_containers(&mut self) {
        for (_, store) in self.containers.drain() {
            clear_store(&store, || {});
            drop_container_store(&store);
        }
    }

    fn export_cookies(&self, done: Box<dyn Fn(Vec<CookieRec>) + 'static>) {
        if let Some(store) = &self.default_store {
            export_cookies(store, move |c| done(c));
        } else {
            done(Vec::new());
        }
    }

    fn import_cookies(&self, cookies: &[CookieRec], done: Box<dyn Fn() + 'static>) {
        if let Some(store) = &self.default_store {
            import_cookies(store, cookies, move || done());
        } else {
            done();
        }
    }

    fn delete_cookies(&self, cookies: &[CookieRec], done: Box<dyn Fn() + 'static>) {
        if let Some(store) = &self.default_store {
            delete_cookies(store, cookies, move || done());
        } else {
            done();
        }
    }

    fn clear_default_store(&self, done: Box<dyn FnOnce() + 'static>) {
        if let Some(store) = &self.default_store {
            clear_store(store, done);
        } else {
            done();
        }
    }

    fn decide_download(&self, key: u32, allow: bool, url: &str, view: Option<ViewId>) {
        let v = view.and_then(|id| self.views.get(&id));
        decide_download(key, allow, url, v);
    }
}
