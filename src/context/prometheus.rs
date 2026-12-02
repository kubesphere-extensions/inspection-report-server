//! KubeEye stores each Prometheus sample as a string such as
//! `{"instance"="n1", "metricName"="up", "timestamp"="1700000000", "value"="1"}`,
//! every key and value quoted by Go's `%q` (`pkg/inspect/prometheus_inspect.go`).

use std::collections::BTreeMap;

/// Keys and values of a sample string, or `None` when it is not one.
pub fn parse_sample(text: &str) -> Option<BTreeMap<String, String>> {
    let mut chars = text.trim().chars().peekable();
    if chars.next()? != '{' {
        return None;
    }
    let mut pairs = BTreeMap::new();
    loop {
        skip_whitespace(&mut chars);
        match chars.peek()? {
            '}' => {
                chars.next();
                break;
            }
            '"' => {}
            _ => return None,
        }
        let key = parse_go_quoted(&mut chars)?;
        skip_whitespace(&mut chars);
        if chars.next()? != '=' {
            return None;
        }
        skip_whitespace(&mut chars);
        let value = parse_go_quoted(&mut chars)?;
        pairs.insert(key, value);
        skip_whitespace(&mut chars);
        match chars.next()? {
            ',' => continue,
            '}' => break,
            _ => return None,
        }
    }
    skip_whitespace(&mut chars);
    chars.next().is_none().then_some(pairs)
}

fn skip_whitespace(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars.peek().is_some_and(|c| c.is_whitespace()) {
        chars.next();
    }
}

/// A string quoted by Go's `strconv.Quote`.
fn parse_go_quoted(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    if chars.next()? != '"' {
        return None;
    }
    let mut out = String::new();
    let mut bytes: Vec<u8> = Vec::new();
    let flush = |out: &mut String, bytes: &mut Vec<u8>| {
        if !bytes.is_empty() {
            out.push_str(&String::from_utf8_lossy(bytes));
            bytes.clear();
        }
    };
    loop {
        match chars.next()? {
            '"' => {
                flush(&mut out, &mut bytes);
                return Some(out);
            }
            '\\' => {
                let escape = chars.next()?;
                if escape == 'x' {
                    let hex: String = [chars.next()?, chars.next()?].iter().collect();
                    bytes.push(u8::from_str_radix(&hex, 16).ok()?);
                    continue;
                }
                flush(&mut out, &mut bytes);
                let decoded = match escape {
                    'a' => '\u{07}',
                    'b' => '\u{08}',
                    'f' => '\u{0c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'v' => '\u{0b}',
                    '\\' => '\\',
                    '"' => '"',
                    '\'' => '\'',
                    'u' | 'U' => {
                        let len = if escape == 'u' { 4 } else { 8 };
                        let hex: String = (0..len).map(|_| chars.next()).collect::<Option<_>>()?;
                        char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
                    }
                    _ => return None,
                };
                out.push(decoded);
            }
            other => {
                flush(&mut out, &mut bytes);
                out.push(other);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_sample() {
        let sample = parse_sample(
            r#"{"instance"="10.0.0.1:9100", "metricName"="node_load15", "mountpoint"="/var/lib", "timestamp"="1700000000.123", "value"="0.53"}"#,
        )
        .unwrap();
        assert_eq!(sample["instance"], "10.0.0.1:9100");
        assert_eq!(sample["value"], "0.53");
        assert_eq!(sample["mountpoint"], "/var/lib");
    }

    #[test]
    fn decodes_go_escapes() {
        let sample = parse_sample(r#"{"a"="x=\"y\"\n\x41é", "value"="1"}"#).unwrap();
        assert_eq!(sample["a"], "x=\"y\"\nAé");
    }

    #[test]
    fn parses_an_empty_sample() {
        assert!(parse_sample("{}").unwrap().is_empty());
    }

    #[test]
    fn rejects_other_text() {
        assert!(parse_sample("not a sample").is_none());
        assert!(parse_sample(r#"{"a"="1""#).is_none());
        assert!(parse_sample(r#"{"a"="1"} trailing"#).is_none());
    }
}
