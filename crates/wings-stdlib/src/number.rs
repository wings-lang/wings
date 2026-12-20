use crate::Runtime;

pub const MAX_NUMBER_BYTES: usize = 1024;

pub fn parse_integer(bytes: &[u8]) -> Option<i64> {
    if bytes.len() > MAX_NUMBER_BYTES {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

pub fn parse_float(bytes: &[u8]) -> Option<f64> {
    if bytes.len() > MAX_NUMBER_BYTES {
        return None;
    }
    let number: f64 = std::str::from_utf8(bytes).ok()?.parse().ok()?;
    number.is_finite().then_some(number)
}

pub fn integer(function: Runtime, [value, first, second]: [i64; 3]) -> Option<i64> {
    match function {
        Runtime::IntAbs => value.checked_abs(),
        Runtime::IntMin => Some(value.min(first)),
        Runtime::IntMax => Some(value.max(first)),
        Runtime::IntClamp if first <= second => Some(value.clamp(first, second)),
        _ => None,
    }
}

pub fn float(function: Runtime, [value, first, second]: [f64; 3]) -> Option<f64> {
    if !value.is_finite() {
        return None;
    }
    match function {
        Runtime::FloatAbs => Some(value.abs()),
        Runtime::FloatMin if first.is_finite() => Some(if first < value { first } else { value }),
        Runtime::FloatMax if first.is_finite() => Some(if first > value { first } else { value }),
        Runtime::FloatClamp if first.is_finite() && second.is_finite() && first <= second => {
            Some(value.clamp(first, second))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_decimal_parsing() {
        for text in ["", " 0", "0 ", "2_3", "--1", "0x10", "NaN", "inf", "1e999"] {
            assert_eq!(parse_integer(text.as_bytes()), None);
            assert_eq!(parse_float(text.as_bytes()), None);
        }
        for value in [i64::MIN, i64::MAX, 0] {
            assert_eq!(parse_integer(value.to_string().as_bytes()), Some(value));
        }
        for value in [f64::MAX, f64::MIN_POSITIVE, -0.0, f64::from_bits(1)] {
            assert_eq!(
                parse_float(value.to_string().as_bytes()).map(f64::to_bits),
                Some(value.to_bits())
            );
        }
        assert_eq!(parse_integer(b"9223372036854775808"), None);
        assert_eq!(parse_integer(b"+42"), Some(42));
        assert_eq!(parse_float(b"-2.5E-1"), Some(-0.25));
        assert_eq!(parse_integer(&[b'0'; MAX_NUMBER_BYTES]), Some(0));
        assert_eq!(parse_float(&[b'0'; MAX_NUMBER_BYTES + 1]), None);
    }

    #[test]
    fn invalid_bounds_overflow_and_nonfinite_values_fail() {
        assert_eq!(integer(Runtime::IntAbs, [i64::MIN, 0, 0]), None);
        assert_eq!(integer(Runtime::IntClamp, [5, 2, 1]), None);
        assert_eq!(integer(Runtime::IntClamp, [5, 2, 2]), Some(2));
        assert_eq!(float(Runtime::FloatClamp, [5.0, 2.0, 1.0]), None);
        assert_eq!(
            float(Runtime::FloatMin, [-0.0, 0.0, 0.0]).map(f64::to_bits),
            Some((-0.0f64).to_bits())
        );
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(float(Runtime::FloatAbs, [value, 0.0, 0.0]), None);
            assert_eq!(float(Runtime::FloatMax, [1.0, value, 0.0]), None);
            assert_eq!(float(Runtime::FloatClamp, [1.0, 1.0, value]), None);
        }
    }
}
