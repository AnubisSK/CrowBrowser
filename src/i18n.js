// Localization & platform adaptation for the browser UI. Injected inline by `ui_view`
// after `window.crowBridge` and before the page's own script.
(function () {
  'use strict';
  const L = /*LOCALES*/;
  let lang = /*LANG*/;
  let dict = L[lang] || L.en;

  const env = (window.crowBridge && window.crowBridge.env) || { platform: 'macos', nativeDecorations: false };
  const isLinux = env.platform === 'linux';
  const LINUX_MAP = [
    ['⌃⌘L', 'Ctrl+Shift+L'],
    ['⌘⌥B', 'Ctrl+Shift+B'],
    ['⌘⌥L', 'Ctrl+Shift+Y'],
    ['⌘⇧H', 'Alt+Home'],
    ['⌘⇧G', 'Shift+F3'],
    ['⌘+ / ⌘− / ⌘0', 'Ctrl++ / Ctrl+− / Ctrl+0'],
    ['⌘[', 'Alt+←'],
    ['⌘]', 'Alt+→'],
    ['⌘G', 'F3'],
    ['⌘', 'Ctrl+'],
    ['Zobraziť vo Finderi', 'Zobraziť v priečinku'],
    ['ukáže vo Finderi', 'ukáže v správcovi súborov'],
    ['Zobrazit ve Finderu', 'Zobrazit ve složce'],
    ['zobrazí ve Finderu', 'zobrazí ve správci souborů'],
    ['Show in Finder', 'Show in folder'],
    ['shown in Finder', 'shown in the file manager'],
    ['Im Finder zeigen', 'Im Ordner zeigen'],
    ['im Finder angezeigt', 'im Dateimanager angezeigt'],
    ['⌥klik', 'Alt+klik'],
    ['⌥click', 'Alt+click'],
    ['⌥Klick', 'Alt+Klick'],
    ['~/Library/Application Support/Crow/', '~/.local/share/crow/'],
  ];
  const adapt = (value) => {
    let s = String(value);
    if (!isLinux) return s;
    for (const [a, b] of LINUX_MAP) s = s.replaceAll(a, b);
    return s;
  };
  const applyPlatformClasses = () => {
    if (!isLinux || !document.body) return;
    document.body.classList.add('linux');
    if (!env.nativeDecorations) document.body.classList.add('chrome');
  };

  // `t('key', a, b)`: translation in the current language, English fallback, then the key itself;
  // `{0}`, `{1}` … are replaced by the arguments.
  const t = (key, ...args) => {
    const s = String(dict[key] ?? L.en[key] ?? key ?? '');
    return adapt(s.replace(/\{(\d+)\}/g, (m, i) => (args[i] === undefined ? m : String(args[i]))));
  };
  // HTML entity escaping for markup contexts. `t()` output is only ever assigned via
  // textContent / attributes; any future HTML template must use `t.html()` instead.
  const escapeHtml = (v) => String(v).replace(/[&<>"']/g, (c) =>
    ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);
  // Like `t()`, but every argument is HTML-escaped before it is substituted.
  t.html = (key, ...args) => t(key, ...args.map(escapeHtml));
  // Plural forms: Slovak/Czech have one / few (2–4) / many, English/German one / other.
  // `shown` replaces `{0}` instead of `n` (e.g. a locale-formatted number).
  t.plural = (n, base, shown = n) => {
    const slavic = lang === 'sk' || lang === 'cs';
    const form = n === 1 ? 'one' : slavic && n >= 2 && n <= 4 ? 'few' : 'many';
    return t(base + '_' + form, shown);
  };

  // Static markup: data-i18n (text), data-i18n-title (+ data-hint suffix, e.g. a shortcut),
  // data-i18n-ph (placeholder). Text only via textContent / attributes, never HTML.
  const apply = (root) => {
    applyPlatformClasses();
    (root || document).querySelectorAll('[data-i18n]').forEach((el) => { el.textContent = t(el.dataset.i18n); });
    (root || document).querySelectorAll('[data-i18n-title]').forEach((el) => { el.title = t(el.dataset.i18nTitle) + adapt(el.dataset.hint || ''); });
    (root || document).querySelectorAll('[data-i18n-ph]').forEach((el) => { el.placeholder = t(el.dataset.i18nPh); });
  };

  // Called from Rust when the language changes; pages re-render their dynamic text in `onLanguage`.
  const setLanguage = (code) => {
    if (!L[code]) return;
    lang = code;
    dict = L[code];
    document.documentElement.lang = code;
    apply();
    if (typeof window.onLanguage === 'function') window.onLanguage();
  };

  document.documentElement.lang = lang;
  window.t = t;
  window.adaptPlatformText = adapt;
  window.applyI18n = apply;
  window.setLanguage = setLanguage;
  window.currentLanguage = () => lang;
  document.addEventListener('DOMContentLoaded', () => apply());
})();
