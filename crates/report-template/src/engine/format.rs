//! Number formatting that reads the same as the reports the console built
//! in JavaScript, so the built-in templates keep their units and rounding.

/// A number as JavaScript's `String(number)` writes it for the values
/// reports show: whole numbers without a fraction, others in their
/// shortest round-trip form.
pub fn js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    format!("{value}")
}

/// JavaScript's `Number.prototype.toFixed`: rounds the exact binary value
/// and, on a tie, picks the larger magnitude.
pub fn js_to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() {
        return js_number(value);
    }
    let negative = value < 0.0;
    // Enough extra digits that only exact ties reach the tie branch.
    let exact = format!("{:.*}", digits + 40, value.abs());
    let (int_part, frac_part) = exact.split_once('.').unwrap_or((exact.as_str(), ""));
    let kept = &frac_part[..digits];
    let rest = &frac_part[digits..];
    let round_up = rest.as_bytes().first().is_some_and(|digit| *digit >= b'5');
    let mut number: Vec<u8> = format!("{int_part}{kept}").into_bytes();
    if round_up {
        let mut index = number.len();
        loop {
            if index == 0 {
                number.insert(0, b'1');
                break;
            }
            index -= 1;
            if number[index] == b'9' {
                number[index] = b'0';
            } else {
                number[index] += 1;
                break;
            }
        }
    }
    let number = String::from_utf8(number).expect("digits are ASCII");
    let split = number.len() - digits;
    let (int_digits, frac_digits) = number.split_at(split);
    let body = if digits == 0 {
        int_digits.to_owned()
    } else {
        format!("{int_digits}.{frac_digits}")
    };
    let is_zero = body.bytes().all(|byte| byte == b'0' || byte == b'.');
    if negative && !is_zero {
        format!("-{body}")
    } else {
        body
    }
}

/// JavaScript's `Number(text)` for the strings KubeEye reports: blank text
/// is zero, anything that is not a number is `None`.
pub fn js_parse_number(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    match trimmed {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    if trimmed.eq_ignore_ascii_case("nan") || trimmed.eq_ignore_ascii_case("inf") {
        return None;
    }
    trimmed.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_numbers_as_javascript() {
        assert_eq!(js_number(37.0), "37");
        assert_eq!(js_number(0.53), "0.53");
        assert_eq!(js_number(-2.5), "-2.5");
        assert_eq!(js_number(0.1 + 0.2), "0.30000000000000004");
    }

    #[test]
    fn rounds_as_to_fixed() {
        assert_eq!(js_to_fixed(53.214, 2), "53.21");
        assert_eq!(js_to_fixed(0.125, 2), "0.13");
        assert_eq!(js_to_fixed(1.005, 2), "1.00");
        assert_eq!(js_to_fixed(99.999, 2), "100.00");
        assert_eq!(js_to_fixed(-0.001, 2), "0.00");
        assert_eq!(js_to_fixed(-1.5, 0), "-2");
        assert_eq!(js_to_fixed(2.0, 3), "2.000");
    }

    #[test]
    fn parses_numbers_as_javascript() {
        assert_eq!(js_parse_number(" 0.5 "), Some(0.5));
        assert_eq!(js_parse_number(""), Some(0.0));
        assert_eq!(js_parse_number("abc"), None);
        assert_eq!(js_parse_number("1e3"), Some(1000.0));
    }
}
