//! 单行文本转义：把换行、控制字符与 Unicode 格式或行分隔字符写成可见字面序列。

/// 把文本转成不截断的单行字符串。
///
/// `\n`、`\r`、`\t` 分别写成 `\\n`、`\\r`、`\\t`；其余控制字符（含 C0、DEL 与
/// C1）以及 Cf、Zl、Zp 类别码点写成小写十六进制的 `\u{...}`；普通中英文、数字
/// 与标点原样保留。
pub fn escape_single_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other if other.is_control() || is_format_or_separator(other) => {
                out.push_str(&format!("\\u{{{:x}}}", other as u32));
            }
            other => out.push(other),
        }
    }
    out
}

/// Cf 格式字符、Zl 行分隔与 Zp 段分隔的码点区间；未分配码点（如 `0x2065`）不在其中。
fn is_format_or_separator(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x2028..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

#[cfg(test)]
mod tests {
    use super::escape_single_line;

    #[test]
    fn escapes_newlines_controls_and_format_chars_to_literal_forms() {
        let input = "a\nb\rc\td\x1b[2J\x07\x7f\u{85}\u{9b}\u{9d}\u{ad}\u{200b}\u{2028}\u{2029}\u{202e}\u{feff}中文 ABC";
        let expected = "a\\nb\\rc\\td\\u{1b}[2J\\u{7}\\u{7f}\\u{85}\\u{9b}\\u{9d}\\u{ad}\\u{200b}\\u{2028}\\u{2029}\\u{202e}\\u{feff}中文 ABC";
        assert_eq!(escape_single_line(input), expected);
    }

    #[test]
    fn escapes_every_code_point_in_format_and_separator_ranges() {
        const RANGES: &[(u32, u32)] = &[
            (0x00AD, 0x00AD),
            (0x0600, 0x0605),
            (0x061C, 0x061C),
            (0x06DD, 0x06DD),
            (0x070F, 0x070F),
            (0x0890, 0x0891),
            (0x08E2, 0x08E2),
            (0x180E, 0x180E),
            (0x200B, 0x200F),
            (0x2028, 0x202E),
            (0x2060, 0x2064),
            (0x2066, 0x206F),
            (0xFEFF, 0xFEFF),
            (0xFFF9, 0xFFFB),
            (0x110BD, 0x110BD),
            (0x110CD, 0x110CD),
            (0x13430, 0x1343F),
            (0x1BCA0, 0x1BCA3),
            (0x1D173, 0x1D17A),
            (0xE0001, 0xE0001),
            (0xE0020, 0xE007F),
        ];
        assert_eq!(RANGES.len(), 21);
        let expected_count: u32 = RANGES.iter().map(|(lo, hi)| hi - lo + 1).sum();
        assert_eq!(expected_count, 172, "区间表码点总数不得缩水");

        let mut checked = 0u32;
        for &(lo, hi) in RANGES {
            for cp in lo..=hi {
                let ch = char::from_u32(cp).expect("区间码点都是合法标量");
                assert!(
                    !ch.is_control(),
                    "U+{cp:04X} 不是 Cc 控制字符，单靠 is_control 覆盖不到"
                );
                assert_eq!(
                    escape_single_line(&ch.to_string()),
                    format!("\\u{{{:x}}}", cp),
                    "U+{cp:04X} 必须转义"
                );
                checked += 1;
            }
        }
        assert_eq!(checked, expected_count);
    }

    #[test]
    fn keeps_adjacent_safe_points_gap_and_common_text_unescaped() {
        const SAFE_NEIGHBOURS: &[u32] = &[
            0x00AC, 0x00AE, 0x0606, 0x061B, 0x061D, 0x06DC, 0x06DE, 0x070D, 0x0710, 0x088F, 0x08E1,
            0x08E3, 0x180D, 0x180F, 0x200A, 0x2010, 0x2027, 0x202F, 0x205F, 0x2065, 0x2070,
            0x110BC, 0x110BE, 0x1342F, 0x13440, 0x1BC9F, 0x1D172, 0x1D17B,
        ];
        assert!(SAFE_NEIGHBOURS.len() >= 28);
        for &cp in SAFE_NEIGHBOURS {
            let ch = char::from_u32(cp).expect("相邻安全点都是合法标量");
            assert!(!ch.is_control(), "U+{cp:04X} 不是控制字符");
            assert_eq!(
                escape_single_line(&ch.to_string()),
                ch.to_string(),
                "U+{cp:04X} 不应被转义"
            );
        }

        for plain in [
            "普通中文 abc 123 ,.;:()[]-",
            "label: gpt (sector_size=512)",
            "e\u{0301} 组合音符",
            "🙂 emoji",
        ] {
            assert_eq!(escape_single_line(plain), plain, "{plain}");
        }
    }

    #[test]
    fn does_not_truncate_long_input() {
        let mut input = "字".repeat(3000);
        input.push('\n');
        input.push('\u{202e}');
        let expected = format!("{}\\n\\u{{202e}}", "字".repeat(3000));
        assert_eq!(escape_single_line(&input), expected);
    }
}
