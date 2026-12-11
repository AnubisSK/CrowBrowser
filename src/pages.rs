//! Built-in offline pages (`crow:changelog`, `crow:gamepad`, `crow:shields`, `crow:game`),
//! error interstitials (TLS / crash / network), HTML escaping, localization templating,
//! and address-bar URL resolution. All pages carry strict CSP (`frame-ancestors 'none'`)
//! and never expose `window.ipc` / `window.crowBridge`.

use crate::{adblock, protocol::Container, settings::{self, Settings}};
use std::{collections::HashMap, fmt::Write as _};

/// Address of the built-in changelog (also reachable as `about:changelog`).
pub const CHANGELOG_URL: &str = "crow:changelog";
/// Gamepad test page (`gamepad.html`, driven from the isolated world by `gamepad.js`).
pub const GAMEPAD_URL: &str = "crow:gamepad";
/// Session shield dashboard (`shields.html` + `shields_html`).
pub const SHIELDS_URL: &str = "crow:shields";
/// Offline game Crow Flight (`game.html`), also part of the network error page.
pub const GAME_URL: &str = "crow:game";
/// Document address of built-in pages. A secure origin, so APIs restricted to secure contexts
/// work there (WebKit hands gamepads only to them; `about:blank` from `load_html` is not one).
/// `.invalid` never resolves and the pages load nothing (CSP `default-src 'none'`).
pub const INTERNAL_BASE: &str = "https://crow.invalid/";

/// Session list of blocked domains shown on `crow:shields` is capped.
pub const MAX_BLOCKED_HOSTS: usize = 500;

/// What the shields did this session (`crow:shields`); never saved.
#[derive(Default)]
pub struct ShieldStats {
    pub blocked: u64,
    /// Blocked loads per domain (macOS reports them; capped at `MAX_BLOCKED_HOSTS`).
    pub domains: HashMap<String, u64>,
    /// Pages that read the gamepads (and got the masked id).
    pub pad_pages: u32,
    /// WebGL contexts refused on sites with WebGL off.
    pub webgl: u64,
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn js(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

pub fn internal_address(url: &str) -> Option<&'static str> {
    match url.trim().to_ascii_lowercase().as_str() {
        "crow:changelog" | "about:changelog" => Some(CHANGELOG_URL),
        "crow:gamepad" | "about:gamepad" => Some(GAMEPAD_URL),
        "crow:shields" | "about:shields" => Some(SHIELDS_URL),
        "crow:game" | "about:game" => Some(GAME_URL),
        _ => None,
    }
}

pub fn is_internal(url: &str) -> bool {
    internal_address(url).is_some()
}

/// Built-in offline pages: static HTML with its own strict CSP and no IPC, loaded into the
/// tab view instead of being fetched. Text is filled in `lang` here, so the tab never gets
/// the dictionaries or `t()`. Returns the address shown for it and the rendered HTML.
pub fn internal_page(url: &str, lang: &str, stats: &str) -> Option<(&'static str, String)> {
    let address = internal_address(url)?;
    let src = match address {
        GAMEPAD_URL => include_str!("gamepad.html"),
        SHIELDS_URL => include_str!("shields.html"),
        GAME_URL => return Some((address, game_page(lang, None))),
        _ => include_str!("changelog.html"),
    };
    Some((address, localize_page(src, lang).replace("<!--STATS-->", stats)))
}

/// `crow:shields` body: only what Crow really does (blocked loads and domains, masked gamepad
/// reads, refused WebGL contexts), the per-site exceptions and the open containers. Every
/// value is escaped; the page itself runs no script.
pub fn shields_html(
    cfg: &Settings,
    stats: &ShieldStats,
    blocked_total: u64,
    block_stats_available: bool,
    container_counts: [usize; 4],
) -> String {
    let lang = cfg.language.as_str();
    let tr = |k: &str, a: &[&str]| html_escape(&settings::tr(lang, k, a));
    let mut o = String::new();
    let _ = write!(o, r#"<div class="grid">"#);
    for (n, k) in [
        (stats.blocked, "sh_blocked_session"),
        (blocked_total, "sh_blocked_total"),
        (u64::from(stats.pad_pages), "sh_pad_pages"),
        (stats.webgl, "sh_webgl"),
    ] {
        let _ = write!(o, r#"<div class="tile"><div class="num">{n}</div><div class="lbl">{}</div></div>"#, tr(k, &[]));
    }
    let _ = write!(o, "</div><section><h2>{}</h2>", tr("sh_domains", &[]));
    let mut domains: Vec<_> = stats.domains.iter().collect();
    domains.sort_unstable_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    if !block_stats_available {
        let _ = write!(o, r#"<p class="note">{}</p>"#, tr("shield_unavailable", &[]));
    } else if domains.is_empty() {
        let _ = write!(o, r#"<p class="note">{}</p>"#, tr("sh_domains_none", &[]));
    } else {
        o.push_str("<table>");
        for (host, n) in domains.into_iter().take(40) {
            let _ = write!(o, r#"<tr><td>{}</td><td class="n">{n}</td></tr>"#, html_escape(host));
        }
        o.push_str("</table>");
    }
    let on_off = |b: bool| tr(if b { "switch_on" } else { "switch_off" }, &[]);
    let _ = write!(o, "</section><section><h2>{}</h2><table>", tr("sh_protections", &[]));
    for (label, value) in [
        (tr("adblock_full", &[""]), on_off(cfg.adblock)),
        (tr("gamepad_setting", &[]), format!("{} · {}", on_off(cfg.gamepad_enabled), html_escape(adblock::PAD_ID))),
    ] {
        let _ = write!(o, "<tr><td>{label}</td><td>{value}</td></tr>");
    }
    o.push_str("</table></section>");
    let none = tr("sh_none", &[]);
    let _ = write!(o, "<section><h2>{}</h2><table>", tr("sh_sites", &[]));
    for (k, list) in [
        ("sh_sites_adblock", &cfg.adblock_allow),
        ("sh_sites_gamepad", &cfg.gamepad_sites),
        ("sh_sites_webgl", &cfg.webgl_off),
    ] {
        let v = if list.is_empty() { none.clone() } else { html_escape(&list.join(", ")) };
        let _ = write!(o, "<tr><td>{}</td><td>{v}</td></tr>", tr(k, &[]));
    }
    let _ = write!(o, "</table></section><section><h2>{}</h2><table>", tr("sh_containers", &[]));
    for (c, n) in Container::ALL.into_iter().zip(container_counts) {
        let _ = write!(o, r#"<tr><td><span class="dot {}"></span>{}</td><td class="n">{n}</td></tr>"#, c.key(), tr(c.label_key(), &[]));
    }
    let _ = write!(o, r#"</table><p class="note">{}</p></section>"#, tr("sh_containers_note", &[]));
    o
}

/// Static certificate-error page (rendered in the tab, which has no IPC), in the UI language.
pub fn interstitial(lang: &str, host: &str, reasons: &[&str]) -> String {
    let tr = |key: &str| html_escape(&settings::tr(lang, key, &[]));
    let items = reasons.iter().fold(String::new(), |mut s, r| {
        let _ = write!(s, "<li>{}</li>", tr(r));
        s
    });
    let host = if host.is_empty() { tr("this_site") } else { html_escape(host) };
    let desc = tr("interstitial_desc").replace("{0}", &format!("<b>{host}</b>"));
    let (title, hint, back) = (tr("not_private_title"), tr("interstitial_hint"), tr("back_to_safety"));
    let lang = html_escape(lang);
    format!(
        r#"<!doctype html><html lang="{lang}"><head><meta charset="utf-8"><title>{title}</title>
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; frame-ancestors 'none';">
<style>
:root {{ color-scheme: dark; }}
body {{ margin: 0; min-height: 100vh; display: grid; place-items: center; background: #1b1b1f; color: #e6e6e9;
  font: 14px -apple-system, BlinkMacSystemFont, system-ui, "Inter", "Cantarell", "Noto Sans", sans-serif; }}
main {{ max-width: 560px; padding: 32px; }}
.icon {{ width: 48px; height: 48px; color: #e5534b; }}
h1 {{ font-size: 22px; margin: 16px 0 8px; }}
p {{ color: #9a9aa3; line-height: 1.5; }}
b {{ color: #e6e6e9; }}
ul {{ color: #e5534b; padding-left: 20px; line-height: 1.6; }}
button {{ margin-top: 16px; font: inherit; color: #fff; background: #5b8def; border: 0; border-radius: 8px; padding: 8px 16px; }}
</style></head><body><main>
<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3l10 18H2z"/><path d="M12 10v4M12 17.5v.01"/></svg>
<h1>{title}</h1>
<p>{desc}</p>
<ul>{items}</ul>
<p>{hint}</p>
<button onclick="history.back()">{back}</button>
</main></body></html>"#
    )
}

/// Static page shown in a tab whose web process ended (rendered in the tab, no IPC).
pub fn crash_page(lang: &str, url: &str) -> String {
    let tr = |key: &str| html_escape(&settings::tr(lang, key, &[]));
    let (title, desc, back) = (tr("tab_crashed_title"), tr("tab_crashed_desc"), tr("back"));
    let lower = url.to_ascii_lowercase();
    let reload = if lower.starts_with("https://") || lower.starts_with("http://") {
        let target = html_escape(&format!("window.location.replace({})", js(url)));
        format!(r#"<button class="primary" onclick="{target}">{}</button>"#, tr("crash_reload"))
    } else {
        String::new()
    };
    let shown = if url.is_empty() { String::new() } else { format!(r#"<p class="url">{}</p>"#, html_escape(url)) };
    let lang = html_escape(lang);
    format!(
        r#"<!doctype html><html lang="{lang}"><head><meta charset="utf-8"><title>{title}</title>
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; frame-ancestors 'none';">
<style>
:root {{ color-scheme: dark; }}
body {{ margin: 0; min-height: 100vh; display: grid; place-items: center; background: #0b0d11; color: #e6e6e9;
  font: 14px -apple-system, BlinkMacSystemFont, system-ui, "Inter", "Cantarell", "Noto Sans", sans-serif; }}
main {{ max-width: 520px; margin: 24px; padding: 32px; background: #14171f; border: 1px solid #232834; border-radius: 14px; }}
.icon {{ width: 44px; height: 44px; color: #6366f1; }}
h1 {{ font-size: 20px; margin: 16px 0 8px; }}
p {{ color: #9a9aa3; line-height: 1.5; margin: 0 0 12px; }}
.url {{ font-size: 12px; overflow-wrap: anywhere; color: #6b7080; }}
.actions {{ display: flex; gap: 8px; margin-top: 20px; }}
button {{ font: inherit; border-radius: 8px; padding: 8px 16px; cursor: pointer; }}
.primary {{ color: #fff; background: #6366f1; border: 1px solid #6366f1; }}
.secondary {{ color: #e6e6e9; background: transparent; border: 1px solid #232834; }}
</style></head><body><main>
<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3l10 18H2z"/><path d="M12 10v4M12 17.5v.01"/></svg>
<h1>{title}</h1>
<p>{desc}</p>
{shown}
<div class="actions">{reload}<button class="secondary" onclick="window.history.back()">{back}</button></div>
</main></body></html>"#
    )
}

/// Crow Flight; with `error` (reason key, failed URL) it is the network error page.
pub fn game_page(lang: &str, error: Option<(&str, &str)>) -> String {
    let page = localize_page(include_str!("game.html"), lang);
    let Some((reason, url)) = error else { return page.replace("<!--ERROR-->", "") };
    let tr = |key: &str| html_escape(&settings::tr(lang, key, &[]));
    let lower = url.to_ascii_lowercase();
    let retry = if lower.starts_with("https://") || lower.starts_with("http://") {
        format!(r#"<a class="btn" href="{}">{}</a>"#, html_escape(url), tr("net_retry"))
    } else {
        String::new()
    };
    let card = format!(
        r#"<div id="err"><div class="card">
<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M2 8.8a15 15 0 0 1 20 0M5 12.5a10 10 0 0 1 9-2.6M8.5 16.1a5 5 0 0 1 4-1M12 20h.01"/><path d="M3 3l18 18"/></svg>
<h1>{}</h1><p>{}</p><p class="url">{}</p>
<div class="actions"><button id="play" class="btn primary">{}</button>{retry}</div>
</div></div>"#,
        tr("net_title"),
        tr(reason),
        html_escape(url),
        tr("net_play"),
    );
    page.replacen("<body>", r#"<body class="err">"#, 1).replace("<!--ERROR-->", &card)
}

/// Isolated-world driver of `crow:gamepad`; `enabled` = the setting (off: shows that instead).
pub fn gamepad_diag_js(enabled: bool) -> String {
    include_str!("gamepad.js")
        .replace("/*ENABLED*/false", if enabled { "true" } else { "false" })
        .replace("/*PAD_ID*/''", &js(adblock::PAD_ID))
}

/// Replaces `{{key}}` with the escaped translation (`**bold**` → `<b>`, `` `code` `` → `<code>`),
/// `{{@lang}}` with the language code, and `{{@version}}` with `CARGO_PKG_VERSION`.
pub fn localize_page(src: &str, lang: &str) -> String {
    let mut out = String::with_capacity(src.len() * 2);
    let mut rest = src;
    while let Some(i) = rest.find("{{") {
        let Some(j) = rest[i..].find("}}") else { break };
        out.push_str(&rest[..i]);
        match &rest[i + 2..i + j] {
            "@lang" => out.push_str(&html_escape(lang)),
            "@version" => out.push_str(env!("CARGO_PKG_VERSION")),
            key => out.push_str(&markup(&html_escape(&settings::tr(lang, key, &[])))),
        }
        rest = &rest[i + j + 2..];
    }
    out.push_str(rest);
    out
}

/// Inline markup of already escaped text: `**bold**` and `` `code` ``.
fn markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 32);
    for (i, part) in s.split("**").enumerate() {
        let bold = i % 2 == 1;
        if bold {
            out.push_str("<b>");
        }
        for (j, p) in part.split('`').enumerate() {
            if j % 2 == 1 {
                out.push_str("<code>");
                out.push_str(p);
                out.push_str("</code>");
            } else {
                out.push_str(p);
            }
        }
        if bold {
            out.push_str("</b>");
        }
    }
    out
}

/// Resolves address-bar input into a navigable URL or search query.
pub fn to_url(input: &str, search_prefix: &str) -> String {
    // Explicit schemes are navigated as typed, never sent to the search engine.
    const SCHEMES: &[&str] = &[
        "http://", "https://", "file:", "about:", "data:", "blob:", "mailto:",
    ];
    let lower = input.to_ascii_lowercase();
    if SCHEMES.iter().any(|s| lower.starts_with(s)) {
        return input.to_string();
    }
    let host = input.split(['/', '?', '#']).next().unwrap_or("");
    let host = match host.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    }
    .to_ascii_lowercase();
    // Local dev servers and mDNS hosts usually have no TLS.
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    let local =
        matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") || host.ends_with(".local");
    if !input.contains(' ') && local {
        format!("http://{input}")
    } else if !input.contains(' ') && input.contains('.') {
        format!("https://{input}")
    } else {
        let mut q = String::from(search_prefix);
        for b in input.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    q.push(b as char);
                }
                b' ' => q.push('+'),
                _ => {
                    let _ = write!(q, "%{b:02X}");
                }
            }
        }
        q
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_url_handles_local_schemes_and_search() {
        let ddg = "https://duckduckgo.com/?q=";
        assert_eq!(to_url("localhost:3000", ddg), "http://localhost:3000");
        assert_eq!(to_url("127.0.0.1:8080/api", ddg), "http://127.0.0.1:8080/api");
        assert_eq!(to_url("printer.local", ddg), "http://printer.local");
        assert_eq!(to_url("example.com", ddg), "https://example.com");
        assert_eq!(to_url("about:blank", ddg), "about:blank");
        assert_eq!(to_url("mailto:a@b.sk", ddg), "mailto:a@b.sk");
        assert_eq!(to_url("hello world", ddg), "https://duckduckgo.com/?q=hello+world");
    }

    #[test]
    fn localize_page_injects_version_and_escapes() {
        let rendered = localize_page("v{{@version}} lang={{@lang}}", "sk");
        assert_eq!(rendered, format!("v{} lang=sk", env!("CARGO_PKG_VERSION")));
    }
}
