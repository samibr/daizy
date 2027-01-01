//! A minimal Chromium-powered browser with a completely custom, branded GTK UI.
//!
//! CEF provides the engine (Blink/V8/network/storage); every visible control is
//! built here in GTK and styled with our own CSS. No Chromium browser chrome is used.

// cef-rs's wrap_* macros expand to unqualified crate types, so bring all of `cef` into scope.
use cef::{args::Args, *};
use gtk::{gdk, glib::{self, translate::ToGlibPtr}, prelude::*};
use zeroize::{Zeroize, Zeroizing};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    ffi::c_int,
    os::raw::c_ulong,
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex, OnceLock,
    },
    time::Duration,
};

static DEBUG: AtomicBool = AtomicBool::new(false);

fn dbg(msg: impl std::fmt::Display) {
    if DEBUG.load(Ordering::Relaxed) {
        eprintln!("DAIZY_DEBUG: {msg}");
    }
}

/// Replace a state/config file through a sibling temp file and rename, so a
/// crash or full disk cannot leave a truncated file behind. Failures are
/// logged when `DAIZY_DEBUG=1`.
fn write_state_file(path: &Path, data: impl AsRef<[u8]>) {
    if let Err(err) = write_state_file_result(path, data.as_ref()) {
        dbg(format!("failed to write {}: {err}", path.display()));
    }
}

fn write_state_file_result(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    static TMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state".to_string());
    let tmp = dir.join(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        TMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let result: std::io::Result<()> = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn remove_state_file(path: &Path) {
    if let Err(err) = std::fs::remove_file(path) {
        if err.kind() != std::io::ErrorKind::NotFound {
            dbg(format!("failed to remove {}: {err}", path.display()));
        }
    }
}

/// Change these to make the browser yours.
const BRAND: &str = "Daizy";
const SEARCH_ENGINES: [(&str, &str); 3] = [
    ("DuckDuckGo", "https://duckduckgo.com/?q="),
    ("Startpage", "https://www.startpage.com/sp/search?query="),
    ("Mojeek", "https://www.mojeek.com/search?q="),
];

/// Index into `SEARCH_ENGINES`. The menu changes it; the file keeps it.
/// Index 3 means a custom engine typed by the user.
const CUSTOM_SEARCH_INDEX: usize = 3;
static SEARCH_INDEX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static CUSTOM_SEARCH_TEMPLATE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// True: tabs sit in a column on the left. False: tabs sit in a row on top.
static VERTICAL_TABS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True: the vertical tab bar is expanded and shows full titles. False: it is
/// collapsed to one letter per tab, like Brave.
static VERTICAL_EXPANDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True while the find bar is shown, so Escape in a page can close it.
static FIND_OPEN: AtomicBool = AtomicBool::new(false);

fn tabs_mode_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("tabs.conf")
}

fn load_tabs_mode() -> bool {
    std::fs::read_to_string(tabs_mode_path())
        .map(|text| text.trim() == "vertical")
        .unwrap_or(false)
}

fn save_tabs_mode(vertical: bool) {
    let text = if vertical { "vertical\n" } else { "horizontal\n" };
    write_state_file(&tabs_mode_path(), text);
    VERTICAL_TABS.store(vertical, Ordering::Relaxed);
}

fn search_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("search.conf")
}

fn session_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("session.conf")
}

/// A second window is its own process with one tab, so it keeps no session.
fn session_enabled() -> bool {
    std::env::var_os("DAIZY_WINDOW_ROOT").is_none()
}

/// One tab saved in the session file.
#[derive(Clone, Debug, PartialEq)]
struct SavedTab {
    url: String,
    pinned: bool,
}

/// The text of the session file: the active tab number on the first line, then
/// one address per line. A pinned tab starts its line with `*`. The home page
/// is written as `home`, because its address is long and changes with the
/// search engine. Incognito tabs stay out.
fn session_text(tabs: &[Tab], active: usize) -> String {
    let mut urls = Vec::new();
    let mut active_saved = 0;
    for (i, tab) in tabs.iter().enumerate() {
        if tab.incognito {
            continue;
        }
        if i == active {
            active_saved = urls.len();
        }
        let raw = if tab.url.is_empty() || tab.url == home_url() {
            "home".to_string()
        } else {
            tab.url.replace(['\n', '\r'], "")
        };
        if tab.pinned {
            urls.push(format!("*{raw}"));
        } else {
            urls.push(raw);
        }
    }
    if urls.is_empty() {
        return String::new();
    }
    format!("{}\n{}\n", active_saved + 1, urls.join("\n"))
}

/// Write the session file. Empty text removes the file, so an old session does
/// not come back.
fn write_session(text: &str) {
    let path = session_path();
    if text.is_empty() {
        remove_state_file(&path);
        return;
    }
    write_state_file(&path, text);
}

/// Read a session text. Pinned tabs always come first; the active index is
/// remapped when a hand-edited file has them in another order.
fn parse_session_text(text: &str) -> (Vec<SavedTab>, usize) {
    let mut lines = text.lines();
    let active = lines
        .next()
        .and_then(|line| line.trim().parse::<usize>().ok())
        .unwrap_or(1);
    let mut indexed: Vec<(usize, SavedTab)> = Vec::new();
    for line in lines.map(str::trim).filter(|line| !line.is_empty()) {
        let (pinned, raw) = match line.strip_prefix('*') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, line),
        };
        if raw.is_empty() {
            continue;
        }
        let url = if raw == "home" { home_url().to_string() } else { raw.to_string() };
        indexed.push((indexed.len(), SavedTab { url, pinned }));
    }
    if indexed.is_empty() {
        return (Vec::new(), 0);
    }
    let active_orig = active.saturating_sub(1).min(indexed.len() - 1);
    indexed.sort_by_key(|(_, tab)| !tab.pinned);
    let active = indexed
        .iter()
        .position(|(orig, _)| *orig == active_orig)
        .unwrap_or(0);
    let tabs = indexed.into_iter().map(|(_, tab)| tab).collect();
    (tabs, active)
}

/// Read the saved tabs: their addresses, pinned state and the active tab
/// number (0-based).
fn load_session() -> (Vec<SavedTab>, usize) {
    let Ok(text) = std::fs::read_to_string(session_path()) else {
        return (Vec::new(), 0);
    };
    parse_session_text(&text)
}

/// Read the saved search engine. A missing or unknown value keeps DuckDuckGo.
fn load_search() {
    let Ok(text) = std::fs::read_to_string(search_path()) else {
        SEARCH_INDEX.store(0, Ordering::Relaxed);
        return;
    };
    let url = text.trim();
    if url.is_empty() {
        SEARCH_INDEX.store(0, Ordering::Relaxed);
        return;
    }
    if let Some(index) = SEARCH_ENGINES.iter().position(|(_, template)| *template == url) {
        SEARCH_INDEX.store(index, Ordering::Relaxed);
        return;
    }
    *CUSTOM_SEARCH_TEMPLATE.lock().unwrap() = url.to_string();
    SEARCH_INDEX.store(CUSTOM_SEARCH_INDEX, Ordering::Relaxed);
}

fn save_search(template: &str) {
    write_state_file(&search_path(), format!("{template}\n"));
    if let Some(index) = SEARCH_ENGINES.iter().position(|(_, t)| *t == template) {
        SEARCH_INDEX.store(index, Ordering::Relaxed);
    } else {
        *CUSTOM_SEARCH_TEMPLATE.lock().unwrap() = template.to_string();
        SEARCH_INDEX.store(CUSTOM_SEARCH_INDEX, Ordering::Relaxed);
    }
}

/// The search URL of the chosen engine.
fn search_url() -> String {
    let index = SEARCH_INDEX.load(Ordering::Relaxed);
    if index == CUSTOM_SEARCH_INDEX {
        CUSTOM_SEARCH_TEMPLATE.lock().unwrap().clone()
    } else {
        SEARCH_ENGINES
            .get(index)
            .unwrap_or(&SEARCH_ENGINES[0])
            .1
            .to_string()
    }
}
const ACCENT: &str = "#7c5cff";

/// The new tab page. `{{BRAND_HEAD}}`, `{{BRAND_TAIL}}`, `{{ACCENT}}` and
/// `{{SEARCH_URL}}` are filled in at runtime from the constants above.
const NEWTAB_HTML: &str = include_str!("../assets/newtab.html");

/// Context menu command ids (see `MenuCallbacks`).
const CMD_BACK: c_int = 1;
const CMD_FORWARD: c_int = 2;
const CMD_RELOAD: c_int = 3;
const CMD_COPY: c_int = 4;
const CMD_PASTE: c_int = 5;
const CMD_SELECT_ALL: c_int = 6;

/// Set when the window is closing, so open browsers close instead of navigating home.
static CLOSING: AtomicBool = AtomicBool::new(false);

/// Dark mode for pages. On by default; the toolbar moon button flips it.
static DARK_ON: AtomicBool = AtomicBool::new(true);

/// True while the user types in the address bar. Then the tab URL does not
/// overwrite the text.
static URL_DIRTY: AtomicBool = AtomicBool::new(false);

/// One fixed user agent for every Daizy user. A common value makes the browser
/// itself less unique.
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";

/// Client hint header matching the brands exposed by `navigator.userAgentData`
/// in SHIELD_JS. Chromium's raw header would only list Chromium, which does not
/// match the Chrome user agent string or the scripted JS values.
const SEC_CH_UA: &str = "\"Not;A=Brand\";v=\"8\", \"Chromium\";v=\"158\", \"Google Chrome\";v=\"158\"";

/// CSS that turns light pages dark. It only acts under `html.daizy-dark`, so a
/// page keeps its own colors when dark mode is off, and a page that is already
/// dark is not inverted to light. Taken from the old Daizy browser.
const DARK_CSS: &str = r#"
html.daizy-dark {
  color-scheme: dark !important;
  background-color: #181a1b !important;
}
html.daizy-dark body, html.daizy-dark [class], html.daizy-dark [id], html.daizy-dark div, html.daizy-dark span, html.daizy-dark p, html.daizy-dark a, html.daizy-dark li, html.daizy-dark ul, html.daizy-dark ol, html.daizy-dark table, html.daizy-dark thead, html.daizy-dark tbody, html.daizy-dark tr, html.daizy-dark td, html.daizy-dark th, html.daizy-dark header, html.daizy-dark footer, html.daizy-dark nav, html.daizy-dark section, html.daizy-dark article, html.daizy-dark aside, html.daizy-dark main, html.daizy-dark form, html.daizy-dark fieldset, html.daizy-dark legend, html.daizy-dark label, html.daizy-dark h1, html.daizy-dark h2, html.daizy-dark h3, html.daizy-dark h4, html.daizy-dark h5, html.daizy-dark h6, html.daizy-dark pre, html.daizy-dark code, html.daizy-dark blockquote, html.daizy-dark figure, html.daizy-dark figcaption, html.daizy-dark dl, html.daizy-dark dt, html.daizy-dark dd, html.daizy-dark caption {
  background-color: transparent !important;
  border-color: #454a4d !important;
}
/* Menus/popovers/dropdowns need a solid background or page text shows through. */
html.daizy-dark [role="menu"],
html.daizy-dark [role="listbox"],
html.daizy-dark [role="dialog"],
html.daizy-dark [role="tooltip"],
html.daizy-dark [class*="menu" i],
html.daizy-dark [class*="dropdown" i],
html.daizy-dark [class*="popover" i],
html.daizy-dark [class*="tooltip" i],
html.daizy-dark [class*="popup" i] {
  background-color: #1f2328 !important;
}
html.daizy-dark body, html.daizy-dark div, html.daizy-dark span, html.daizy-dark p, html.daizy-dark li, html.daizy-dark td, html.daizy-dark th, html.daizy-dark h1, html.daizy-dark h2, html.daizy-dark h3, html.daizy-dark h4, html.daizy-dark h5, html.daizy-dark h6, html.daizy-dark label, html.daizy-dark legend, html.daizy-dark dt, html.daizy-dark dd, html.daizy-dark caption, html.daizy-dark pre, html.daizy-dark code, html.daizy-dark blockquote {
  color: #d6dde2 !important;
}
html.daizy-dark a, html.daizy-dark a *, html.daizy-dark a:link, html.daizy-dark a:visited {
  color: #5ea2e5 !important;
}
/* Titles (news/article headings) stay white instead of the link blue. */
html.daizy-dark h1 a, html.daizy-dark h2 a, html.daizy-dark h3 a, html.daizy-dark h4 a, html.daizy-dark h5 a, html.daizy-dark h6 a,
html.daizy-dark .post-title, html.daizy-dark .post-title a,
html.daizy-dark [class*="title"], html.daizy-dark [class*="title"] a {
  color: #ffffff !important;
}
html.daizy-dark a:hover, html.daizy-dark a:active {
  color: #8ab8ea !important;
}
html.daizy-dark input, html.daizy-dark textarea, html.daizy-dark select, html.daizy-dark button {
  background-color: #202326 !important;
  color: #d6dde2 !important;
  border-color: #454a4d !important;
}
html.daizy-dark input::placeholder, html.daizy-dark textarea::placeholder {
  color: #8d979e !important;
}
html.daizy-dark hr {
  border-color: #454a4d !important;
}
/* Light mode: only the scheme, so pages keep their own colors. */
html.daizy-light {
  color-scheme: light !important;
}
"#;

/// Script that hides common fingerprint values behind fixed, common ones.
/// Canvas and audio output get a small change that is the same for one site
/// and different for other sites, so the same machine does not answer the same
/// way on every site. Taken from the old Daizy browser and adapted to Chromium.
const SHIELD_JS: &str = r#"
(() => {
  // YouTube's player/integrity check and sign-in/captcha flows must see the
  // native browser values. Any scripted override (even a matching one) is easy
  // to detect: YouTube refuses captions and Google rejects sign-in as an
  // insecure browser. Keep this list in sync with is_youtube_host and
  // is_signin_host in Rust.
  try {
    let h = '';
    try { h = new URL(window.origin).hostname.toLowerCase(); } catch(e) {}
    if (!h) h = (location.hostname || '').toLowerCase();
    const nativeHosts = [
      'youtube.com','youtube-nocookie.com',
      'accounts.google.com','google.com','googleusercontent.com','gstatic.com',
      'recaptcha.net','hcaptcha.com','challenges.cloudflare.com','awswaf.com'
    ];
    if (nativeHosts.some(d => h === d || h.endsWith('.' + d))) return;
    // Don't apply or lock the shield on blank/internal documents. Their host
    // is unknown at context creation, and locking here would stick for the
    // real navigation (including YouTube), breaking captions.
    const proto = String(location.protocol || '').toLowerCase();
    if (proto === 'about:' || proto === 'chrome-extension:' || (!h && proto !== 'file:')) return;
  } catch(e) {}
  // The shield is also injected from the load handlers; run it once per
  // JavaScript context so wrappers and domain farbling are never stacked.
  try {
    if (window.__daizyShield) return;
    Object.defineProperty(window, '__daizyShield', { value: true, configurable: true });
  } catch(e) {}
  const def = (obj, prop, get) => { try { Object.defineProperty(obj, prop, { get, configurable: true }); } catch(e) {} };
  const NavProto = (window.Navigator && window.Navigator.prototype) || navigator;
  const defNav = (prop, get) => def(NavProto, prop, get);

  // Per-registrable-domain seed. Used for Tor-style farbling (stable within a
  // site, different between sites) and for small per-site variations in the
  // randomized Cover Your Tracks signals (canvas, audio, plugins, WebGL,
  // hardwareConcurrency).
  const host = (() => { try { return location.hostname || ''; } catch(e) { return ''; } })();
  const regDom = (h) => { const p = String(h).split('.'); return p.length >= 2 ? p.slice(-2).join('.') : String(h); };
  const dom = regDom(host);
  let seed = 2166136261 >>> 0;
  for (let i = 0; i < dom.length; i++) { seed ^= dom.charCodeAt(i); seed = Math.imul(seed, 16777619) >>> 0; }

  const uaBrands = [
    { brand: 'Not;A=Brand', version: '8' },
    { brand: 'Chromium', version: '158' },
    { brand: 'Google Chrome', version: '158' }
  ];
  const fullBrands = [
    { brand: 'Not;A=Brand', version: '8.0.0.0' },
    { brand: 'Chromium', version: '158.0.0.0' },
    { brand: 'Google Chrome', version: '158.0.0.0' }
  ];
  const copyBrands = (list) => list.map(b => ({ brand: b.brand, version: b.version }));
  const uaHigh = {
    architecture: 'x86', bitness: '64', model: '', platformVersion: '6.1.0',
    uaFullVersion: '158.0.0.0', fullVersionList: copyBrands(fullBrands), wow64: false
  };
  const uaData = {
    brands: copyBrands(uaBrands),
    mobile: false, platform: 'Linux',
    getHighEntropyValues: (hints) => {
      const out = { brands: copyBrands(uaBrands), mobile: false, platform: 'Linux' };
      const want = Array.isArray(hints) ? hints : [];
      for (const h of want) {
        if (h === 'fullVersionList') out[h] = copyBrands(fullBrands);
        else if (h === 'uaFullVersion') out[h] = uaHigh.uaFullVersion;
        else if (Object.prototype.hasOwnProperty.call(uaHigh, h)) out[h] = uaHigh[h];
      }
      return Promise.resolve(out);
    },
    toJSON: () => ({ brands: copyBrands(uaBrands), mobile: false, platform: 'Linux' })
  };
  try { def(NavProto, 'userAgentData', () => uaData); } catch(e) {}
  defNav('webdriver', () => false);
  defNav('deviceMemory', () => 8);
  defNav('languages', () => ['en-US', 'en']);
  defNav('language', () => 'en-US');
  defNav('platform', () => 'Linux x86_64');
  defNav('maxTouchPoints', () => 0);
  defNav('vendor', () => 'Google Inc.');
  defNav('doNotTrack', () => null);

  // Chrome always exposes its five built-in PDF viewer entries. A valid
  // PluginArray is less identifying than an empty/odd one.
  const pdfDesc = (seed & 1) ? 'Portable Document Format (PDF)' : 'Portable Document Format';
  const tag = (obj, name) => { try { Object.defineProperty(obj, Symbol.toStringTag, { value: name, configurable: true }); } catch(e) {} };
  const makeArrayLike = (items, named, tagName) => {
    const out = {};
    items.forEach((v, i) => Object.defineProperty(out, i, { value: v, enumerable: true }));
    Object.defineProperty(out, 'length', { value: items.length });
    out.item = (i) => out[i] || null;
    out.namedItem = (n) => items.find(x => named(x) === n) || null;
    out[Symbol.iterator] = function* () { for (let i = 0; i < items.length; i++) yield out[i]; };
    if (tagName) tag(out, tagName);
    return out;
  };
  const pluginNames = ['PDF Viewer', 'Chrome PDF Viewer', 'Chromium PDF Viewer', 'Microsoft Edge PDF Viewer', 'WebKit built-in PDF'];
  const pluginList = pluginNames.map((name) => {
    const mimes = [
      { type: 'application/pdf', suffixes: 'pdf', description: pdfDesc },
      { type: 'text/pdf', suffixes: 'pdf', description: pdfDesc }
    ];
    mimes.forEach(m => tag(m, 'MimeType'));
    const p = { name, description: pdfDesc, filename: 'internal-pdf-viewer', length: mimes.length };
    tag(p, 'Plugin');
    mimes.forEach((m, i) => { m.enabledPlugin = p; Object.defineProperty(p, i, { value: m, enumerable: true }); });
    p.item = (i) => p[i] || null;
    p.namedItem = (n) => mimes.find(m => m.type === n) || null;
    p[Symbol.iterator] = function* () { for (let i = 0; i < mimes.length; i++) yield p[i]; };
    return p;
  });
  const plugins = makeArrayLike(pluginList, x => x.name, 'PluginArray');
  plugins.refresh = () => {};
  const mimeTypes = makeArrayLike([pluginList[0][0], pluginList[0][1]], x => x.type, 'MimeTypeArray');
  defNav('plugins', () => plugins);
  defNav('mimeTypes', () => mimeTypes);
  defNav('pdfViewerEnabled', () => true);

  // Fixed, common battery state instead of rejecting (a rejection is itself a
  // stable tell and differs from Chrome when the API is present).
  try {
    const battery = {
      charging: true, chargingTime: 0, dischargingTime: Infinity, level: 1,
      onchargingchange: null, onchargingtimechange: null,
      ondischargingtimechange: null, onlevelchange: null,
      addEventListener: function(){}, removeEventListener: function(){},
      dispatchEvent: function(){ return true; }
    };
    NavProto.getBattery = () => Promise.resolve(battery);
  } catch(e) {}
  // Camera, microphone, geolocation and notifications are handled by the
  // browser's CEF permission handler (denied by default; per-site decisions in
  // Site permissions). The Permissions.query override below only normalizes a
  // few fingerprint-prone APIs.
  try {
    const PermProto = window.Permissions && window.Permissions.prototype;
    const origQ = PermProto && PermProto.query;
    if (origQ) {
      PermProto.query = function(p) {
        if (p && ['midi','persistent-storage','clipboard-read','clipboard-write'].includes(p.name))
          return Promise.resolve({ state: 'denied', onchange: null, name: p.name });
        return origQ.apply(this, arguments);
      };
    }
  } catch(e) {}
  try {
    const SP = window.Screen && window.Screen.prototype;
    def(SP, 'width', () => 1920);
    def(SP, 'height', () => 1080);
    def(SP, 'availWidth', () => 1920);
    def(SP, 'availHeight', () => 1040);
    def(SP, 'availLeft', () => 0);
    def(SP, 'availTop', () => 0);
    def(SP, 'colorDepth', () => 24);
    def(SP, 'pixelDepth', () => 24);
  } catch(e) {}
  // Keep the real devicePixelRatio: forcing 1 makes HiDPI PDF/text rendering blurry.
  // Mask WebGL identity and capabilities with common desktop Linux values,
  // and rotate the extension order per site so the WebGL hash is stable on
  // one site but differs across sites (like canvas and audio farbling).
  const glIds = [
    ['Google Inc. (Intel)', 'ANGLE (Intel, Mesa Intel(R) UHD Graphics 620 (KBL GT2), OpenGL 4.6)'],
    ['Google Inc. (Intel)', 'ANGLE (Intel, Mesa Intel(R) UHD Graphics 630 (CFL GT2), OpenGL 4.6)'],
    ['Google Inc. (Intel)', 'ANGLE (Intel, Mesa Intel(R) Xe Graphics (TGL GT2), OpenGL 4.6)'],
    ['Google Inc. (NVIDIA)', 'ANGLE (NVIDIA Corporation, NVIDIA GeForce GTX 1060 6GB/PCIe/SSE2, OpenGL 4.6.0 NVIDIA 535.113.01)'],
    ['Google Inc. (AMD)', 'ANGLE (AMD, AMD Radeon RX 580 Series (polaris10, LLVM 15.0.7, DRM 3.42, 5.15.0-91-generic), OpenGL 4.6)']
  ];
  const glId = glIds[seed % glIds.length];
  const maskGL = (proto, isGL2) => {
    if (!proto || !proto.getParameter) return;
    const orig = proto.getParameter;
    const values = {
      0x1F00: 'WebKit',
      0x1F01: 'WebKit WebGL',
      0x1F02: isGL2 ? 'WebGL 2.0 (OpenGL ES 3.0 Chromium)' : 'WebGL 1.0 (OpenGL ES 2.0 Chromium)',
      0x8B8C: isGL2 ? 'WebGL GLSL ES 3.00 (OpenGL ES GLSL ES 3.00 Chromium)' : 'WebGL GLSL ES 1.0 (OpenGL ES GLSL ES 1.0 Chromium)',
      0x9245: glId[0],
      0x9246: glId[1],
      0x0D33: 16384, 0x851C: 16384, 0x84E8: 16384,
      0x8869: 16, 0x8872: 16, 0x8B4C: 16, 0x8B4D: 32,
      0x8DFB: 1024, 0x8DFC: 30, 0x8DFD: 1024,
      0x0D52: 8, 0x0D53: 8, 0x0D54: 8, 0x0D55: 8,
      0x0D56: 24, 0x0D57: 8, 0x84FF: 16
    };
    proto.getParameter = function(p) {
      if (Object.prototype.hasOwnProperty.call(values, p)) return values[p];
      if (p === 0x846E) return new Float32Array([1, 1 + (seed & 1)]);
      if (p === 0x846D) return new Float32Array([1, 1024]);
      if (p === 0x0D3A) return new Int32Array([32767, 32767]);
      return orig.apply(this, arguments);
    };
    if (proto.getSupportedExtensions) {
      const origExt = proto.getSupportedExtensions;
      proto.getSupportedExtensions = function() {
        const list = origExt.apply(this, arguments);
        if (!list || !list.length) return list;
        const shift = seed % list.length;
        return list.slice(shift).concat(list.slice(0, shift));
      };
    }
  };
  try { maskGL(window.WebGLRenderingContext && WebGLRenderingContext.prototype, false); } catch(e) {}
  try { maskGL(window.WebGL2RenderingContext && WebGL2RenderingContext.prototype, true); } catch(e) {}
  // Per-registrable-domain canvas farbling (Tor-style): same site always sees
  // the same pixels (back-to-back checks agree), other sites see a different
  // render. Only non-transparent RGB pixels are perturbed, so getImageData
  // and the decoded toDataURL/toBlob match and alpha is never corrupted.
  try {
    const farbleStep = 1 + (seed % 5);
    const farble = (data, x0, y0, w, h, stride) => {
      for (let y = 0; y < h; y++) {
        for (let x = 0; x < w; x++) {
          const i = (y * w + x) * 4;
          if (data[i + 3] === 0) continue;
          const px = (y0 + y) * stride + (x0 + x);
          const hv = (Math.imul(px + 1, 2654435761) ^ seed) >>> 0;
          const d = (hv & 1) ? farbleStep : -farbleStep;
          data[i] = (data[i] + d) & 255;
          data[i + 1] = (data[i + 1] - d) & 255;
        }
      }
    };
    const _gi2 = CanvasRenderingContext2D.prototype.getImageData;
    CanvasRenderingContext2D.prototype.getImageData = function(sx, sy) {
      const r = _gi2.apply(this, arguments);
      try {
        const x0 = Math.trunc(Number(sx)) || 0;
        const y0 = Math.trunc(Number(sy)) || 0;
        const stride = (this.canvas && this.canvas.width) || r.width;
        farble(r.data, x0, y0, r.width, r.height, stride);
      } catch(e) {}
      return r;
    };
    const farbledScratch = (canvas) => {
      if (!(canvas.width > 0 && canvas.height > 0 && canvas.width * canvas.height <= 4000000)) return null;
      const tmp = document.createElement('canvas');
      tmp.width = canvas.width; tmp.height = canvas.height;
      const ctx = tmp.getContext('2d');
      if (!ctx) return null;
      ctx.drawImage(canvas, 0, 0);
      // Call the ORIGINAL getImageData so the scratch image is farbled once.
      const img = _gi2.call(ctx, 0, 0, tmp.width, tmp.height);
      farble(img.data, 0, 0, tmp.width, tmp.height, tmp.width);
      ctx.putImageData(img, 0, 0);
      return tmp;
    };
    const _tdu = HTMLCanvasElement.prototype.toDataURL;
    HTMLCanvasElement.prototype.toDataURL = function(type, quality) {
      try {
        const tmp = farbledScratch(this);
        if (tmp) return _tdu.call(tmp, type, quality);
      } catch(e) {}
      return _tdu.apply(this, arguments);
    };
    const _tblob = HTMLCanvasElement.prototype.toBlob;
    if (_tblob) {
      HTMLCanvasElement.prototype.toBlob = function(cb, type, quality) {
        try {
          const tmp = farbledScratch(this);
          if (tmp) return _tblob.call(tmp, cb, type, quality);
        } catch(e) {}
        return _tblob.apply(this, arguments);
      };
    }
    // OffscreenCanvas is another canvas readout path.
    const OCD = window.OffscreenCanvasRenderingContext2D;
    let _ogi = null;
    if (OCD && OCD.prototype && OCD.prototype.getImageData) {
      _ogi = OCD.prototype.getImageData;
      OCD.prototype.getImageData = function(sx, sy) {
        const r = _ogi.apply(this, arguments);
        try {
          const x0 = Math.trunc(Number(sx)) || 0;
          const y0 = Math.trunc(Number(sy)) || 0;
          const stride = (this.canvas && this.canvas.width) || r.width;
          farble(r.data, x0, y0, r.width, r.height, stride);
        } catch(e) {}
        return r;
      };
    }
    const OC = window.OffscreenCanvas;
    if (OC && OC.prototype && OC.prototype.convertToBlob) {
      const _ocb = OC.prototype.convertToBlob;
      OC.prototype.convertToBlob = function(opts) {
        try {
          if (this.width > 0 && this.height > 0 && this.width * this.height <= 4000000) {
            const tmp = new OC(this.width, this.height);
            const ctx = tmp.getContext('2d');
            if (ctx) {
              ctx.drawImage(this, 0, 0);
              const img = _ogi ? _ogi.call(ctx, 0, 0, tmp.width, tmp.height) : ctx.getImageData(0, 0, tmp.width, tmp.height);
              farble(img.data, 0, 0, tmp.width, tmp.height, tmp.width);
              ctx.putImageData(img, 0, 0);
              return _ocb.call(tmp, opts);
            }
          }
        } catch(e) {}
        return _ocb.apply(this, arguments);
      };
    }
  } catch(e) {}
  // Stable per-registrable-domain audio perturbation: same site always hears
  // the same samples (so back-to-back checks agree), different sites hear a
  // slightly different render. FP2 reads OfflineAudioContext's AudioBuffer.
  try {
    const factor = 1 + ((seed % 10007) / 1000000) * 0.01;
    const domHw = [4, 8][seed % 2];
    try { defNav('hardwareConcurrency', () => domHw); } catch(e) {}
    try {
      const AB = window.AudioBuffer;
      if (AB && AB.prototype && AB.prototype.getChannelData) {
        const _agcd = AB.prototype.getChannelData;
        const cache = new WeakMap();
        AB.prototype.getChannelData = function(ch) {
          const d = _agcd.apply(this, arguments);
          try {
            let perCh = cache.get(this);
            if (!perCh) { perCh = new Map(); cache.set(this, perCh); }
            if (!perCh.has(ch)) perCh.set(ch, new Float32Array(d));
            const orig = perCh.get(ch);
            for (let i = 0; i < d.length; i++) d[i] = orig[i] * factor;
          } catch(e) {}
          return d;
        };
      }
    } catch(e) {}
  } catch(e) {}
  // Font detection mask: only the common web-safe families report as
  // installed, and page-loaded webfonts still report honestly. Everything
  // else reports absent so the installed-font list is not enumerable.
  try {
    if (document.fonts && document.fonts.check) {
      const origCheck = document.fonts.check.bind(document.fonts);
      const common = ['arial','helvetica','times new roman','times','courier new','courier','verdana','georgia','serif','sans-serif','monospace','tahoma','trebuchet ms','impact','comic sans ms','lucida grande','palatino','bookman','century gothic','wingdings','webdings'];
      document.fonts.check = function(font, text) {
        const fam = String(font).toLowerCase();
        if (common.some(c => fam.includes(c))) return true;
        try {
          for (const face of document.fonts) {
            const ff = String(face.family || '').replace(/["']/g, '').toLowerCase();
            if (ff && fam.includes(ff) && face.status === 'loaded') return origCheck(font, text);
          }
        } catch(e) {}
        return false;
      };
    }
  } catch(e) {}
  try {
    def(window, 'chrome', () => ({ runtime: {}, loadTimes: function(){ return {}; }, csi: function(){ return {}; }, app: { isInstalled: false, getDetails: function(){ return null; }, getIsInstalled: function(){ return false; }, runningState: function(){ return 'cannot_run'; }, installState: function(){ return 'not_installed'; } } }));
  } catch(e) {}
  // Camera and microphone are not masked here: sites must reach the real
  // getUserMedia so the CEF permission handler can ask the user, and the
  // device list stays real so sites detect available hardware correctly.
})();
"#;

/// The ad/tracker host names, made at build time from the EasyList and
/// EasyPrivacy files in `lists/` (the same files the old Daizy browser used).
mod block_hosts {
    include!(concat!(env!("OUT_DIR"), "/block_hosts.rs"));
}
use block_hosts::BLOCK_HOSTS;

/// Fast lookup of `BLOCK_HOSTS`, made on first use. It can be read from any
/// thread.
fn block_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| BLOCK_HOSTS.iter().copied().collect())
}

/// The registrable site of a host, from the Public Suffix List:
/// `a.b.example.com` gives `example.com`, `user1.github.io` stays itself.
fn site_of(host: &str) -> &str {
    let host = host.trim_end_matches('.');
    if host.parse::<std::net::IpAddr>().is_ok() {
        return host;
    }
    psl::domain_str(host).unwrap_or(host)
}

/// The registrable site of an address, when it has a host.
fn site_key(url: &str) -> Option<String> {
    url_host(url).map(|host| site_of(&host).to_string())
}

/// True when the filter lists block this request. A host is blocked with all
/// its subdomains, except when the page is on the same site: a site may load
/// its own files.
fn is_blocked(url: &str, source_url: &str) -> bool {
    if std::env::var("DAIZY_NO_BLOCK").is_ok() { return false; }
    let Some(host) = url_host(url) else { return false };
    if let Some(page) = url_host(source_url) {
        if site_of(&page) == site_of(&host) {
            return false;
        }
    }
    let set = block_set();
    let mut name = host.as_str();
    loop {
        if set.contains(name) {
            return true;
        }
        match name.find('.') {
            Some(i) => name = &name[i + 1..],
            None => break,
        }
    }
    is_ad_url(url)
}

// ---------------- Privacy and per-site blocking ----------------

fn privacy_conf_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("privacy.conf")
}

/// Sites where the user turned blocking off. Read by the CEF threads too.
fn allowed_sites() -> &'static Mutex<HashSet<String>> {
    static ALLOWED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ALLOWED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn allowed_sites_lock() -> std::sync::MutexGuard<'static, HashSet<String>> {
    allowed_sites().lock().unwrap_or_else(|e| e.into_inner())
}

/// Read `~/.config/daizy/privacy.conf`. Missing or unreadable means no site
/// is exempt.
fn load_allowed_sites() {
    let mut set = allowed_sites_lock();
    set.clear();
    let Ok(text) = std::fs::read_to_string(privacy_conf_path()) else { return };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let site = site_key(line).unwrap_or_else(|| line.to_ascii_lowercase());
        if !site.is_empty() {
            set.insert(site);
        }
    }
}

fn save_allowed_sites(set: &HashSet<String>) {
    let mut sites: Vec<&String> = set.iter().collect();
    sites.sort();
    let mut text = String::from(
        "# Sites where Daizy turns off ad and tracker blocking.\n\
         # One registrable site per line, for example: example.com\n",
    );
    for site in sites {
        text.push_str(site);
        text.push('\n');
    }
    write_state_file(&privacy_conf_path(), text);
}

fn site_is_allowed(site: &str) -> bool {
    allowed_sites_lock().contains(site)
}

/// Turn blocking off (`allow = true`) or back on (`allow = false`) for a site
/// and save the choice for the next start.
fn set_site_allowed(site: &str, allow: bool) {
    let snapshot = {
        let mut set = allowed_sites_lock();
        if allow {
            set.insert(site.to_string());
        } else {
            set.remove(site);
        }
        set.clone()
    };
    save_allowed_sites(&snapshot);
    dbg(format!(
        "site {site}: blocking {}",
        if allow { "off" } else { "on" }
    ));
}

// ---------------- Per-site permissions ----------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PermissionDecision { Allow, Deny }
impl PermissionDecision {
    fn as_str(self) -> &'static str { match self { Self::Allow => "allow", Self::Deny => "deny" } }
    fn parse(s: &str) -> Option<Self> { match s { "allow" => Some(Self::Allow), "deny" => Some(Self::Deny), _ => None } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SitePermission { Camera, Microphone, Geolocation, Notifications }
impl SitePermission {
    fn key(self) -> &'static str {
        match self { Self::Camera=>"camera", Self::Microphone=>"microphone", Self::Geolocation=>"geolocation", Self::Notifications=>"notifications" }
    }
    fn label(self) -> &'static str {
        match self { Self::Camera=>"Camera", Self::Microphone=>"Microphone", Self::Geolocation=>"Location", Self::Notifications=>"Notifications" }
    }
    fn parse(s: &str) -> Option<Self> {
        match s { "camera"=>Some(Self::Camera), "microphone"=>Some(Self::Microphone), "geolocation"=>Some(Self::Geolocation), "notifications"=>Some(Self::Notifications), _=>None }
    }
    fn all() -> [Self; 4] { [Self::Camera, Self::Microphone, Self::Geolocation, Self::Notifications] }
}

fn permissions_path() -> PathBuf { glib::user_config_dir().join("daizy").join("permissions.conf") }

fn load_site_permissions() -> HashMap<String, HashMap<SitePermission, PermissionDecision>> {
    let Ok(text) = std::fs::read_to_string(permissions_path()) else { return HashMap::new(); };
    let mut out: HashMap<String, HashMap<SitePermission, PermissionDecision>> = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let mut parts = line.split('\t');
        let Some(site) = parts.next() else { continue; };
        let Some(perm) = parts.next().and_then(SitePermission::parse) else { continue; };
        let Some(dec) = parts.next().and_then(PermissionDecision::parse) else { continue; };
        let site = site.to_ascii_lowercase();
        if site.is_empty() { continue; }
        out.entry(site).or_default().insert(perm, dec);
    }
    out
}

fn save_site_permissions(map: &HashMap<String, HashMap<SitePermission, PermissionDecision>>) {
    let mut sites: Vec<&String> = map.keys().collect();
    sites.sort();
    let mut out = String::new();
    for site in sites {
        let Some(perms) = map.get(site) else { continue; };
        let mut items: Vec<(SitePermission, PermissionDecision)> = perms.iter().map(|(k,v)| (*k,*v)).collect();
        items.sort_by_key(|(k,_)| k.key());
        for (perm, dec) in items {
            out.push_str(site); out.push('\t'); out.push_str(perm.key()); out.push('\t'); out.push_str(dec.as_str()); out.push('\n');
        }
    }
    write_state_file(&permissions_path(), out);
}

fn permission_decision_for(site: &str, perm: SitePermission) -> Option<PermissionDecision> {
    load_site_permissions().get(site).and_then(|m| m.get(&perm).copied())
}
fn set_permission_decision(site: &str, perm: SitePermission, decision: PermissionDecision) {
    let mut map = load_site_permissions();
    map.entry(site.to_ascii_lowercase()).or_default().insert(perm, decision);
    save_site_permissions(&map);
}
fn clear_permission_decision(site: &str, perm: SitePermission) {
    let mut map = load_site_permissions();
    if let Some(perms) = map.get_mut(site) { perms.remove(&perm); if perms.is_empty() { map.remove(site); } }
    save_site_permissions(&map);
}
fn permission_prompt_text(site: &str, perm: SitePermission) -> String {
    match perm {
        SitePermission::Camera => format!("{site} wants to use your camera."),
        SitePermission::Microphone => format!("{site} wants to use your microphone."),
        SitePermission::Geolocation => format!("{site} wants to know your location."),
        SitePermission::Notifications => format!("{site} wants to show notifications."),
    }
}

// ---------------- Request blocking (ad/tracker hosts) ----------------

/// Ad and tracker hosts. A request to one of them, or to a subdomain of one,
/// is cancelled before it leaves the browser.
const AD_HOSTS: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "googletagmanager.com",
    "googletagservices.com",
    "google-analytics.com",
    "adservice.google.com",
    "amazon-adsystem.com",
    "adnxs.com",
    "adsrvr.org",
    "advertising.com",
    "casalemedia.com",
    "criteo.com",
    "criteo.net",
    "connect.facebook.net",
    "moatads.com",
    "openx.net",
    "outbrain.com",
    "pubmatic.com",
    "quantserve.com",
    "rubiconproject.com",
    "scorecardresearch.com",
    "taboola.com",
    "hotjar.com",
    "mixpanel.com",
    "segment.io",
    "fullstory.com",
    "clarity.ms",
    "eviltracker.net",
    "trackersimulator.org",
    "do-not-tracker.org",
    "firstpartysimulator.net",
    "firstpartysimulator.org",
    "media.net",
];

/// Hosts that a sign-in or captcha flow needs. Their frames must load even
/// when a filter list matches them, or the box stays blank.
fn is_signin_host(url: &str) -> bool {
    let Some(host) = url_host(url) else { return false };
    const HOSTS: &[&str] = &[
        "accounts.google.com",
        "google.com",
        "googleusercontent.com",
        "gstatic.com",
        "recaptcha.net",
        "hcaptcha.com",
        "challenges.cloudflare.com",
        "awswaf.com",
    ];
    HOSTS.iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// True for YouTube hosts. The page must see the native browser values (no
/// script overrides) and the native client hints, or its integrity check fails
/// and YouTube returns empty captions.
fn is_youtube_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    ["youtube.com", "youtube-nocookie.com"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Hosts that must see the browser's native, self-consistent values: no
/// fingerprint shield and no header overrides. Scripted overrides on Google
/// sign-in and captcha/OAuth hosts make Google reject the flow with "This
/// browser or app may not be secure" (and WAFs flag the browser).
fn uses_native_identity(url: &str) -> bool {
    if is_signin_host(url) {
        return true;
    }
    url_host(url).is_some_and(|h| is_youtube_host(&h))
}

/// True for local addresses that must stay on plain HTTP.
fn is_local_host(host: &str) -> bool {
    host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host == "0.0.0.0"
}

/// The lower-case host of an URL, without port or user info.
fn url_host(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    if host.is_empty() { None } else { Some(host.to_ascii_lowercase()) }
}

/// True when the URL points at a known ad or tracker host.
fn is_ad_url(url: &str) -> bool {
    let Some(host) = url_host(url) else { return false };
    AD_HOSTS.iter().any(|blocked| host == *blocked || host.ends_with(&format!(".{blocked}")))
}

/// CSS that styles the GTK chrome.
const APP_CSS: &str = r#"
    window { background: #14151c; color: #e9eaf2; }
    .toolbar { background: #1c1e28; border-bottom: 1px solid #2a2d3c; padding: 8px 12px; }
    button.nav {
        background: transparent; border: none; color: #c7c9d8;
        font-size: 16px; min-width: 34px; min-height: 34px; border-radius: 8px;
    }
    menu menuitem { padding: 2px 4px; }
    button.nav:hover { background: #2b2e40; color: #ffffff; }
    entry.url {
        background: #262936; color: #f2f3fa; border: 1px solid #343849;
        border-radius: 10px; padding: 6px 14px; font-size: 14px;
    }
    entry.url:focus { border-color: #7c5cff; }

    .tabbar { background: #171923; padding: 6px 8px 0 8px; }
    .tabbar.vertical { padding: 6px; }
    .tabbar.vertical button.tab {
        border: 1px solid #2a2d3c; border-radius: 8px; margin: 0 0 2px 0; padding: 4px 6px;
    }
    button.tab {
        background: #1f2230; border: 1px solid #2a2d3c; border-bottom: none;
        color: #c7c9d8; border-radius: 8px 8px 0 0; padding: 2px 6px; margin-right: 2px;
        font-size: 12px; min-height: 0;
    }
    button.tab.active { background: #2b2e40; color: #ffffff; }
    button.tab:hover { background: #2b2e40; color: #ffffff; }
    button.tab.pinned { padding: 4px 7px; min-width: 24px; }
    button.tab.pinned.active { border-color: #7c5cff; }
    button.tab-close {
        background: transparent; border: none; color: #9a9db0;
        min-width: 0; min-height: 0; padding: 0 4px; margin: 0; font-size: 12px;
    }
    button.tab-close:hover { color: #ffffff; background: #3a3d52; border-radius: 4px; }
    .downloads { background: #14151c; padding: 12px; }
    .download { background: #1c1e28; border-radius: 8px; padding: 8px 10px; }
    .dl-title { font-size: 13px; color: #e9eaf2; }
    .dl-status { font-size: 11px; color: #9a9db0; }
    button.dl-open {
        background: #2b2e40; border: 1px solid #343849; color: #e9eaf2;
        border-radius: 6px; padding: 2px 8px; font-size: 11px; min-height: 0;
    }
    button.dl-open:hover { background: #3a3d52; }
    .privacy-count { font-size: 20px; font-weight: 700; }
    .findbar { background: #1c1e28; padding: 6px 8px; border-bottom: 1px solid #2d3040; }
    .findbar entry { background: #12131a; color: #e9eaf2; border: 1px solid #343849; border-radius: 6px; padding: 4px 8px; min-height: 0; }
    .findbar .find-button { background: #2b2e40; border: 1px solid #343849; color: #e9eaf2; border-radius: 6px; padding: 2px 9px; min-height: 0; }
    .findbar .find-button:hover { background: #3a3d52; }
    .find-count { color: #9a9db0; font-size: 12px; }

    progress, progressbar { background: #262936; border: none; }
    progress > trough, progressbar > trough { background: #262936; border: none; }
    progress > progress, progressbar > progress { background: #7c5cff; border-radius: 2px; }
"#;

/// A small about page in the style of the old Daizy browser, built once.
const ABOUT_HTML: &str = r###"<!doctype html><html><head><meta charset="utf-8"><meta name="color-scheme" content="dark light">
<title>About Daizy</title>
<style>
:root{--bg:#f6f7fb;--fg:#1e2430;--card:#ffffff;--muted:#5b6472;--accent:#7c5cff;--line:#d9dde7}
@media(prefers-color-scheme:dark){:root{--bg:#12151b;--fg:#e8ecf3;--card:#1a1f29;--muted:#a7b0bf;--accent:#a996ff;--line:#2d3442}}
body{margin:0;font:16px/1.6 system-ui,-apple-system,Segoe UI,Roboto,sans-serif;background:var(--bg);color:var(--fg)}
.wrap{max-width:980px;margin:0 auto;padding:32px 20px 60px}
h1{margin:0;font-size:40px;letter-spacing:-.02em} h1 span{color:var(--accent)}
.lead{color:var(--muted);max-width:760px;margin:10px 0 0}
.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(280px,1fr));gap:16px;margin-top:24px}
.card{background:var(--card);border:1px solid var(--line);border-radius:14px;padding:18px}
.card h2{margin:0 0 10px;font-size:18px}
.card ul{margin:0;padding-left:18px}
.card li{margin:6px 0}
code,kbd{background:rgba(127,127,127,.12);padding:1px 6px;border-radius:6px;font-size:.95em}
.small{margin-top:28px;color:var(--muted);font-size:14px}
</style></head><body><div class="wrap">
<div style="display:flex;align-items:center;gap:18px">
  <img src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAIAAAACACAYAAADDPmHLAAAABmJLR0QA/wD/AP+gvaeTAAAefUlEQVR4nO2dZ2AUVdfH/9O2Jtm0DWkQQkcwoUjHAAKCUhWjgKAUCyIIyIOd9xGxvcIDCliQIiJNinSQEgJBQJQaeoCEkt6T7TuzM++HhDwJKTtbMpv45vcJNnfuPbv3zC3nnnsOATchCAKVmJiomL9gWXRObkEfo8HS2mQyN2c5LlwQBF+BF1QAZO5q7x+OlSAJI0EQBQxNpymVitsqtfyGNtDv2JKv5l0ICQmxEARhc0dDhCsPC4JAnD17Vvnx/GX9M3Pyxuj0+kFWjvXnOA48z7tDvgZKIUkSNE1DRjN5Pt7qA8FB2o3//vDNI507dzYRBCE4W69TCiAIArFhwwbf5Wu3T8rOyp9mtliasizrrAySQ9M0evfsghbNIgAAN2/fwYlTZ8BxnIclEw/DMFDIFSmNgv2XTXjh6dUTJkwockYRHFaAlJQUxeSpH05Mz8iYazSZQmy2+vOmEwSB0bHD8e7bbyAwwK/C33Jy8/HVou+xaetuCILTL5TkUBQJlVKVHhoaNH/Vt1+siYyMNDvyvGgFEASBHD9pVoeLl68uLS7W9eRsbpmCJEMmk2HR/87FyKFP1lhux+4DePu9T2G1WiWSzD3QNA2Nj/qPTtEdpv/041cXxY4GohRAEARm0IiXx6bcvfeN0WDUuCaq9FAUiW8Xf4qhT/UXVf7A4QS8Pu091DclBwC1SqkPbxL+dtzudWsIgrA7L5P2CqSkpCi69xu5OOnm7TX1sfMBYM7MKaI7HwAGDYjBrLdeqUWJag+D0eSVfPvOjz36jlx48+ZNub3yNSrA5vh4r9hx09dkZmS/WZ8WeeXp1qUjpr423uHnpk+ZgK6PRdeCRLUPy7LIyMx+a8zEWWs2x8d71VS22ikgJSVF8fy46auycnPH1qeFXnloisL+HWvRtk0Lp55PupmMJ4eNq5dTAVAy9WkDtVs2rVk0vmXLlpaqylQ5AgiCwIyeOHNhdm6epJ1P0zQ0Gm/IZO6xF42OHe505wNAq5bNEDtqqFtkkclk0Gi8QdO0W+oTg83GIzc3N3b8K//6ShAEpqoylUYAQRDIgUPHTbiVfGeVFMM+QRB4dsRgvDR2FKLatwHDMOBsNiSn3MPxE39h977DOHMu0eF6aZpGwqEtaBIe6pJ89+6nIWZgrFOjQJfO0Rj2dH883qsbIps2Bk1RYFkWFy9dw9oNv2H7rt8l2XIyDIPmkU2mHN674ceHdweVFGDcxJmd/jp7/pjBaKpx7nAHcrkMy5d+gQH9etdY7kLiFSxauhJHjp4UXffTg/rhx2VfuioiAODVN9/D/oPxosv379sLs996FVGPtq2x3MG443hjxgewWGp/y6lWKXU9u3WNWbNiwYXyn1eYAlJSUhSJV65+LUXnA8CCzz6w2/kA0CGqHdauWIz1q79B47AQUXU/98wQV8UrY9SIwaLKNWkchg1rluLnFYvsdj4APNn/cfzv/PddFU8UBqPJ++yFi9+mpKQoyn9epgCCIBCT3vhgUlGR7nEpBOrV4zE8O+Iph57p83h3HNq7AS/YmZf9fDXoF9PdFfEq0L9fL/j51rwDHhM7HIf2rEdMr64O1f3cM0+je9dOrognmmKdvuer0z58SRCEspGfevCPxo3b+R88cnST2WLxlkKYeR+9jealtnhHkMkYDBrQB42CtDiacAp8FXPomNjhGPCE+/SYoijcT01H4uVrVfyNxPv/mooP35kOGVPlOssuPt5e2LXvsKti2oXneVgs1k5eCmH1zp07zUDpCCAIArF28+ZJRpNJ3PjqIiqlEk/06eFSHS+OHonVPyyEt5e60t+GDxnoUt1VMXJYZROyt7cXfv5xEaa+9pJLdffv1wtKpcJ+QTdgNBnDft70+4QHowAJAGfPnlVmZ+e/KdWWLzqqrVu2Q0/07Ykdv65ASHBQ2WdKpQIdoh5xue6H6dShfYVOCgsNxs7NK9E3xjVFBkpW6VHt2rhcjxhsNh7ZOTnTU1NTFUCpAvz7k6UDTGZzU0kkANCimfuaat2qOTb/8h202gAAQOeOj4JxciiuCYZhyhQrwN8P63/6Bq1aRLqt/mZOTIfOYjRZmk2bObcfAJCCIFBZufmjpTwLf9BZ7iKyaWOsW/U1fHy80fWxDm6tuzzdHusIX40PNv28zK1KDADBQYFura8mWJZFembeGEEQKDojI0Ou0+trPiN1M7Ux37Vr2wrrV38Di6VKi6db6N6tE2J6d3PJulgdcrndcxu3UqzXDcrIyJDT0+bM7WjlWPe+knYgXPNEq5aO0e1gq0W7fY+unUBRdg9QnYIka+c3qQ4ry2lnzJ4XTeblFcVI7Qql1xtqrW6KouwXcrru2ul8ANAbjLVWd1VwHIes/IIY0qC3tpHagbOgsEjS9uoDhYXFkrbH8zxMRlNr0mw2N5e0ZQB37t6Xusk6T/Kde5K3aTZbmpM2jmssdcPXbtyWusk6z40k6X8TluWakDbeJonptzzZObnIyy+Qutk6S05uPnJy8yVvV+AFb5IXhMq2VAm4kZTsiWbrJNdu3PJIu7wgeJHw0HWtxMvXPdFsneTyFc/8FgJ4ee3ta+wQnyDeueOfTpwDji7uxqUTGZVSieiotmgeGYFGjbSQy0ps8CaTGfkFRUi5cw/Xk5KRnZNb6dnTf1+ATqeHt7ckvid1lqIiHc5W4/IWpA1E29bNEdm0Mfx8NWUWVLPFiuzsXNxKvovES9dgNJmcbt8pBejV4zFMfnk0nujTQ9SpXkFhEa5eu4lLV24gPuEkTv99ARzHIT7hVK0c3dYn4o+fAmezgaZpdO/aEU/06Yn2j7RG2zYt7DqhACV2/SPHTmHlmo04dfqcw+0TLR6NEUwmcdfJ5HIZFnz2gcOePA+j0+lx9PifKCrWYdzoZ1yqq77zy8bt8PP1QZ/e3VweDbft2I93PvpctI+hUqkQrwAEQeCn5QtF+fA14DkOxh3H5DfmiPI2VioV9q+GPeDZEYMbOr8e8GT/x/HMcHFOrICIu4EPeGnsKKcEakB6xo8RP62KUgCaphHVXhqXpQZcJ6p9W9AiT0VFKYBSIa8VN6sGage5XCb6ep0oBTBbrPX2guT/R1iWFR3gQpQCsCyL5BTpjysbcI7klHuiX1jRi8DjJ/5yWqAGpOXYH6dFlxWtALsluLnSgHvYtVd8X4lWgDPnEnH+4hWnBGpAOs6cS8SFRPH95NBp4OJlKx0WqAFpWbxslUPlHToMOnL0JI4d/xN9HnffzVtPYDPlgjNmQmBLPHEJRgVaFQxKKd3ljNog7ugJHDv+p0PPOHQYBACNw0JwaO8GeKlVjsrnMSz5V2FI3gtjWgIs2edhs1btgUvJfSAP6gRVWB94RQ6BzL/+GL90egMGDBmLtPRM0c84dBhUnhdGDcV/vpzrqIySIvAsdElbUHDxW1hyLwEEAUYuh0ImBy2TgaIokGTJDMjzPGw2GzirFWaLFazVDAgCFIFR8O0wDd4tnwNBShfbxxlmvfsJtvy216FnnFYAAPj4w1l4ZcJoh5+TAn3KPuQcnwNWdx8yuRJqby+ovbxAijSP8jYbDHo9DDo9rBYTGJ8IBD2+AOqm4g9ZpOTH1RvwyRffOPycSwpAkiRWff8VBroxEIOr8NZiZMVPg+7WDsjkSmj8/aBUuTZVmQwGFBYUgLWY4d1yFBr1XQJSJrkjdbXEHzuJCa/PhjNX+11SAADwUquw49eVaNNa8rsllbAWJCFtzyhwuvvQ+PvBW+MLgnDPfTtBEKArLERRQQEYnwiEDt0Gma/7L4g6StKtFIx4/hXodHqnnnfIH6Aq9AYjxr8yE7eS77hSjcuYcy7g/raB4I0ZaBQaCh9fP7d1PlDiDOPj54eg0FBwhjTc39YflpyLbqvfGZJupWDMy9Oc7vwHuOwVnJGZjefGTsGVa0muVuUU1oIkpO0cAYI3olFoCGSK2gu1IlcoEBwaAsJmROquEbAWesaf/9KVG3hu7BRkZVd2tnUUt7iF5+YVIHbcVKcCOroCby1G2p5RgM2AoJBg0BIcWdMMg6CQYAicHul7RoG36mq9zfJcSLyCMS9PQ35BoVvqo/wbRXzsyvVwpVKBTh3aYfDAvggKCkTjsNCy7VVtk3n4VZgz/0ZQSDAYCQMskBQFuUIGXW4q2OI78G4+UpJ2bTyPzIwchIQEQaFQICc336W8BgxDO7cI9PfzxYihAzF8yEB07NBetPeJO9Gn7EP6vtHwDQiAj6+f/QcegrOaYCjMAgCofRuBlikdrqO4IB+F+fkIG7oV6ghJg6wAKLnjf+7CFezaexA79xxy+Nq9Q7sAmqLw5IAYPPfMEPSL6e5RDyGBZ3FnXQcQ1lw0Cgt1eMEn8Dxy718BbysZ+UiaRmB4OxAOjlyCICAzNQ2EMgQRY8961Fj04H7A1u37cCguQZQ/gFKpsH8WQFMURscOx9TXX3I58LK70N3cClZ3H9oQxzsfAGysuazzAYDnONhYM2h5ic1A4HnYWDMoRlGjUhAEAY2/H3IzU6C7uQ0+rV9w/Mu4CYZhMGhADAYNiMG9+2lYtnwtNm/dbVcRalwDdOvSEWuWL8To2OHQ+NQd40dm3BRQNh38AuyHNuKsJujy0mAxFIJm5CApBgRJwaTPg1AaGYWkaXj5lSgTZzUhP+0GjEU5MOnzIFdqQFLVvyeMTAaT0QRL4W1o2k1y23d0BY3GBwOfeByDB/bF9aRbSEvPqrIcw9BV7wIoisR7s6diy7rv0LqV54085bHkX4Ul9xLUIm7RCDyPgoxbMOsLYNYXoCDzFgSeB0GS8AtuCYWXHxRefvALbln2phsKs8pGB57jYCi0f7ii8vKCOecirPl168Zzm9bNsWXdD5gz6/Vq4xtV+lQmk+GHJZ9j2pSXJVvNO4IheS9AEFB72VeA6oZ6AKBlCmiCmkIT1BS0zDXbgVepLPo7+1yqpzagKBIzpk7Cd19/VqWncIUeJggC//niQzz1ZD/JBHQUY1oCGLlC1MEOxShAlru8StI0KKbmzlb7Nip7hqRpqH2D7bZD0hRkciWMqUftlvUUQwY/gSULP660ZqowuY2OHe7QtSJPYMk+D5VCnM/7g6H+wTCu9g0GQZJgLVak302DvjQyl9rHGyERYZAr5aBlSgSGtxO1CCyPTCGDKfu8c19KIoY+1R/xx07i1217yj4r+3YMw+CdWVM8IphYbKZc2KzFoB3IKfTwUM9arEhKvI6ivELYbDxsNh7FBUW4dfkG2NJbtQRJgparyjqfYy3g2JojkDIMA5ulCDaz9LF+HOG92VMrXOkvU4BePR6DNtDfI0KJhTOWrGZrNDwJAoyF2SjMSoaxMBt46JZs+t002LjKWyMbZ0P63bRKn+ty7yPv/lXk3b8KXW714e2o0h+VM4r3yPEEWm0AenXvXPb/MgVo3bKZRwRyBJ4tOfkialAAY1EOdPlpsBiKoMtPg7E4p8Lf9TUEZNQXVrTrc6wFxuL/HrgYi3OrHQkIouSnFKyunc5JQatyfV2mAP+UdO9WS8UOsJoc6BBpw/V6jPKxA8oUIOlWikeEcQSSKdluCTVYt2TyittDmbLi/9U1GLS8fH0q/J9m5FD5/NdTWOWjBc1UfegkCKVGpTrkLVQdSTf/G6KvbDVw4tQZ5OTm1+l1AK1qBAA1mjdVGi1AlLz5MqVXyf/LERIRBoNOX2kdQDE0QiPCKtXnHdgYSk1JRpLqOh8AbKXWVKpUxrpKdk4uTpaLJVQ2AnAch68Wfe8RocRCKQNByX3A1XQEShBQaYLgG9wMKk0QHh7X5Uo5WkW1gSbAFxRFgaIoaAL90CqqDRhZ1QdcNCOvsfMBgLWyoOS+oBR19wUCgC8Wfofypv8KdoBNW3ejZ/fOddoWIA/qBHO2yMuPggBjUQ6sFj1k8tLRgCDAyGWIaFV9uhdnjoqtFivkQXX7wsy2HfsruY5XsHIIgoDZ73+GfQfEZ8mUGlVYDFirGbyI4057O4KqqO78oCZsNg5Wiwmq8L5iv4bk7N53GHM+/LzS55XMXFarFW/M+ADffLfaKVfj2sYrciggCDDo7a/undkR1HR+UB3GUlm8It2XrdRd2Gw8Fi1diTdnza3Se6hKO6fNxmPB4uV4ftwbuHbdM46P1SHzbwNFYBQMIrxha9oRcFYTirLvoCj7DjjrfyNtOnN+YCg2QKHtAJlfK7FfQxKuXEvCqLGvY9GSFdVu82v0B0hLz8TGzTuRlp6JNq2aQ6PxqbKc1BCMCkU3t0Mml4OpwSzMyFUgKQoEQULlE1i6IyAg8Dzy026AtRjBWc2wGAuh8taCIAgQBAG5UgOBt4GWKeETGAGKrt77yWQwQFdUAG2vzyAPaFcL39Zx7t5LxfwvvsGH8xbUeFfQIZ9AmqIwsH8MRo18Cv379vSwSxiHO+s7ApYsBIeFOewVxFmMyEu7UeGzgLDWZR5BouUocwkLQ9MXzwCE9L6RD7BarThy9CS27tyPw3HHRbuEOeUU6qvxwfAhAzFi6EB06tDeI8pguHsAaXti4esfAB8/x5xCBZ5HbuoV8JxrPoFFBfkoys9H2LDtUDfp79Cz7oBlWZw9fwk79xzC7n2HUVjkWN4hl6+GASUxBB9p0wK9e3ZFz26d0LtnV9C0NG9CxsGJ0N/ajqDQUMgdvBDCWc0VjokddQqxmE3ITs+Ad6tYBA9Y4dCzzmLjeVy4eAWn/z6P4yf+xt/nLsJsdj5PoiinUHtwHIfEy9dx514aBg2IkazzAaBR3yUwZ51FTlY6gkNDHLoY8uCY2BlYlkVOVjYYn0gE9fnaqTqcgSJJ0BSF71esc1vmNbf4fGkD/bFt/Q/o3PFRd1QnGlLmjbBhv4GgvZCdkQmOZWu9TZZlkZORAYL2QdiwbSAZaTPuREc9gk1rlyEwwPG7EFXhsgKEhQZj24bltZJOVQwy3xYIH74TAqVGZnoGLGbnpzN7WMwmZKWnQ6C8ED58BxiNZ47Q27Vtha0bfqiQNd1ZXFIAL7UKa1csQrPIJi4L4gpybTQaj4oDrQ5Ddno6igvyRYVLF4sgCCgqyEd2egZodRM0ee4I5Npot9XvDC2aNcX6n5a4nGPAaQWgKBLLFs+vM27jMt/maPL8H/Bq8SwK8/ORmZoGo8H1FLUmgwGZqWkoys+Hd6tYNHnhuMfe/Idp1SISP3zzmUtX85y+HDrvo1kYNfJppxuuDQhKDu/mI6Bo1BnG9FPQ5d2HyWgCzwtgaEb0Ns9m46Av1qEgJxe6okLQXhEIfnIV/DvOBEF5JMlatTSNCIeXlxpHHYwOBrhwOXT0c8Ow8IuPHG5QSgSeg+7mNhReXAZzaTAHmVwJmUIGhmFAUTRIsuTN4XkbbDauJMiy2QqrpcQ0rNB2gF+H6fBu+axHjTxiePvd+dj82x77BcvhlB2gSXgoDu5ZX6/CxFnzr0N/Zx+MqUdLwsRZqt5CUXJNSZi48L4lYeLqmG2/JowmEwYOHYe791JFP+OUAmxYsxQxvbo6I2OdwWbOLwkUaS1ZIxAydUmgyDruzGGPowmnMG7yTNHlHTYEDejXu953PgBQCv9639lV0TemB/rG9MDRhFOin3FoFzBzWt24/dpA9cyZ8ZpD5UUrQJfO0egQVTeOOxuonuioR9AxWnw/iVaAYU9Lf9rVgHM4ko1VtAL07ln/5/7/LziyThOlAAzDeNzc24B4mjeLcG/aOIVc5pFIYA04B03T7k0bZzJbXIpH14C0WCxW96aN4zgOl67csF+wgTrBxUvX3J827uf125wWqAFpWbdpu+iyohVg+67fcTDuuFMCNSAdBw4nYPuu30WXd+g4eP/BowgLDcYjbVs6Kx8AoKhIhwOHE3DmXCKi2rd1qa76zi8bt+PuvVSEBAdB7mK84y2/7cXMdz6BTeTwzzC0Y2cBVqsVM9+Zh01bd+OVCaNF3w/IzSvAtRs3cenydRw5dgpnzl4EZ7Nh+dIvHGn+H4nGxwtTZ34EmqLQtUsH9I3pgah2bdC2TQsE+Nv3+2NZFnHxJ7Dip404feaCw+275BauVCoQ1a4NmjWLQEgjLRSKEg3WG4woLCxGyp37uJ50Czm5lQMn0TSNS38dcNmlqb5TXKxDVLfBqGoU1gb6o23rFmga0Rh+vhqo1SW3lM1mCzIys5Gccg+JV67Dlf5z+V6Aszzesys2/rxU8nbrIs+Pn4qTf56VvF2XU8a4Qr8+PTzVdJ2jX5+eHmubBOARC09U+/qTlLG2efSR1h5plwBpIUmCcN111gnqijdxXcDVXZWzkAShJymSkjbpDYAgbSD8fDVSN1tn8ffzhVZrP/S9uyFIQkdSNF19+Mtaom0dyDNY12jrgRGRYeh7pFIplzwESNOIxlI3WefxxG+iVCpukSq1/IbUeQEC/H0lba8+IPWUSJIkFEpFEhkQoEkoHz1aClQu5vOtCbFm0LpW9wMjj1TQNI2QwIBj5LIF88/LaCZPysYFuO/iZnnOXbiMv5wwh4rl1OlzTplbxcDztfObVIeMoXMWL5ibSIaEhFh8vNUHpGy8NiyPl67cwIuTZuBUuTCo7ubU6XOY+Pq/aiVNrsXifKQPZ/D29tkfEhJiIQmCsDUKDNwkZZyfbDfkvC1Pcso9vPTKTOh0+lp7QwHg9JkLKC7WYeyEt9weXDszy34QS3fBMAyCtP4bCYKwkQDw8dxpcQq5QrJw4beS77qtrmvXbyF23BtlB07nLlwGWwuRQliWxcVLVwEAefkFeHHiW7iRdNtt9Sen3HNbXfZQKeXJy5fMPwaUOoR07tzZ1CjYf1l1qcXcTeKla27ppMPxf+CZ0a9WyKJtMplx/uJVl+t+mHMXLleYujIyszHyhVdx5OhJl+tmWRaJV6RJOUdRJIK02iXh4eFmoFQBCIIQXhs/8ieVUpUuhRBGkwlHjom/v1YVq9f+islvzIHeYKz0t117D7pUd1Vs31V5maTTGzBxymx89+Nal+o+HP9HrayLqkKlVKVOnTxqDUEQAlDOJWzs2LGFoaEh86XaEq5cs9Gp53R6A2a9+wn+Z/6iamMZ79h90K1ezCzLYu/vR6r8m83G4/MF3+Ltd+dXqYxiWLnmV1fEEw1N0wgNDZ0XGxtbFlCwTAEIghDi9q77SePjlSCFMKdOn8O2Hfsdeibu6AkMGDK2UsjzhyksKkZ8guMRM6ptN/6E3bBsm3/bg4FDxjp0MxcoceM6/bc06eZ8NT4nVn07f92Dtx+onDjS0ik6eoZapZTkgOidjz4X5Wh69vwlvDhpBl5+9e0aY9+WZ+t292Xx3LpTnKLeT8vAuMkzMW7yTJy7cNlu+QOHE/Du3C9dFU8UKrWyuEun9lMjIyMrzDWVguwKgkAMHDZ+wq3bKatrYzX9MARB4JnhgzFu9DOIfrQt5HIZOI7D7eS7OPbHaezaexgXEq84XC9FkTh2YAuaRoS7JN/de6no8+Tzov3sy9Mxuh2GDxmImF5dS65r0TQsFisuXrqGXzb+hh27D7g1mll1MAyDZs2bvha3e93K8m8/UE2eLEEQmB59Ry7MyMx+y5kv7iw0RUHtpYLBYKrSR85Rxr4wEl99+r5Ldfzr/U+xaetul2WhaRpqtRIGvdEpZXK6XYpCcIj26z/jd84hCKLSj1rlvo8gCPaXlQvfCQoMWC/V1hAoSQZVVKRzS+cDwK9bd+Hq9ZtOP38j6bbbphKO40q+m4SdT1EkAgMDN69b8Z/3qup8oIaLIS1btrTM+XT2lCBt4Kb6ejHUZuPx0bwFTmU+sdl4vDv3S0k7zJ3QFIVGgYEbZvzPtEktW7as1s5cY89u+fln67G4vXsOHTnhYzJbutXH5JJp6VlgGBrdu3R06Lmvv13l8C6lrsAwDIKDA79ev3rR9Ce6djXVVFZUpgVBEJjBw18anXzv/lKjwVjvfLlIksS3i+dj2NMDRJX//dAxvD79vTqZM8keapVSFx7e+O24vb+sqW7YL4+oCZ4gCPb3XWvX9erapW+Av+9xqf0HXIXnecyYMw+/idjObduxH1NnflTvOp+maWgD/BJienXpHbf3l1ViOh9wIltuSkqK4pU3P3g5LT1rrtFkDKtvP9QLo4bivdlTKzlhZufk4suF3zscbdPTUBQJlVKVGhoaOi9u7y9rCYJwyATqVLpkQRCILVu2+Hy3atvErOzct0xmc6QUNgN3QdM0enXvjJYtSpJHJt1Mxsk/z9arBR/DMFAp5clBWu2SqZNHrYmNjS1+eI8vBpfyZQuCQKSmpiqmzZzbLz0zb0yxXjfIynJajuP+MdnI6wokSZaEfmHoHG9v79+DtAEbli+Zfyw8PNzsTMc/wG0J0wVBoDIyMuQzZs+LzsnL72MwmVuZzZbmLMuFCzzvxwuCmhf4uhVqu45CEqSVJEg9QRKFDEOnKhTy20qV8kZIYMCxxQvmJoaEhFgIgnDLcPV/FX7cBzpdQbAAAAAASUVORK5CYII=" alt="Daizy logo" width="88" height="88" style="border-radius:20px;flex:0 0 auto">
  <div>
    <h1 style="margin:0">Daizy <span>Browser</span></h1>
    <p class="lead">A small, privacy-focused browser. The Chromium engine (CEF) does the page work; every button, tab and menu is our own GTK UI in Rust.</p>
  </div>
</div>
<div class="grid">
  <div class="card"><h2>Privacy</h2><ul>
    <li>Ad and tracker blocking from EasyList and EasyPrivacy lists.</li>
    <li>One fixed user agent and a fingerprint shield for every user.</li>
    <li>Chromium password saving is off; KeePassXC fills logins.</li>
    <li>Privacy panel shows blocked-request counts and has a per-site blocking switch.</li>
    <li>Incognito tabs keep cache and cookies in memory only.</li>
  </ul></div>
  <div class="card"><h2>Tabs</h2><ul>
    <li>Sleeping background tabs give their memory back.</li>
    <li>Vertical tabs, or a tab bar on top. Vertical tabs stay collapsed to icons (the page favicon) and open on hover. Drag a tab to change the order.</li>
    <li>Open tabs come back after a restart (not incognito tabs).</li>
    <li>Right-click a tab to pin it, duplicate it, or close the other tabs or tabs to the right. Pinned tabs stay icon-only at the start, come back after a restart and are skipped by bulk close.</li>
    <li><kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>T</kbd> reopens the last closed tab.</li>
    <li>Incognito tabs with their own store.</li>
    <li>History, jump list and downloads.</li>
    <li>Tab keys: <kbd>Ctrl</kbd>+<kbd>T</kbd>, <kbd>Ctrl</kbd>+<kbd>W</kbd>, <kbd>Ctrl</kbd>+<kbd>Tab</kbd>.</li>
  </ul></div>
  <div class="card"><h2>Page tools</h2><ul>
    <li>Find in page with <kbd>Ctrl</kbd>+<kbd>F</kbd>, showing the match count.</li>
    <li>Zoom, print and dark mode.</li>
    <li>Downloads can be paused, resumed and canceled from the Downloads window.</li>
    <li>Site permissions for camera, microphone, location and notifications (default deny, per-site decisions).</li>
    <li>Right-click menu with Back, Forward, Reload, Copy, Paste.</li>
  </ul></div>
  <div class="card"><h2>Shortcuts</h2><ul>
    <li><kbd>Ctrl</kbd>+<kbd>L</kbd> address bar, <kbd>Ctrl</kbd>+<kbd>F</kbd> find in page, <kbd>Ctrl</kbd>+<kbd>K</kbd> jump list.</li>
    <li><kbd>Ctrl</kbd>+<kbd>H</kbd> history, <kbd>Ctrl</kbd>+<kbd>J</kbd> downloads.</li>
    <li><kbd>Ctrl</kbd>+<kbd>P</kbd> print, <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>P</kbd> privacy, <kbd>Ctrl</kbd>+<kbd>Q</kbd> exit.</li>
    <li><kbd>Ctrl</kbd>+<kbd>+</kbd> / <kbd>Ctrl</kbd>+<kbd>-</kbd> / <kbd>Ctrl</kbd>+<kbd>0</kbd> zoom.</li>
  </ul></div>
  <div class="card"><h2>Files</h2><ul>
    <li>Keybinds: <code>~/.config/daizy/keys.conf</code></li>
    <li>History: <code>~/.config/daizy/history.tsv</code></li>
  </ul></div>
  <div class="card"><h2>Version</h2><ul>
    <li>Daizy {{VERSION}}</li>
    <li>Engine: CEF 158, Chromium 158</li>
    <li>Built with Rust and GTK 3.</li>
  </ul></div>
</div>
</div></body></html>"###;

#[link(name = "gdk-3")]
extern "C" {
    fn gdk_x11_window_get_xid(window: *mut gdk::ffi::GdkWindow) -> c_ulong;
    fn gdk_x11_display_get_xdisplay(display: *mut gdk::ffi::GdkDisplay) -> *mut std::ffi::c_void;
    fn gdk_x11_screen_lookup_visual(
        screen: *mut gdk::ffi::GdkScreen,
        xvisualid: c_ulong,
    ) -> *mut gdk::ffi::GdkVisual;
}

#[link(name = "X11")]
extern "C" {
    fn XSetInputFocus(
        display: *mut std::ffi::c_void,
        focus: c_ulong,
        revert_to: c_int,
        time: c_ulong,
    ) -> c_int;
    fn XMoveResizeWindow(
        display: *mut std::ffi::c_void,
        w: c_ulong,
        x: c_int,
        y: c_int,
        width: std::ffi::c_uint,
        height: std::ffi::c_uint,
    ) -> c_int;
    fn XMapWindow(display: *mut std::ffi::c_void, w: c_ulong) -> c_int;
    fn XUnmapWindow(display: *mut std::ffi::c_void, w: c_ulong) -> c_int;
    fn XFlush(display: *mut std::ffi::c_void) -> c_int;
    fn XDefaultVisual(display: *mut std::ffi::c_void, screen_number: c_int) -> *mut std::ffi::c_void;
    fn XVisualIDFromVisual(visual: *mut std::ffi::c_void) -> c_ulong;
}

#[link(name = "gtk-3")]
extern "C" {
    fn gtk_disable_setlocale();
}

fn x_display() -> Option<*mut std::ffi::c_void> {
    gdk::Display::default().map(|d| unsafe { gdk_x11_display_get_xdisplay(d.to_glib_none().0) })
}

/// Give the X keyboard focus to our GTK window, so the address bar can get keys.
fn window_xid(window: &gtk::Window) -> Option<c_ulong> {
    window
        .window()
        .map(|w| unsafe { gdk_x11_window_get_xid(w.to_glib_none().0) })
}

fn take_x_focus(top_xid: c_ulong) {
    if let Some(display) = x_display() {
        unsafe {
            // 2 = RevertToParent, 0 = CurrentTime
            XSetInputFocus(display, top_xid, 2, 0);
            XFlush(display);
        }
    }
}

type TabId = u64;
type BrowserHandle = Rc<RefCell<Option<Browser>>>;
/// The CEF threads send UI events to the window thread through this channel.
type UiSender = mpsc::Sender<UiEvent>;

#[derive(Clone, Debug)]
enum UiEvent {
    Title { tab: TabId, title: String },
    Address { tab: TabId, url: String },
    FaviconUrl { tab: TabId, url: String },
    FaviconImage { tab: TabId, png: Vec<u8> },
    Loading {
        tab: TabId,
        is_loading: bool,
        can_back: bool,
        can_forward: bool,
    },
    Progress { tab: TabId, progress: f64 },
    /// A request was blocked by the ad/tracker filter in this tab.
    Blocked { tab: TabId, host: String },
    OpenTab { url: String },
    ReopenClosed,
    CloseTab { tab: TabId },
    OpenFind,
    CloseFind,
    FindResult { tab: TabId, count: c_int, active: c_int },
    FocusUrl,
    ShowDownloads,
    OpenNewWindow,
    Print,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Exit,
    Reload,
    ToggleDark,
    OpenIncognito,
    OpenJump,
    OpenHistory,
    OpenPrivacy,
    OpenKeepass,
    /// Fill the login and the one-time code of the active page again.
    AutoFill,
    NextTab,
    PrevTab,
    /// 1-based tab number; 9 means the last tab.
    SelectTab(usize),
    Download(DownloadUpdate),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum DownloadState {
    Started,
    InProgress,
    Done,
    Failed,
    Canceled,
}

#[derive(Clone, Debug)]
struct DownloadUpdate {
    id: u32,
    name: String,
    path: PathBuf,
    received: i64,
    total: i64,
    state: DownloadState,
    paused: bool,
}

/// CEF callbacks used to pause, resume or cancel active downloads by id.
type DownloadControls = Rc<RefCell<HashMap<u32, DownloadItemCallback>>>;

thread_local! {
    static DOWNLOAD_CONTROLS: DownloadControls = Rc::new(RefCell::new(HashMap::new()));
}

fn display_url(url: &str) -> &str {
    // Pages built by the browser itself have no place in the address bar.
    if url == home_url().as_str() || url.starts_with("data:text/html") { "" } else { url }
}

/// Where downloads are saved: the XDG Downloads folder, else `~/Downloads`.
fn downloads_dir() -> PathBuf {
    glib::user_special_dir(glib::UserDirectory::Downloads)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| glib::home_dir().join("Downloads"))
}

/// Remove path separators and control characters from a suggested file name.
fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').to_string();
    if trimmed.is_empty() { "download".to_string() } else { trimmed }
}

/// Return `dir/name`, or `dir/name (1).ext`, `name (2).ext`... if the file exists.
fn unique_download_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let path = Path::new(name);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for n in 1..1000 {
        let candidate = dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-{}{ext}", std::process::id()))
}

fn human_bytes(bytes: i64) -> String {
    if bytes < 0 {
        return "unknown size".to_string();
    }
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn normalize_url(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed == "daizy://home" || trimmed == "daizy://newtab" {
        return home_url().to_string();
    }
    if trimmed.starts_with("http://") {
        if let Some(host) = url_host(trimmed) {
            if !is_local_host(&host) {
                return format!("https://{}", &trimmed["http://".len()..]);
            }
        }
    }
    if trimmed.contains("://") || trimmed.starts_with("about:") || trimmed.starts_with("data:") {
        return trimmed.to_string();
    }
    let looks_like_host = trimmed.contains('.')
        && !trimmed.contains(' ')
        && !trimmed.starts_with('.');
    let looks_like_localhost = trimmed.starts_with("localhost");
    if looks_like_host || looks_like_localhost {
        format!("https://{}", trimmed)
    } else {
        format!("{}{}", search_url(), url_encode(trimmed))
    }
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn new_tab_html() -> String {
    let chars: Vec<char> = BRAND.chars().collect();
    let split = chars.len().saturating_sub(2);
    let head: String = chars[..split].iter().collect();
    let tail: String = chars[split..].iter().collect();
    NEWTAB_HTML
        .replace("{{BRAND_HEAD}}", &head)
        .replace("{{BRAND_TAIL}}", &tail)
        .replace("{{ACCENT}}", ACCENT)
        .replace("{{SEARCH_URL}}", &search_url())
}

/// The home page as a `data:` URL, built once from the brand constants.
fn home_url() -> String {
    let index = SEARCH_INDEX.load(Ordering::Relaxed);
    if index == CUSTOM_SEARCH_INDEX {
        format!("data:text/html;charset=utf-8,{}", url_encode(&new_tab_html()))
    } else {
        static URLS: [std::sync::OnceLock<String>; 3] =
            [std::sync::OnceLock::new(), std::sync::OnceLock::new(), std::sync::OnceLock::new()];
        let idx = index.min(URLS.len() - 1);
        URLS[idx]
            .get_or_init(|| {
                format!("data:text/html;charset=utf-8,{}", url_encode(&new_tab_html()))
            })
            .clone()
    }
}


fn about_url() -> &'static str {
    static URL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    URL.get_or_init(|| {
        let html = ABOUT_HTML.replace("{{VERSION}}", env!("CARGO_PKG_VERSION"));
        format!("data:text/html;charset=utf-8,{}", url_encode(&html))
    })
}

fn fingerprint_conf_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("fingerprint.conf")
}

/// (force_utc_timezone, spoof_language, spoof_ua). Defaults keep previous privacy behavior.
fn load_fingerprint_conf() -> (bool, bool, bool) {
    let mut force_utc = true;
    let mut spoof_language = true;
    let mut spoof_ua = true;
    if let Ok(text) = std::fs::read_to_string(fingerprint_conf_path()) {
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("force_utc=") {
                let v = v.trim().to_ascii_lowercase();
                force_utc = !(v == "0" || v == "false" || v == "no");
            } else if let Some(v) = line.strip_prefix("spoof_language=") {
                let v = v.trim().to_ascii_lowercase();
                spoof_language = !(v == "0" || v == "false" || v == "no");
            } else if let Some(v) = line.strip_prefix("spoof_ua=") {
                let v = v.trim().to_ascii_lowercase();
                spoof_ua = !(v == "0" || v == "false" || v == "no");
            }
        }
    }
    (force_utc, spoof_language, spoof_ua)
}

fn save_fingerprint_conf(force_utc: bool, spoof_language: bool, spoof_ua: bool) {
    let path = fingerprint_conf_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let text = format!(
        "force_utc={}\nspoof_language={}\nspoof_ua={}\n",
        if force_utc { "1" } else { "0" },
        if spoof_language { "1" } else { "0" },
        if spoof_ua { "1" } else { "0" }
    );
    let _ = std::fs::write(path, text);
}

/// The fingerprint script with the user's page language in it, so the browser
/// never says one language to a page and sends another to the site.
fn shield_js() -> String {
    if std::env::var("DAIZY_NO_SHIELD").is_ok() { return String::new(); }
    let (_force_utc, spoof_language, spoof_ua) = load_fingerprint_conf();
    let mut js = SHIELD_JS.to_string();
    if spoof_language {
        let code = preferred_language();
        let short = code.split_once('-').map(|(s, _)| s.to_string()).unwrap_or_else(|| code.clone());
        js = js
            .replace("['en-US', 'en']", &format!("['{code}', '{short}']"))
            .replace("() => 'en-US'", &format!("() => '{code}'"));
    } else {
        // Keep native language: remove the spoof lines so JS and HTTP both use
        // the browser's real language.
        js = js
            .replace("defNav('language', () => 'en-US');", "/* language: native */")
            .replace("defNav('languages', () => ['en-US', 'en']);", "/* languages: native */");
    }
    if !spoof_ua {
        // Keep native UA/client-hints signals to avoid bot/PO-token mismatches.
        js = js
            .replace(
                "try { def(NavProto, 'userAgentData', () => uaData); } catch(e) {}",
                "/* userAgentData: native */",
            )
            .replace("defNav('vendor', () => 'Google Inc.');", "/* vendor: native */");
    }
    js
}
fn language_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("language.conf")
}

/// The page language the user picked last; English if the file is missing.
fn preferred_language() -> String {
    let Ok(text) = std::fs::read_to_string(language_path()) else {
        return "en-US".to_string();
    };
    let code = text.trim();
    if code.is_empty() {
        "en-US".to_string()
    } else {
        code.to_string()
    }
}

/// `de-DE` becomes `de-DE,de` for the Accept-Language header.
fn accept_language(code: &str) -> String {
    match code.split_once('-') {
        Some((short, _)) => format!("{code},{short}"),
        None => code.to_string(),
    }
}

/// JavaScript that turns the dark style sheet on or off in the current page.
fn dark_script(on: bool) -> String {
    let class = if on { "daizy-dark" } else { "daizy-light" };
    format!(
        "(function(){{try{{var p=location.protocol;\
         if(p==='data:'||p==='about:')return;\
         var e=document.documentElement;\
         var s=document.getElementById('daizy-dark');\
         if(!s){{s=document.createElement('style');s.id='daizy-dark';\
         (document.head||e).appendChild(s);}}\
         s.textContent={DARK_CSS:?};\
         e.classList.remove('daizy-dark','daizy-light');\
         e.classList.add('{class}');}}catch(e){{}}}})();"
    )
}

struct Tab {
    id: TabId,
    label: gtk::Label,
    tab_button: gtk::Button,
    /// The close button of the tab. Hidden when the bar is collapsed.
    close: gtk::Button,
    /// The favicon shown when the vertical bar is collapsed.
    favicon: gtk::Image,
    viewport: gtk::DrawingArea,
    browser: BrowserHandle,
    /// True for a tab that uses the in-memory store.
    incognito: bool,
    title: String,
    url: String,
    /// The last address written to the history, so one page is written once.
    recorded_url: String,
    loading: bool,
    can_back: bool,
    can_forward: bool,
    /// True while the page is unloaded to save RAM. `sleep_url` keeps the
    /// address of the page, so it loads again when the tab is selected.
    sleeping: bool,
    sleep_url: String,
    /// When the tab was shown last. The sleep timer counts from this time.
    last_used: std::time::Instant,
    /// Requests cancelled on the page currently loaded in this tab.
    blocked_count: u32,
    /// Blocked hosts of the current page and how many requests each made.
    blocked_hosts: HashMap<String, u32>,
    /// True for a pinned tab: icon-only and kept at the start of the tab bar.
    pinned: bool,
}

/// A tab the user closed, kept so Ctrl+Shift+T can open it again.
#[derive(Clone, Debug)]
struct ClosedTab {
    url: String,
    title: String,
    incognito: bool,
    pinned: bool,
}

const CLOSED_TABS_LIMIT: usize = 20;

struct AppState {
    tabs: Vec<Tab>,
    active: usize,
    next_id: TabId,
    /// Requests blocked in every tab since this process started.
    blocked_session: u64,
    /// Recently closed tabs, newest last.
    closed_tabs: Vec<ClosedTab>,
}

impl AppState {
    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }
    fn find_index(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }
    fn find_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }
}

type SharedState = Rc<RefCell<AppState>>;

fn browser_host(tab: &Tab) -> Option<BrowserHost> {
    tab.browser.borrow().as_ref().and_then(|b| b.host())
}

fn with_browser(tab: &Tab, f: impl FnOnce(&Browser)) {
    if let Some(b) = tab.browser.borrow().as_ref() {
        f(b);
    }
}

/// Zoom the active page. `None` resets to 100%, `Some(step)` adds a step.
fn zoom_active(state: &SharedState, step: Option<f64>) {
    let st = state.borrow();
    if let Some(tab) = st.active_tab() {
        if let Some(host) = browser_host(tab) {
            let level = match step {
                Some(step) => ((host.zoom_level() + step) * 10.0).round() / 10.0,
                None => 1.0,
            };
            host.set_zoom_level(level.clamp(0.25, 5.0));
        }
    }
}

/// Open the print dialog of the active page.
fn print_active(state: &SharedState) {
    let st = state.borrow();
    if let Some(tab) = st.active_tab() {
        if let Some(host) = browser_host(tab) {
            host.print();
        }
    }
}

/// A fresh cache root for one extra window. CEF allows one browser process
/// per cache directory, so each window needs its own root. The pid alone is
/// not enough: two windows opened from the same window share that pid.
fn new_window_root() -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    glib::user_cache_dir()
        .join(BRAND.to_lowercase())
        .join(format!("window-{}-{}-{}", std::process::id(), seq, nanos))
}

/// A second window is a second Daizy process. CEF allows one browser process
/// per cache directory, so the new process gets its own in-memory store root
/// and no disk cache. Cookies from this window are not in the new one.
fn open_new_window(url: &str) {
    let Ok(exe) = std::env::current_exe() else { return };
    let root = new_window_root();
    let _ = std::fs::create_dir_all(&root);
    let result = std::process::Command::new(exe)
        .arg(url)
        .env("DAIZY_WINDOW_ROOT", &root)
        .spawn();
    if let Err(err) = result {
        eprintln!("DAIZY: could not open a new window: {err}");
    }
}

/// The URL of the active tab, else the home page.
fn active_url(state: &SharedState) -> String {
    let st = state.borrow();
    st.active_tab()
        .map(|tab| tab.url.clone())
        .filter(|url| !url.is_empty() && !url.starts_with("about:"))
        .unwrap_or_else(|| home_url().to_string())
}

/// Free the memory of a tab that stayed in the background. The tab keeps its
/// address and title; the page loads again when the tab is selected.
fn put_tab_to_sleep(tab: &mut Tab) {
    if tab.sleeping || tab.loading || tab.url.is_empty() {
        return;
    }
    if tab.url.starts_with("about:") || tab.url.starts_with("data:") {
        return;
    }
    tab.sleep_url = tab.url.clone();
    tab.sleeping = true;
    let blank = CefString::from("about:blank");
    with_browser(tab, |b| {
        if let Some(frame) = b.main_frame() {
            frame.load_url(Some(&blank));
        }
    });
    dbg(format!("tab {} sleeps, url={}", tab.id, tab.sleep_url));
}

/// Load the page of a sleeping tab again.
fn wake_tab(tab: &mut Tab) {
    if !tab.sleeping {
        return;
    }
    tab.sleeping = false;
    let url = std::mem::take(&mut tab.sleep_url);
    if url.is_empty() {
        return;
    }
    dbg(format!("tab {} wakes, url={url}", tab.id));
    with_browser(tab, |b| {
        if let Some(frame) = b.main_frame() {
            frame.load_url(Some(&CefString::from(url.as_str())));
        }
    });
}

fn set_browser_visibility(tab: &Tab, visible: bool) {
    if let Some(host) = browser_host(tab) {
        host.was_hidden(if visible { 0 } else { 1 });
        let handle = host.window_handle();
        if handle != 0 {
            if let Some(display) = x_display() {
                unsafe {
                    if visible {
                        XMapWindow(display, handle);
                    } else {
                        XUnmapWindow(display, handle);
                    }
                    XFlush(display);
                }
            }
        }
    }
}

fn resize_browser_to_viewport(tab: &Tab, window: &gtk::Window) {
    if let Some(host) = browser_host(tab) {
        let rect = viewport_rect_in_window(&tab.viewport, window);
        let handle = host.window_handle();
        if handle != 0 {
            if let Some(display) = x_display() {
                unsafe {
                    XMoveResizeWindow(
                        display,
                        handle,
                        rect.x,
                        rect.y,
                        rect.width as std::ffi::c_uint,
                        rect.height as std::ffi::c_uint,
                    );
                    XFlush(display);
                }
            }
        }
        host.was_resized();
    }
}

wrap_app! {
    struct BrowserApp;
    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            if let Some(cmd) = command_line {
                cmd.append_switch_with_value(
                    Some(&CefString::from("ozone-platform")),
                    Some(&CefString::from("x11")),
                );
                // No hardware video decoding: it asks libva for a driver that
                // many Linux machines do not have, and prints an error.
                cmd.append_switch(Some(&CefString::from("disable-accelerated-video-decode")));
                // Allow software WebGL when the GPU is blocklisted (for
                // example under Xvfb or a VM). Masked WebGL is less unique
                // than no WebGL at all.
                cmd.append_switch(Some(&CefString::from("enable-unsafe-swiftshader")));
            }
        }

        fn render_process_handler(&self) -> Option<RenderProcessHandler> {
            Some(ShieldHandler::new())
        }
    }
}

wrap_render_process_handler! {
    struct ShieldHandler;
    impl RenderProcessHandler {
        /// Called when a frame gets its JavaScript context, before the page's
        /// own scripts run. The shield goes in here, so a page that reads the
        /// fingerprint while it parses gets the masked values. The load
        /// handlers add it again for pages that reload their content.
        fn on_context_created(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _context: Option<&mut V8Context>,
        ) {
            if let Some(frame) = frame {
                let url = CefString::from(&frame.url()).to_string();
                if uses_native_identity(&url) { return; }
                let script = shield_js();
                frame.execute_java_script(Some(&CefString::from(script.as_str())), None, 0);
            }
        }
    }
}

wrap_display_handler! {
    struct DisplayCallbacks {
        tab: TabId,
        tx: UiSender,
    }
    impl DisplayHandler {
        fn on_title_change(
            &self,
            _browser: Option<&mut Browser>,
            title: Option<&CefString>,
        ) {
            if let Some(title) = title {
                let _ = self.tx.send(UiEvent::Title { tab: self.tab, title: title.to_string() });
            }
        }

        fn on_favicon_urlchange(
            &self,
            _browser: Option<&mut Browser>,
            icon_urls: Option<&mut cef::string::CefStringList>,
        ) {
            let url = icon_urls
                .map(|list| list.clone().into_iter().find(|u| !u.trim().is_empty()))
                .flatten()
                .unwrap_or_default();
            if !url.is_empty() {
                let _ = self.tx.send(UiEvent::FaviconUrl { tab: self.tab, url });
            }
        }

        fn on_address_change(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            if let Some(url) = url {
                let _ = self.tx.send(UiEvent::Address { tab: self.tab, url: url.to_string() });
            }
        }

        fn on_loading_progress_change(
            &self,
            _browser: Option<&mut Browser>,
            progress: f64,
        ) {
            let _ = self.tx.send(UiEvent::Progress { tab: self.tab, progress });
        }
    }
}

// ---------------- Jump list (keys.conf) ----------------

/// `~/.config/daizy/keys.conf` holds two-letter keys, one per line:
/// `go = https://example.com`.
fn keys_conf_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("keys.conf")
}

const DEFAULT_KEYS_CONF: &str = "# Two-letter jump keys. One key per line:\n\
#   go = https://example.com\n\
# Press Ctrl+K to open the jump list.\n\
# Type the two letters there to open the site in a new tab.\n\
# Lines that start with # are comments. Daizy reads this file each time\n\
# the list opens, so a new key works at once.\n\
# Examples (remove the # to use them):\n\
#gh = https://github.com\n\
#yt = https://www.youtube.com\n\
#wiki = https://en.wikipedia.org\n";

/// Read the jump keys, newest file first. A missing file is created with the
/// default text, so the list always has a home.
fn load_key_binds() -> Vec<(String, String)> {
    let path = keys_conf_path();
    if !path.exists() {
        write_state_file(&path, DEFAULT_KEYS_CONF);
    }
    let mut out = Vec::new();
    if let Ok(text) = std::fs::read_to_string(&path) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((key, url)) = line.split_once('=') {
                let key = key.trim().to_lowercase();
                let url = url.trim().to_string();
                if !key.is_empty() && !url.is_empty() {
                    out.push((key, url));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The site name of a jump target: the host part of the URL.
fn site_name(url: &str) -> String {
    let rest = url.trim().split("://").nth(1).unwrap_or(url.trim());
    let host = rest.split('/').next().unwrap_or(rest);
    if host.is_empty() { url.to_string() } else { host.to_string() }
}

/// The "Jump to a site" window. Type two letters to open the site, Enter
/// opens the marked row, Esc closes. Taken from the old Daizy browser.
fn show_jump_dialog(window: &gtk::Window, tx: &UiSender) {
    let binds = load_key_binds();

    let dialog = gtk::Dialog::new();
    dialog.set_title(&format!("{BRAND} — Jump to a site"));
    dialog.set_transient_for(Some(window));
    dialog.set_modal(true);
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    dialog.set_default_size(620, 540);

    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.pack_start(&vbox, true, true, 0);

    let title = gtk::Label::new(None);
    title.set_markup("<span size=\"large\"><b>Jump to a site</b></span>");
    title.set_xalign(0.0);
    vbox.pack_start(&title, false, false, 0);

    let hint = gtk::Label::new(Some(&format!(
        "{} key{} in {}",
        binds.len(),
        if binds.len() == 1 { "" } else { "s" },
        keys_conf_path().display()
    )));
    hint.set_xalign(0.0);
    hint.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    hint.style_context().add_class("dim-label");
    vbox.pack_start(&hint, false, false, 0);

    let filter = gtk::Entry::new();
    filter.set_placeholder_text(Some("type two letters — e.g. go, gh, yt"));
    filter.set_icon_from_icon_name(gtk::EntryIconPosition::Primary, Some("system-search-symbolic"));
    vbox.pack_start(&filter, false, false, 0);

    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_activate_on_single_click(true);
    let scroller = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_vexpand(true);
    scroller.add(&list);
    vbox.pack_start(&scroller, true, true, 0);

    let count = gtk::Label::new(None);
    count.set_xalign(0.0);
    count.style_context().add_class("dim-label");
    vbox.pack_start(&count, false, false, 0);

    // Open one jump target in a new tab and close the list.
    let open: Rc<dyn Fn(String)> = {
        let tx = tx.clone();
        let dialog = dialog.clone();
        Rc::new(move |raw: String| {
            let url = normalize_url(&raw);
            dbg(format!("jump to {url}"));
            let _ = tx.send(UiEvent::OpenTab { url });
            dialog.close();
        })
    };

    // The URLs of the rows that are on screen, in order.
    let shown: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

    let refresh: Rc<dyn Fn(&str)> = {
        let list = list.clone();
        let count = count.clone();
        let shown = shown.clone();
        let binds = binds.clone();
        Rc::new(move |text: &str| {
            for child in list.children() {
                list.remove(&child);
            }
            let needle = text.trim().to_lowercase();
            let mut urls = Vec::new();
            for (key, url) in &binds {
                if !needle.is_empty()
                    && !key.contains(&needle)
                    && !url.to_lowercase().contains(&needle)
                {
                    continue;
                }
                let row = gtk::ListBoxRow::new();
                let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                let badge = gtk::Label::new(None);
                badge.set_markup(&format!("<b>{}</b>", key.to_uppercase()));
                badge.set_width_chars(5);
                let texts = gtk::Box::new(gtk::Orientation::Vertical, 1);
                let name = gtk::Label::new(Some(&site_name(url)));
                name.set_xalign(0.0);
                name.set_ellipsize(gtk::pango::EllipsizeMode::End);
                let addr = gtk::Label::new(Some(url));
                addr.set_xalign(0.0);
                addr.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                addr.style_context().add_class("dim-label");
                texts.pack_start(&name, false, false, 0);
                texts.pack_start(&addr, false, false, 0);
                line.pack_start(&badge, false, false, 2);
                line.pack_start(&texts, true, true, 0);
                row.add(&line);
                list.add(&row);
                urls.push(url.clone());
            }
            if urls.is_empty() {
                let row = gtk::ListBoxRow::new();
                row.set_selectable(false);
                row.set_activatable(false);
                let msg = if binds.is_empty() {
                    format!("No keys yet. Add lines like \"go = https://example.com\" to {}", keys_conf_path().display())
                } else {
                    "No match. Change the text, or edit keys.conf.".to_string()
                };
                let label = gtk::Label::new(Some(&msg));
                label.set_xalign(0.0);
                label.set_line_wrap(true);
                label.style_context().add_class("dim-label");
                row.add(&label);
                list.add(&row);
            }
            *shown.borrow_mut() = urls.clone();
            list.show_all();
            if let Some(first) = list.row_at_index(0) {
                list.select_row(Some(&first));
            }
            count.set_text(&format!(
                "{} of {} shown — Enter opens, Esc closes",
                urls.len(),
                binds.len()
            ));
        })
    };

    refresh("");

    {
        let refresh = refresh.clone();
        let open = open.clone();
        let binds = binds.clone();
        filter.connect_changed(move |entry| {
            let text = entry.text().to_string();
            refresh(&text);
            // Two exact letters open at once, like the old browser.
            let typed = text.trim().to_lowercase();
            if typed.chars().count() == 2 {
                if let Some((_, url)) = binds.iter().find(|(k, _)| *k == typed) {
                    open(url.clone());
                }
            }
        });
    }
    {
        let open = open.clone();
        let shown = shown.clone();
        let list = list.clone();
        let binds = binds.clone();
        filter.connect_activate(move |entry| {
            let typed = entry.text().trim().to_lowercase();
            let mut target: Option<String> = None;
            if let Some(row) = list.selected_row() {
                let idx = row.index();
                if idx >= 0 {
                    target = shown.borrow().get(idx as usize).cloned();
                }
            }
            if target.is_none() {
                target = binds.iter().find(|(k, _)| *k == typed).map(|(_, u)| u.clone());
            }
            if target.is_none() && !typed.is_empty() {
                target = binds
                    .iter()
                    .find(|(k, u)| k.contains(&typed) || u.to_lowercase().contains(&typed))
                    .map(|(_, u)| u.clone());
            }
            if let Some(url) = target {
                open(url);
            }
        });
    }
    {
        let open = open.clone();
        let shown = shown.clone();
        list.connect_row_activated(move |_, row| {
            let idx = row.index();
            if idx >= 0 {
                if let Some(url) = shown.borrow().get(idx as usize).cloned() {
                    open(url);
                }
            }
        });
    }
    {
        let dialog_key = dialog.clone();
        dialog.connect_key_press_event(move |_, event| {
            if event.keyval() == gdk::keys::constants::Escape {
                dialog_key.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    {
        // The page holds the X keyboard focus, so take it for the dialog.
        // Give it back to the window when the dialog closes.
        let parent = window.clone();
        dialog.connect_destroy(move |_| {
            if let Some(gdk_window) = parent.window() {
                let xid = unsafe { gdk_x11_window_get_xid(gdk_window.to_glib_none().0) };
                take_x_focus(xid);
            }
        });
    }

    dialog.show_all();
    filter.grab_focus();
    dialog.present();
    if let Some(gdk_window) = dialog.window() {
        let xid = unsafe { gdk_x11_window_get_xid(gdk_window.to_glib_none().0) };
        take_x_focus(xid);
        // GTK sets the X focus again while the dialog settles. Take it back
        // once more, so typed keys go to the filter entry.
        glib::timeout_add_local_once(Duration::from_millis(150), move || take_x_focus(xid));
    }
}

// ---------------- History ----------------

/// One visit: time, address, title.
type HistoryEntry = (i64, String, String);

const HISTORY_LIMIT: usize = 10_000;

fn history_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("history.tsv")
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// One visit per line: time<TAB>address<TAB>title.
fn load_history() -> Vec<HistoryEntry> {
    let mut out = Vec::new();
    let Ok(text) = std::fs::read_to_string(history_path()) else {
        return out;
    };
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(ts), Some(url)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(ts) = ts.trim().parse::<i64>() else {
            continue;
        };
        let url = url.trim();
        if url.is_empty() {
            continue;
        }
        let title = parts.next().unwrap_or("").trim();
        out.push((ts, url.to_string(), title.to_string()));
    }
    out
}

fn save_history(entries: &[HistoryEntry]) {
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    let mut text = String::new();
    for (ts, url, title) in entries {
        text.push_str(&format!("{ts}\t{}\t{}\n", clean(url), clean(title)));
    }
    write_state_file(&history_path(), text);
}

/// Keep one visit of a normal page. The home page and internal pages stay out.
fn record_history(url: &str, title: &str) {
    if url.is_empty()
        || url == home_url().as_str()
        || url.starts_with("data:")
        || url.starts_with("about:")
        || url.starts_with("devtools:")
    {
        return;
    }
    let mut entries = load_history();
    entries.push((now_secs(), url.to_string(), title.to_string()));
    if entries.len() > HISTORY_LIMIT {
        let cut = entries.len() - HISTORY_LIMIT;
        entries.drain(0..cut);
    }
    save_history(&entries);
}

/// Remove visits newer than `secs_ago`. 0 removes all.
fn clear_history(secs_ago: i64) -> usize {
    let mut entries = load_history();
    let before = entries.len();
    if secs_ago == 0 {
        entries.clear();
    } else {
        let cut = now_secs() - secs_ago;
        entries.retain(|e| e.0 < cut);
    }
    let removed = before - entries.len();
    save_history(&entries);
    removed
}

fn history_time(ts: i64) -> String {
    glib::DateTime::from_unix_local(ts)
        .ok()
        .and_then(|d| d.format("%d.%m %H:%M").ok())
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// Newest first, filtered by text in the title or the address.
fn history_matches(query: &str) -> Vec<HistoryEntry> {
    let needle = query.trim().to_lowercase();
    let mut entries = load_history();
    entries.reverse();
    entries
        .into_iter()
        .filter(|(_, url, title)| {
            needle.is_empty()
                || url.to_lowercase().contains(&needle)
                || title.to_lowercase().contains(&needle)
        })
        .take(500)
        .collect()
}

/// The History window: search, open, delete one visit, clear a time range.
fn show_history_dialog(window: &gtk::Window, tx: &UiSender) {
    let dialog = gtk::Dialog::new();
    dialog.set_title(&format!("{BRAND} — History"));
    dialog.set_transient_for(Some(window));
    dialog.set_modal(true);
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    dialog.set_default_size(760, 560);

    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.pack_start(&vbox, true, true, 0);

    let filter = gtk::Entry::new();
    filter.set_placeholder_text(Some("Search history (title or address)"));
    filter.set_icon_from_icon_name(gtk::EntryIconPosition::Primary, Some("system-search-symbolic"));
    vbox.pack_start(&filter, false, false, 0);

    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_activate_on_single_click(false);
    let scroller = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_vexpand(true);
    scroller.add(&list);
    vbox.pack_start(&scroller, true, true, 0);

    let count = gtk::Label::new(None);
    count.set_xalign(0.0);
    count.style_context().add_class("dim-label");
    vbox.pack_start(&count, false, false, 0);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let delete = gtk::Button::with_label("Delete selected");
    let last_hour = gtk::Button::with_label("Last hour");
    let last_day = gtk::Button::with_label("Last day");
    let last_week = gtk::Button::with_label("Last week");
    let all = gtk::Button::with_label("Clear all");
    let close = gtk::Button::with_label("Close");
    for b in [&delete, &last_hour, &last_day, &last_week, &all] {
        buttons.pack_start(b, false, false, 0);
    }
    buttons.pack_end(&close, false, false, 0);
    vbox.pack_start(&buttons, false, false, 0);

    // The visits of the rows on screen, in row order.
    let shown: Rc<RefCell<Vec<HistoryEntry>>> = Rc::new(RefCell::new(Vec::new()));

    let refresh: Rc<dyn Fn(&str)> = {
        let list = list.clone();
        let shown = shown.clone();
        let count = count.clone();
        Rc::new(move |text: &str| {
            for child in list.children() {
                list.remove(&child);
            }
            let rows = history_matches(text);
            for (ts, url, title) in &rows {
                let row = gtk::ListBoxRow::new();
                let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                let when = gtk::Label::new(Some(&history_time(*ts)));
                when.set_width_chars(12);
                when.style_context().add_class("dim-label");
                let texts = gtk::Box::new(gtk::Orientation::Vertical, 1);
                let name = gtk::Label::new(Some(if title.is_empty() { url } else { title }));
                name.set_xalign(0.0);
                name.set_ellipsize(gtk::pango::EllipsizeMode::End);
                let addr = gtk::Label::new(Some(url));
                addr.set_xalign(0.0);
                addr.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                addr.style_context().add_class("dim-label");
                texts.pack_start(&name, false, false, 0);
                texts.pack_start(&addr, false, false, 0);
                line.pack_start(&when, false, false, 0);
                line.pack_start(&texts, true, true, 0);
                row.add(&line);
                row.set_tooltip_text(Some(url));
                list.add(&row);
            }
            if rows.is_empty() {
                let row = gtk::ListBoxRow::new();
                row.set_selectable(false);
                row.set_activatable(false);
                let msg = if text.trim().is_empty() {
                    "No history yet. Open a page to fill this list.".to_string()
                } else {
                    "No visit matches.".to_string()
                };
                let label = gtk::Label::new(Some(&msg));
                label.set_xalign(0.0);
                label.style_context().add_class("dim-label");
                row.add(&label);
                list.add(&row);
            }
            count.set_text(&format!(
                "{} visit{} shown — double-click or Enter opens, Delete removes one",
                rows.len(),
                if rows.len() == 1 { "" } else { "s" }
            ));
            *shown.borrow_mut() = rows;
            list.show_all();
        })
    };

    refresh("");

    {
        let refresh = refresh.clone();
        filter.connect_changed(move |entry| refresh(&entry.text()));
    }
    {
        let open = {
            let tx = tx.clone();
            let dialog = dialog.clone();
            move |url: String| {
                let _ = tx.send(UiEvent::OpenTab { url });
                dialog.close();
            }
        };
        let open = Rc::new(open);
        let shown = shown.clone();
        let clicked = open.clone();
        list.connect_row_activated(move |_, row| {
            let idx = row.index();
            if idx >= 0 {
                if let Some((_, url, _)) = shown.borrow().get(idx as usize) {
                    clicked(url.clone());
                }
            }
        });
        dialog.connect_response(move |_, _| {});
        let close_btn = close.clone();
        let dialog_close = dialog.clone();
        close_btn.connect_clicked(move |_| dialog_close.close());
    }
    {
        let refresh = refresh.clone();
        let shown = shown.clone();
        let list = list.clone();
        let filter = filter.clone();
        delete.connect_clicked(move |_| {
            let Some(row) = list.selected_row() else { return };
            let idx = row.index();
            if idx < 0 {
                return;
            }
            let target = shown.borrow().get(idx as usize).cloned();
            let Some(target) = target else { return };
            let mut entries = load_history();
            entries.retain(|e| *e != target);
            save_history(&entries);
            refresh(&filter.text());
        });
    }
    for (button, secs) in [
        (&last_hour, 3600i64),
        (&last_day, 86_400),
        (&last_week, 7 * 86_400),
        (&all, 0),
    ] {
        let refresh = refresh.clone();
        let filter = filter.clone();
        let button = button.clone();
        button.connect_clicked(move |_| {
            clear_history(secs);
            refresh(&filter.text());
        });
    }
    {
        let dialog_key = dialog.clone();
        dialog.connect_key_press_event(move |_, event| {
            if event.keyval() == gdk::keys::constants::Escape {
                dialog_key.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    {
        let parent = window.clone();
        dialog.connect_destroy(move |_| {
            if let Some(xid) = window_xid(&parent) {
                take_x_focus(xid);
            }
        });
    }

    dialog.show_all();
    filter.grab_focus();
    dialog.present();
    if let Some(xid) = dialog.window().map(|w| unsafe { gdk_x11_window_get_xid(w.to_glib_none().0) }) {
        take_x_focus(xid);
        glib::timeout_add_local_once(Duration::from_millis(150), move || take_x_focus(xid));
    }
}

// ---------------- Privacy dashboard ----------------

/// Show blocked-request counts for the active page, the blocked hosts, and a
/// saved switch to turn blocking off or on for the page's site.
fn show_site_permissions_dialog(parent: &gtk::Dialog, site: Option<&str>) {
    let dialog = gtk::Dialog::with_buttons(
        Some(&format!("{BRAND} — Site permissions")),
        Some(parent),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[("Close", gtk::ResponseType::Close)],
    );
    dialog.set_default_width(460);
    let area = dialog.content_area();
    area.set_spacing(8);
    area.set_margin_top(12);
    area.set_margin_bottom(12);
    area.set_margin_start(12);
    area.set_margin_end(12);

    let title = gtk::Label::new(Some("Site permissions"));
    title.set_xalign(0.0);
    title.style_context().add_class("privacy-title");
    area.pack_start(&title, false, false, 0);

    let site_text = site.map(|s| format!("Site: {s}")).unwrap_or_else(|| "No site (open a normal website first)".to_string());
    let site_label = gtk::Label::new(Some(&site_text));
    site_label.set_xalign(0.0);
    site_label.style_context().add_class("dim-label");
    site_label.set_line_wrap(true);
    area.pack_start(&site_label, false, false, 0);

    let note = gtk::Label::new(Some("Camera, microphone, location and notifications are blocked until you allow them. Changes are saved for this site."));
    note.set_xalign(0.0);
    note.set_line_wrap(true);
    note.style_context().add_class("dim-label");
    area.pack_start(&note, false, false, 0);

    let grid = gtk::Grid::new();
    grid.set_row_spacing(8);
    grid.set_column_spacing(12);
    area.pack_start(&grid, false, false, 6);

    let site_owned = site.map(|s| s.to_string());
    for (row, perm) in SitePermission::all().iter().copied().enumerate() {
        let label = gtk::Label::new(Some(perm.label()));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        let combo = gtk::ComboBoxText::new();
        combo.append(Some("ask"), "Ask");
        combo.append(Some("allow"), "Allow");
        combo.append(Some("deny"), "Deny");
        let current = site_owned.as_deref().and_then(|s| permission_decision_for(s, perm));
        let id = match current {
            Some(PermissionDecision::Allow) => "allow",
            Some(PermissionDecision::Deny) => "deny",
            None => "ask",
        };
        combo.set_active_id(Some(id));
        combo.set_sensitive(site_owned.is_some());
        if let Some(site_name) = site_owned.clone() {
            combo.connect_changed(move |combo| {
                match combo.active_id().as_deref() {
                    Some("allow") => set_permission_decision(&site_name, perm, PermissionDecision::Allow),
                    Some("deny") => set_permission_decision(&site_name, perm, PermissionDecision::Deny),
                    _ => clear_permission_decision(&site_name, perm),
                }
            });
        }
        grid.attach(&label, 0, row as i32, 1, 1);
        grid.attach(&combo, 1, row as i32, 1, 1);
    }

    dialog.show_all();
    dialog.run();
    dialog.close();
}

fn show_privacy_dialog(window: &gtk::Window, state: &SharedState) {
    let dialog = gtk::Dialog::new();
    dialog.set_title(&format!("{BRAND} — Privacy and blocking"));
    dialog.set_transient_for(Some(window));
    dialog.set_modal(true);
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    dialog.set_default_size(600, 520);

    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.pack_start(&vbox, true, true, 0);

    let head = gtk::Label::new(None);
    head.set_markup("<span size=\"large\"><b>Privacy and blocking</b></span>");
    head.set_xalign(0.0);
    vbox.pack_start(&head, false, false, 0);

    let count = gtk::Label::new(None);
    count.set_xalign(0.0);
    count.style_context().add_class("privacy-count");
    vbox.pack_start(&count, false, false, 0);

    let session = gtk::Label::new(None);
    session.set_xalign(0.0);
    session.style_context().add_class("dim-label");
    vbox.pack_start(&session, false, false, 0);

    vbox.pack_start(&gtk::Separator::new(gtk::Orientation::Horizontal), false, false, 0);

    let site_label = gtk::Label::new(None);
    site_label.set_xalign(0.0);
    site_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    vbox.pack_start(&site_label, false, false, 0);

    let block_toggle = gtk::CheckButton::with_label("Block ads and trackers on this site");
    vbox.pack_start(&block_toggle, false, false, 0);

    let site_note = gtk::Label::new(None);
    site_note.set_xalign(0.0);
    site_note.set_line_wrap(true);
    site_note.style_context().add_class("dim-label");
    vbox.pack_start(&site_note, false, false, 0);

    let perms_button = gtk::Button::with_label("Site permissions…");
    perms_button.set_halign(gtk::Align::Start);
    vbox.pack_start(&perms_button, false, false, 0);

    vbox.pack_start(&gtk::Separator::new(gtk::Orientation::Horizontal), false, false, 0);

    let hosts_head = gtk::Label::new(Some("Blocked on this page"));
    hosts_head.set_xalign(0.0);
    vbox.pack_start(&hosts_head, false, false, 0);

    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    let scroller = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_vexpand(true);
    scroller.set_size_request(-1, 180);
    scroller.add(&list);
    vbox.pack_start(&scroller, true, true, 0);

    let hint = gtk::Label::new(Some(
        "Hosts come from the EasyList and EasyPrivacy lists built into Daizy, plus a small fixed tracker list.\n\
         Blocked requests are cancelled before they leave the browser. A site's own files and sign-in/captcha frames always load.",
    ));
    hint.set_xalign(0.0);
    hint.set_line_wrap(true);
    hint.style_context().add_class("dim-label");
    vbox.pack_start(&hint, false, false, 0);

    vbox.pack_start(&gtk::Separator::new(gtk::Orientation::Horizontal), false, false, 0);
    let fp_head = gtk::Label::new(Some("Fingerprint privacy"));
    fp_head.set_xalign(0.0);
    vbox.pack_start(&fp_head, false, false, 0);
    let (force_utc, spoof_language, spoof_ua) = load_fingerprint_conf();
    let utc_toggle = gtk::CheckButton::with_label("Force UTC timezone (hide local timezone)");
    utc_toggle.set_active(force_utc);
    let lang_toggle = gtk::CheckButton::with_label("Spoof page/Accept-Language to selected language");
    lang_toggle.set_active(spoof_language);
    let ua_toggle = gtk::CheckButton::with_label("Spoof User-Agent / client hints (may break some sites)");
    ua_toggle.set_active(spoof_ua);
    vbox.pack_start(&utc_toggle, false, false, 0);
    vbox.pack_start(&lang_toggle, false, false, 0);
    vbox.pack_start(&ua_toggle, false, false, 0);
    let fp_note = gtk::Label::new(Some("Saved immediately. Timezone/UA changes apply after restart; language applies on next page load. If a site breaks (e.g. YouTube captions), try turning these off."));
    fp_note.set_xalign(0.0);
    fp_note.set_line_wrap(true);
    fp_note.style_context().add_class("dim-label");
    vbox.pack_start(&fp_note, false, false, 0);

    {
        let utc_toggle_c = utc_toggle.clone();
        let lang_toggle_c = lang_toggle.clone();
        let ua_toggle_c = ua_toggle.clone();
        utc_toggle.connect_toggled(move |_| {
            save_fingerprint_conf(utc_toggle_c.is_active(), lang_toggle_c.is_active(), ua_toggle_c.is_active());
        });
        let utc_toggle_c = utc_toggle.clone();
        let lang_toggle_c = lang_toggle.clone();
        let ua_toggle_c = ua_toggle.clone();
        lang_toggle.connect_toggled(move |_| {
            save_fingerprint_conf(utc_toggle_c.is_active(), lang_toggle_c.is_active(), ua_toggle_c.is_active());
        });
        let utc_toggle_c = utc_toggle.clone();
        let lang_toggle_c = lang_toggle.clone();
        let ua_toggle_c = ua_toggle.clone();
        ua_toggle.connect_toggled(move |_| {
            save_fingerprint_conf(utc_toggle_c.is_active(), lang_toggle_c.is_active(), ua_toggle_c.is_active());
        });
    }

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let close = gtk::Button::with_label("Close");
    buttons.pack_end(&close, false, false, 0);
    vbox.pack_start(&buttons, false, false, 0);

    let updating = Rc::new(Cell::new(false));
    let last_sig: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let current_site: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    {
        let current_site = current_site.clone();
        let dialog_ref = dialog.clone();
        perms_button.connect_clicked(move |_| {
            let site = current_site.borrow().clone();
            show_site_permissions_dialog(&dialog_ref, site.as_deref());
        });
    }

    let refresh: Rc<dyn Fn()> = {
        let state = state.clone();
        let count = count.clone();
        let session = session.clone();
        let site_label = site_label.clone();
        let block_toggle = block_toggle.clone();
        let site_note = site_note.clone();
        let list = list.clone();
        let updating = updating.clone();
        let last_sig = last_sig.clone();
        let current_site = current_site.clone();
        Rc::new(move || {
            let (blocked, hosts, site, site_off, session_total) = {
                let st = state.borrow();
                match st.active_tab() {
                    Some(t) => {
                        let site = site_key(&t.url);
                        let off = site.as_deref().is_some_and(site_is_allowed);
                        (
                            t.blocked_count,
                            t.blocked_hosts.clone(),
                            site,
                            off,
                            st.blocked_session,
                        )
                    }
                    None => (0, HashMap::new(), None, false, st.blocked_session),
                }
            };
            count.set_text(&format!(
                "{blocked} request{} blocked on this page",
                if blocked == 1 { "" } else { "s" }
            ));
            session.set_text(&format!(
                "{session_total} request{} blocked in this session",
                if session_total == 1 { "" } else { "s" }
            ));

            *current_site.borrow_mut() = site.clone();
            updating.set(true);
            match &site {
                Some(site) => {
                    site_label.set_text(&format!("Site: {site}"));
                    block_toggle.set_sensitive(true);
                    block_toggle.set_active(!site_off);
                    if site_off {
                        site_note.set_text(&format!(
                            "Blocking is off for {site}, so its ads and trackers load. Changing this reloads the page."
                        ));
                    } else {
                        site_note.set_text(&format!(
                            "Blocking is on for {site}. The choice is saved for future windows."
                        ));
                    }
                }
                None => {
                    site_label.set_text("Site: this page has no site");
                    block_toggle.set_sensitive(false);
                    block_toggle.set_active(false);
                    site_note.set_text("Open a website to turn blocking on or off for its site.");
                }
            }
            updating.set(false);

            let mut items: Vec<(&String, &u32)> = hosts.iter().collect();
            items.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            let sig = format!(
                "{blocked}|{site_off}|{}",
                items
                    .iter()
                    .map(|(h, n)| format!("{h}={n}"))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            if *last_sig.borrow() != sig {
                *last_sig.borrow_mut() = sig;
                for child in list.children() {
                    list.remove(&child);
                }
                if items.is_empty() {
                    let row = gtk::ListBoxRow::new();
                    row.set_selectable(false);
                    row.set_activatable(false);
                    let text = if site_off {
                        "Blocking is off for this site, so nothing is blocked here."
                    } else {
                        "Nothing blocked on this page yet."
                    };
                    let label = gtk::Label::new(Some(text));
                    label.set_xalign(0.0);
                    label.style_context().add_class("dim-label");
                    row.add(&label);
                    list.add(&row);
                } else {
                    const MAX_ROWS: usize = 30;
                    for (host, n) in items.iter().take(MAX_ROWS) {
                        let row = gtk::ListBoxRow::new();
                        row.set_selectable(false);
                        row.set_activatable(false);
                        let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                        let name = gtk::Label::new(Some(host.as_str()));
                        name.set_xalign(0.0);
                        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                        let num = gtk::Label::new(Some(&format!("×{n}")));
                        num.style_context().add_class("dim-label");
                        line.pack_start(&name, true, true, 0);
                        line.pack_end(&num, false, false, 0);
                        row.add(&line);
                        list.add(&row);
                    }
                    if items.len() > MAX_ROWS {
                        let row = gtk::ListBoxRow::new();
                        row.set_selectable(false);
                        row.set_activatable(false);
                        let label = gtk::Label::new(Some(&format!(
                            "… and {} more host{}",
                            items.len() - MAX_ROWS,
                            if items.len() - MAX_ROWS == 1 { "" } else { "s" }
                        )));
                        label.set_xalign(0.0);
                        label.style_context().add_class("dim-label");
                        row.add(&label);
                        list.add(&row);
                    }
                }
                list.show_all();
            }
        })
    };

    refresh();

    // Turn blocking off or on for the active page's site, save the choice,
    // and reload so the change takes effect at once.
    {
        let state = state.clone();
        let updating = updating.clone();
        let refresh = refresh.clone();
        block_toggle.connect_toggled(move |button| {
            if updating.get() {
                return;
            }
            let site = {
                let st = state.borrow();
                st.active_tab().and_then(|t| site_key(&t.url))
            };
            let Some(site) = site else { return };
            let blocking_on = button.is_active();
            set_site_allowed(&site, !blocking_on);
            {
                let st = state.borrow();
                if let Some(tab) = st.active_tab() {
                    with_browser(tab, |b| b.reload());
                }
            }
            refresh();
        });
    }

    let open = Rc::new(Cell::new(true));
    {
        let dialog_close = dialog.clone();
        close.connect_clicked(move |_| dialog_close.close());
    }
    {
        let open = open.clone();
        let refresh = refresh.clone();
        glib::timeout_add_local(Duration::from_millis(500), move || {
            if !open.get() {
                return glib::ControlFlow::Break;
            }
            refresh();
            glib::ControlFlow::Continue
        });
    }
    {
        let dialog_key = dialog.clone();
        dialog.connect_key_press_event(move |_, event| {
            if event.keyval() == gdk::keys::constants::Escape {
                dialog_key.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    {
        let parent = window.clone();
        let open = open.clone();
        dialog.connect_destroy(move |_| {
            open.set(false);
            if let Some(xid) = window_xid(&parent) {
                take_x_focus(xid);
            }
        });
    }

    dialog.show_all();
    dialog.present();
    if let Some(xid) = dialog.window().map(|w| unsafe { gdk_x11_window_get_xid(w.to_glib_none().0) }) {
        take_x_focus(xid);
        glib::timeout_add_local_once(Duration::from_millis(150), move || take_x_focus(xid));
    }
}

// ---------------- KeePassXC ----------------

/// One login from the KeePassXC database.
#[derive(Clone)]
struct KpEntry {
    name: String,
    user: String,
    pass: String,
    url: String,
    /// The entry path in the database (`Group/Title`). It is used to read the
    /// one-time code from `keepassxc-cli`. Empty when the path is unknown.
    path: String,
}

/// The unlocked logins of this session. Memory only: the master password is
/// never written to disk, and the secrets are wiped when the session is locked
/// or replaced.
struct KpSession {
    db: PathBuf,
    password: Zeroizing<String>,
    entries: Vec<KpEntry>,
}

impl Drop for KpSession {
    fn drop(&mut self) {
        for entry in &mut self.entries {
            entry.pass.zeroize();
        }
    }
}

/// One matching login ready to fill. The secrets wipe themselves on drop.
struct KpFill {
    user: String,
    pass: Zeroizing<String>,
    path: String,
    db: PathBuf,
    master: Zeroizing<String>,
    entry_host: String,
    page_host: String,
}

static KP_SESSION: Mutex<Option<KpSession>> = Mutex::new(None);

fn kp_session_clear() {
    *KP_SESSION.lock().unwrap() = None;
}

fn keepass_conf_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("keepass.conf")
}

fn expand_home(path: &str) -> PathBuf {
    let text = path.trim();
    if text == "~" {
        return glib::home_dir();
    }
    if let Some(rest) = text.strip_prefix("~/") {
        return glib::home_dir().join(rest);
    }
    PathBuf::from(text)
}

fn saved_keepass_db() -> Option<PathBuf> {
    let text = std::fs::read_to_string(keepass_conf_path()).ok()?;
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(expand_home(text))
    }
}

fn remember_keepass_db(path: &Path) {
    write_state_file(&keepass_conf_path(), format!("{}\n", path.display()));
}

/// Look in the usual KeePassXC places for a `.kdbx` file.
fn find_keepass_db() -> Option<PathBuf> {
    let home = glib::home_dir();
    for dir in [
        home.join(".config/keepassxc"),
        home.join(".local/share/keepassxc/databases"),
        home.join("Documents"),
        home.join(".local/share/keepassxc"),
        home.clone(),
    ] {
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        let mut found: Vec<PathBuf> = read
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "kdbx"))
            .collect();
        found.sort();
        if let Some(path) = found.into_iter().next() {
            return Some(path);
        }
    }
    None
}

/// Run keepassxc-cli with the master password on stdin, like the old browser.
fn kp_run(password: &str, args: &[&str]) -> Result<String, String> {
    use std::io::Write;
    let mut child = std::process::Command::new("keepassxc-cli")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run keepassxc-cli: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{password}");
        drop(stdin);
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    if out.status.success() {
        return Ok(text);
    }
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    let clean: Vec<&str> = err
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with("Enter password"))
        .collect();
    Err(if clean.is_empty() {
        format!("keepassxc-cli failed ({}) — is keepassxc-cli installed?", out.status)
    } else {
        clean.join(" ")
    })
}

/// Write a line about KeePassXC work to `~/.config/daizy/keepass.log`, to
/// find out why a fill did not work. Never write a password or a code.
fn kp_log(text: &str) {
    use std::io::Write;
    let path = glib::user_config_dir().join("daizy").join("keepass.log");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = writeln!(file, "{secs} {text}");
}

/// The bytes of a base32 secret (RFC 4648), as the one-time code uses it.
fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for ch in text.chars() {
        let upper = ch.to_ascii_uppercase();
        let value = match upper {
            'A'..='Z' => upper as u32 - 'A' as u32,
            '2'..='7' => upper as u32 - '2' as u32 + 26,
            ' ' | '\t' | '\n' | '\r' | '=' | '-' => continue,
            _ => return None,
        };
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// SHA-1, for the one-time code.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..20].copy_from_slice(&sha1(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner: Vec<u8> = block.iter().map(|b| b ^ 0x36).collect();
    inner.extend_from_slice(data);
    let inner_hash = sha1(&inner);
    let mut outer: Vec<u8> = block.iter().map(|b| b ^ 0x5c).collect();
    outer.extend_from_slice(&inner_hash);
    sha1(&outer)
}

/// Make a one-time code from an `otpauth://` address or a plain base32 secret.
/// Only the SHA-1 algorithm is made here; KeePassXC makes the other ones.
fn totp_from_secret(value: &str) -> Option<String> {
    let text = value.trim();
    let mut secret = text.to_string();
    let mut digits: u32 = 6;
    let mut period: u64 = 30;
    let mut algorithm = String::from("SHA1");
    if text.to_ascii_lowercase().starts_with("otpauth://") {
        let query = text.splitn(2, '?').nth(1)?;
        for pair in query.split('&') {
            let mut parts = pair.splitn(2, '=');
            let key = parts.next().unwrap_or("").to_ascii_lowercase();
            let val = parts.next().unwrap_or("");
            match key.as_str() {
                "secret" => secret = val.to_string(),
                "digits" => digits = val.parse().unwrap_or(6),
                "period" => period = val.parse().unwrap_or(30),
                "algorithm" => algorithm = val.to_ascii_uppercase(),
                _ => {}
            }
        }
    }
    if algorithm != "SHA1" {
        return None;
    }
    let key = base32_decode(&secret)?;
    if !(4..=10).contains(&digits) {
        return None;
    }
    let step = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs()
        / period.max(1);
    let mac = hmac_sha1(&key, &step.to_be_bytes());
    let offset = (mac[19] & 0x0f) as usize;
    let word = u32::from_be_bytes([
        mac[offset],
        mac[offset + 1],
        mac[offset + 2],
        mac[offset + 3],
    ]) & 0x7fff_ffff;
    let code = word % 10u32.pow(digits);
    Some(format!("{code:0width$}", width = digits as usize))
}

/// The one-time code of an entry: ask KeePassXC first, then make it here from
/// a seed that an older browser put in a field.
fn kp_totp_code(master: &str, db: &str, path: &str) -> Result<String, String> {
    let last_error = match kp_run(master, &["show", "-s", "-t", db, path]) {
        Ok(out) => {
            let code = out.trim().to_string();
            if !code.is_empty() && code.chars().all(|c| c.is_ascii_digit()) {
                kp_log(&format!("code: keepassxc-cli made one for {path}"));
                return Ok(code);
            }
            format!("keepassxc-cli gave no code ({code})")
        }
        Err(error) => error,
    };
    for attr in ["otp", "TOTP Seed", "TOTP Key", "TOTP Secret"] {
        let Ok(value) = kp_run(master, &["show", "-s", "-a", attr, db, path]) else {
            continue;
        };
        if value.trim().is_empty() {
            continue;
        }
        match totp_from_secret(&value) {
            Some(code) => {
                kp_log(&format!("code: made one from the {attr} field of {path}"));
                return Ok(code);
            }
            None => kp_log(&format!(
                "code: the {attr} field of {path} has no SHA-1 secret"
            )),
        }
    }
    kp_log(&format!("code: none for {path}: {last_error}"));
    Err(last_error)
}

/// The host part of an address, without `www.` or a trailing dot.
fn kp_host_of(url: &str) -> String {
    let url = url.trim().to_ascii_lowercase();
    let rest = url.split("://").nth(1).unwrap_or(&url);
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(rest)
        .split(':')
        .next()
        .unwrap_or("");
    host.strip_prefix("www.")
        .unwrap_or(host)
        .trim_end_matches('.')
        .to_string()
}

/// The registrable site name of a host, from the Public Suffix List, so
/// `login.example.co.uk` and `example.co.uk` share `example.co.uk`, while
/// `user1.github.io` and `user2.github.io` stay separate sites.
fn kp_site_root(host: &str) -> String {
    site_of(host).to_string()
}

/// True when the login and the page are the same site: the same host, a
/// subdomain, or both under the same registrable site.
fn kp_host_matches(entry_host: &str, page_host: &str) -> bool {
    if entry_host.is_empty() || page_host.is_empty() {
        return false;
    }
    if entry_host == page_host
        || page_host.ends_with(&format!(".{entry_host}"))
        || entry_host.ends_with(&format!(".{page_host}"))
    {
        return true;
    }
    kp_site_root(entry_host) == kp_site_root(page_host)
}

/// True only for https pages. A password filled into a plain HTTP page would
/// travel in the clear.
fn is_https_url(url: &str) -> bool {
    url.trim_start()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// The unlocked login that belongs to this page, with the database and the
/// master password, so the one-time code can be read later.
fn kp_match_for(url: &str) -> Option<KpFill> {
    let host = kp_host_of(url);
    if host.is_empty() {
        return None;
    }
    let lock = KP_SESSION.lock().unwrap();
    let session = lock.as_ref()?;
    let entry = session
        .entries
        .iter()
        .find(|e| kp_host_of(&e.url) == host)
        .or_else(|| {
            session
                .entries
                .iter()
                .find(|e| kp_host_matches(&kp_host_of(&e.url), &host))
        })?;
    let entry_host = kp_host_of(&entry.url);
    kp_log(&format!(
        "page {host}: login \"{}\" ({}), path \"{}\"",
        entry.name, entry_host, entry.path
    ));
    Some(KpFill {
        user: entry.user.clone(),
        pass: Zeroizing::new(entry.pass.clone()),
        path: entry.path.clone(),
        db: session.db.clone(),
        master: session.password.clone(),
        entry_host,
        page_host: host,
    })
}

/// Read the entry blocks of `keepassxc-cli export`.
fn parse_kp_xml(xml: &str) -> Vec<KpEntry> {
    fn unescape(raw: &str) -> String {
        let raw = raw
            .strip_prefix("<![CDATA[")
            .and_then(|r| r.strip_suffix("]]>"))
            .unwrap_or(raw);
        raw.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    }
    fn field(block: &str, key: &str) -> String {
        let needle = format!("<Key>{key}</Key>");
        let Some(a) = block.find(&needle) else { return String::new() };
        let rest = &block[a + needle.len()..];
        let Some(v) = rest.find("<Value") else { return String::new() };
        let rest = &rest[v..];
        let Some(open_end) = rest.find('>') else { return String::new() };
        if rest[..open_end].ends_with('/') {
            return String::new();
        }
        let rest = &rest[open_end + 1..];
        let Some(b) = rest.find("</Value>") else { return String::new() };
        unescape(&rest[..b])
    }
    let mut out: Vec<KpEntry> = Vec::new();
    let mut rest = xml;
    while let Some(a) = rest.find("<Entry>") {
        let inner = &rest[a + 7..];
        // Count nested blocks: old copies of an entry sit in <History>.
        let mut depth = 1usize;
        let mut scan = 0usize;
        let mut block_end = None;
        while scan < inner.len() {
            match (inner[scan..].find("<Entry>"), inner[scan..].find("</Entry>")) {
                (Some(o), Some(c)) if o < c => {
                    depth += 1;
                    scan += o + 7;
                }
                (_, Some(c)) => {
                    depth -= 1;
                    if depth == 0 {
                        block_end = Some((scan + c, scan + c + 8));
                        break;
                    }
                    scan += c + 8;
                }
                _ => break,
            }
        }
        let Some((be, after_end)) = block_end else { break };
        let full = &inner[..be];
        let block = full.split("<History").next().unwrap_or(full);
        let user = field(block, "UserName");
        let pass = field(block, "Password");
        if !user.is_empty() || !pass.is_empty() {
            let entry = KpEntry {
                name: field(block, "Title"),
                user,
                pass,
                url: field(block, "URL"),
                path: String::new(),
            };
            let key = (entry.user.to_ascii_lowercase(), entry.url.to_ascii_lowercase());
            if !out.iter().any(|e| {
                (e.user.to_ascii_lowercase(), e.url.to_ascii_lowercase()) == key
            }) {
                out.push(entry);
            }
        }
        rest = &inner[after_end..];
    }
    out
}

/// Put the login of an entry into the page fields, like the old browser.
/// With `require_password`, the page must have a password box; the automatic
/// fill uses this, so a one-time-code page never gets a user name in its code
/// box.
fn fill_login_js(user: &str, pass: &str, require_password: bool) -> String {
    format!(r#"
    (() => {{
      if ({require_password}) {{
        if (!document.querySelector('input[type="password"]:not([disabled])')) return;
      }}
      const U = {user:?}, P = {pass:?};
      const set = (el, v) => {{
        if (!el) return false;
        const proto = el.constructor && el.constructor.prototype;
        const desc = proto && Object.getOwnPropertyDescriptor(proto, 'value');
        if (desc && desc.set) desc.set.call(el, v); else el.value = v;
        el.dispatchEvent(new Event('input', {{ bubbles: true }}));
        el.dispatchEvent(new Event('change', {{ bubbles: true }}));
        return true;
      }};
      const pw = document.querySelector('input[type="password"]:not([disabled])')
              || document.querySelector('input[name*="pass" i]');
      const userSel = 'input[autocomplete="username"], input[type="email"], input[name*="user" i], input[name*="email" i], input[id*="user" i], input:not([type])';
      let userEl = document.querySelector(userSel);
      if (!userEl) {{
        const inputs = [...document.querySelectorAll('input')].filter(i => i.type !== 'password' && i.type !== 'hidden' && i.type !== 'checkbox' && i.type !== 'radio' && i.type !== 'submit');
        userEl = inputs[0] || null;
      }}
      let userDone = false, passDone = false;
      if (pw) {{
        if (userEl) userDone = set(userEl, U);
        passDone = set(pw, P);
      }} else if (userEl) {{
        userDone = set(userEl, U);
      }}
      try {{ window.__daizyFillStatus = passDone ? 'ok' : (userDone ? 'user-only' : 'none'); }} catch(e) {{}}
    }})();
    "#)
}

/// Put a one-time code into the code box of the page, if the page has one.
/// The script says what it did in `window.__daizyOtpStatus`.
fn fill_otp_js(code: &str) -> String {
    format!(r#"
    (() => {{
      const C = {code:?};
      if (!C) return;
      const set = (el, v) => {{
        const proto = el.constructor && el.constructor.prototype;
        const desc = proto && Object.getOwnPropertyDescriptor(proto, 'value');
        try {{ el.focus(); }} catch(e) {{}}
        if (desc && desc.set) desc.set.call(el, v); else el.value = v;
        el.dispatchEvent(new Event('input', {{ bubbles: true }}));
        el.dispatchEvent(new Event('change', {{ bubbles: true }}));
        el.dispatchEvent(new KeyboardEvent('keyup', {{ bubbles: true }}));
      }};
      const hintOf = el => [el.name, el.id, el.placeholder,
        el.getAttribute('autocomplete'), el.getAttribute('aria-label'),
        el.getAttribute('data-testid'), el.className].join(' ').toLowerCase();
      const inputs = [...document.querySelectorAll('input')].filter(el =>
        !el.disabled && !el.readOnly && el.type !== 'hidden' && el.type !== 'password');
      const codeBox = el => {{
        const hint = hintOf(el);
        if (/user|email|login|account|search|phone|tel/.test(hint) &&
            !/otp|totp|one.?time|token|code|2fa|mfa/.test(hint)) return false;
        if (/one.?time|otp|totp|2fa|mfa|token|passcode|passcode|verification|auth.?code|security.?code|sms.?code|\bcode\b|\bpin\b/.test(hint)) return true;
        const max = parseInt(el.getAttribute('maxlength') || '0', 10);
        return max >= 6 && max <= 8 &&
          (el.type === 'text' || el.type === 'tel' || el.type === 'number' || el.inputMode === 'numeric');
      }};
      let el = inputs.find(el => !el.value && codeBox(el));
      if (el) {{
        set(el, C);
        window.__daizyOtpStatus = 'filled';
        return;
      }}
      // Some pages use one small box for each digit.
      const digits = inputs.filter(el => !el.value && el.getAttribute('maxlength') === '1');
      if (digits.length >= C.length) {{
        [...C].forEach((d, i) => set(digits[i], d));
        window.__daizyOtpStatus = 'filled';
        return;
      }}
      window.__daizyOtpStatus = 'none';
    }})();
    "#)
}

/// Put the code into the page of a tab.
fn otp_into_page(state: &SharedState, tab_id: TabId, code: &str) {
    let js = fill_otp_js(code);
    let st = state.borrow();
    if let Some(tab) = st.tabs.iter().find(|t| t.id == tab_id) {
        with_browser(tab, |b| {
            if let Some(frame) = b.main_frame() {
                frame.execute_java_script(Some(&CefString::from(js.as_str())), None, 0);
            }
        });
    }
}

/// Answers the user already gave for a broad (subdomain/same-site) match, so
/// a page does not ask again on every load. Kept for the process lifetime.
#[derive(Default)]
struct KpDecisions {
    confirmed: HashSet<String>,
    denied: HashSet<String>,
    pending: HashSet<String>,
}

fn kp_decisions() -> &'static Mutex<KpDecisions> {
    static DECISIONS: OnceLock<Mutex<KpDecisions>> = OnceLock::new();
    DECISIONS.get_or_init(|| Mutex::new(KpDecisions::default()))
}

/// Fill the login of the unlocked keepass entry that matches this page. When
/// the entry has got a one-time code and the page asks for it, fill that too.
/// Only https pages are filled. An exact host fills at once; a subdomain or
/// same-site match asks the user first.
fn kp_auto_fill(state: &SharedState, tab_id: TabId, window: Option<&gtk::Window>) {
    let url = {
        let mut st = state.borrow_mut();
        match st.find_mut(tab_id) {
            Some(t) => t.url.clone(),
            None => return,
        }
    };
    if !is_https_url(&url) {
        kp_log(&format!("skip fill: page is not https: {url}"));
        return;
    }
    let Some(fill) = kp_match_for(&url) else {
        return;
    };
    if fill.entry_host != fill.page_host {
        let key = format!("{} -> {}", fill.entry_host, fill.page_host);
        let decision = {
            let mut d = kp_decisions().lock().unwrap();
            if d.confirmed.contains(&key) {
                Some(true)
            } else if d.denied.contains(&key) {
                Some(false)
            } else if d.pending.contains(&key) {
                // A confirmation dialog is already open for this pair.
                return;
            } else {
                d.pending.insert(key.clone());
                None
            }
        };
        match decision {
            Some(true) => {}
            Some(false) => {
                kp_log(&format!(
                    "skip fill: user declined {} on {}",
                    fill.entry_host, fill.page_host
                ));
                return;
            }
            None => {
                if let Some(window) = window {
                    ask_fill_confirmation(window, key, fill, state, tab_id, url);
                } else {
                    kp_decisions().lock().unwrap().pending.remove(&key);
                    kp_log(&format!(
                        "skip fill: no window to confirm {} on {}",
                        fill.entry_host, fill.page_host
                    ));
                }
                return;
            }
        }
    }
    fill_login_in_tab(state, tab_id, &url, &fill);
}

/// Ask before filling a login into a related host (a subdomain or another
/// host under the same registrable site).
fn ask_fill_confirmation(
    window: &gtk::Window,
    key: String,
    fill: KpFill,
    state: &SharedState,
    tab_id: TabId,
    url: String,
) {
    let dialog = gtk::MessageDialog::new(
        Some(window),
        gtk::DialogFlags::MODAL,
        gtk::MessageType::Question,
        gtk::ButtonsType::None,
        &format!("Fill the login for {} on {}?", fill.entry_host, fill.page_host),
    );
    dialog.set_title(&format!("{BRAND} — KeePassXC"));
    let secondary = format!(
        "The saved login is for {}, and this page is {}. They share the site {}.\n\n\
         Fill the user name, password and one-time code on this page?",
        fill.entry_host,
        fill.page_host,
        kp_site_root(&fill.page_host)
    );
    dialog.set_secondary_text(Some(&secondary));
    dialog.add_button("Don't fill", gtk::ResponseType::Reject);
    dialog.add_button("Fill", gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Reject);
    let state = state.clone();
    dialog.connect_response(move |dialog, response| {
        dialog.close();
        {
            let mut d = kp_decisions().lock().unwrap();
            d.pending.remove(&key);
            if response == gtk::ResponseType::Accept {
                d.confirmed.insert(key.clone());
            } else {
                d.denied.insert(key.clone());
            }
        }
        if response == gtk::ResponseType::Accept {
            fill_login_in_tab(&state, tab_id, &url, &fill);
        }
    });
    dialog.show_all();
    if let Some(xid) = dialog.window().map(|w| unsafe { gdk_x11_window_get_xid(w.to_glib_none().0) }) {
        take_x_focus(xid);
        glib::timeout_add_local_once(Duration::from_millis(150), move || take_x_focus(xid));
    }
}

/// Run the fill scripts in the page of a tab, and deliver the one-time code
/// when the entry has one.
fn fill_login_in_tab(state: &SharedState, tab_id: TabId, url: &str, fill: &KpFill) {
    let mut script = fill_login_js(&fill.user, fill.pass.as_str(), true);
    {
        let st = state.borrow();
        if let Some(tab) = st.tabs.iter().find(|t| t.id == tab_id) {
            with_browser(tab, |b| {
                if let Some(frame) = b.main_frame() {
                    frame.execute_java_script(Some(&CefString::from(script.as_str())), None, 0);
                }
            });
        }
    }
    script.zeroize();
    if fill.path.is_empty() {
        kp_log(&format!("page {url}: no entry path, so no code"));
        return;
    }
    let db_text = fill.db.to_string_lossy().to_string();
    let path = fill.path.clone();
    let master = fill.master.clone();
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    std::thread::spawn(move || {
        let result = kp_totp_code(master.as_str(), &db_text, &path);
        let _ = tx.send(result);
    });
    // The code box can come after the load, so try again for a few seconds.
    let rx = Rc::new(RefCell::new(Some(rx)));
    let code_ready: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let ticks = Rc::new(Cell::new(0u32));
    let state = state.clone();
    glib::timeout_add_local(Duration::from_millis(150), move || {
        ticks.set(ticks.get() + 1);
        if code_ready.borrow().is_none() {
            let mut slot = rx.borrow_mut();
            let Some(rx) = slot.as_mut() else {
                return glib::ControlFlow::Break;
            };
            match rx.try_recv() {
                Ok(Ok(code)) if !code.is_empty() => *code_ready.borrow_mut() = Some(code),
                Ok(_) | Err(mpsc::TryRecvError::Disconnected) => {
                    return glib::ControlFlow::Break;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if ticks.get() > 60 {
                        return glib::ControlFlow::Break;
                    }
                    return glib::ControlFlow::Continue;
                }
            }
        }
        if let Some(code) = code_ready.borrow().as_deref() {
            otp_into_page(&state, tab_id, code);
        }
        if ticks.get() > 80 {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

/// The KeePassXC window: pick the database and unlock it. Pages fill by
/// themselves after that, so there is no list of logins here.
fn show_keepass_dialog(window: &gtk::Window, tx: &UiSender) {
    let db_path: Rc<RefCell<PathBuf>> = Rc::new(RefCell::new(
        saved_keepass_db()
            .or_else(find_keepass_db)
            .unwrap_or_else(|| PathBuf::from("database.kdbx")),
    ));
    let dialog = gtk::Dialog::new();
    dialog.set_title(&format!("{BRAND} — KeePassXC"));
    dialog.set_transient_for(Some(window));
    dialog.set_modal(true);
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    dialog.set_default_size(560, 300);

    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.pack_start(&vbox, true, true, 0);

    let head = gtk::Label::new(None);
    head.set_markup("<span size=\"large\"><b>KeePassXC login</b></span>");
    head.set_xalign(0.0);
    vbox.pack_start(&head, false, false, 0);

    let db_label = gtk::Label::new(Some(&format!("Database: {}", db_path.borrow().display())));
    db_label.set_xalign(0.0);
    db_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    db_label.style_context().add_class("dim-label");
    vbox.pack_start(&db_label, false, false, 0);

    let db_entry = gtk::Entry::new();
    db_entry.set_text(&db_path.borrow().display().to_string());
    db_entry.set_placeholder_text(Some("Database path, e.g. ~/.config/keepassxc/passwords.kdbx"));
    vbox.pack_start(&db_entry, false, false, 0);

    let choose = gtk::Button::with_label("Choose database file…");
    vbox.pack_start(&choose, false, false, 0);

    let pw_entry = gtk::Entry::new();
    pw_entry.set_visibility(false);
    pw_entry.set_placeholder_text(Some("KeePassXC master password"));
    vbox.pack_start(&pw_entry, false, false, 0);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let unlock = gtk::Button::with_label("Unlock");
    let lock = gtk::Button::with_label("Lock");
    buttons.pack_start(&unlock, false, false, 0);
    buttons.pack_start(&lock, false, false, 0);
    vbox.pack_start(&buttons, false, false, 0);

    let hint = gtk::Label::new(Some(
        "Unlock once. Then a matching https page gets the login and the\n\
         one-time code by itself. A related subdomain or site asks first.",
    ));
    hint.set_xalign(0.0);
    hint.set_line_wrap(true);
    hint.style_context().add_class("dim-label");
    vbox.pack_start(&hint, false, false, 0);

    let msg = gtk::Label::new(Some(""));
    msg.set_xalign(0.0);
    msg.set_line_wrap(true);
    msg.set_vexpand(true);
    msg.set_valign(gtk::Align::Start);
    vbox.pack_start(&msg, true, true, 0);

    let close = gtk::Button::with_label("Close");
    let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bottom.pack_end(&close, false, false, 0);
    vbox.pack_start(&bottom, false, false, 0);
    {
        let dialog_close = dialog.clone();
        close.connect_clicked(move |_| dialog_close.close());
    }

    // Pick the database file.
    {
        let db_path = db_path.clone();
        let db_label = db_label.clone();
        let db_entry = db_entry.clone();
        let msg = msg.clone();
        let dialog_pick = dialog.clone();
        choose.connect_clicked(move |_| {
            let chooser = gtk::FileChooserDialog::new(
                Some("Select the KeePassXC database"),
                Some(&dialog_pick),
                gtk::FileChooserAction::Open,
            );
            chooser.add_buttons(&[
                ("Open", gtk::ResponseType::Accept),
                ("Cancel", gtk::ResponseType::Cancel),
            ]);
            chooser.set_show_hidden(true);
            let filter = gtk::FileFilter::new();
            filter.add_pattern("*.kdbx");
            filter.set_name(Some("KeePassXC databases"));
            chooser.add_filter(filter);
            let db_path = db_path.clone();
            let db_label = db_label.clone();
            let db_entry = db_entry.clone();
            let msg = msg.clone();
            chooser.connect_response(move |chooser, response| {
                if response == gtk::ResponseType::Accept {
                    if let Some(path) = chooser.filename() {
                        *db_path.borrow_mut() = path.clone();
                        db_label.set_text(&format!("Database: {}", path.display()));
                        db_entry.set_text(&path.display().to_string());
                        remember_keepass_db(&path);
                        msg.set_text("Database chosen.");
                    }
                }
                chooser.close();
            });
            chooser.show_all();
        });
    }

    // Unlock: read the entries in a worker thread and keep them for this
    // session, so pages fill by themselves.
    {
        let db_path = db_path.clone();
        let db_label = db_label.clone();
        let db_entry = db_entry.clone();
        let pw_entry = pw_entry.clone();
        let msg = msg.clone();
        let button = unlock.clone();
        let tx_fill: UiSender = tx.clone();
        button.connect_clicked(move |_| {
            let typed = expand_home(&db_entry.text());
            if !typed.as_os_str().is_empty() {
                *db_path.borrow_mut() = typed.clone();
                if typed.is_file() {
                    db_label.set_text(&format!("Database: {}", typed.display()));
                } else {
                    msg.set_text(&format!("File not found: {}", typed.display()));
                    return;
                }
            }
            let db = db_path.borrow().clone();
            if !db.is_file() {
                msg.set_text("Choose the .kdbx file first.");
                return;
            }
            remember_keepass_db(&db);
            let password = pw_entry.text().to_string();
            pw_entry.set_text("");
            msg.set_text("Unlocking…");

            let (tx_kp, rx_kp) = mpsc::channel::<Result<Vec<KpEntry>, String>>();
            let db_text = db.to_string_lossy().to_string();
            let password_clone = Zeroizing::new(password.clone());
            std::thread::spawn(move || {
                let result = (|| {
                    // The listing gives the entry paths; the TOTP needs them.
                    let listing = kp_run(password_clone.as_str(), &["ls", "-R", &db_text])?;
                    let paths: Vec<String> = listing
                        .lines()
                        .map(|l| l.trim().to_string())
                        .filter(|l| !l.is_empty() && !l.ends_with('/'))
                        .collect();
                    let xml = kp_run(password_clone.as_str(), &["export", &db_text])?;
                    let mut found = parse_kp_xml(&xml);
                    for entry in &mut found {
                        let wanted = entry.name.trim();
                        if let Some(path) = paths.iter().find(|p| {
                            p.rsplit('/')
                                .next()
                                .is_some_and(|last| last.trim().eq_ignore_ascii_case(wanted))
                        }) {
                            entry.path = path.clone();
                        } else if !wanted.is_empty() {
                            // No group: the title is the whole path.
                            entry.path = wanted.to_string();
                        }
                    }
                    kp_log(&format!(
                        "unlock: {} logins, {} with a path",
                        found.len(),
                        found.iter().filter(|e| !e.path.is_empty()).count()
                    ));
                    Ok(found)
                })();
                let _ = tx_kp.send(result);
            });
            let password_session = Zeroizing::new(password);
            let db_session = db.clone();

            let msg_ui = msg.clone();
            let tx_ui = tx_fill.clone();
            let rx_kp = Rc::new(RefCell::new(Some(rx_kp)));
            glib::timeout_add_local(Duration::from_millis(120), move || {
                let mut slot = rx_kp.borrow_mut();
                let Some(rx_kp) = slot.as_mut() else {
                    return glib::ControlFlow::Break;
                };
                match rx_kp.try_recv() {
                    Ok(Ok(found)) => {
                        let total = found.len();
                        msg_ui.set_text(&format!(
                            "Unlocked. {total} login{} ready.\nMatching https pages fill themselves; a related host asks first.",
                            if total == 1 { "" } else { "s" }
                        ));
                        // Keep the unlocked logins for this session, so open
                        // pages can be filled without the window.
                        *KP_SESSION.lock().unwrap() = Some(KpSession {
                            db: db_session.clone(),
                            password: password_session.clone(),
                            entries: found,
                        });
                        // The page that is open now gets its fill too.
                        let _ = tx_ui.send(UiEvent::AutoFill);
                        glib::ControlFlow::Break
                    }
                    Ok(Err(error)) => {
                        msg_ui.set_text(&format!("Unlock failed: {error}"));
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                }
            });
        });
    }

    {
        let msg = msg.clone();
        let button = lock.clone();
        button.connect_clicked(move |_| {
            kp_session_clear();
            msg.set_text("Locked. The logins are gone from memory.");
        });
    }

    {
        let unlock_button = unlock.clone();
        pw_entry.connect_activate(move |_| unlock_button.clicked());
    }
    {
        let dialog_key = dialog.clone();
        dialog.connect_key_press_event(move |_, event| {
            if event.keyval() == gdk::keys::constants::Escape {
                dialog_key.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    {
        let parent = window.clone();
        dialog.connect_destroy(move |_| {
            if let Some(xid) = window_xid(&parent) {
                take_x_focus(xid);
            }
        });
    }

    dialog.show_all();
    pw_entry.grab_focus();
    dialog.present();
    if let Some(xid) = dialog.window().map(|w| unsafe { gdk_x11_window_get_xid(w.to_glib_none().0) }) {
        take_x_focus(xid);
        glib::timeout_add_local_once(Duration::from_millis(150), move || take_x_focus(xid));
    }
}

/// Runs the fingerprint shield in a frame, and the dark style sheet in the top
/// frame.
fn add_page_scripts(frame: Option<&mut Frame>) {
    let Some(frame) = frame else { return };
    let url = CefString::from(&frame.url()).to_string();
    if !uses_native_identity(&url) {
        frame.execute_java_script(Some(&CefString::from(shield_js().as_str())), None, 0);
    }
    if frame.is_main() != 0 {
        let on = DARK_ON.load(Ordering::Relaxed);
        let script = dark_script(on);
        frame.execute_java_script(Some(&CefString::from(script.as_str())), None, 0);
    }
}

wrap_load_handler! {
    struct LoadCallbacks {
        tab: TabId,
        tx: UiSender,
    }
    impl LoadHandler {
        /// Called when a frame starts loading. The shield goes in early, so
        /// the page cannot read the real values before it. The dark style goes
        /// in here too, so the page does not flash white first.
        fn on_load_start(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _transition_type: TransitionType,
        ) {
            add_page_scripts(frame);
        }

        /// Called when a frame finishes loading. Adds the dark style and the
        /// fingerprint shield again, for pages that reload their content.
        fn on_load_end(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _http_status_code: c_int,
        ) {
            add_page_scripts(frame);
        }

        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Browser>,
            is_loading: c_int,
            can_go_back: c_int,
            can_go_forward: c_int,
        ) {
            let _ = self.tx.send(UiEvent::Loading {
                tab: self.tab,
                is_loading: is_loading != 0,
                can_back: can_go_back != 0,
                can_forward: can_go_forward != 0,
            });
        }
    }
}

wrap_life_span_handler! {
    struct LifeSpanCallbacks {
        tab: TabId,
        tx: UiSender,
        handle: BrowserHandle,
    }
    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: ::std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            _user_gesture: ::std::os::raw::c_int,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let url = target_url
                .map(|u| u.to_string())
                .unwrap_or_default();
            let url = if url.is_empty() || url == "about:blank" || url == "chrome://newtab/" {
                home_url().to_string()
            } else {
                url
            };
            dbg(format!("popup intercepted -> open tab: {url}"));
            let _ = self.tx.send(UiEvent::OpenTab { url });
            1
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                dbg(format!("tab {} on_after_created: child_xid={:?}", self.tab, browser.host().map(|h| h.window_handle())));
                *self.handle.borrow_mut() = Some(browser.clone());
            }
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            dbg(format!("tab {} on_before_close", self.tab));
            *self.handle.borrow_mut() = None;
            let _ = self.tx.send(UiEvent::CloseTab { tab: self.tab });
        }
    }
}

wrap_context_menu_handler! {
    struct MenuCallbacks;
    impl ContextMenuHandler {
        fn on_before_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
        ) {
            let Some(model) = model else { return };
            model.clear();

            let has_selection = params.as_ref().is_some_and(|p| {
                let flags: sys::cef_context_menu_type_flags_t = p.type_flags().into();
                flags.0 & sys::cef_context_menu_type_flags_t::CM_TYPEFLAG_SELECTION.0 != 0
            });
            let editable = params
                .as_ref()
                .is_some_and(|p| p.is_editable() != 0);

            model.add_item(CMD_BACK, Some(&CefString::from("Back")));
            model.add_item(CMD_FORWARD, Some(&CefString::from("Forward")));
            model.add_item(CMD_RELOAD, Some(&CefString::from("Reload")));
            model.add_separator();
            model.add_item(CMD_COPY, Some(&CefString::from("Copy")));
            model.set_enabled(CMD_COPY, has_selection as c_int);
            model.add_item(CMD_PASTE, Some(&CefString::from("Paste")));
            model.set_enabled(CMD_PASTE, editable as c_int);
            model.add_item(CMD_SELECT_ALL, Some(&CefString::from("Select All")));
        }

        fn on_context_menu_command(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _params: Option<&mut ContextMenuParams>,
            command_id: c_int,
            _event_flags: EventFlags,
        ) -> c_int {
            match command_id {
                CMD_BACK => {
                    if let Some(browser) = browser {
                        browser.go_back();
                    }
                }
                CMD_FORWARD => {
                    if let Some(browser) = browser {
                        browser.go_forward();
                    }
                }
                CMD_RELOAD => {
                    if let Some(browser) = browser {
                        browser.reload();
                    }
                }
                CMD_COPY => {
                    if let Some(frame) = frame {
                        frame.copy();
                    }
                }
                CMD_PASTE => {
                    if let Some(frame) = frame {
                        frame.paste();
                    }
                }
                CMD_SELECT_ALL => {
                    if let Some(frame) = frame {
                        frame.select_all();
                    }
                }
                _ => return 0,
            }
            1
        }
    }
}

fn site_from_origin(origin: Option<&CefString>) -> Option<String> {
    origin.map(|s| s.to_string()).and_then(|s| site_key(&s)).filter(|s| !s.is_empty())
}

fn permission_dialog(parent: Option<&gtk::Window>, site: &str, text: &str) -> (PermissionDecision, bool) {
    let dialog = gtk::Dialog::with_buttons(
        Some("Daizy — Site permission"),
        parent,
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[
            ("Deny", gtk::ResponseType::Reject),
            ("Allow", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_width(420);
    let area = dialog.content_area();
    area.set_spacing(8);
    area.set_margin_top(12);
    area.set_margin_bottom(12);
    area.set_margin_start(12);
    area.set_margin_end(12);
    let title = gtk::Label::new(Some("Permission request"));
    title.set_xalign(0.0);
    title.style_context().add_class("privacy-title");
    let body = gtk::Label::new(Some(text));
    body.set_xalign(0.0);
    body.set_line_wrap(true);
    let site_label = gtk::Label::new(Some(&format!("Site: {site}")));
    site_label.set_xalign(0.0);
    site_label.style_context().add_class("dim-label");
    let remember = gtk::CheckButton::with_label("Remember this decision for this site");
    remember.set_active(true);
    area.pack_start(&title, false, false, 0);
    area.pack_start(&body, false, false, 0);
    area.pack_start(&site_label, false, false, 0);
    area.pack_start(&remember, false, false, 4);
    dialog.show_all();
    let response = dialog.run();
    let decision = if response == gtk::ResponseType::Accept { PermissionDecision::Allow } else { PermissionDecision::Deny };
    let save = remember.is_active();
    dialog.close();
    (decision, save)
}

fn decide_site_permission(origin: Option<&CefString>, perm: SitePermission) -> PermissionDecision {
    let Some(site) = site_from_origin(origin) else { return PermissionDecision::Deny; };
    if let Some(decision) = permission_decision_for(&site, perm) {
        return decision;
    }
    let text = permission_prompt_text(&site, perm);
    let (decision, save) = permission_dialog(None, &site, &text);
    if save {
        set_permission_decision(&site, perm, decision);
    }
    decision
}

fn decide_media_permissions(origin: Option<&CefString>, requested: u32) -> u32 {
    let Some(site) = site_from_origin(origin) else { return 0; };
    let wants_audio = requested & MediaAccessPermissionTypes::DEVICE_AUDIO_CAPTURE.get_raw() != 0;
    let wants_video = requested & MediaAccessPermissionTypes::DEVICE_VIDEO_CAPTURE.get_raw() != 0;
    let mut allowed = 0u32;
    let mut ask_audio = wants_audio;
    let mut ask_video = wants_video;
    if wants_audio {
        if let Some(dec) = permission_decision_for(&site, SitePermission::Microphone) {
            ask_audio = false;
            if dec == PermissionDecision::Allow { allowed |= MediaAccessPermissionTypes::DEVICE_AUDIO_CAPTURE.get_raw(); }
        }
    }
    if wants_video {
        if let Some(dec) = permission_decision_for(&site, SitePermission::Camera) {
            ask_video = false;
            if dec == PermissionDecision::Allow { allowed |= MediaAccessPermissionTypes::DEVICE_VIDEO_CAPTURE.get_raw(); }
        }
    }
    if ask_audio || ask_video {
        let text = match (ask_audio, ask_video) {
            (true, true) => format!("{site} wants to use your camera and microphone."),
            (true, false) => permission_prompt_text(&site, SitePermission::Microphone),
            (false, true) => permission_prompt_text(&site, SitePermission::Camera),
            (false, false) => String::new(),
        };
        let (decision, save) = permission_dialog(None, &site, &text);
        if ask_audio {
            if save { set_permission_decision(&site, SitePermission::Microphone, decision); }
            if decision == PermissionDecision::Allow { allowed |= MediaAccessPermissionTypes::DEVICE_AUDIO_CAPTURE.get_raw(); }
        }
        if ask_video {
            if save { set_permission_decision(&site, SitePermission::Camera, decision); }
            if decision == PermissionDecision::Allow { allowed |= MediaAccessPermissionTypes::DEVICE_VIDEO_CAPTURE.get_raw(); }
        }
    }
    // Desktop capture is not granted by site permissions.
    allowed & requested
}

wrap_permission_handler! {
    struct PermissionCallbacks;
    impl PermissionHandler {
        fn on_request_media_access_permission(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            requesting_origin: Option<&CefString>,
            requested_permissions: u32,
            callback: Option<&mut MediaAccessCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(callback) = callback else { return 0; };
            let cb = callback.clone();
            let origin = requesting_origin.map(|s| s.to_string());
            glib::idle_add_local_once(move || {
                let origin_cef = origin.as_deref().map(CefString::from);
                let allowed = decide_media_permissions(origin_cef.as_ref(), requested_permissions);
                cb.cont(allowed);
            });
            1
        }

        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            _prompt_id: u64,
            requesting_origin: Option<&CefString>,
            requested_permissions: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(callback) = callback else { return 0; };
            let cb = callback.clone();
            let origin = requesting_origin.map(|s| s.to_string());
            let requested = requested_permissions;
            glib::idle_add_local_once(move || {
                let origin_cef = origin.as_deref().map(CefString::from);
                let mut result = PermissionRequestResult::ACCEPT;
                let mut deny = false;
                // Handle the permissions we support; deny unknown ones.
                let mut handled_any = false;
                for (perm, bit) in [
                    (SitePermission::Geolocation, PermissionRequestTypes::GEOLOCATION.get_raw()),
                    (SitePermission::Notifications, PermissionRequestTypes::NOTIFICATIONS.get_raw()),
                ] {
                    if requested & bit != 0 {
                        handled_any = true;
                        if decide_site_permission(origin_cef.as_ref(), perm) == PermissionDecision::Deny {
                            deny = true;
                        }
                    }
                }
                if !handled_any {
                    // Unsupported permission type: deny by default.
                    deny = true;
                }
                if deny { result = PermissionRequestResult::DENY; }
                cb.cont(result);
            });
            1
        }
    }
}

wrap_find_handler! {
    struct FindCallbacks {
        tab: TabId,
        tx: UiSender,
    }
    impl FindHandler {
        fn on_find_result(
            &self,
            _browser: Option<&mut Browser>,
            _identifier: c_int,
            count: c_int,
            _selection_rect: Option<&Rect>,
            active_match_ordinal: c_int,
            _final_update: c_int,
        ) {
            let _ = self.tx.send(UiEvent::FindResult {
                tab: self.tab,
                count,
                active: active_match_ordinal,
            });
        }
    }
}

wrap_keyboard_handler! {
    struct KeyboardCallbacks {
        tab: TabId,
        tx: UiSender,
    }
    impl KeyboardHandler {
        /// Handle browser shortcuts that Chromium would otherwise take over.
        fn on_pre_key_event(
            &self,
            _browser: Option<&mut Browser>,
            event: Option<&KeyEvent>,
            _os_event: Option<&mut sys::XEvent>,
            is_keyboard_shortcut: Option<&mut c_int>,
        ) -> c_int {
            let Some(event) = event else { return 0 };
            let ctrl = event.modifiers & sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN.0 != 0;
            let shift = event.modifiers & sys::cef_event_flags_t::EVENTFLAG_SHIFT_DOWN.0 != 0;
            if event.type_ != KeyEventType::RAWKEYDOWN {
                return 0;
            }
            if event.windows_key_code == 27 && FIND_OPEN.load(Ordering::Relaxed) {
                if let Some(shortcut) = is_keyboard_shortcut {
                    *shortcut = 1;
                }
                let _ = self.tx.send(UiEvent::CloseFind);
                return 1;
            }
            if !ctrl {
                return 0;
            }
            let action = match event.windows_key_code as u8 {
                b'T' if shift => UiEvent::ReopenClosed,
                b'T' => UiEvent::OpenTab { url: home_url().to_string() },
                b'W' => UiEvent::CloseTab { tab: self.tab },
                b'N' if shift => UiEvent::OpenIncognito,
                b'N' => UiEvent::OpenNewWindow,
                b'P' if shift => UiEvent::OpenPrivacy,
                b'P' => UiEvent::Print,
                b'Q' => UiEvent::Exit,
                b'0' => UiEvent::ZoomReset,
                b'+' | b'=' => UiEvent::ZoomIn,
                b'-' => UiEvent::ZoomOut,
                b'L' => UiEvent::FocusUrl,
                b'K' if shift => UiEvent::OpenKeepass,
                b'K' => UiEvent::OpenJump,
                b'H' => UiEvent::OpenHistory,
                b'J' => UiEvent::ShowDownloads,
                b'F' => UiEvent::OpenFind,
                b'R' => UiEvent::Reload,
                b'D' if shift => UiEvent::ToggleDark,
                // Tab (9) cycles tabs; a digit selects one.
                9 if shift => UiEvent::PrevTab,
                9 => UiEvent::NextTab,
                n @ b'1'..=b'9' => UiEvent::SelectTab((n - b'0') as usize),
                _ => return 0,
            };
            dbg(format!("shortcut key {}", event.windows_key_code));
            if let Some(shortcut) = is_keyboard_shortcut {
                *shortcut = 1;
            }
            let _ = self.tx.send(action);
            1
        }

        /// Called for key events that the page did not use.
        fn on_key_event(
            &self,
            _browser: Option<&mut Browser>,
            event: Option<&KeyEvent>,
            _os_event: Option<&mut sys::XEvent>,
        ) -> c_int {
            let _ = event;
            0
        }
    }
}

wrap_download_image_callback! {
    struct FaviconImageCallback {
        tab: TabId,
        tx: UiSender,
    }
    impl DownloadImageCallback {
        fn on_download_image_finished(
            &self,
            image_url: Option<&CefString>,
            _http_status_code: i32,
            image: Option<&mut Image>,
        ) {
            // No third-party favicon fallback: if the site's own icon cannot be
            // downloaded/decoded, leave the tab without a favicon.
            let Some(image) = image else { return };
            let mut w = 0;
            let mut h = 0;
            let binary = [1.0f32, 2.0, 1.5, 0.5]
                .iter()
                .find_map(|&scale| {
                    let r = image.as_png(scale, 1, Some(&mut w), Some(&mut h));
                    r
                });
            let Some(binary) = binary else { return };
            let size = binary.size();
            if size == 0 { return; }
            let mut buf = vec![0u8; size];
            binary.data(Some(&mut buf), 0);
            let _ = self.tx.send(UiEvent::FaviconImage { tab: self.tab, png: buf });
        }
    }
}

wrap_download_handler! {
    struct DownloadCallbacks {
        tx: UiSender,
        controls: DownloadControls,
    }
    impl DownloadHandler {
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> c_int {
            1
        }

        fn on_before_download(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> c_int {
            let (Some(item), Some(callback)) = (download_item, callback) else { return 0 };
            let raw_name = suggested_name
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| CefString::from(&item.suggested_file_name()).to_string());
            let name = sanitize_file_name(&raw_name);
            let dir = downloads_dir();
            if let Err(err) = std::fs::create_dir_all(&dir) {
                eprintln!("cannot create {}: {err}", dir.display());
                return 0;
            }
            let path = unique_download_path(&dir, &name);
            dbg(format!("download {} -> {}", item.id(), path.display()));
            let _ = self.tx.send(UiEvent::Download(DownloadUpdate {
                id: item.id(),
                name,
                path: path.clone(),
                received: 0,
                total: item.total_bytes(),
                state: DownloadState::Started,
                paused: false,
            }));
            callback.cont(Some(&CefString::from(path.to_string_lossy().as_ref())), 0);
            1
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            let Some(item) = download_item else { return };
            let state = if item.is_complete() != 0 {
                DownloadState::Done
            } else if item.is_canceled() != 0 {
                DownloadState::Canceled
            } else if item.is_interrupted() != 0 {
                DownloadState::Failed
            } else if item.is_in_progress() != 0 {
                DownloadState::InProgress
            } else {
                DownloadState::Started
            };
            let paused = item.is_paused() != 0;
            let terminal = matches!(
                state,
                DownloadState::Done | DownloadState::Canceled | DownloadState::Failed
            );
            if terminal {
                self.controls.borrow_mut().remove(&item.id());
            } else if let Some(cb) = callback {
                self.controls.borrow_mut().insert(item.id(), cb.clone());
            }
            let _ = self.tx.send(UiEvent::Download(DownloadUpdate {
                id: item.id(),
                name: CefString::from(&item.suggested_file_name()).to_string(),
                path: PathBuf::from(CefString::from(&item.full_path()).to_string()),
                received: item.received_bytes(),
                total: item.total_bytes(),
                state,
                paused,
            }));
        }
    }
}

wrap_resource_request_handler! {
    struct AdBlockCallbacks {
        // True when this request loads a document (a page or a frame).
        is_navigation: bool,
        tab: TabId,
        tx: UiSender,
    }
    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            let Some(request) = request else { return ReturnValue::CONTINUE };
            let request_url = CefString::from(&request.url()).to_string();
            // Keep the HTTP client hints and Accept-Language in lockstep with the
            // user agent and navigator values; otherwise the mismatch is a strong
            // fingerprint (and a bot signal). YouTube and sign-in/captcha pages
            // get the native values, because their shield is off and both their
            // integrity checks and Google's sign-in flow expect native values.
            if !uses_native_identity(&request_url) {
                let (_force_utc, spoof_language, spoof_ua) = load_fingerprint_conf();
                if spoof_ua {
                    request.set_header_by_name(
                        Some(&CefString::from("sec-ch-ua")),
                        Some(&CefString::from(SEC_CH_UA)),
                        1,
                    );
                    request.set_header_by_name(
                        Some(&CefString::from("sec-ch-ua-mobile")),
                        Some(&CefString::from("?0")),
                        1,
                    );
                    request.set_header_by_name(
                        Some(&CefString::from("sec-ch-ua-platform")),
                        Some(&CefString::from("\"Linux\"")),
                        1,
                    );
                }
                if spoof_language {
                    request.set_header_by_name(
                        Some(&CefString::from("Accept-Language")),
                        Some(&CefString::from(accept_language(&preferred_language()).as_str())),
                        1,
                    );
                }
            }
            let url = request_url;
            if url.contains("timedtext") || url.contains("/api/caption") {
                dbg(format!("caption request: {url}"));
            }
            // HTTPS-Only: turn plain HTTP requests into HTTPS, except local hosts.
            if url.starts_with("http://") {
                if let Some(host) = url_host(&url) {
                    if !is_local_host(&host) {
                        let https = format!("https://{}", &url["http://".len()..]);
                        request.set_url(Some(&CefString::from(https.as_str())));
                    }
                }
            }
            let url = CefString::from(&request.url()).to_string();
            let is_main = frame.as_ref().map(|f| f.is_main() != 0).unwrap_or(false);
            let source = frame.as_ref().map(|f| CefString::from(&f.url()).to_string()).unwrap_or_default();
            // The page the user asked for always loads; a frame inside it may
            // be a tracker, so it is checked like any other request.
            if self.is_navigation && is_main {
                return ReturnValue::CONTINUE;
            }
            // The site controls use the top-level page address, so a tracker
            // inside an iframe is still covered by the page's site choice.
            let page_url = match browser {
                Some(b) => b
                    .main_frame()
                    .map(|f| CefString::from(&f.url()).to_string())
                    .unwrap_or_default(),
                None => String::new(),
            };
            let page_url = if page_url.is_empty() { source.clone() } else { page_url };
            if site_key(&page_url).is_some_and(|site| site_is_allowed(&site)) {
                return ReturnValue::CONTINUE;
            }
            if is_signin_host(&url) {
                return ReturnValue::CONTINUE;
            }
            if is_blocked(&url, &source) {
                let host = url_host(&url).unwrap_or_else(|| url.clone());
                dbg(format!("blocked ad request {url}"));
                let _ = self.tx.send(UiEvent::Blocked { tab: self.tab, host });
                return ReturnValue::CANCEL;
            }
            ReturnValue::CONTINUE
        }
    }
}

wrap_request_handler! {
    struct RequestCallbacks {
        tab: TabId,
        tx: UiSender,
    }
    impl RequestHandler {
        /// Check every request, including the documents loaded into frames.
        /// `AdBlockCallbacks` lets the main page load and blocks frames and
        /// sub-resources that match the lists, so a link to a blocked host
        /// still opens if you click it.
        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            is_navigation: c_int,
            _is_download: c_int,
            _request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut c_int>,
        ) -> Option<ResourceRequestHandler> {
            Some(AdBlockCallbacks::new(is_navigation != 0, self.tab, self.tx.clone()))
        }
    }
}

wrap_client! {
    struct BrowserClient {
        display: DisplayHandler,
        load: LoadHandler,
        life_span: LifeSpanHandler,
        menu: ContextMenuHandler,
        download: DownloadHandler,
        find: FindHandler,
        keyboard: KeyboardHandler,
        permission: PermissionHandler,
        request: RequestHandler,
    }
    impl Client {
        fn display_handler(&self) -> Option<DisplayHandler> { Some(self.display.clone()) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(self.load.clone()) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(self.life_span.clone()) }
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> { Some(self.menu.clone()) }
        fn download_handler(&self) -> Option<DownloadHandler> { Some(self.download.clone()) }
        fn find_handler(&self) -> Option<FindHandler> { Some(self.find.clone()) }
        fn keyboard_handler(&self) -> Option<KeyboardHandler> { Some(self.keyboard.clone()) }
        fn permission_handler(&self) -> Option<PermissionHandler> { Some(self.permission.clone()) }
        fn request_handler(&self) -> Option<RequestHandler> { Some(self.request.clone()) }
    }
}

#[derive(Clone)]
struct Chrome {
    window: gtk::Window,
    url_entry: gtk::Entry,
    back: gtk::Button,
    forward: gtk::Button,
    reload: gtk::Button,
    home: gtk::Button,
    new_tab: gtk::Button,
    dark: gtk::Button,
    downloads: gtk::Button,
    privacy: gtk::Button,
    find_bar: gtk::Box,
    find_entry: gtk::Entry,
    find_count: gtk::Label,
    find_prev: gtk::Button,
    find_next: gtk::Button,
    find_close: gtk::Button,
    /// The tab the find bar is searching, used to close it on a tab switch.
    find_tab: Rc<RefCell<Option<TabId>>>,
    menu_new_tab: gtk::MenuItem,
    menu_new_window: gtk::MenuItem,
    menu_incognito: gtk::MenuItem,
    menu_reopen_closed: gtk::MenuItem,
    menu_duplicate_tab: gtk::MenuItem,
    menu_pin_tab: gtk::MenuItem,
    menu_pin_tab_label: gtk::Label,
    menu_home: gtk::MenuItem,
    menu_jump: gtk::MenuItem,
    menu_history: gtk::MenuItem,
    menu_privacy: gtk::MenuItem,
    menu_keepass: gtk::MenuItem,
    menu_downloads: gtk::MenuItem,
    menu_zoom_in: gtk::MenuItem,
    menu_zoom_out: gtk::MenuItem,
    menu_zoom_reset: gtk::MenuItem,
    menu_print: gtk::MenuItem,
    menu_reload: gtk::MenuItem,
    menu_focus_url: gtk::MenuItem,
    menu_dark: gtk::MenuItem,
    menu_next_tab: gtk::MenuItem,
    menu_prev_tab: gtk::MenuItem,
    /// One item per tab number; item 9 means the last tab.
    menu_select_tabs: Vec<gtk::MenuItem>,
    menu_about: gtk::MenuItem,
    menu_exit: gtk::MenuItem,
    progress: gtk::ProgressBar,
    notebook: gtk::Notebook,
    tab_bar: gtk::Box,
    /// Holds the tab bar and the page column; its orientation follows the tab mode.
    body: gtk::Box,
    main_col: gtk::Box,
    tabs_scroller: gtk::ScrolledWindow,
    menu_vertical_tabs: gtk::CheckMenuItem,
}

/// A menu row with the action on the left and its key on the right. The
/// action label is returned so a row such as Pin/Unpin can change its text.
fn shortcut_item_labeled(name: &str, key: Option<&str>) -> (gtk::MenuItem, gtk::Label) {
    let item = gtk::MenuItem::new();
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 28);
    let label = gtk::Label::new(Some(name));
    label.set_xalign(0.0);
    row.pack_start(&label, true, true, 0);
    if let Some(key) = key {
        let short = gtk::Label::new(Some(key));
        short.set_xalign(1.0);
        short.style_context().add_class("dim-label");
        row.pack_end(&short, false, false, 0);
    }
    item.add(&row);
    (item, label)
}

fn shortcut_item(name: &str, key: Option<&str>) -> gtk::MenuItem {
    shortcut_item_labeled(name, key).0
}

fn build_ui() -> Chrome {
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_default_size(1280, 800);
    window.set_title(BRAND);
    if let Some(icon) = daizy_icon_pixbuf() {
        window.set_icon(Some(&icon));
        gtk::Window::set_default_icon(&icon);
    } else {
        window.set_icon_name(Some("applications-internet"));
    }
    if let Some(screen) = gdk::Screen::default() {
        if let Some(display) = gdk::Display::default() {
            unsafe {
                let xdisplay = gdk_x11_display_get_xdisplay(display.to_glib_none().0);
                let xvisual = XDefaultVisual(xdisplay, 0);
                let visual_id = XVisualIDFromVisual(xvisual);
                let gdk_visual = gdk_x11_screen_lookup_visual(screen.to_glib_none().0, visual_id);
                if !gdk_visual.is_null() {
                    let visual: gdk::Visual = glib::translate::from_glib_none(gdk_visual);
                    dbg(format!("forcing GTK window visual to 0x{visual_id:x}"));
                    window.set_visual(Some(&visual));
                }
            }
        }
    }

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);

    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    toolbar.style_context().add_class("toolbar");

    let back = gtk::Button::new();
    back.set_label("←");
    back.style_context().add_class("nav");
    back.set_tooltip_text(Some("Back"));
    toolbar.pack_start(&back, false, false, 0);

    let forward = gtk::Button::new();
    forward.set_label("→");
    forward.style_context().add_class("nav");
    forward.set_tooltip_text(Some("Forward"));
    toolbar.pack_start(&forward, false, false, 0);

    let reload = gtk::Button::new();
    reload.set_label("↻");
    reload.style_context().add_class("nav");
    reload.set_tooltip_text(Some("Reload"));
    toolbar.pack_start(&reload, false, false, 0);

    let home = gtk::Button::new();
    home.set_label("⌂");
    home.style_context().add_class("nav");
    home.set_tooltip_text(Some("Home"));
    toolbar.pack_start(&home, false, false, 0);

    let url_entry = gtk::Entry::new();
    url_entry.set_text("");
    url_entry.set_placeholder_text(Some("Search or enter address"));
    url_entry.set_hexpand(true);
    url_entry.style_context().add_class("url");
    toolbar.pack_start(&url_entry, true, true, 4);

    let new_tab = gtk::Button::new();
    new_tab.set_label("+");
    new_tab.style_context().add_class("nav");
    new_tab.set_tooltip_text(Some("New tab"));
    toolbar.pack_start(&new_tab, false, false, 0);

    let dark = gtk::Button::new();
    dark.set_label("☾");
    dark.style_context().add_class("nav");
    dark.set_tooltip_text(Some("Dark mode"));

    let privacy = gtk::Button::new();
    privacy.set_label("🛡");
    privacy.style_context().add_class("nav");
    privacy.set_tooltip_text(Some("Privacy and blocking"));
    toolbar.pack_start(&privacy, false, false, 0);

    let downloads = gtk::Button::new();
    downloads.set_label("↓");
    downloads.style_context().add_class("nav");
    downloads.set_tooltip_text(Some("Downloads"));
    toolbar.pack_start(&downloads, false, false, 0);

    // The menu: the actions of a browser, each with its key on the right.
    let menu_new_tab = shortcut_item("New tab", Some("Ctrl+T"));
    let menu_new_window = shortcut_item("New window", Some("Ctrl+N"));
    let menu_incognito = shortcut_item("New incognito", Some("Ctrl+Shift+N"));
    let menu_reopen_closed = shortcut_item("Reopen closed tab", Some("Ctrl+Shift+T"));
    let menu_duplicate_tab = shortcut_item("Duplicate tab", None);
    let (menu_pin_tab, menu_pin_tab_label) = shortcut_item_labeled("Pin tab", None);
    let menu_home = shortcut_item("Home", None);
    let menu_jump = shortcut_item("Jump to a site…", Some("Ctrl+K"));
    let menu_history = shortcut_item("History", Some("Ctrl+H"));
    let menu_privacy = shortcut_item("Privacy and blocking…", Some("Ctrl+Shift+P"));
    let menu_keepass = shortcut_item("KeePassXC login…", Some("Ctrl+Shift+K"));
    let menu_downloads = shortcut_item("Downloads", Some("Ctrl+J"));
    let menu_print = shortcut_item("Print…", Some("Ctrl+P"));
    let menu_reload = shortcut_item("Reload", Some("Ctrl+R"));
    let menu_focus_url = shortcut_item("Address bar", Some("Ctrl+L"));
    let menu_dark = shortcut_item("Dark mode", Some("Ctrl+Shift+D"));
    let menu_next_tab = shortcut_item("Next tab", Some("Ctrl+Tab"));
    let menu_prev_tab = shortcut_item("Previous tab", Some("Ctrl+Shift+Tab"));
    let menu_vertical_tabs = gtk::CheckMenuItem::with_label("Vertical tabs");
    menu_vertical_tabs.set_active(VERTICAL_TABS.load(Ordering::Relaxed));
    let menu_about = shortcut_item("About Daizy", None);
    let menu_exit = shortcut_item("Exit", Some("Ctrl+Q"));

    // Zoom is a submenu with its three steps.
    let menu_zoom = gtk::MenuItem::with_label("Zoom");
    let zoom_menu = gtk::Menu::new();
    let menu_zoom_in = shortcut_item("Zoom in", Some("Ctrl++"));
    let menu_zoom_out = shortcut_item("Zoom out", Some("Ctrl+-"));
    let menu_zoom_reset = shortcut_item("Reset zoom", Some("Ctrl+0"));
    zoom_menu.append(&menu_zoom_in);
    zoom_menu.append(&menu_zoom_out);
    zoom_menu.append(&menu_zoom_reset);
    menu_zoom.set_submenu(Some(&zoom_menu));

    // Search engine: one radio row per engine, the chosen one is ticked.
    let current_search = search_url();
    let menu_search = gtk::MenuItem::with_label("Search engine");
    let search_menu = gtk::Menu::new();
    let mut search_group: Option<gtk::RadioMenuItem> = None;
    for (name, template) in SEARCH_ENGINES {
        let item = match &search_group {
            Some(group) => gtk::RadioMenuItem::with_label_from_widget(group, Some(name)),
            None => gtk::RadioMenuItem::with_label(name),
        };
        if search_group.is_none() {
            search_group = Some(item.clone());
        }
        if template == current_search {
            item.set_active(true);
        }
        item.connect_toggled(move |item| {
            if item.is_active() {
                save_search(template);
            }
        });
        search_menu.append(&item);
    }
    let menu_search_custom = gtk::MenuItem::with_label("Custom search engine…");
    search_menu.append(&gtk::SeparatorMenuItem::new());
    search_menu.append(&menu_search_custom);
    {
        let window = window.clone();
        menu_search_custom.connect_activate(move |_| show_search_engine_dialog(&window));
    }
    menu_search.set_submenu(Some(&search_menu));

    // Select tab: one row per tab number, 9 selects the last tab.
    let menu_select = gtk::MenuItem::with_label("Select tab");
    let select_menu = gtk::Menu::new();
    let mut menu_select_tabs = Vec::new();
    for n in 1..=9u8 {
        let key = format!("Ctrl+{n}");
        let name = if n == 9 { format!("Tab {n} (last)") } else { format!("Tab {n}") };
        let item = shortcut_item(&name, Some(&key));
        select_menu.append(&item);
        menu_select_tabs.push(item);
    }
    menu_select.set_submenu(Some(&select_menu));

    let popup = gtk::Menu::new();
    popup.append(&menu_new_tab);
    popup.append(&menu_new_window);
    popup.append(&menu_incognito);
    popup.append(&menu_reopen_closed);
    popup.append(&menu_duplicate_tab);
    popup.append(&menu_pin_tab);
    popup.append(&gtk::SeparatorMenuItem::new());
    popup.append(&menu_home);
    popup.append(&menu_jump);
    popup.append(&menu_search);
    popup.append(&menu_history);
    popup.append(&menu_privacy);
    popup.append(&menu_downloads);
    popup.append(&gtk::SeparatorMenuItem::new());
    popup.append(&menu_zoom);
    popup.append(&menu_print);
    popup.append(&gtk::SeparatorMenuItem::new());
    popup.append(&menu_keepass);
    popup.append(&gtk::SeparatorMenuItem::new());
    popup.append(&menu_reload);
    popup.append(&menu_focus_url);
    popup.append(&menu_dark);
    popup.append(&menu_next_tab);
    popup.append(&menu_prev_tab);
    popup.append(&menu_select);
    popup.append(&menu_vertical_tabs);
    popup.append(&gtk::SeparatorMenuItem::new());
    popup.append(&menu_about);
    popup.append(&menu_exit);
    popup.show_all();
    let menu = gtk::MenuButton::new();
    menu.set_label("☰");
    menu.style_context().add_class("nav");
    menu.set_tooltip_text(Some("Menu"));
    menu.set_popup(Some(&popup));
    toolbar.pack_start(&menu, false, false, 0);

    // Find in page bar, shown under the toolbar by Ctrl+F.
    let find_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    find_bar.style_context().add_class("findbar");
    let find_entry = gtk::Entry::new();
    find_entry.set_placeholder_text(Some("Find in page"));
    find_entry.set_hexpand(true);
    let find_count = gtk::Label::new(Some(""));
    find_count.style_context().add_class("find-count");
    find_count.set_width_chars(9);
    let find_prev = gtk::Button::with_label("↑");
    find_prev.style_context().add_class("find-button");
    find_prev.set_tooltip_text(Some("Previous match"));
    let find_next = gtk::Button::with_label("↓");
    find_next.style_context().add_class("find-button");
    find_next.set_tooltip_text(Some("Next match"));
    let find_close = gtk::Button::with_label("×");
    find_close.style_context().add_class("find-button");
    find_close.set_tooltip_text(Some("Close find bar"));
    find_bar.pack_start(&find_entry, true, true, 0);
    find_bar.pack_start(&find_count, false, false, 0);
    find_bar.pack_start(&find_prev, false, false, 0);
    find_bar.pack_start(&find_next, false, false, 0);
    find_bar.pack_start(&find_close, false, false, 0);

    let tab_bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    tab_bar.style_context().add_class("tabbar");

    let tabs_scroller = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    tabs_scroller.add(&tab_bar);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let main_col = gtk::Box::new(gtk::Orientation::Vertical, 0);


    let progress = gtk::ProgressBar::new();
    progress.set_show_text(false);
    progress.set_fraction(0.0);

    let notebook = gtk::Notebook::new();
    notebook.set_show_tabs(false);
    notebook.set_show_border(false);
    notebook.set_vexpand(true);
    notebook.set_hexpand(true);

    main_col.pack_start(&progress, false, false, 0);
    main_col.pack_start(&notebook, true, true, 0);

    root.pack_start(&toolbar, false, false, 0);
    root.pack_start(&find_bar, false, false, 0);
    root.pack_start(&body, true, true, 0);
    window.add(&root);

    let provider = gtk::CssProvider::new();
    let css = APP_CSS.replace("#7c5cff", ACCENT);
    provider.load_from_data(css.as_bytes()).expect("valid CSS");
    gtk::StyleContext::add_provider_for_screen(
        &gdk::Screen::default().expect("GDK screen"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    window.show_all();
    progress.set_visible(false);
    find_bar.hide();

    let chrome = Chrome {
        window,
        url_entry,
        back,
        forward,
        reload,
        home,
        new_tab,
        dark,
        downloads,
        privacy,
        find_bar,
        find_entry,
        find_count,
        find_prev,
        find_next,
        find_close,
        find_tab: Rc::new(RefCell::new(None)),
        menu_new_tab,
        menu_new_window,
        menu_incognito,
        menu_reopen_closed,
        menu_duplicate_tab,
        menu_pin_tab,
        menu_pin_tab_label,
        menu_home,
        menu_jump,
        menu_history,
        menu_privacy,
        menu_keepass,
        menu_downloads,
        menu_zoom_in,
        menu_zoom_out,
        menu_zoom_reset,
        menu_print,
        menu_reload,
        menu_focus_url,
        menu_dark,
        menu_next_tab,
        menu_prev_tab,
        menu_select_tabs,
        menu_about,
        menu_exit,
        progress,
        notebook,
        tab_bar,
        body,
        main_col,
        tabs_scroller,
        menu_vertical_tabs,
    };
    apply_tabs_mode(&chrome, VERTICAL_TABS.load(Ordering::Relaxed));
    chrome
}

/// Put the tab bar on top or on the left, and fit the buttons to that side.
fn apply_tabs_mode(chrome: &Chrome, vertical: bool) {
    chrome.body.remove(&chrome.tabs_scroller);
    chrome.body.remove(&chrome.main_col);
    if vertical {
        chrome.body.set_orientation(gtk::Orientation::Horizontal);
        chrome.tab_bar.set_orientation(gtk::Orientation::Vertical);
        chrome.tab_bar.style_context().add_class("vertical");
        chrome.tabs_scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        VERTICAL_EXPANDED.store(false, Ordering::Relaxed);
        chrome.tabs_scroller.set_size_request(56, -1);
        chrome.tab_bar.set_size_request(48, -1);
        chrome.body.pack_start(&chrome.tabs_scroller, false, false, 0);
        chrome.tabs_scroller.set_hexpand(false);
        chrome.tabs_scroller.set_vexpand(true);
        chrome.tab_bar.set_hexpand(true);
        chrome.tab_bar.set_vexpand(false);
    } else {
        chrome.body.set_orientation(gtk::Orientation::Vertical);
        chrome.tab_bar.set_orientation(gtk::Orientation::Horizontal);
        chrome.tab_bar.style_context().remove_class("vertical");
        chrome.tabs_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        chrome.tabs_scroller.set_size_request(-1, -1);
        chrome.tab_bar.set_size_request(-1, -1);
        chrome.body.pack_start(&chrome.tabs_scroller, false, true, 0);
        chrome.tabs_scroller.set_hexpand(true);
        chrome.tabs_scroller.set_vexpand(false);
        chrome.tab_bar.set_hexpand(true);
        chrome.tab_bar.set_vexpand(false);
    }
    chrome.body.pack_start(&chrome.main_col, true, true, 0);
    chrome.body.show_all();
    repack_tab_buttons(chrome);
}

/// Take every tab button out and add it back, so the frame side matches the mode.
fn repack_tab_buttons(chrome: &Chrome) {
    let vertical = VERTICAL_TABS.load(Ordering::Relaxed);
    let children = chrome.tab_bar.children();
    for child in &children {
        chrome.tab_bar.remove(child);
    }
    for child in children {
        chrome.tab_bar.pack_start(&child, false, true, 0);
    }
    if vertical {
        chrome.tab_bar.set_size_request(200, -1);
    }
    chrome.tab_bar.show_all();
}

/// A download row: file name, status text, progress bar and the buttons.
struct DownloadRow {
    name: gtk::Label,
    status: gtk::Label,
    bar: gtk::ProgressBar,
    open: gtk::Button,
    pause: gtk::Button,
    cancel: gtk::Button,
    path: Rc<RefCell<PathBuf>>,
}

/// The Downloads window. It is built with the app and hidden until needed.
struct DownloadsUi {
    window: gtk::Window,
    list: gtk::Box,
    rows: Rc<RefCell<HashMap<u32, DownloadRow>>>,
    controls: DownloadControls,
}

impl DownloadsUi {
    fn new(parent: &gtk::Window, controls: DownloadControls) -> Self {
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title(&format!("{BRAND} — Downloads"));
        window.set_default_size(520, 380);
        window.set_transient_for(Some(parent));
        window.set_position(gtk::WindowPosition::CenterOnParent);
        // Hide instead of destroy, so the window can open again.
        window.connect_delete_event(|window, _| {
            window.hide();
            glib::Propagation::Stop
        });
        {
            let win = window.clone();
            window.connect_key_press_event(move |_, event| {
                if event.keyval() == gdk::keys::constants::Escape {
                    win.hide();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }

        let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
        list.style_context().add_class("downloads");
        let scroller = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroller.add(&list);

        // Top row: open the Downloads folder, and empty this list.
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        header.style_context().add_class("downloads");
        let folder = gtk::Button::with_label("Open downloads folder");
        folder.style_context().add_class("dl-open");
        folder.connect_clicked(|_| {
            let dir = downloads_dir();
            if let Ok(uri) = glib::filename_to_uri(&dir, None::<&str>) {
                let _ = gtk::show_uri_on_window(None::<&gtk::Window>, &uri, gtk::current_event_time());
            }
        });
        let clear = gtk::Button::with_label("Clear list");
        clear.style_context().add_class("dl-open");
        header.pack_start(&folder, false, false, 0);
        header.pack_end(&clear, false, false, 0);

        let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
        column.pack_start(&header, false, false, 0);
        column.pack_start(&scroller, true, true, 0);
        window.add(&column);

        let rows: Rc<RefCell<HashMap<u32, DownloadRow>>> = Rc::new(RefCell::new(HashMap::new()));
        {
            let list = list.clone();
            let rows = rows.clone();
            clear.connect_clicked(move |_| {
                for child in list.children() {
                    list.remove(&child);
                }
                rows.borrow_mut().clear();
            });
        }

        DownloadsUi { window, list, rows, controls }
    }


    fn show(&self) {
        self.window.show_all();
        self.window.present();
    }

    fn update(&mut self, update: &DownloadUpdate) {
        if !self.rows.borrow().contains_key(&update.id) {
            let row = self.make_row(update);
            self.rows.borrow_mut().insert(update.id, row);
            self.list.show_all();
            self.show();
        }
        let rows = self.rows.borrow();
        let Some(row) = rows.get(&update.id) else { return };
        if !update.name.is_empty() {
            row.name.set_text(&update.name);
        }
        if !update.path.as_os_str().is_empty() {
            row.path.replace(update.path.clone());
        }
        let fraction = if update.total > 0 {
            (update.received as f64 / update.total as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        match update.state {
            DownloadState::Started => {
                row.status.set_text("Starting…");
                row.bar.set_fraction(0.0);
                row.pause.set_label("Pause");
                row.pause.set_visible(true);
                row.cancel.set_visible(true);
            }
            DownloadState::InProgress => {
                if update.paused {
                    row.status.set_text("Paused");
                    row.pause.set_label("Resume");
                } else {
                    row.status.set_text(&format!(
                        "{} of {}",
                        human_bytes(update.received),
                        human_bytes(update.total)
                    ));
                    row.pause.set_label("Pause");
                }
                row.bar.set_fraction(fraction);
                row.pause.set_visible(true);
                row.cancel.set_visible(true);
            }
            DownloadState::Done => {
                row.status.set_text("Done");
                row.bar.set_fraction(1.0);
                row.open.show();
                row.pause.set_visible(false);
                row.cancel.set_visible(false);
            }
            DownloadState::Failed => {
                row.status.set_text("Failed");
                row.pause.set_visible(false);
                row.cancel.set_visible(false);
            }
            DownloadState::Canceled => {
                row.status.set_text("Canceled");
                row.pause.set_visible(false);
                row.cancel.set_visible(false);
            }
        }
        self.list.show_all();
    }

    fn make_row(&self, update: &DownloadUpdate) -> DownloadRow {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 4);
        container.style_context().add_class("download");

        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let name = gtk::Label::new(Some(&update.name));
        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        name.set_hexpand(true);
        name.set_xalign(0.0);
        name.style_context().add_class("dl-title");
        let status = gtk::Label::new(Some("Starting…"));
        status.style_context().add_class("dl-status");
        let open = gtk::Button::with_label("Open");
        open.style_context().add_class("dl-open");
        open.set_no_show_all(true);
        open.set_visible(false);
        let pause = gtk::Button::with_label("Pause");
        pause.style_context().add_class("dl-open");
        pause.set_no_show_all(true);
        pause.set_visible(false);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.style_context().add_class("dl-open");
        cancel.set_no_show_all(true);
        cancel.set_visible(false);
        {
            let controls = self.controls.clone();
            let id = update.id;
            pause.connect_clicked(move |button| {
                let cb = controls.borrow().get(&id).cloned();
                if let Some(cb) = cb {
                    if button.label().as_deref() == Some("Resume") {
                        cb.resume();
                    } else {
                        cb.pause();
                    }
                }
            });
        }
        {
            let controls = self.controls.clone();
            let id = update.id;
            cancel.connect_clicked(move |_| {
                let cb = controls.borrow().get(&id).cloned();
                if let Some(cb) = cb {
                    cb.cancel();
                }
            });
        }
        let folder = gtk::Button::with_label("Folder");
        folder.style_context().add_class("dl-open");
        folder.set_tooltip_text(Some("Open the folder of this file"));

        let path = Rc::new(RefCell::new(update.path.clone()));
        {
            let path_folder = path.clone();
            folder.connect_clicked(move |_| {
                let path = path_folder.borrow();
                let dir = if path.as_os_str().is_empty() {
                    downloads_dir()
                } else {
                    path.parent().map(|p| p.to_path_buf()).unwrap_or_else(downloads_dir)
                };
                if let Ok(uri) = glib::filename_to_uri(&dir, None::<&str>) {
                    let _ = gtk::show_uri_on_window(None::<&gtk::Window>, &uri, gtk::current_event_time());
                }
            });
        }
        let path_click = path.clone();
        open.connect_clicked(move |_| {
            let path = path_click.borrow();
            if !path.as_os_str().is_empty() {
                if let Ok(uri) = glib::filename_to_uri(&*path, None::<&str>) {
                    let _ = gtk::show_uri_on_window(None::<&gtk::Window>, &uri, gtk::current_event_time());
                }
            }
        });

        top.pack_start(&name, true, true, 0);
        top.pack_start(&status, false, false, 0);
        top.pack_start(&pause, false, false, 0);
        top.pack_start(&cancel, false, false, 0);
        top.pack_start(&folder, false, false, 0);
        top.pack_start(&open, false, false, 0);

        let bar = gtk::ProgressBar::new();
        bar.set_show_text(false);
        bar.set_fraction(0.0);

        container.pack_start(&top, false, false, 0);
        container.pack_start(&bar, false, false, 0);
        self.list.pack_start(&container, false, false, 0);

        DownloadRow { name, status, bar, open, pause, cancel, path }
    }
}

fn make_tab_ui(id: TabId, title: &str, incognito: bool, state: SharedState, notebook: gtk::Notebook, window: gtk::Window, chrome: &Chrome, top_xid: c_ulong, tx: UiSender) -> Tab {
    let label = gtk::Label::new(Some(title));
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_max_width_chars(12);
    label.set_width_chars(10);

    let close = gtk::Button::with_label("×");
    close.set_relief(gtk::ReliefStyle::None);
    close.style_context().add_class("tab-close");

    let favicon = gtk::Image::from_icon_name(Some("text-html-symbolic"), gtk::IconSize::Menu);
    favicon.set_pixel_size(16);
    favicon.set_visible(false);

    let tab_button = gtk::Button::new();
    tab_button.style_context().add_class("tab");
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    inner.pack_start(&favicon, false, false, 0);
    inner.pack_start(&label, false, false, 0);
    inner.pack_start(&close, false, false, 0);
    tab_button.add(&inner);
    chrome.tab_bar.pack_start(&tab_button, false, true, 0);
    chrome.tab_bar.show_all();

    // Pull a tab sideways or up and down, then let go on another tab to put it there.
    tab_button.add_events(
        gdk::EventMask::BUTTON_PRESS_MASK
            | gdk::EventMask::BUTTON_RELEASE_MASK
            | gdk::EventMask::POINTER_MOTION_MASK
            | gdk::EventMask::BUTTON1_MOTION_MASK,
    );
    let pressing = Rc::new(std::cell::Cell::new(false));
    let over = Rc::new(std::cell::RefCell::new(Some(id)));
    {
        let pressing = pressing.clone();
        let state_menu = state.clone();
        let chrome_menu = chrome.clone();
        let tx_menu = tx.clone();
        tab_button.connect_button_press_event(move |_button, event| {
            if event.button() == 3 {
                pressing.set(false);
                show_tab_menu(&state_menu, &chrome_menu, top_xid, &tx_menu, id, event.button(), event.time());
                return glib::Propagation::Stop;
            }
            pressing.set(event.button() == 1);
            glib::Propagation::Proceed
        });
    }
    {
        let pressing = pressing.clone();
        let over = over.clone();
        let state_move = state.clone();
        tab_button.connect_motion_notify_event(move |button, event| {
            if !pressing.get() {
                return glib::Propagation::Proceed;
            }
            let _ = event;
            let Some(display) = gdk::Display::default() else { return glib::Propagation::Proceed };
            let Some(seat) = display.default_seat() else { return glib::Propagation::Proceed };
            let Some(pointer) = seat.pointer() else { return glib::Propagation::Proceed };
            let (_, x, y) = pointer.position();
            *over.borrow_mut() = tab_under_pointer(&state_move, button.upcast_ref(), x, y);
            glib::Propagation::Proceed
        });
    }
    {
        let pressing = pressing.clone();
        let over = over.clone();
        let state_drop = state.clone();
        let notebook_drop = notebook.clone();
        let chrome_drop = chrome.clone();
        let dragged = id;
        tab_button.connect_button_release_event(move |_, _| {
            pressing.set(false);
            let target = over.borrow_mut().take();
            // A drop on empty bar space moves the tab to the end.
            reorder_tab(&state_drop, &notebook_drop, &chrome_drop, dragged, target);
            glib::Propagation::Proceed
        });
    }

    let viewport = gtk::DrawingArea::new();
    viewport.set_vexpand(true);
    viewport.set_hexpand(true);
    viewport.set_app_paintable(true);
    viewport.connect_draw(|_, _| glib::Propagation::Stop);
    notebook.append_page(&viewport, Some(&gtk::Label::new(Some(title))));
    notebook.show_all();

    let state_switch = state.clone();
    let notebook_switch = notebook.clone();
    let window_switch = window.clone();
    let chrome_switch = chrome.clone();
    tab_button.connect_clicked(move |_| {
        let mut st = state_switch.borrow_mut();
        if let Some(idx) = st.find_index(id) {
            st.active = idx;
            notebook_switch.set_current_page(Some(idx as u32));
        }
        drop(st);
        sync_active_tab(&state_switch, &notebook_switch, &window_switch);
        sync_ui_from_active(&state_switch, &chrome_switch);
    });

    let state_close = state.clone();
    let notebook_close = notebook.clone();
    let window_close = window.clone();
    let chrome_close = chrome.clone();
    close.connect_clicked(move |_| {
        close_tab(&state_close, &notebook_close, &window_close, id);
        sync_ui_from_active(&state_close, &chrome_close);
    });

    Tab {
        id,
        label,
        tab_button,
        close: close.clone(),
        favicon: favicon.clone(),
        viewport,
        browser: Rc::new(RefCell::new(None)),
        incognito,
        title: title.to_string(),
        url: String::new(),
        recorded_url: String::new(),
        loading: false,
        can_back: false,
        can_forward: false,
        sleeping: false,
        sleep_url: String::new(),
        last_used: std::time::Instant::now(),
        blocked_count: 0,
        blocked_hosts: HashMap::new(),
        pinned: false,
    }
}

/// The id of the tab button under the window point (x, y), if there is one.
fn tab_under_pointer(state: &SharedState, widget: &gtk::Widget, x: i32, y: i32) -> Option<TabId> {
    let root = widget.toplevel()?;
    let st = state.borrow();
    for tab in &st.tabs {
        let Some((bx, by)) = tab.tab_button.translate_coordinates(&root, 0, 0) else { continue };
        let alloc = tab.tab_button.allocation();
        if x >= bx && x < bx + alloc.width() && y >= by && y < by + alloc.height() {
            return Some(tab.id);
        }
    }
    None
}

/// Put the notebook pages and the tab buttons in the order of `st.tabs`.
/// Pinned tabs remain at the start because the caller keeps that order.
fn apply_tab_order(st: &AppState, chrome: &Chrome) {
    for (i, tab) in st.tabs.iter().enumerate() {
        chrome.notebook.reorder_child(&tab.viewport, Some(i as u32));
    }
    let vertical = VERTICAL_TABS.load(Ordering::Relaxed);
    let children = chrome.tab_bar.children();
    for child in &children {
        chrome.tab_bar.remove(child);
    }
    for tab in &st.tabs {
        chrome.tab_bar.pack_start(&tab.tab_button, false, true, 0);
    }
    if vertical {
        chrome.tab_bar.set_size_request(200, -1);
    } else {
        chrome.tab_bar.set_size_request(-1, -1);
    }
    chrome.tab_bar.show_all();
}

/// Move a tab before `before`, or to the end when `before` is None. Pinned
/// tabs stay in the pinned group at the start; normal tabs stay after them.
fn reorder_tab(
    state: &SharedState,
    notebook: &gtk::Notebook,
    chrome: &Chrome,
    dragged: TabId,
    before: Option<TabId>,
) {
    if before == Some(dragged) {
        return;
    }
    let mut st = state.borrow_mut();
    let Some(from) = st.find_index(dragged) else { return };
    let dragged_pinned = st.tabs[from].pinned;
    let active_id = st.tabs.get(st.active).map(|tab| tab.id);
    let tab = st.tabs.remove(from);
    // Insert at the row the pointer let go on, so the tab lands where it was dropped.
    let raw_to = match before {
        Some(target) => match st.find_index(target) {
            Some(idx) => idx,
            None => {
                st.tabs.insert(from, tab);
                return;
            }
        },
        None => st.tabs.len(),
    };
    let pinned_count = st.tabs.iter().filter(|t| t.pinned).count();
    let to = if dragged_pinned {
        raw_to.min(pinned_count)
    } else {
        raw_to.max(pinned_count).min(st.tabs.len())
    };
    st.tabs.insert(to, tab);
    if to == from {
        return;
    }
    st.active = active_id
        .and_then(|id| st.tabs.iter().position(|tab| tab.id == id))
        .unwrap_or(0);
    apply_tab_order(&st, chrome);
    drop(st);
    {
        let st = state.borrow();
        update_tab_labels(&st);
    }
    sync_active_tab(state, notebook, &chrome.window);
    sync_ui_from_active(state, chrome);
}

fn update_tab_labels(state: &AppState) {
    for (i, tab) in state.tabs.iter().enumerate() {
        let full = if tab.title.is_empty() { "New Tab".to_string() } else { tab.title.clone() };
        let short = if full.chars().count() > 22 {
            format!("{}…", full.chars().take(22).collect::<String>())
        } else {
            full.clone()
        };
        let mut text = short;
        if tab.sleeping {
            text = format!("☾ {text}");
        }
        if tab.incognito {
            text = format!("🕶 {text}");
        }
        tab.label.set_text(&text);
        if tab.pinned {
            tab.tab_button.set_tooltip_text(Some(&format!("Pinned: {full}")));
        } else {
            tab.tab_button.set_tooltip_text(Some(&full));
        }
        if tab.pinned {
            // Pinned tabs are always icon-only, with no close button.
            tab.label.set_visible(false);
            tab.favicon.set_visible(true);
            tab.close.set_visible(false);
        } else if VERTICAL_TABS.load(Ordering::Relaxed) && VERTICAL_EXPANDED.load(Ordering::Relaxed) {
            tab.label.set_max_width_chars(28);
            tab.label.set_width_chars(20);
            tab.label.set_visible(true);
            tab.favicon.set_visible(false);
            tab.close.set_visible(true);
        } else if VERTICAL_TABS.load(Ordering::Relaxed) {
            // Collapsed: show the favicon instead of the title.
            tab.label.set_visible(false);
            tab.favicon.set_visible(true);
            tab.close.set_visible(false);
        } else {
            tab.close.set_visible(true);
            tab.label.set_visible(true);
            tab.favicon.set_visible(false);
            tab.label.set_max_width_chars(12);
            tab.label.set_width_chars(10);
        }
        let ctx = tab.tab_button.style_context();
        if i == state.active { ctx.add_class("active"); } else { ctx.remove_class("active"); }
        if tab.pinned { ctx.add_class("pinned"); } else { ctx.remove_class("pinned"); }
    }
}

/// Show the active page's blocked-request count on the toolbar shield.
fn update_privacy_button(chrome: &Chrome, tab: Option<&Tab>) {
    let count = tab.map(|t| t.blocked_count).unwrap_or(0);
    if count > 0 {
        chrome.privacy.set_label(&format!("🛡 {count}"));
        chrome.privacy.set_tooltip_text(Some(&format!(
            "{count} request{} blocked on this page — privacy and blocking",
            if count == 1 { "" } else { "s" }
        )));
    } else {
        chrome.privacy.set_label("🛡");
        chrome.privacy.set_tooltip_text(Some("Privacy and blocking"));
    }
}

fn sync_ui_from_active(state: &SharedState, chrome: &Chrome) {
    close_find_if_tab_changed(state, chrome);
    let st = state.borrow();
    if let Some(tab) = st.active_tab() {
        update_privacy_button(chrome, Some(tab));
        chrome.menu_pin_tab_label.set_text(if tab.pinned { "Unpin tab" } else { "Pin tab" });
        let title = if tab.title.is_empty() { BRAND.to_string() } else { format!("{} — {}", tab.title, BRAND) };
        chrome.window.set_title(&title);
        // Keep the text the user is typing, else show the page URL.
        if !(chrome.url_entry.has_focus() && URL_DIRTY.load(Ordering::Relaxed)) {
            chrome.url_entry.set_text(display_url(&tab.url));
        }
        chrome.back.set_sensitive(tab.can_back);
        chrome.forward.set_sensitive(tab.can_forward);
        chrome.progress.set_visible(tab.loading);
    } else {
        chrome.window.set_title(BRAND);
        chrome.url_entry.set_text("");
        chrome.back.set_sensitive(false);
        chrome.forward.set_sensitive(false);
        chrome.progress.set_visible(false);
        update_privacy_button(chrome, None);
        chrome.menu_pin_tab_label.set_text("Pin tab");
    }
    update_tab_labels(&st);
}

fn sync_active_tab(state: &SharedState, notebook: &gtk::Notebook, window: &gtk::Window) {
    let mut st = state.borrow_mut();
    let active = st.active;
    for (i, tab) in st.tabs.iter_mut().enumerate() {
        let on = i == active;
        if on {
            // This tab is in use now: load it again if it slept, and start a
            // new idle period for it.
            tab.last_used = std::time::Instant::now();
            wake_tab(tab);
        }
        set_browser_visibility(tab, on);
        if on {
            notebook.set_current_page(Some(i as u32));
            resize_browser_to_viewport(tab, window);
        }
    }
    update_tab_labels(&st);
}

/// Make tab `idx` active (0-based) and update the chrome.
fn activate_tab(state: &SharedState, chrome: &Chrome, idx: usize) {
    {
        let mut st = state.borrow_mut();
        if st.tabs.is_empty() {
            return;
        }
        st.active = idx.min(st.tabs.len() - 1);
    }
    sync_active_tab(state, &chrome.notebook, &chrome.window);
    sync_ui_from_active(state, chrome);
}

/// Put the cursor in the address bar. The page gets no keyboard focus and
/// gives the X keyboard focus back to our window, or typed keys go nowhere.
fn focus_address_bar(state: &SharedState, chrome: &Chrome) {
    {
        let st = state.borrow();
        if let Some(tab) = st.active_tab() {
            if let Some(host) = browser_host(tab) {
                host.set_focus(0);
            }
        }
    }
    if let Some(xid) = window_xid(&chrome.window) {
        take_x_focus(xid);
    }
    chrome.url_entry.grab_focus();
    chrome.url_entry.select_region(0, -1);
}

/// Show the find bar and put the cursor in its entry.
fn show_find_bar(state: &SharedState, chrome: &Chrome) {
    let active_id = state.borrow().active_tab().map(|t| t.id);
    let Some(active_id) = active_id else { return };
    {
        let st = state.borrow();
        if let Some(tab) = st.active_tab() {
            if let Some(host) = browser_host(tab) {
                host.set_focus(0);
            }
        }
    }
    chrome.find_tab.replace(Some(active_id));
    FIND_OPEN.store(true, Ordering::Relaxed);
    chrome.find_bar.show_all();
    chrome.find_entry.grab_focus();
    chrome.find_entry.select_region(0, -1);
    if let Some(xid) = window_xid(&chrome.window) {
        take_x_focus(xid);
        // The bar was unmapped; take the X focus once more after GTK maps it.
        let entry = chrome.find_entry.clone();
        let win = chrome.window.clone();
        glib::timeout_add_local_once(Duration::from_millis(150), move || {
            if gtk::prelude::WidgetExt::is_visible(&entry) {
                win.present();
                entry.grab_focus();
                take_x_focus(xid);
            }
        });
    }
    let query = chrome.find_entry.text().to_string();
    if !query.is_empty() {
        run_find(state, &query, true, false);
    }
}

/// Hide the find bar and clear the highlight on the active page.
fn hide_find_bar(state: &SharedState, chrome: &Chrome) {
    FIND_OPEN.store(false, Ordering::Relaxed);
    chrome.find_bar.hide();
    chrome.find_count.set_text("");
    let query = chrome.find_entry.text().to_string();
    if !query.is_empty() || chrome.find_tab.borrow().is_some() {
        let st = state.borrow();
        if let Some(tab) = st.active_tab() {
            if let Some(host) = browser_host(tab) {
                host.stop_finding(1);
            }
        }
    }
    chrome.find_tab.replace(None);
    if !chrome.find_entry.text().is_empty() {
        chrome.find_entry.set_text("");
    }
}

/// Ask CEF to search the active page. `find_next` continues from the active match.
fn run_find(state: &SharedState, query: &str, forward: bool, find_next: bool) {
    let st = state.borrow();
    if let Some(tab) = st.active_tab() {
        if let Some(host) = browser_host(tab) {
            let text = CefString::from(query);
            host.find(
                Some(&text),
                if forward { 1 } else { 0 },
                0,
                if find_next { 1 } else { 0 },
            );
        }
    }
}

fn find_step(state: &SharedState, chrome: &Chrome, forward: bool) {
    let query = chrome.find_entry.text().to_string();
    if query.is_empty() {
        return;
    }
    run_find(state, &query, forward, true);
}

/// Close the find bar when the active tab changes, and stop the old page search.
fn close_find_if_tab_changed(state: &SharedState, chrome: &Chrome) {
    let active_id = state.borrow().active_tab().map(|t| t.id);
    let Some(old) = *chrome.find_tab.borrow() else { return };
    if Some(old) == active_id {
        return;
    }
    FIND_OPEN.store(false, Ordering::Relaxed);
    chrome.find_tab.replace(None);
    {
        let st = state.borrow();
        if let Some(tab) = st.tabs.iter().find(|t| t.id == old) {
            if let Some(host) = browser_host(tab) {
                host.stop_finding(1);
            }
        }
    }
    chrome.find_bar.hide();
    chrome.find_count.set_text("");
    if !chrome.find_entry.text().is_empty() {
        chrome.find_entry.set_text("");
    }
}

/// Move to the next (or previous) tab, wrapping around at the ends.
fn cycle_tab(state: &SharedState, chrome: &Chrome, forward: bool) {
    let (len, active) = {
        let st = state.borrow();
        (st.tabs.len(), st.active)
    };
    if len < 2 {
        return;
    }
    let idx = if forward { (active + 1) % len } else { (active + len - 1) % len };
    activate_tab(state, chrome, idx);
}

/// Ctrl+1..8 select that tab; Ctrl+9 selects the last tab.
fn select_tab(state: &SharedState, chrome: &Chrome, number: usize) {
    let len = state.borrow().tabs.len();
    if len == 0 {
        return;
    }
    let idx = if number >= 9 { len - 1 } else { number - 1 };
    activate_tab(state, chrome, idx);
}

/// Turn page dark mode on or off, and restyle every open tab at once.
fn toggle_dark_mode(state: &SharedState) {
    let on = !DARK_ON.load(Ordering::Relaxed);
    DARK_ON.store(on, Ordering::Relaxed);
    let script = dark_script(on);
    let st = state.borrow();
    for tab in &st.tabs {
        with_browser(tab, |b| {
            if let Some(frame) = b.main_frame() {
                frame.execute_java_script(Some(&CefString::from(script.as_str())), None, 0);
            }
        });
    }
}

fn close_tab(state: &SharedState, notebook: &gtk::Notebook, window: &gtk::Window, id: TabId) {
    let closing = CLOSING.load(Ordering::Relaxed);
    let mut st = state.borrow_mut();
    if st.tabs.len() <= 1 && !closing {
        // last tab: just navigate home
        if let Some(tab) = st.tabs.first() {
            with_browser(tab, |b| { if let Some(f) = b.main_frame() { f.load_url(Some(&CefString::from(home_url().as_str()))); } });
        }
        return;
    }
    if let Some(idx) = st.find_index(id) {
        let tab = st.tabs.remove(idx);
        notebook.remove_page(Some(idx as u32));
        // destroy tab button from tab_bar
        if let Some(parent) = tab.tab_button.parent() {
            if let Ok(container) = parent.downcast::<gtk::Container>() {
                container.remove(&tab.tab_button);
            }
        }
        if !closing {
            st.closed_tabs.push(ClosedTab {
                url: if tab.url.is_empty() { "home".to_string() } else { tab.url.clone() },
                title: tab.title.clone(),
                incognito: tab.incognito,
                pinned: tab.pinned,
            });
            if st.closed_tabs.len() > CLOSED_TABS_LIMIT {
                st.closed_tabs.remove(0);
            }
        }
        if let Some(host) = browser_host(&tab) {
            host.try_close_browser();
        }
        if st.tabs.is_empty() {
            st.active = 0;
        } else {
            if st.active >= st.tabs.len() { st.active = st.tabs.len() - 1; }
            else if st.active > idx { st.active -= 1; }
        }
    }
    let empty = st.tabs.is_empty();
    drop(st);
    if closing {
        // The window is already gone; only stop the loop once every browser closed.
        if empty {
            quit_message_loop();
        }
        return;
    }
    sync_active_tab(state, notebook, window);
}

fn viewport_rect_in_window(viewport: &gtk::DrawingArea, window: &gtk::Window) -> Rect {
    let alloc = viewport.allocation();
    let (x, y) = viewport
        .translate_coordinates(window, 0, 0)
        .unwrap_or((alloc.x(), alloc.y()));
    Rect { x, y, width: alloc.width(), height: alloc.height() }
}

thread_local! {
    /// The store for incognito tabs. It is made on first use and kept for the
    /// life of the window, so all incognito tabs share it.
    static INCOGNITO_CONTEXT: RefCell<Option<RequestContext>> = RefCell::new(None);
}

wrap_request_context_handler! {
    struct IncognitoHandler;
    impl RequestContextHandler {
        // The preferences of a profile can be written only after the profile
        // exists, which is what this event tells us.
        fn on_request_context_initialized(&self, request_context: Option<&mut RequestContext>) {
            if let Some(ctx) = request_context {
                configure_request_context(ctx);
            }
        }
    }
}

/// A request context with no disk cache. The cache and the cookies stay in
/// memory, so they are gone when the browser closes.
/// Daizy has no password store: KeePassXC fills the logins. Turn off
/// Chromium's password manager, so it does not offer to save a password. The
/// error argument of `set_preference` must not be null, or the call fails.
fn doh_path() -> PathBuf {
    glib::user_config_dir().join("daizy").join("doh.conf")
}

fn doh_template() -> Option<String> {
    std::fs::read_to_string(doh_path())
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn set_string_pref(ctx: &RequestContext, name: &str, value: &str) {
    let mut v = value_create().expect("preference value");
    v.set_string(Some(&CefString::from(value)));
    let mut error = CefString::from("");
    let _ = ctx.set_preference(Some(&CefString::from(name)), Some(&mut v), Some(&mut error));
}

fn set_bool_pref(ctx: &RequestContext, name: &str, value: bool) {
    let mut v = value_create().expect("preference value");
    v.set_bool(if value { 1 } else { 0 });
    let mut error = CefString::from("");
    let _ = ctx.set_preference(Some(&CefString::from(name)), Some(&mut v), Some(&mut error));
}

fn configure_request_context(ctx: &RequestContext) {
    for name in ["credentials_enable_service", "profile.password_manager_leak_detection"] {
        let mut value = value_create().expect("preference value");
        value.set_bool(0);
        let mut error = CefString::from("");
        let _ = ctx.set_preference(Some(&CefString::from(name)), Some(&mut value), Some(&mut error));
    }
    // DNS-over-HTTPS is opt-in: only use it when the user configured a
    // resolver in ~/.config/daizy/doh.conf. Default is system DNS (no forced
    // third-party resolver).
    if let Some(template) = doh_template() {
        set_string_pref(ctx, "dns_over_https.mode", "secure");
        set_string_pref(ctx, "dns_over_https.templates", &template);
    } else {
        set_string_pref(ctx, "dns_over_https.mode", "off");
    }
    // Reduce WebRTC IP leaks.
    set_string_pref(ctx, "webrtc.ip_handling_policy", "disable_non_proxied_udp");
    set_bool_pref(ctx, "webrtc.multiple_routes_enabled", false);
}

fn incognito_context() -> RequestContext {
    INCOGNITO_CONTEXT.with(|slot| {
        if let Some(ctx) = slot.borrow().as_ref() {
            return ctx.clone();
        }
        let mut settings = RequestContextSettings::default();
        settings.cache_path = CefString::from("");
        settings.persist_session_cookies = 0;
        let mut handler = IncognitoHandler::new();
        let ctx = request_context_create_context(Some(&settings), Some(&mut handler))
            .expect("incognito request context");
        *slot.borrow_mut() = Some(ctx.clone());
        ctx
    })
}

fn create_browser_for_tab(tab: &Tab, top_xid: c_ulong, window: &gtk::Window, tx: UiSender, url: &str, incognito: bool) {
    let rect = viewport_rect_in_window(&tab.viewport, window);
    dbg(format!("create tab {} browser parent_xid={top_xid} rect={rect:?} url={url}", tab.id));
    let window_info = WindowInfo::default().set_as_child(top_xid, &rect);

    let display = DisplayCallbacks::new(tab.id, tx.clone());
    let load = LoadCallbacks::new(tab.id, tx.clone());
    let life_span = LifeSpanCallbacks::new(tab.id, tx.clone(), tab.browser.clone());
    let menu = MenuCallbacks::new();
    let keyboard = KeyboardCallbacks::new(tab.id, tx.clone());
    let download = DownloadCallbacks::new(tx.clone(), DOWNLOAD_CONTROLS.with(|c| c.clone()));
    let find = FindCallbacks::new(tab.id, tx.clone());
    let permission = PermissionCallbacks::new();
    let request = RequestCallbacks::new(tab.id, tx);
    let mut client =
        BrowserClient::new(display, load, life_span, menu, download, find, keyboard, permission, request);

    let mut context = if incognito { Some(incognito_context()) } else { None };
    let created = browser_host_create_browser(
        Some(&window_info),
        Some(&mut client),
        Some(&CefString::from(url)),
        Some(&BrowserSettings::default()),
        None,
        context.as_mut(),
    );
    dbg(format!("tab {} create_browser returned {created}", tab.id));
}

/// Let the user type a search engine URL. Use %s where the search term goes.
fn show_search_engine_dialog(window: &gtk::Window) {
    let dialog = gtk::Dialog::new();
    dialog.set_title(&format!("{BRAND} — Search engine"));
    dialog.set_transient_for(Some(window));
    dialog.set_modal(true);
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    dialog.set_default_size(520, 180);

    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.pack_start(&vbox, true, true, 0);

    let head = gtk::Label::new(None);
    head.set_markup("<span size=\"large\"><b>Search engine</b></span>");
    head.set_xalign(0.0);
    vbox.pack_start(&head, false, false, 0);

    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some("https://duckduckgo.com/?q=%s"));
    vbox.pack_start(&entry, false, false, 0);

    let hint = gtk::Label::new(Some(
        "Type the search page address. Put %s where the search term goes.\n\
         Leave it empty to keep the current engine.",
    ));
    hint.set_xalign(0.0);
    hint.set_line_wrap(true);
    hint.style_context().add_class("dim-label");
    vbox.pack_start(&hint, false, false, 0);

    let msg = gtk::Label::new(Some(""));
    msg.set_xalign(0.0);
    vbox.pack_start(&msg, false, false, 0);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let save = gtk::Button::with_label("Save");
    let close = gtk::Button::with_label("Close");
    buttons.pack_start(&save, false, false, 0);
    buttons.pack_end(&close, false, false, 0);
    vbox.pack_start(&buttons, false, false, 0);

    {
        let dialog_close = dialog.clone();
        close.connect_clicked(move |_| dialog_close.close());
    }
    {
        let entry = entry.clone();
        let msg = msg.clone();
        let dialog_close = dialog.clone();
        save.connect_clicked(move |_| {
            let text = entry.text().to_string();
            let text = text.trim();
            if text.is_empty() {
                dialog_close.close();
                return;
            }
            let template = if text.contains("%s") {
                text.replace("%s", "")
            } else {
                text.to_string()
            };
            save_search(&template);
            msg.set_text("Saved. New tabs use this engine.");
            dialog_close.close();
        });
    }
    {
        let entry = entry.clone();
        entry.connect_activate(move |_| save.clicked());
    }

    dialog.show_all();
}

/// Find CEF's `chrome-sandbox` helper in the places the runtime may load CEF
/// from.
fn find_chrome_sandbox() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("CEF_PATH") {
        dirs.push(PathBuf::from(path));
    }
    if let Some(paths) = std::env::var_os("LD_LIBRARY_PATH") {
        for dir in std::env::split_paths(&paths) {
            if !dir.as_os_str().is_empty() {
                dirs.push(dir);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs.push(glib::home_dir().join(".local/share/cef"));
    for dir in dirs {
        let candidate = dir.join("chrome-sandbox");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Decide whether the Chromium sandbox runs. `DAIZY_SANDBOX` forces it on or
/// off; otherwise it is on only when a usable setuid-root `chrome-sandbox`
/// exists, so a configured sandbox is never silently skipped. Anything less
/// keeps it off; package installers are expected to set up `chrome-sandbox`.
fn sandbox_setting() -> (bool, String) {
    if let Ok(value) = std::env::var("DAIZY_SANDBOX") {
        let value = value.trim().to_ascii_lowercase();
        if matches!(value.as_str(), "1" | "on" | "true" | "yes") {
            return (true, format!("on (forced by DAIZY_SANDBOX={value})"));
        }
        if matches!(value.as_str(), "0" | "off" | "false" | "no" | "") {
            return (false, format!("off (disabled by DAIZY_SANDBOX={value})"));
        }
        dbg(format!("unknown DAIZY_SANDBOX={value:?}; detecting automatically"));
    }
    let Some(path) = find_chrome_sandbox() else {
        return (
            false,
            "off: no chrome-sandbox helper was found. Configure one and set DAIZY_SANDBOX=1, or leave it off knowingly.".to_string(),
        );
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return (
            false,
            format!("off: cannot read {}; check its permissions.", path.display()),
        );
    };
    use std::os::unix::fs::MetadataExt;
    let uid = meta.uid();
    let setuid = meta.mode() & 0o4000 != 0;
    if uid == 0 && setuid {
        (true, format!("on (setuid chrome-sandbox at {})", path.display()))
    } else {
        let why = if uid != 0 { "is not owned by root" } else { "is not setuid root" };
        (
            false,
            format!(
                "off: {} {why}. Run `sudo chown root:root` and `sudo chmod 4755` on it, then restart.",
                path.display()
            ),
        )
    }
}

/// Open a new tab with a browser for `url`. A pinned tab goes after the other
/// pinned tabs at the start of the bar; a normal tab goes at the end.
fn open_new_tab(
    state: &SharedState,
    chrome: &Chrome,
    top_xid: c_ulong,
    tx: UiSender,
    url: &str,
    make_active: bool,
    incognito: bool,
) {
    open_new_tab_ex(state, chrome, top_xid, tx, url, make_active, incognito, false, None);
}

fn open_new_tab_ex(
    state: &SharedState,
    chrome: &Chrome,
    top_xid: c_ulong,
    tx: UiSender,
    url: &str,
    make_active: bool,
    incognito: bool,
    pinned: bool,
    initial_title: Option<&str>,
) {
    let id = {
        let mut st = state.borrow_mut();
        let id = st.next_id;
        st.next_id += 1;
        id
    };
    let title = if incognito {
        "Incognito"
    } else {
        initial_title.filter(|t| !t.is_empty()).unwrap_or("New Tab")
    };
    let mut tab = make_tab_ui(
        id,
        title,
        incognito,
        state.clone(),
        chrome.notebook.clone(),
        chrome.window.clone(),
        chrome,
        top_xid,
        tx.clone(),
    );
    tab.pinned = pinned;
    create_browser_for_tab(&tab, top_xid, &chrome.window, tx, url, incognito);
    {
        let mut st = state.borrow_mut();
        tab.url = url.to_string();
        let active_id = st.active_tab().map(|t| t.id);
        let index = if pinned {
            st.tabs.iter().position(|t| !t.pinned).unwrap_or(st.tabs.len())
        } else {
            st.tabs.len()
        };
        st.tabs.insert(index, tab);
        if make_active {
            st.active = index;
        } else {
            st.active = active_id
                .and_then(|id| st.tabs.iter().position(|t| t.id == id))
                .unwrap_or(0);
        }
        apply_tab_order(&st, chrome);
    }
    sync_active_tab(state, &chrome.notebook, &chrome.window);
    sync_ui_from_active(state, chrome);
    // make sure the newly active browser is sized
    let st = state.borrow();
    if let Some(tab) = st.active_tab() {
        resize_browser_to_viewport(tab, &chrome.window);
    }
}

/// Pin or unpin a tab. Pinned tabs are moved after the other pinned tabs;
/// unpinned tabs go to the start of the normal tabs.
fn set_tab_pinned(state: &SharedState, chrome: &Chrome, id: TabId, pinned: bool) {
    let active_id = state.borrow().active_tab().map(|t| t.id);
    {
        let mut st = state.borrow_mut();
        let Some(idx) = st.find_index(id) else { return };
        if st.tabs[idx].pinned == pinned {
            return;
        }
        st.tabs[idx].pinned = pinned;
        let tab = st.tabs.remove(idx);
        let at = st.tabs.iter().position(|t| !t.pinned).unwrap_or(st.tabs.len());
        st.tabs.insert(at, tab);
        st.active = active_id
            .and_then(|id| st.tabs.iter().position(|t| t.id == id))
            .unwrap_or(0);
        apply_tab_order(&st, chrome);
        update_tab_labels(&st);
    }
    sync_active_tab(state, &chrome.notebook, &chrome.window);
    sync_ui_from_active(state, chrome);
}

/// Open the same address as `id` in a new normal tab.
fn duplicate_tab(
    state: &SharedState,
    chrome: &Chrome,
    top_xid: c_ulong,
    tx: UiSender,
    id: TabId,
) {
    let (url, incognito, title) = {
        let st = state.borrow();
        let Some(tab) = st.tabs.iter().find(|t| t.id == id) else { return };
        (
            if tab.url.is_empty() { home_url() } else { tab.url.clone() },
            tab.incognito,
            if tab.title.is_empty() { None } else { Some(tab.title.clone()) },
        )
    };
    open_new_tab_ex(
        state,
        chrome,
        top_xid,
        tx,
        &url,
        true,
        incognito,
        false,
        title.as_deref(),
    );
}

/// Reopen the most recently closed tab, restoring its pinned state and kind.
fn reopen_last_closed(
    state: &SharedState,
    chrome: &Chrome,
    top_xid: c_ulong,
    tx: UiSender,
) {
    let closed = {
        let mut st = state.borrow_mut();
        st.closed_tabs.pop()
    };
    let Some(closed) = closed else { return };
    let url = if closed.url.is_empty() { home_url() } else { closed.url };
    let title = if closed.title.is_empty() { None } else { Some(closed.title.as_str()) };
    open_new_tab_ex(
        state,
        chrome,
        top_xid,
        tx,
        &url,
        true,
        closed.incognito,
        closed.pinned,
        title,
    );
}

/// The right-click menu of a tab button.
fn show_tab_menu(
    state: &SharedState,
    chrome: &Chrome,
    top_xid: c_ulong,
    tx: &UiSender,
    id: TabId,
    button: u32,
    time: u32,
) {
    let (pinned, can_close_other, can_close_right) = {
        let st = state.borrow();
        let Some(idx) = st.find_index(id) else { return };
        let pinned = st.tabs[idx].pinned;
        let can_close_other = st.tabs.iter().any(|t| t.id != id && !t.pinned);
        let can_close_right = st.tabs.iter().skip(idx + 1).any(|t| !t.pinned);
        (pinned, can_close_other, can_close_right)
    };

    let menu = gtk::Menu::new();
    let pin_item = gtk::MenuItem::with_label(if pinned { "Unpin tab" } else { "Pin tab" });
    let duplicate_item = gtk::MenuItem::with_label("Duplicate tab");
    let close_item = gtk::MenuItem::with_label("Close tab");
    let close_other_item = gtk::MenuItem::with_label("Close other tabs");
    close_other_item.set_sensitive(can_close_other);
    let close_right_item = gtk::MenuItem::with_label("Close tabs to the right");
    close_right_item.set_sensitive(can_close_right);
    menu.append(&pin_item);
    menu.append(&duplicate_item);
    menu.append(&gtk::SeparatorMenuItem::new());
    menu.append(&close_item);
    menu.append(&close_other_item);
    menu.append(&close_right_item);

    {
        let state = state.clone();
        let chrome = chrome.clone();
        pin_item.connect_activate(move |_| {
            set_tab_pinned(&state, &chrome, id, !pinned);
        });
    }
    {
        let state = state.clone();
        let chrome = chrome.clone();
        let tx = tx.clone();
        duplicate_item.connect_activate(move |_| {
            duplicate_tab(&state, &chrome, top_xid, tx.clone(), id);
        });
    }
    {
        let state = state.clone();
        let chrome = chrome.clone();
        close_item.connect_activate(move |_| {
            close_tab(&state, &chrome.notebook, &chrome.window, id);
            sync_ui_from_active(&state, &chrome);
        });
    }
    {
        let state = state.clone();
        let chrome = chrome.clone();
        close_other_item.connect_activate(move |_| {
            let ids: Vec<TabId> = {
                let st = state.borrow();
                st.tabs
                    .iter()
                    .filter(|t| t.id != id && !t.pinned)
                    .map(|t| t.id)
                    .collect()
            };
            for close_id in ids {
                close_tab(&state, &chrome.notebook, &chrome.window, close_id);
            }
            sync_ui_from_active(&state, &chrome);
        });
    }
    {
        let state = state.clone();
        let chrome = chrome.clone();
        close_right_item.connect_activate(move |_| {
            let ids: Vec<TabId> = {
                let st = state.borrow();
                let Some(idx) = st.find_index(id) else { return };
                st.tabs
                    .iter()
                    .skip(idx + 1)
                    .filter(|t| !t.pinned)
                    .map(|t| t.id)
                    .collect()
            };
            for close_id in ids {
                close_tab(&state, &chrome.notebook, &chrome.window, close_id);
            }
            sync_ui_from_active(&state, &chrome);
        });
    }

    menu.show_all();
    menu.popup_easy(button, time);
}

/// If a live process holds CEF's `SingletonLock` in `cache_dir`, return its pid.
/// A new launch then uses its own cache root, because CEF allows one browser
/// process per cache directory. A stale lock from a dead process is ignored and
/// left for CEF to clean up.
fn running_browser_pid(cache_dir: &Path) -> Option<u32> {
    let target = std::fs::read_link(cache_dir.join("SingletonLock")).ok()?;
    let name = target.file_name()?.to_string_lossy().into_owned();
    let pid = name.rsplit('-').next()?.parse::<u32>().ok()?;
    if pid == std::process::id() {
        return None;
    }
    if Path::new("/proc").join(pid.to_string()).exists() {
        Some(pid)
    } else {
        None
    }
}

fn daizy_icon_pixbuf() -> Option<gtk::gdk_pixbuf::Pixbuf> {
    let bytes: &[u8] = include_bytes!("../assets/daizy-128.png");
    let loader = gtk::gdk_pixbuf::PixbufLoader::new();
    loader.write(bytes).ok()?;
    loader.close().ok()?;
    loader.pixbuf()
}

fn main() {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("daizy-browser {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    DEBUG.store(std::env::var("DAIZY_DEBUG").is_ok(), Ordering::Relaxed);
    let (force_utc, _spoof_language, _spoof_ua) = load_fingerprint_conf();
    // One time zone for every user, so the OS does not leak the real one.
    // Can be disabled in ~/.config/daizy/fingerprint.conf (force_utc=0).
    if force_utc {
        unsafe { std::env::set_var("TZ", "UTC") };
    }
    load_search();
    load_allowed_sites();
    VERTICAL_TABS.store(load_tabs_mode(), Ordering::Relaxed);

    // Must run before GTK starts, or GTK prints a warning.
    unsafe { gtk_disable_setlocale() };

    if std::env::var("GDK_BACKEND").is_err() && std::env::var("WAYLAND_DISPLAY").is_ok() {
        unsafe { std::env::set_var("GDK_BACKEND", "x11") };
    }

    let args = Args::new();
    let mut app = BrowserApp::new();
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);

    let result = execute_process(Some(args.as_main_args()), Some(&mut app), ptr::null_mut());
    if result >= 0 {
        std::process::exit(result);
    }

    let mut settings = Settings::default();
    settings.user_agent_product = CefString::from(BRAND);
    // Always present a normal Chrome user agent. CEF's default UA contains
    // "CEF/..." and Google sign-in rejects the browser as insecure.
    // The spoof_ua toggle only controls client-hint/JS spoofing overrides.
    settings.user_agent = CefString::from(USER_AGENT);
    settings.log_severity = LogSeverity::WARNING;
    // Accept-Language is set per request in on_before_resource_load so that
    // non-YouTube pages match the fingerprint shield language, while YouTube
    // keeps the browser's native value (its integrity check rejects scripted
    // overrides and will not serve captions on a mismatch).
    // A new window is a second process: CEF allows one process per cache
    // directory, so it gets its own root and no disk cache. Also treat a launch
    // while another Daizy is already running as a second window, instead of
    // letting CEF's singleton reject the new process.
    let mut window_root = std::env::var_os("DAIZY_WINDOW_ROOT");
    if window_root.is_none() {
        let cache_dir = glib::user_cache_dir().join(BRAND.to_lowercase()).join("cef");
        if running_browser_pid(&cache_dir).is_some() {
            let root = new_window_root();
            let _ = std::fs::create_dir_all(&root);
            dbg(format!("another Daizy is running; using {}", root.display()));
            unsafe { std::env::set_var("DAIZY_WINDOW_ROOT", &root) };
            window_root = Some(root.into_os_string());
        }
    }
    if let Some(root) = window_root {
        settings.root_cache_path = CefString::from(root.to_string_lossy().as_ref());
    } else {
        let cache_dir = glib::user_cache_dir().join(BRAND.to_lowercase()).join("cef");
        settings.cache_path = CefString::from(cache_dir.to_string_lossy().as_ref());
    }
    // The sandbox is on when a usable setuid chrome-sandbox exists (or when
    // DAIZY_SANDBOX=1 forces it); otherwise it stays off. Packaged installs
    // (for example from the AUR) own chrome-sandbox as root and set 4755.
    let (sandbox_enabled, sandbox_note) = sandbox_setting();
    settings.no_sandbox = if sandbox_enabled { 0 } else { 1 };
    dbg(format!("sandbox: {sandbox_note}"));

    dbg("before initialize");
    if initialize(Some(args.as_main_args()), Some(&settings), Some(&mut app), ptr::null_mut()) != 1 {
        eprintln!("DAIZY: CEF initialization failed: another browser process may still be using the cache directory.");
        std::process::exit(1);
    }
    dbg("after initialize");

    // CEF starts GTK itself, and it calls gtk_disable_setlocale() there. Start
    // GTK only now, so that GTK does not print "must be called before" first.
    gtk::init().expect("failed to initialize GTK");

    let chrome = build_ui();
    let (tx, rx) = mpsc::channel::<UiEvent>();
    let download_controls = DOWNLOAD_CONTROLS.with(|c| c.clone());
    let downloads: Rc<RefCell<DownloadsUi>> =
        Rc::new(RefCell::new(DownloadsUi::new(&chrome.window, download_controls)));
    {
        let downloads = downloads.clone();
        chrome.downloads.connect_clicked(move |_| downloads.borrow().show());
    }

    configure_request_context(&request_context_get_global_context().expect("global context"));

    let top_gdk = chrome.window.window().expect("window must be realized");
    let top_xid = unsafe { gdk_x11_window_get_xid(top_gdk.to_glib_none().0) };

    let state: SharedState = Rc::new(RefCell::new(AppState {
        tabs: Vec::new(),
        active: 0,
        next_id: 1,
        blocked_session: 0,
        closed_tabs: Vec::new(),
    }));

    // Find bar: typing searches from the start, arrows/Enter step matches.
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.find_entry.connect_changed(move |entry| {
            let query = entry.text().to_string();
            if query.is_empty() {
                chrome_all.find_count.set_text("");
                if chrome_all.find_bar.is_visible() {
                    let st = state.borrow();
                    if let Some(tab) = st.active_tab() {
                        if let Some(host) = browser_host(tab) {
                            host.stop_finding(1);
                        }
                    }
                }
            } else {
                let active_id = state.borrow().active_tab().map(|t| t.id);
                if let Some(id) = active_id {
                    chrome_all.find_tab.replace(Some(id));
                }
                chrome_all.find_count.set_text("…");
                run_find(&state, &query, true, false);
            }
        });
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.find_entry.connect_key_press_event(move |_, event| {
            let key = event.keyval();
            if key == gdk::keys::constants::Escape {
                hide_find_bar(&state, &chrome_all);
                return glib::Propagation::Stop;
            }
            if key == gdk::keys::constants::Return || key == gdk::keys::constants::KP_Enter {
                let backward = event.state().contains(gdk::ModifierType::SHIFT_MASK);
                find_step(&state, &chrome_all, !backward);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.find_prev.connect_clicked(move |_| find_step(&state, &chrome_all, false));
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.find_next.connect_clicked(move |_| find_step(&state, &chrome_all, true));
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.find_close.connect_clicked(move |_| hide_find_bar(&state, &chrome_all));
    }

    // Dark mode button: flip page dark mode for every open tab.
    {
        let state = state.clone();
        chrome.dark.connect_clicked(move |_| toggle_dark_mode(&state));
    }

    // Privacy button: blocked counts and the per-site blocking switch.
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.privacy.connect_clicked(move |_| {
            show_privacy_dialog(&chrome_all.window, &state);
        });
    }

    // `daizy-browser <url>` opens that page. With no address, the tabs of the
    // last session come back. With no saved session, the home page opens.
    let saved = if std::env::args().nth(1).is_none() && session_enabled() {
        load_session()
    } else {
        (Vec::new(), 0)
    };
    if let Some(arg) = std::env::args().nth(1) {
        dbg(format!("opening first tab"));
        let url = normalize_url(&arg);
        open_new_tab(&state, &chrome, top_xid, tx.clone(), &url, true, false);
    } else if saved.0.is_empty() {
        dbg(format!("opening first tab"));
        let url = home_url().to_string();
        open_new_tab(&state, &chrome, top_xid, tx.clone(), &url, true, false);
    } else {
        dbg(format!("restoring {} tabs", saved.0.len()));
        for saved_tab in &saved.0 {
            open_new_tab_ex(
                &state,
                &chrome,
                top_xid,
                tx.clone(),
                &saved_tab.url,
                false,
                false,
                saved_tab.pinned,
                None,
            );
        }
        activate_tab(&state, &chrome, saved.1);
    }
    dbg("first tab opened");
    // focus URL bar initially
    chrome.url_entry.grab_focus();

    // Session: keep the tab list on disk, so a crash loses no tabs. The window
    // close handler writes it too.
    if session_enabled() {
        let state = state.clone();
        let last: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
        glib::timeout_add_seconds_local(5, move || {
            let text = {
                let st = state.borrow();
                session_text(&st.tabs, st.active)
            };
            if *last.borrow() != text {
                write_session(&text);
                *last.borrow_mut() = text;
            }
            glib::ControlFlow::Continue
        });
    }

    // UI events from CEF
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        let tx2 = tx.clone();
        let downloads = downloads.clone();
        // The CEF threads put events on the channel. This timer moves them to
        // the window thread.
        glib::timeout_add_local(Duration::from_millis(10), move || {
            while let Ok(event) = rx.try_recv() {
              match event {
                UiEvent::Title { tab, title } => {
                    // A sleeping tab shows about:blank; keep the page title.
                    if let Some(t) = state.borrow_mut().find_mut(tab) {
                        if !t.sleeping { t.title = title; }
                    }
                    sync_ui_from_active(&state, &chrome_all);
                }
                UiEvent::Address { tab, url } => {
                    // A sleeping tab shows about:blank; keep its real address.
                    if let Some(t) = state.borrow_mut().find_mut(tab) {
                        if !t.sleeping { t.url = url; }
                    }
                    sync_ui_from_active(&state, &chrome_all);
                }
                UiEvent::FaviconUrl { tab, url } => {
                    // Fetch the favicon and store it for the collapsed tab icon.
                    // The tab may be closed already: CEF callbacks are async.
                    let host = state
                        .borrow()
                        .tabs
                        .iter()
                        .find(|t| t.id == tab)
                        .and_then(browser_host);
                    if let Some(host) = host {
                        let tx = tx2.clone();
                        let mut cb = FaviconImageCallback::new(tab, tx);
                        host.download_image(Some(&cef::CefString::from(url.as_str())), 1, 0, 0, Some(&mut cb));
                    }
                }
                UiEvent::FaviconImage { tab, png } => {
                    if let Ok(pixbuf) = gtk::gdk_pixbuf::Pixbuf::from_read(std::io::Cursor::new(png)) {
                        let image = gtk::gdk_pixbuf::Pixbuf::scale_simple(&pixbuf, 16, 16, gtk::gdk_pixbuf::InterpType::Bilinear).unwrap_or(pixbuf);
                        if let Some(t) = state.borrow().tabs.iter().find(|t| t.id == tab) {
                            t.favicon.set_from_pixbuf(Some(&image));
                        }
                        update_tab_labels(&state.borrow());
                    }
                }
                UiEvent::Loading { tab, is_loading, can_back, can_forward } => {
                    let mut record: Option<(String, String)> = None;
                    if let Some(t) = state.borrow_mut().find_mut(tab) {
                        if is_loading && !t.loading {
                            // New page load: start its privacy counters fresh.
                            t.blocked_count = 0;
                            t.blocked_hosts.clear();
                        }
                        t.loading = is_loading; t.can_back = can_back; t.can_forward = can_forward;
                        // One history entry per finished page. An incognito
                        // tab stays out of the history.
                        if !t.incognito && !t.sleeping && !is_loading && !t.url.is_empty() && t.url != t.recorded_url {
                            t.recorded_url = t.url.clone();
                            record = Some((t.url.clone(), t.title.clone()));
                        }
                    }
                    if let Some((url, title)) = record {
                        record_history(&url, &title);
                    }
                    // A page that just opened gets its keepass login filled.
                    if !is_loading {
                        kp_auto_fill(&state, tab, Some(&chrome_all.window));
                        // Fallback favicon: many sites serve /favicon.ico.
                        let fav_url = {
                            let u = state.borrow().tabs.iter().find(|t| t.id == tab).map(|t| t.url.clone()).unwrap_or_default();
                            if let Some(i) = u.find("://") {
                                let rest = &u[i + 3..];
                                let host_end = rest.find('/').unwrap_or(rest.len());
                                format!("{}/favicon.ico", &u[..i + 3 + host_end])
                            } else { String::new() }
                        };
                        if !fav_url.is_empty() {
                            let _ = tx2.send(UiEvent::FaviconUrl { tab, url: fav_url });
                        }
                    }
                    sync_ui_from_active(&state, &chrome_all);
                }
                UiEvent::Progress { tab, progress } => {
                    let active = state.borrow().active_tab().map(|t| t.id == tab).unwrap_or(false);
                    if active { chrome_all.progress.set_fraction(progress); }
                }
                UiEvent::Blocked { tab, host } => {
                    let mut st = state.borrow_mut();
                    st.blocked_session = st.blocked_session.saturating_add(1);
                    if let Some(t) = st.find_mut(tab) {
                        t.blocked_count = t.blocked_count.saturating_add(1);
                        *t.blocked_hosts.entry(host).or_insert(0) += 1;
                    }
                    update_privacy_button(&chrome_all, st.active_tab());
                }
                UiEvent::OpenTab { url } => {
                    open_new_tab(&state, &chrome_all, top_xid, tx2.clone(), &url, true, false);
                }
                UiEvent::ReopenClosed => {
                    reopen_last_closed(&state, &chrome_all, top_xid, tx2.clone());
                }
                UiEvent::OpenFind => show_find_bar(&state, &chrome_all),
                UiEvent::CloseFind => hide_find_bar(&state, &chrome_all),
                UiEvent::FindResult { tab, count, active } => {
                    let active_tab = state.borrow().active_tab().map(|t| t.id);
                    if active_tab == Some(tab) && chrome_all.find_bar.is_visible() {
                        if count > 0 {
                            let current = active.clamp(1, count);
                            chrome_all.find_count.set_text(&format!("{current}/{count}"));
                        } else {
                            chrome_all.find_count.set_text("0/0");
                        }
                    }
                }
                UiEvent::OpenIncognito => {
                    open_new_tab(&state, &chrome_all, top_xid, tx2.clone(), home_url().as_str(), true, true);
                    focus_address_bar(&state, &chrome_all);
                }
                UiEvent::OpenJump => show_jump_dialog(&chrome_all.window, &tx2),
                UiEvent::OpenHistory => show_history_dialog(&chrome_all.window, &tx2),
                UiEvent::OpenPrivacy => show_privacy_dialog(&chrome_all.window, &state),
                UiEvent::OpenKeepass => show_keepass_dialog(&chrome_all.window, &tx2),
                UiEvent::AutoFill => {
                    let id = state.borrow().active_tab().map(|t| t.id);
                    if let Some(id) = id {
                        kp_auto_fill(&state, id, Some(&chrome_all.window));
                    }
                }
                UiEvent::ToggleDark => toggle_dark_mode(&state),
                UiEvent::FocusUrl => focus_address_bar(&state, &chrome_all),
                UiEvent::ShowDownloads => downloads.borrow().show(),
                UiEvent::OpenNewWindow => {
                    let url = active_url(&state);
                    open_new_window(&url);
                }
                UiEvent::Print => print_active(&state),
                UiEvent::ZoomIn => zoom_active(&state, Some(0.1)),
                UiEvent::ZoomOut => zoom_active(&state, Some(-0.1)),
                UiEvent::ZoomReset => zoom_active(&state, None),
                UiEvent::Exit => chrome_all.window.close(),
                UiEvent::Reload => {
                    let st = state.borrow();
                    if let Some(tab) = st.active_tab() {
                        with_browser(tab, |b| b.reload());
                    }
                }
                UiEvent::NextTab => cycle_tab(&state, &chrome_all, true),
                UiEvent::PrevTab => cycle_tab(&state, &chrome_all, false),
                UiEvent::SelectTab(n) => select_tab(&state, &chrome_all, n),
                UiEvent::Download(update) => {
                    downloads.borrow_mut().update(&update);
                }
                UiEvent::CloseTab { tab } => {
                    // If CEF closed a tab/browser, remove from UI if it still exists.
                    let exists = state.borrow().find_index(tab).is_some();
                    if exists {
                        close_tab(&state, &chrome_all.notebook, &chrome_all.window, tab);
                        if state.borrow().tabs.is_empty() { quit_message_loop(); }
                        sync_ui_from_active(&state, &chrome_all);
                    } else if state.borrow().tabs.is_empty() {
                        quit_message_loop();
                    }
                }
            }
            }
            glib::ControlFlow::Continue
        });
    }

    // Tab sleep: free the page of a tab that stayed in the background, so a
    // long tab list does not hold the RAM of every page. The page loads again
    // when the tab is selected. DAIZY_SLEEP_MINUTES=0 turns it off.
    {
        let minutes: u64 = std::env::var("DAIZY_SLEEP_MINUTES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(15);
        if minutes > 0 {
            let state = state.clone();
            glib::timeout_add_seconds_local(60, move || {
                let mut st = state.borrow_mut();
                let active = st.active;
                let mut changed = false;
                for (i, tab) in st.tabs.iter_mut().enumerate() {
                    if i == active || tab.sleeping {
                        continue;
                    }
                    if tab.last_used.elapsed() >= Duration::from_secs(minutes * 60) {
                        put_tab_to_sleep(tab);
                        changed |= tab.sleeping;
                    }
                }
                if changed {
                    update_tab_labels(&st);
                }
                glib::ControlFlow::Continue
            });
        }
    }

    // Nav controls
    {
        let state = state.clone();
        chrome.back.connect_clicked(move |_| {
            let st = state.borrow();
            if let Some(tab) = st.active_tab() { with_browser(tab, |b| b.go_back()); }
        });
    }
    {
        let state = state.clone();
        chrome.forward.connect_clicked(move |_| {
            let st = state.borrow();
            if let Some(tab) = st.active_tab() { with_browser(tab, |b| b.go_forward()); }
        });
    }
    {
        let state = state.clone();
        chrome.reload.connect_clicked(move |_| {
            let st = state.borrow();
            if let Some(tab) = st.active_tab() { with_browser(tab, |b| b.reload()); }
        });
    }
    {
        let state = state.clone();
        let url_entry = chrome.url_entry.clone();
        let do_nav = Rc::new(move || {
            let url = normalize_url(&url_entry.text());
            dbg(format!("navigate: {url}"));
            URL_DIRTY.store(false, Ordering::Relaxed);
            url_entry.set_text(&url);
            let st = state.borrow();
            if let Some(tab) = st.active_tab() {
                with_browser(tab, |b| { if let Some(f) = b.main_frame() { f.load_url(Some(&CefString::from(url.as_str()))); } });
            }
        });
        let d1 = do_nav.clone();
        chrome.url_entry.connect_activate(move |_| d1());
    }

    // Typing in the address bar marks it as edited; leaving it clears the mark.
    {
        chrome.url_entry.connect_key_press_event(|_, _| {
            URL_DIRTY.store(true, Ordering::Relaxed);
            glib::Propagation::Proceed
        });
        chrome.url_entry.connect_focus_out_event(|_, _| {
            URL_DIRTY.store(false, Ordering::Relaxed);
            glib::Propagation::Proceed
        });
    }

    // Focus URL bar -> release CEF focus and take the X keyboard focus.
    // CEF gives its page window the X focus, so without this the address bar
    // can show a cursor but never receives typed text.
    {
        let state = state.clone();
        let window = chrome.window.clone();
        chrome.url_entry.connect_focus_in_event(move |_, _| {
            {
                let st = state.borrow();
                if let Some(tab) = st.active_tab() {
                    if let Some(host) = browser_host(tab) { host.set_focus(0); }
                }
            }
            if let Some(gdk_window) = window.window() {
                let xid = unsafe { gdk_x11_window_get_xid(gdk_window.to_glib_none().0) };
                take_x_focus(xid);
            }
            glib::Propagation::Proceed
        });
    }

    // Home button: the home page in the active tab.
    {
        let state = state.clone();
        chrome.home.connect_clicked(move |_| {
            let st = state.borrow();
            if let Some(tab) = st.active_tab() {
                with_browser(tab, |b| {
                    if let Some(frame) = b.main_frame() {
                        frame.load_url(Some(&CefString::from(home_url().as_str())));
                    }
                });
            }
        });
    }

    // New tab button
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.new_tab.connect_clicked(move |_| {
            open_new_tab(&state, &chrome_all, top_xid, tx.clone(), home_url().as_str(), true, false);
            focus_address_bar(&state, &chrome_all);
        });
    }

    // Menu: Home.
    {
        let state = state.clone();
        chrome.menu_home.connect_activate(move |_| {
            let st = state.borrow();
            if let Some(tab) = st.active_tab() {
                with_browser(tab, |b| {
                    if let Some(frame) = b.main_frame() {
                        frame.load_url(Some(&CefString::from(home_url().as_str())));
                    }
                });
            }
        });
    }
    // Menu: Jump to a site.
    {
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.menu_jump.connect_activate(move |_| {
            show_jump_dialog(&chrome_all.window, &tx);
        });
    }
    // Menu: History and KeePassXC.
    {
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.menu_history.connect_activate(move |_| {
            show_history_dialog(&chrome_all.window, &tx);
        });
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.menu_privacy.connect_activate(move |_| {
            show_privacy_dialog(&chrome_all.window, &state);
        });
    }
    {
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.menu_keepass.connect_activate(move |_| {
            show_keepass_dialog(&chrome_all.window, &tx);
        });
    }

    // Menu: New tab and New incognito.
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.menu_new_tab.connect_activate(move |_| {
            open_new_tab(&state, &chrome_all, top_xid, tx.clone(), home_url().as_str(), true, false);
            focus_address_bar(&state, &chrome_all);
        });
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.menu_incognito.connect_activate(move |_| {
            open_new_tab(&state, &chrome_all, top_xid, tx.clone(), home_url().as_str(), true, true);
            focus_address_bar(&state, &chrome_all);
        });
    }

    // Menu: Reopen closed tab, Duplicate tab, Pin/Unpin tab.
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.menu_reopen_closed.connect_activate(move |_| {
            reopen_last_closed(&state, &chrome_all, top_xid, tx.clone());
        });
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.menu_duplicate_tab.connect_activate(move |_| {
            let id = state.borrow().active_tab().map(|t| t.id);
            if let Some(id) = id {
                duplicate_tab(&state, &chrome_all, top_xid, tx.clone(), id);
            }
        });
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.menu_pin_tab.connect_activate(move |_| {
            let info = state.borrow().active_tab().map(|t| (t.id, t.pinned));
            if let Some((id, pinned)) = info {
                set_tab_pinned(&state, &chrome_all, id, !pinned);
            }
        });
    }
    // Menu: New window.
    {
        let state = state.clone();
        chrome.menu_new_window.connect_activate(move |_| {
            let url = active_url(&state);
            open_new_window(&url);
        });
    }
    // Menu: Downloads.
    {
        let downloads = downloads.clone();
        chrome.menu_downloads.connect_activate(move |_| downloads.borrow().show());
    }
    // Menu: Zoom in, Zoom out, Reset zoom.
    {
        let state = state.clone();
        chrome.menu_zoom_in.connect_activate(move |_| zoom_active(&state, Some(0.1)));
    }
    {
        let state = state.clone();
        chrome.menu_zoom_out.connect_activate(move |_| zoom_active(&state, Some(-0.1)));
    }
    {
        let state = state.clone();
        chrome.menu_zoom_reset.connect_activate(move |_| zoom_active(&state, None));
    }
    // Menu: Print.
    {
        let state = state.clone();
        chrome.menu_print.connect_activate(move |_| print_active(&state));
    }
    // Menu: Vertical tabs, on or off. The choice is kept for the next start.
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.menu_vertical_tabs.connect_toggled(move |item| {
            let vertical = item.is_active();
            save_tabs_mode(vertical);
            apply_tabs_mode(&chrome_all, vertical);
            {
                let st = state.borrow();
                update_tab_labels(&st);
            }
            sync_active_tab(&state, &chrome_all.notebook, &chrome_all.window);
        });
    }
    // Menu: Reload, Address bar, Dark mode and the tab keys.
    {
        let state = state.clone();
        chrome.menu_reload.connect_activate(move |_| {
            let st = state.borrow();
            if let Some(tab) = st.active_tab() {
                with_browser(tab, |b| b.reload());
            }
        });
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.menu_focus_url.connect_activate(move |_| focus_address_bar(&state, &chrome_all));
    }
    {
        let state = state.clone();
        chrome.menu_dark.connect_activate(move |_| toggle_dark_mode(&state));
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.menu_next_tab.connect_activate(move |_| cycle_tab(&state, &chrome_all, true));
    }
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        chrome.menu_prev_tab.connect_activate(move |_| cycle_tab(&state, &chrome_all, false));
    }
    for (i, item) in chrome.menu_select_tabs.iter().enumerate() {
        let state = state.clone();
        let chrome_all = chrome.clone();
        let number = i + 1;
        item.connect_activate(move |_| select_tab(&state, &chrome_all, number));
    }
    // Menu: About Daizy, in its own tab.
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.menu_about.connect_activate(move |_| {
            open_new_tab(&state, &chrome_all, top_xid, tx.clone(), about_url(), true, false);
        });
    }
    // Menu: Exit. The window close handler closes every browser cleanly.
    {
        let window = chrome.window.clone();
        chrome.menu_exit.connect_activate(move |_| window.close());
    }

    // Resize active browser when viewport size changes (notebook allocation changes)
    {
        let state = state.clone();
        let window = chrome.window.clone();
        chrome.notebook.connect_size_allocate(move |_, _| {
            let st = state.borrow();
            if let Some(tab) = st.active_tab() {
                resize_browser_to_viewport(tab, &window);
            }
        });
    }

    // Ctrl+L focuses URL bar; Ctrl+T new tab; Ctrl+Shift+D dark mode
    {
        let state = state.clone();
        let chrome_all = chrome.clone();
        let tx = tx.clone();
        chrome.window.connect_key_press_event(move |_, event| {
            if event.keyval() == gdk::keys::constants::Escape && chrome_all.find_bar.is_visible() {
                hide_find_bar(&state, &chrome_all);
                return glib::Propagation::Stop;
            }
            if event.state().contains(gdk::ModifierType::CONTROL_MASK) {
                match event.keyval().to_lower() {
                    k if k == gdk::keys::constants::l => {
                        focus_address_bar(&state, &chrome_all);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::t
                        && event.state().contains(gdk::ModifierType::SHIFT_MASK) =>
                    {
                        reopen_last_closed(&state, &chrome_all, top_xid, tx.clone());
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::t => {
                        open_new_tab(&state, &chrome_all, top_xid, tx.clone(), home_url().as_str(), true, false);
                        focus_address_bar(&state, &chrome_all);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::n
                        && event.state().contains(gdk::ModifierType::SHIFT_MASK) =>
                    {
                        open_new_tab(&state, &chrome_all, top_xid, tx.clone(), home_url().as_str(), true, true);
                        focus_address_bar(&state, &chrome_all);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::n => {
                        let url = active_url(&state);
                        open_new_window(&url);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::p
                        && event.state().contains(gdk::ModifierType::SHIFT_MASK) =>
                    {
                        show_privacy_dialog(&chrome_all.window, &state);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::p => {
                        print_active(&state);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::q => {
                        chrome_all.window.close();
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::plus || k == gdk::keys::constants::equal => {
                        zoom_active(&state, Some(0.1));
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::minus => {
                        zoom_active(&state, Some(-0.1));
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::_0 => {
                        zoom_active(&state, None);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::w => {
                        let id = state.borrow().active_tab().map(|t| t.id);
                        if let Some(id) = id { close_tab(&state, &chrome_all.notebook, &chrome_all.window, id); }
                        sync_ui_from_active(&state, &chrome_all);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::j => {
                        chrome_all.downloads.clicked();
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::f => {
                        show_find_bar(&state, &chrome_all);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::k
                        && event.state().contains(gdk::ModifierType::SHIFT_MASK) =>
                    {
                        show_keepass_dialog(&chrome_all.window, &tx);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::k => {
                        show_jump_dialog(&chrome_all.window, &tx);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::h => {
                        show_history_dialog(&chrome_all.window, &tx);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::d
                        && event.state().contains(gdk::ModifierType::SHIFT_MASK) =>
                    {
                        toggle_dark_mode(&state);
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::r => {
                        let st = state.borrow();
                        if let Some(tab) = st.active_tab() {
                            with_browser(tab, |b| b.reload());
                        }
                        return glib::Propagation::Stop;
                    }
                    k if k == gdk::keys::constants::Tab => {
                        cycle_tab(&state, &chrome_all, !event.state().contains(gdk::ModifierType::SHIFT_MASK));
                        return glib::Propagation::Stop;
                    }
                    k if *k >= *gdk::keys::constants::_1 && *k <= *gdk::keys::constants::_9 => {
                        let n = (*k - *gdk::keys::constants::_1 + 1) as usize;
                        select_tab(&state, &chrome_all, n);
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
            }
            glib::Propagation::Proceed
        });
    }

    // Vertical tabs: collapsed to icons, expand on hover (Brave style).
    {
        let state = state.clone();
        let chrome = chrome.clone();
        let pending: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        chrome.tabs_scroller.add_events(gdk::EventMask::ENTER_NOTIFY_MASK | gdk::EventMask::LEAVE_NOTIFY_MASK);
        // Enter: expand now.
        {
            let state = state.clone();
            let chrome_for_closure = chrome.clone();
            let pending = pending.clone();
            let scroller = chrome.tabs_scroller.clone();
            scroller.connect_enter_notify_event(move |_, _| {
                if !VERTICAL_TABS.load(Ordering::Relaxed) {
                    return glib::Propagation::Proceed;
                }
                if let Some(id) = pending.borrow_mut().take() {
                    id.remove();
                }
                VERTICAL_EXPANDED.store(true, Ordering::Relaxed);
                chrome_for_closure.tabs_scroller.set_size_request(220, -1);
                chrome_for_closure.tab_bar.set_size_request(200, -1);
                update_tab_labels(&state.borrow());
                glib::Propagation::Proceed
            });
        }
        // Leave: collapse after a short delay, so moving across tabs does not flicker.
        {
            let state = state.clone();
            let chrome_for_closure = chrome.clone();
            let pending = pending.clone();
            let scroller = chrome.tabs_scroller.clone();
            scroller.connect_leave_notify_event(move |_, _| {
                if !VERTICAL_TABS.load(Ordering::Relaxed) {
                    return glib::Propagation::Proceed;
                }
                let state = state.clone();
                let chrome_for_closure = chrome_for_closure.clone();
                let pending_timer = pending.clone();
                let id = glib::timeout_add_local(Duration::from_millis(150), move || {
                    VERTICAL_EXPANDED.store(false, Ordering::Relaxed);
                    chrome_for_closure.tabs_scroller.set_size_request(56, -1);
                    chrome_for_closure.tab_bar.set_size_request(48, -1);
                    update_tab_labels(&state.borrow());
                    *pending_timer.borrow_mut() = None;
                    glib::ControlFlow::Break
                });
                *pending.borrow_mut() = Some(id);
                glib::Propagation::Proceed
            });
        }
    }

    // Close every browser before leaving the CEF loop, so child processes stop
    // cleanly. The last CloseTab event ends the loop (see `close_tab`).
    {
        let state = state.clone();
        chrome.window.connect_destroy(move |_| {
            CLOSING.store(true, Ordering::Relaxed);
            let st = state.borrow();
            if session_enabled() {
                write_session(&session_text(&st.tabs, st.active));
            }
            if st.tabs.is_empty() {
                drop(st);
                quit_message_loop();
                return;
            }
            let mut found_browser = false;
            for tab in &st.tabs {
                if let Some(host) = browser_host(tab) {
                    found_browser = true;
                    host.try_close_browser();
                }
            }
            drop(st);
            if !found_browser {
                quit_message_loop();
            }
        });
    }
    run_message_loop();
    shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_only_for_fill() {
        assert!(is_https_url("https://example.com/login"));
        assert!(is_https_url("HTTPS://EXAMPLE.COM"));
        assert!(!is_https_url("http://example.com/login"));
        assert!(!is_https_url("about:blank"));
        assert!(!is_https_url(""));
        assert!(!is_https_url("https"));
        assert!(!is_https_url("httpsé://x"));
    }

    #[test]
    fn site_root_uses_public_suffix_list() {
        assert_eq!(kp_site_root("login.example.co.uk"), "example.co.uk");
        assert_eq!(kp_site_root("user1.github.io"), "user1.github.io");
        assert_eq!(kp_site_root("user2.github.io"), "user2.github.io");
        assert_eq!(kp_site_root("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn shared_hosts_do_not_share_logins() {
        assert!(kp_host_matches("example.com", "example.com"));
        assert!(kp_host_matches("example.com", "login.example.com"));
        assert!(kp_host_matches("login.example.com", "example.com"));
        assert!(kp_host_matches("example.co.uk", "accounts.example.co.uk"));
        assert!(kp_host_matches("login.example.co.uk", "example.co.uk"));
        assert!(!kp_host_matches("user1.github.io", "user2.github.io"));
        assert!(!kp_host_matches("example.co.uk", "other.co.uk"));
        assert!(!kp_host_matches("example.com", "example.com.evil.net"));
    }

    #[test]
    fn singleton_lock_detects_live_pid_only() {
        let dir = std::env::temp_dir().join(format!("daizy-singleton-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("SingletonLock");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(format!("host-{}", std::process::id()), &lock).unwrap();
            assert_eq!(running_browser_pid(&dir), None); // own pid is ignored
            std::fs::remove_file(&lock).unwrap();
            std::os::unix::fs::symlink("host-99999999", &lock).unwrap();
            assert_eq!(running_browser_pid(&dir), None); // dead pid is stale
            std::fs::remove_file(&lock).unwrap();
            std::os::unix::fs::symlink("host-1", &lock).unwrap();
            assert_eq!(running_browser_pid(&dir), Some(1));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_keeps_pinned_first_and_remaps_active() {
        let text = "2\nhttps://normal.example/\n*https://pinned.example/\n*home\n";
        let (tabs, active) = parse_session_text(text);
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[0], SavedTab { url: "https://pinned.example/".to_string(), pinned: true });
        assert_eq!(tabs[1], SavedTab { url: home_url(), pinned: true });
        assert_eq!(tabs[2], SavedTab { url: "https://normal.example/".to_string(), pinned: false });
        assert_eq!(active, 0);

        // Old session files without `*` still load in order.
        let (tabs, active) = parse_session_text("2\nhttps://a.example/\nhttps://b.example/\n");
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0], SavedTab { url: "https://a.example/".to_string(), pinned: false });
        assert_eq!(tabs[1], SavedTab { url: "https://b.example/".to_string(), pinned: false });
        assert_eq!(active, 1);
    }

    #[test]
    fn site_key_groups_only_registrable_sites() {
        assert_eq!(site_key("https://login.example.com/a").as_deref(), Some("example.com"));
        assert_eq!(site_key("https://a.example.co.uk/").as_deref(), Some("example.co.uk"));
        assert_eq!(site_key("https://user1.github.io/x").as_deref(), Some("user1.github.io"));
        assert_eq!(site_key("https://user2.github.io/x").as_deref(), Some("user2.github.io"));
        assert_eq!(site_key("https://127.0.0.1:8080/").as_deref(), Some("127.0.0.1"));
        assert_eq!(site_key("about:blank"), None);
    }

    #[test]
    fn native_identity_for_youtube_and_signin_hosts() {
        assert!(uses_native_identity("https://www.youtube.com/watch?v=x"));
        assert!(uses_native_identity("https://accounts.google.com/ServiceLogin"));
        assert!(uses_native_identity("https://consent.google.com/"));
        assert!(uses_native_identity("https://www.gstatic.com/x.js"));
        assert!(uses_native_identity("https://challenges.cloudflare.com/turnstile"));
        assert!(!uses_native_identity("https://example.com/"));
        assert!(!uses_native_identity("data:text/html,hi"));
    }

    #[test]
    fn host_of_strips_www_and_dots() {
        assert_eq!(kp_host_of("https://www.Example.COM:8443/x"), "example.com");
        assert_eq!(kp_host_of("https://example.com./path"), "example.com");
    }

    #[test]
    fn state_file_is_replaced_without_leaving_temps() {
        let dir = std::env::temp_dir().join(format!("daizy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.conf");
        write_state_file_result(&path, b"first\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\n");
        write_state_file_result(&path, b"second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\n");
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.conf".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
