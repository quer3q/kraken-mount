//! Toast texts in the console's language, from locales/toasts/<language>.json (as ps5-dump-forge
//! notice.rs); English when it can't be read. "Kraken Mount" and arguments (names, sizes, paths)
//! stay untranslated.

/// A toast language: the content of its file.
pub type Lang = &'static str;

macro_rules! toasts {
    ($lang:literal) => {
        include_str!(concat!("../locales/toasts/", $lang, ".json"))
    };
}

/// `SCE_SYSTEM_PARAM_LANG_*`; regional variants share one text (pt: Brazil), unknown = English.
fn from_console(code: i32) -> Lang {
    match code {
        0 => toasts!("ja"),
        2 | 22 => toasts!("fr"),
        3 | 20 => toasts!("es"),
        4 => toasts!("de"),
        5 => toasts!("it"),
        7 | 17 => toasts!("pt"),
        8 => toasts!("ru"),
        9 => toasts!("ko"),
        6 => toasts!("nl"),
        10 => toasts!("zh-Hant"),
        11 => toasts!("zh"),
        12 => toasts!("fi"),
        13 => toasts!("sv"),
        14 => toasts!("da"),
        15 => toasts!("no"),
        16 => toasts!("pl"),
        19 => toasts!("tr"),
        21 => toasts!("ar"),
        23 => toasts!("cs"),
        24 => toasts!("hu"),
        25 => toasts!("el"),
        26 => toasts!("ro"),
        27 => toasts!("th"),
        28 => toasts!("vi"),
        29 => toasts!("id"),
        30 => toasts!("uk"),
        _ => toasts!("en"),
    }
}

extern "C" {
    /// libSceSystemService: a system setting by id.
    fn sceSystemServiceParamGetInt(param_id: i32, value: *mut i32) -> i32;
}

/// The console's language now (read per toast); English when it can't be read.
pub fn lang() -> Lang {
    console_code().map_or(toasts!("en"), from_console)
}

/// `SCE_SYSTEM_PARAM_LANG_*` of the console now, None when it can't be read.
fn console_code() -> Option<i32> {
    /// `SCE_SYSTEM_SERVICE_PARAM_ID_LANG`.
    const LANG: i32 = 1;
    let mut code = -1;
    // SAFETY: one i32 out-parameter that outlives the call.
    (unsafe { sceSystemServiceParamGetInt(LANG, &mut code) } == 0).then_some(code)
}

/// param.json `localizedParameters` tags by `SCE_SYSTEM_PARAM_LANG_*` (SMP sm_l10n.c order).
const TITLE_TAGS: [&str; 31] = [
    "ja-JP", "en-US", "fr-FR", "es-ES", "de-DE", "it-IT", "nl-NL", "pt-PT", "ru-RU", "ko-KR",
    "zh-Hant", "zh-Hans", "fi-FI", "sv-SE", "da-DK", "no-NO", "pl-PL", "pt-BR", "en-GB", "tr-TR",
    "es-419", "ar-AE", "fr-CA", "cs-CZ", "hu-HU", "el-GR", "ro-RO", "th-TH", "vi-VN", "id-ID",
    "uk-UA",
];

/// The console language's `localizedParameters` tag; en-US when it can't be read.
pub fn title_tag() -> &'static str {
    console_code().and_then(|c| TITLE_TAGS.get(usize::try_from(c).ok()?)).copied().unwrap_or("en-US")
}

/// One text with its {name}s filled in; the English one when the language has none.
fn text(l: Lang, key: &str, args: &[(&str, &str)]) -> String {
    let find = |file: Lang| Some(serde_json::from_str::<serde_json::Value>(file).ok()?.get(key)?.as_str()?.to_string());
    fill(&find(l).or_else(|| find(toasts!("en"))).unwrap_or_else(|| key.to_string()), args)
}

/// One pass: a "{path}" inside a game's name stays as it is.
fn fill(text: &str, args: &[(&str, &str)]) -> String {
    let mut parts = text.split('{');
    let mut out = parts.next().unwrap_or("").to_string();
    for part in parts {
        match part.split_once('}').and_then(|(name, rest)| Some((args.iter().find(|a| a.0 == name)?.1, rest))) {
            Some((value, rest)) => out.extend([value, rest]),
            None => out.extend(["{", part]),
        }
    }
    out
}

/// The payload is up and serving the web UI.
pub fn started(l: Lang) -> String {
    text(l, "started", &[])
}

/// Shut down from the web UI.
pub fn stopped(l: Lang) -> String {
    text(l, "stopped", &[])
}

/// The web UI port is taken: an older copy with a game running, or another app.
pub fn port_busy(l: Lang, port: u16) -> String {
    text(l, "port_busy", &[("port", &port.to_string())])
}

/// `/data` free space is below `low_space_gb`.
pub fn low_space(l: Lang, gb: u64) -> String {
    text(l, "low_space", &[("gb", &gb.to_string())])
}

/// A data directory can't be created at start-up; `err` is the OS error (English).
pub fn cannot_create(l: Lang, dir: &str, err: &str) -> String {
    text(l, "cannot_create", &[("dir", dir), ("err", err)])
}

/// A game was newly registered on the home screen.
pub fn registered(l: Lang, name: &str) -> String {
    text(l, "registered", &[("name", name)])
}

/// `n` games registered by one install call (FW 12+ batch): one toast instead of one per game.
pub fn registered_many(l: Lang, n: usize) -> String {
    text(l, "registered_many", &[("n", &n.to_string())])
}

/// A newer ampr-emu-ng release (`version`, its tag) was downloaded and installed.
pub fn ampr_updated(l: Lang, version: &str) -> String {
    text(l, "ampr_updated", &[("version", version)])
}

/// A game moved to another drive or folder (`path`, the new source) was relinked, no rebuild.
pub fn moved(l: Lang, name: &str, path: &str) -> String {
    text(l, "moved", &[("name", name), ("path", path)])
}

/// A game's build or registration failed; the error is in kraken.log and the UI.
pub fn failed(l: Lang, name: &str) -> String {
    text(l, "failed", &[("name", name)])
}

/// The install call for a batch of `n` games failed; each error is in kraken.log and the UI.
pub fn failed_many(l: Lang, n: usize) -> String {
    text(l, "failed_many", &[("n", &n.to_string())])
}

/// A game's source and cache were deleted from the web UI.
pub fn deleted(l: Lang, name: &str) -> String {
    text(l, "deleted", &[("name", name)])
}

/// A fake-signed title's sandbox went (or timed out) without its game process and the kstuff probe
/// does not answer (launch.rs).
pub fn kstuff_missing(l: Lang, tid: &str) -> String {
    text(l, "kstuff_missing", &[("tid", tid)])
}

/// ShadowMount+ is running (it mounts the same titles): start-up waits for it to stop.
pub fn smp_running(l: Lang) -> String {
    text(l, "smp_running", &[])
}
