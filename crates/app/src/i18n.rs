//! Native UI language. Store the override separately from the power settings
//! so changing language cannot toggle sleep or restart a timed session.
use objc2_foundation::{ns_string, NSLocale, NSString, NSUserDefaults};
use std::sync::{LazyLock, RwLock};

const KEY: &str = "OpenLidInterfaceLanguage";

fn supported(s: &str) -> Option<&'static str> {
    ["system", "en", "zh-Hans"].into_iter().find(|&v| v == s)
}

static LANGUAGE: LazyLock<RwLock<&'static str>> = LazyLock::new(|| {
    let stored = NSUserDefaults::standardUserDefaults().stringForKey(ns_string!(KEY));
    RwLock::new(
        stored
            .and_then(|v| supported(&v.to_string()))
            .unwrap_or("system"),
    )
});

static SYSTEM_ZH: LazyLock<bool> = LazyLock::new(|| {
    NSLocale::preferredLanguages()
        .firstObject()
        .is_some_and(|v| is_chinese(&v.to_string()))
});

fn is_chinese(locale: &str) -> bool {
    locale
        .split(['-', '_'])
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("zh"))
}

pub fn language() -> &'static str {
    *LANGUAGE.read().unwrap()
}

pub fn set_language(code: &str) -> bool {
    let Some(code) = supported(code) else {
        return false;
    };
    let defaults = NSUserDefaults::standardUserDefaults();
    // SAFETY: NSString is an immutable property-list object.
    unsafe { defaults.setObject_forKey(Some(&NSString::from_str(code)), ns_string!(KEY)) };
    *LANGUAGE.write().unwrap() = code;
    true
}

pub fn is_zh() -> bool {
    match language() {
        "system" => *SYSTEM_ZH,
        "zh-Hans" => true,
        _ => false,
    }
}

pub fn tr(en: &'static str, zh: &'static str) -> &'static str {
    if is_zh() {
        zh
    } else {
        en
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn language_codes_and_locale_matching() {
        assert!(is_chinese("zh-Hans-CN"));
        assert!(is_chinese("zh_CN"));
        assert!(!is_chinese("en-CN"));
        assert!(!is_chinese("zho"));
        for v in ["system", "en", "zh-Hans"] {
            assert_eq!(supported(v), Some(v));
        }
        assert!(!set_language("invalid"));
    }
}
