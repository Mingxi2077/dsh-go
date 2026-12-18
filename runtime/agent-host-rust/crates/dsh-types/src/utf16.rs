use std::cmp::Ordering;

pub fn cmp_utf16_code_units(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}
pub fn utf16_code_units_len(s: &str) -> usize {
    s.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn surrogate_order_differs_from_utf8() {
        assert!("😀" > "\u{e000}");
        assert_eq!(cmp_utf16_code_units("😀", "\u{e000}"), Ordering::Less);
        assert_eq!(cmp_utf16_code_units("😃", "😀"), Ordering::Greater);
        assert_eq!(cmp_utf16_code_units("a", "a🌐"), Ordering::Less);
        assert_eq!(cmp_utf16_code_units("蜂", "蜂"), Ordering::Equal);
    }
    #[test]
    fn length_counts_code_units_not_graphemes() {
        for (s, n) in [("", 0), ("Hi蜂", 3), ("👩‍💻", 5), ("e\u{301}", 2), ("🦀", 2)] {
            assert_eq!(utf16_code_units_len(s), n)
        }
    }
}
