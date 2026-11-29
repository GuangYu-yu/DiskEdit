//! 文本类守卫共用的源码预处理。
//!
//! 只留下代码：注释里的示例、字面量里的单词都不应算作定义或引用。

/// 把注释、字符串与字符字面量替换成空格，换行保持不变。
pub fn code_only(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(end) = comment(bytes, index) {
            blank(&mut out, &bytes[index..end]);
            index = end;
        } else if let Some(end) = literal(bytes, index) {
            blank(&mut out, &bytes[index..end]);
            index = end;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).expect("整段替换为空格后仍应是 UTF-8")
}

fn blank(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend(
        bytes
            .iter()
            .map(|byte| if *byte == b'\n' { b'\n' } else { b' ' }),
    );
}

/// 从 `start` 起的注释结束位置（不含）。
fn comment(bytes: &[u8], start: usize) -> Option<usize> {
    match (bytes[start], bytes.get(start + 1)) {
        (b'/', Some(b'/')) => {
            let mut at = start;
            while at < bytes.len() && bytes[at] != b'\n' {
                at += 1;
            }
            Some(at)
        }
        (b'/', Some(b'*')) => {
            let mut depth = 0usize;
            let mut at = start;
            while at < bytes.len() {
                if bytes[at] == b'/' && bytes.get(at + 1) == Some(&b'*') {
                    depth += 1;
                    at += 2;
                } else if bytes[at] == b'*' && bytes.get(at + 1) == Some(&b'/') {
                    depth -= 1;
                    at += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    at += 1;
                }
            }
            Some(at)
        }
        _ => None,
    }
}

/// 从 `start` 起的字面量结束位置（不含）；不是字面量开头时返回 `None`。
fn literal(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes[start] == b'\'' {
        return char_literal(bytes, start);
    }
    let mut at = start;
    let mut prefixed = false;
    if matches!(bytes[start], b'b' | b'c') && bytes.get(start + 1) == Some(&b'r') {
        at = start + 2;
        prefixed = true;
    } else if bytes[start] == b'r' {
        at = start + 1;
        prefixed = true;
    }
    let mut hashes = 0;
    while bytes.get(at) == Some(&b'#') {
        hashes += 1;
        at += 1;
    }
    if bytes.get(at) != Some(&b'"') {
        return None;
    }
    let mut cursor = at + 1;
    if prefixed || hashes > 0 {
        while cursor < bytes.len() {
            if bytes[cursor] == b'"' && hashes_at(bytes, cursor + 1, hashes) {
                return Some(cursor + 1 + hashes);
            }
            cursor += 1;
        }
        return Some(bytes.len());
    }
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor += 2,
            b'"' => return Some(cursor + 1),
            _ => cursor += 1,
        }
    }
    Some(bytes.len())
}

/// 字符字面量；裸生命周期不算。
fn char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start + 1) == Some(&b'\\') {
        let mut at = start + 2;
        while at < bytes.len() && bytes[at] != b'\'' {
            at += 1;
        }
        return Some((at + 1).min(bytes.len()));
    }
    match (bytes.get(start + 1), bytes.get(start + 2)) {
        (Some(inner), Some(quote)) if *inner != b'\n' && *inner != b'\'' && *quote == b'\'' => {
            Some(start + 3)
        }
        _ => None,
    }
}

fn hashes_at(bytes: &[u8], at: usize, count: usize) -> bool {
    bytes.len() >= at + count && bytes[at..at + count].iter().all(|byte| *byte == b'#')
}
