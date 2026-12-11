//! `localeCompare(a, b, undefined, { sensitivity: "base" })`。
//!
//! Node 的 locale 是 `undefined`，即**宿主默认 locale**（本机 zh-CN）；Rust 这边钉死
//! ICU 的 `en`（与 `meow-store` / `meow-git` / `meow-lsp` / `meow-server` 同一口径），
//! 强度钉在 primary（等价 `sensitivity: "base"`：只比基字母，忽略大小写 / 变音）。
//!
//! 已知偏差：纯 ASCII 名字在 en / zh-CN 下顺序一致；**汉字与拉丁字母混排时不一致**
//! （zh 的 collation 把汉字排在拉丁字母前，en 排在最后）。契约 fixtures 因此把 CJK 与
//! ASCII 放在不同的目录里，比较只发生在同组内。
//!
//! 并列时必须保留发现顺序：JS 的 `Array.prototype.sort` 是稳定排序，Rust 的 `sort_by` 同样稳定。

use icu_collator::options::{CollatorOptions, Strength};
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale_core::locale;

/// `new Intl.Collator("en", { sensitivity: "base" })`。
pub fn base_sensitivity_collator() -> CollatorBorrowed<'static> {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    // `CollatorOptions` 是 non_exhaustive：只能默认构造后逐字段改
    let mut options = CollatorOptions::default();
    options.strength = Some(Strength::Primary);
    Collator::try_new(preferences, options).expect("the baked en collator is always constructible")
}

/// 按 base 强度稳定排序（并列保留原顺序）。
pub fn sort_base_sensitive(items: &mut [String]) {
    let collator = base_sensitivity_collator();
    items.sort_by(|left, right| collator.compare(left, right));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punctuation_digits_and_letters_follow_the_icu_order() {
        let mut names: Vec<String> = ["b", "1", "10", "2", "a", "_x", "-y", ".hidden", "#h", "Z"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        sort_base_sensitive(&mut names);
        assert_eq!(
            names,
            ["_x", "-y", ".hidden", "#h", "1", "10", "2", "a", "b", "Z"]
        );
    }

    #[test]
    fn base_sensitivity_ignores_case_and_accents() {
        let collator = base_sensitivity_collator();
        assert_eq!(collator.compare("a", "A"), std::cmp::Ordering::Equal);
        assert_eq!(collator.compare("e", "é"), std::cmp::Ordering::Equal);
    }

    #[test]
    fn ties_keep_the_discovery_order() {
        let mut names: Vec<String> = ["A", "a", "B"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        sort_base_sensitive(&mut names);
        assert_eq!(names, ["A", "a", "B"]);
    }
}
