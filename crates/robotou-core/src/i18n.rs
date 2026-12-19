//! The language of robotou's own text: English or Simplified Chinese.
//!
//! Text is written in English in the code and translated where it is shown, with [`tr`] (or
//! [`trf`] for text with `{name}` places). Each language's catalog (`locales/<code>.toml`) maps
//! the English text to its translation; text it does not have stays English. Typed command
//! words (`sql connect`, `split`) are never translated, so commands, history and docs work the
//! same in every language.
//!
//! The language follows `[ui] language` in `config.toml`: `"auto"` (the default) takes it from
//! the system locale (`LC_ALL`, `LC_MESSAGES`, `LANG`, then the system's own setting).

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

/// A language robotou's text can be shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Lang {
    #[default]
    En,
    ZhCn,
}

impl Lang {
    /// Every language, English first.
    pub const ALL: [Lang; 2] = [Lang::En, Lang::ZhCn];

    /// The code written in `config.toml`: `en`, `zh-CN`.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::ZhCn => "zh-CN",
        }
    }

    /// The language's own name.
    pub fn name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::ZhCn => "简体中文",
        }
    }

    /// The language of a code from `config.toml` (case and `_`/`-` ignored).
    pub fn parse(code: &str) -> Option<Lang> {
        match code.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "en" => Some(Lang::En),
            "zh-cn" | "zh" | "zh-hans" => Some(Lang::ZhCn),
            _ => None,
        }
    }

    /// The language of a locale name such as `zh_CN.UTF-8`, `en-US` or `C`: Chinese
    /// of any region is shown as Simplified Chinese, the only Chinese there is.
    pub fn from_locale(locale: &str) -> Option<Lang> {
        let lower = locale.trim().to_ascii_lowercase();
        let tag = lower.split(['.', '@']).next().unwrap_or_default();
        let primary = tag.split(['_', '-']).next().unwrap_or_default();
        match primary {
            "zh" => Some(Lang::ZhCn),
            "en" | "c" | "posix" => Some(Lang::En),
            _ => None,
        }
    }

    fn index(self) -> u8 {
        match self {
            Lang::En => 0,
            Lang::ZhCn => 1,
        }
    }

    fn from_index(i: u8) -> Lang {
        match i {
            1 => Lang::ZhCn,
            _ => Lang::En,
        }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

thread_local! {
    /// A language for this thread only, for tests that run side by side.
    static OVERRIDE: Cell<Option<Lang>> = const { Cell::new(None) };
}

/// Shows robotou's text in `lang` from now on.
pub fn set(lang: Lang) {
    CURRENT.store(lang.index(), Ordering::Relaxed);
}

/// The language text is shown in now.
pub fn current() -> Lang {
    OVERRIDE
        .with(Cell::get)
        .unwrap_or_else(|| Lang::from_index(CURRENT.load(Ordering::Relaxed)))
}

/// Runs `f` with text shown in `lang` on this thread (for tests).
pub fn with_lang<T>(lang: Lang, f: impl FnOnce() -> T) -> T {
    let before = OVERRIDE.with(|o| o.replace(Some(lang)));
    let out = f();
    OVERRIDE.with(|o| o.set(before));
    out
}

/// Keep old language settings usable without offering the retired locale or
/// rewriting the user's file. Unknown codes still go through normal validation.
pub fn normalize_setting(code: &str) -> &str {
    let code = code.trim();
    if ["ja", "jp", "ja-jp", "ja_jp"]
        .iter()
        .any(|old| code.eq_ignore_ascii_case(old))
    {
        "en"
    } else {
        code
    }
}

/// The language for `[ui] language` (`None` or `"auto"`: the system's).
pub fn resolve(setting: Option<&str>) -> Result<Lang, String> {
    match setting.map(normalize_setting) {
        None | Some("") | Some("auto") => Ok(system()),
        Some(code) => Lang::parse(code).ok_or_else(|| {
            format!("[ui] language must be \"auto\", \"en\" or \"zh-CN\", not \"{code}\"")
        }),
    }
}

/// The system's language: the first of `LC_ALL`, `LC_MESSAGES` and `LANG` that is set, then
/// the system's own setting (Windows); English when it is none of robotou's.
pub fn system() -> Lang {
    let from_env = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .find(|value| !value.is_empty());
    match from_env {
        Some(locale) => Lang::from_locale(&locale).unwrap_or_default(),
        None => sys_locale::get_locale()
            .and_then(|locale| Lang::from_locale(&locale))
            .unwrap_or_default(),
    }
}

/// `[ui] language` of a `config.toml` text; `None` when it is not set.
pub fn setting_from_toml(text: &str) -> Result<Option<String>, String> {
    let value: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    match value.get("ui").and_then(|ui| ui.get("language")) {
        None => Ok(None),
        Some(toml::Value::String(code)) => {
            resolve(Some(code))?;
            Ok(Some(code.clone()))
        }
        Some(_) => Err("[ui] language must be a string such as \"zh-CN\"".into()),
    }
}

/// The catalog of `lang`: English text to its translation. English has none.
pub fn catalog(lang: Lang) -> &'static HashMap<&'static str, &'static str> {
    static EMPTY: OnceLock<HashMap<&str, &str>> = OnceLock::new();
    static ZH_CN: OnceLock<HashMap<&str, &str>> = OnceLock::new();
    match lang {
        Lang::En => EMPTY.get_or_init(HashMap::new),
        Lang::ZhCn => ZH_CN.get_or_init(|| parse_catalog(include_str!("../locales/zh-CN.toml"))),
    }
}

/// Reads a catalog: a TOML table of English text = translation. Kept for the life of robotou.
fn parse_catalog(text: &'static str) -> HashMap<&'static str, &'static str> {
    let table: toml::Table = toml::from_str(text).expect("a locale catalog is valid TOML");
    table
        .into_iter()
        .filter_map(|(en, value)| {
            let value = value.as_str()?.to_string();
            let en: &'static str = Box::leak(en.into_boxed_str());
            let value: &'static str = Box::leak(value.into_boxed_str());
            Some((en, value))
        })
        .collect()
}

/// `text` (English) in the current language; `text` itself when there is no translation.
pub fn tr(text: &str) -> &str {
    match current() {
        Lang::En => text,
        lang => catalog(lang).get(text).copied().unwrap_or(text),
    }
}

/// [`tr`], then each `{name}` replaced by its value: the translation may put them elsewhere.
/// Names are identifiers, as `t!` gives them. The text is read once, from left to right: a
/// value goes in as it is, and nothing put in (or around it) is read again for places.
pub fn trf(text: &str, args: &[(&str, &str)]) -> String {
    let text = tr(text);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    // A place ends at a `}` and starts at the last `{` before it: a name has no braces.
    while let Some(close) = rest.find('}') {
        let before = &rest[..close];
        let value = before.rfind('{').and_then(|open| {
            let name = &before[open + 1..];
            let value = args.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)?;
            Some((open, value))
        });
        match value {
            Some((open, value)) => {
                out.push_str(&before[..open]);
                out.push_str(value);
            }
            None => out.push_str(&rest[..=close]),
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

/// `text` (an English literal) translated, with its `{name}` places filled like `format!`'s:
/// `t!("no tab named {name}", name)` takes `name` from scope, `t!("{n} left", n = count)`
/// gives it. Without places it is [`tr`].
#[macro_export]
macro_rules! t {
    ($text:literal $(,)?) => {
        $crate::i18n::tr($text).to_string()
    };
    ($text:literal, $($name:ident $(= $value:expr)?),+ $(,)?) => {
        $crate::i18n::trf(
            $text,
            &[$((stringify!($name), &$crate::t!(@value $name $(= $value)?) as &str)),+],
        )
    };
    (@value $name:ident) => {
        $name.to_string()
    };
    (@value $name:ident = $value:expr) => {
        ($value).to_string()
    };
}

/// `text` padded with spaces to `width` cells: translated text is often wider than it has
/// characters (CJK characters take two cells each), so `{:<n}` would not line it up.
pub fn pad(text: &str, width: usize) -> String {
    let used = unicode_width::UnicodeWidthStr::width(text);
    format!("{text}{}", " ".repeat(width.saturating_sub(used)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locales_and_codes_name_the_language() {
        assert_eq!(Lang::from_locale("zh_CN.UTF-8"), Some(Lang::ZhCn));
        assert_eq!(Lang::from_locale("zh-TW"), Some(Lang::ZhCn));
        assert_eq!(Lang::from_locale("ja_JP.eucJP"), None);
        assert_eq!(Lang::from_locale("en_US.UTF-8"), Some(Lang::En));
        assert_eq!(Lang::from_locale("C"), Some(Lang::En));
        assert_eq!(Lang::from_locale("de_DE"), None);
        assert_eq!(Lang::parse("zh_CN"), Some(Lang::ZhCn));
        assert_eq!(Lang::ALL.map(Lang::code).as_slice(), ["en", "zh-CN"]);
        for legacy in ["ja", "JP", "ja_JP", " JA-jp "] {
            assert_eq!(Lang::parse(legacy), None);
            assert_eq!(resolve(Some(legacy)), Ok(Lang::En));
        }
        assert!(resolve(Some("fr")).unwrap_err().contains("zh-CN"));
        for lang in Lang::ALL {
            assert_eq!(Lang::parse(lang.code()), Some(lang));
        }
    }

    #[test]
    fn the_setting_is_read_from_the_ui_table() {
        assert_eq!(setting_from_toml(""), Ok(None));
        assert_eq!(
            setting_from_toml("[ui]\nlanguage = \"zh-CN\""),
            Ok(Some("zh-CN".into()))
        );
        assert!(setting_from_toml("[ui]\nlanguage = \"xx\"").is_err());
        assert!(setting_from_toml("[ui]\nlanguage = 3").is_err());
    }

    #[test]
    fn text_is_translated_with_english_as_the_fallback() {
        with_lang(Lang::ZhCn, || {
            assert_eq!(tr("close"), "关闭");
            assert_eq!(tr("no such text anywhere"), "no such text anywhere");
            assert_eq!(
                trf("yes: new chats use {name}", &[("name", "claude")]),
                "是：新对话使用 claude"
            );
        });
        let name = "claude";
        with_lang(Lang::ZhCn, || {
            assert_eq!(crate::t!("close"), "关闭");
            assert_eq!(
                crate::t!("yes: new chats use {name}", name),
                "是：新对话使用 claude"
            );
            assert_eq!(
                crate::t!("yes: new chats use {name}", name = 3),
                "是：新对话使用 3"
            );
        });
        assert_eq!(
            crate::t!("missing {n} of {m}", n = 1, m = 2),
            "missing 1 of 2"
        );
        assert_eq!(pad("関閉", 6), "関閉  ");
        assert_eq!(tr("close"), "close");
    }

    #[test]
    fn a_value_is_put_in_as_it_is() {
        // A value that looks like another place is not filled in again.
        assert_eq!(
            trf(
                "cannot open {path}: {error}",
                &[("path", "{error}"), ("error", "denied")]
            ),
            "cannot open {error}: denied"
        );
        assert_eq!(trf("{a}{b}", &[("a", "{b}"), ("b", "{a}")]), "{b}{a}");
        // Repeated places, unknown places, stray braces and multi-byte text are kept as before.
        assert_eq!(trf("{n} and {n}", &[("n", "x")]), "x and x");
        assert_eq!(trf("{n} {other} {", &[("n", "x")]), "x {other} {");
        assert_eq!(trf("{{n}}", &[("n", "x")]), "{x}");
        assert_eq!(trf("{{a}}", &[("a", "b"), ("b", "X")]), "{b}");
        assert_eq!(trf("{}{}", &[("", "x")]), "xx");
        assert_eq!(trf("{a}{ab}", &[("ab", "2"), ("a", "1")]), "12");
        // Many unmatched braces are read once, not once per brace.
        let braces = "{".repeat(200_000) + "}";
        assert_eq!(trf(&braces, &[("n", "x")]), braces);
        assert_eq!(trf("関 {n} 閉}", &[("n", "値")]), "関 値 閉}");
        with_lang(Lang::ZhCn, || {
            assert_eq!(
                trf("yes: new chats use {name}", &[("name", "{name}")]),
                "是：新对话使用 {name}"
            );
        });
    }

    #[test]
    fn catalogs_parse_and_keep_their_places() {
        for &lang in &Lang::ALL[1..] {
            let catalog = catalog(lang);
            assert!(!catalog.is_empty(), "{lang:?}");
            for (en, translated) in catalog {
                assert!(!translated.trim().is_empty(), "{lang:?}: {en}");
                // Every `{name}` of the English text is in the translation too.
                for place in en
                    .split('{')
                    .skip(1)
                    .filter_map(|s| s.split_once('}').map(|(place, _)| place))
                {
                    assert!(
                        translated.contains(&format!("{{{place}}}")),
                        "{lang:?}: {en} -> {translated} lacks {{{place}}}"
                    );
                }
            }
        }
    }
}
