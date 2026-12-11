//! `localeCompare`：插件 id 与 markdown 命令名的排序。
//!
//! Node 的 `a.id.localeCompare(b.id)` 用进程默认 locale 的 ICU 三级排序。这里钉死成
//! `en`（与 `meow-store::skills` 同一套）：标点 < 数字 < 字母、大小写是第三级、
//! 重音是第二级。排序必须**稳定**（V8 的 `Array.prototype.sort` 是稳定的），
//! 所以调用方一律用 `sort_by`。

use std::cmp::Ordering;
use std::sync::OnceLock;

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale_core::locale;

fn collator() -> &'static CollatorBorrowed<'static> {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    COLLATOR.get_or_init(|| {
        let mut preferences = CollatorPreferences::from(&locale!("en"));
        preferences.case_first = Some(CollationCaseFirst::False);
        preferences.numeric_ordering = Some(CollationNumericOrdering::False);
        Collator::try_new(preferences, CollatorOptions::default())
            .expect("the baked en collator is always constructible")
    })
}

/// `left.localeCompare(right)`。
pub fn compare_locale(left: &str, right: &str) -> Ordering {
    collator().compare(left, right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_sort_before_letters_and_case_is_tertiary() {
        assert_eq!(compare_locale("alpha", "beta"), Ordering::Less);
        assert_eq!(compare_locale("alpha-10", "alpha-2"), Ordering::Less);
        assert_eq!(compare_locale("alpha", "Alpha"), Ordering::Less);
    }
}
