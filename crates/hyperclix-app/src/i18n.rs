//! Embedded translations shared by desktop services and GPUI views.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::LazyLock};

#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Language {
    #[default]
    #[serde(rename = "auto")]
    System,
    #[serde(rename = "zh-CN")]
    Chinese,
    #[serde(rename = "en-US")]
    English,
}

#[derive(Deserialize)]
struct Table {
    #[serde(rename = "_meta")]
    meta: Meta,
    #[serde(flatten)]
    strings: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Meta {
    name: String,
}

static ZH: LazyLock<Table> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/locales/zh-CN.json")).expect("embedded zh-CN")
});
static EN: LazyLock<Table> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/locales/en-US.json")).expect("embedded en-US")
});

impl Language {
    fn from_locale_tag(locale: &str) -> Self {
        if locale
            .trim()
            .split(['_', '-', '.'])
            .next()
            .is_some_and(|lang| lang.eq_ignore_ascii_case("zh"))
        {
            Self::Chinese
        } else {
            Self::English
        }
    }

    pub fn resolved(self) -> Self {
        if self != Self::System {
            return self;
        }
        Self::from_locale_tag(&crate::sys::system_locale())
    }

    pub fn tag(self) -> &'static str {
        if self.resolved() == Self::Chinese {
            "zh-CN"
        } else {
            "en-US"
        }
    }

    fn table(self) -> &'static Table {
        if self.resolved() == Self::Chinese {
            &ZH
        } else {
            &EN
        }
    }

    pub fn name(self) -> &'static str {
        &self.table().meta.name
    }

    pub fn text(self, key: &str) -> &str {
        self.table()
            .strings
            .get(key)
            .map(String::as_str)
            .unwrap_or(key)
    }

    /// Substitute only placeholders in the template, never in values supplied by a peer.
    pub fn format(self, key: &str, values: &[(&str, &str)]) -> String {
        let mut result = String::new();
        let mut rest = self.text(key);
        while let Some((prefix, tail)) = rest.split_once('{')
            && let Some((name, suffix)) = tail.split_once('}')
        {
            result.push_str(prefix);
            if let Some((_, value)) = values.iter().find(|(k, _)| *k == name) {
                result.push_str(value);
            } else {
                result.push('{');
                result.push_str(&tail[..name.len() + 1]);
            }
            rest = suffix;
        }
        result.push_str(rest);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_locales_have_key_and_parameter_parity() {
        assert!(!ZH.meta.name.is_empty() && !EN.meta.name.is_empty());
        assert!(ZH.strings.keys().eq(EN.strings.keys()));
        fn params(s: &str) -> Vec<&str> {
            let mut p: Vec<_> = s
                .split('{')
                .skip(1)
                .filter_map(|v| v.split_once('}').map(|x| x.0))
                .collect();
            p.sort_unstable();
            p
        }
        for (k, v) in &ZH.strings {
            assert!(!v.is_empty() && !EN.strings[k].is_empty(), "{k}");
            assert_eq!(params(v), params(&EN.strings[k]), "{k}");
        }
        assert_eq!(
            Language::English.format(
                "notify.incomingCallBody",
                &[("caller", "{device}"), ("device", "Mobile")]
            ),
            "{device} via Mobile"
        );
    }

    #[test]
    fn resolves_posix_and_windows_bcp47_locale_tags() {
        for tag in ["zh_CN.UTF-8", "zh-CN", "zh-Hans-CN", "ZH-TW"] {
            assert_eq!(Language::from_locale_tag(tag), Language::Chinese, "{tag}");
        }
        for tag in ["", "C", "en_US.UTF-8", "en-US", "ja-JP"] {
            assert_eq!(Language::from_locale_tag(tag), Language::English, "{tag}");
        }
    }
}
