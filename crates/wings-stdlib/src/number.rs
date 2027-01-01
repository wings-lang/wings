use crate::Runtime;

pub const MAX_NUMBER_BYTES: usize = 1024;

pub fn parse_integer(bytes: &[u8]) -> Option<i64> {
    parse_radix(bytes, 10)
}

pub fn parse_radix(bytes: &[u8], radix: i64) -> Option<i64> {
    if bytes.len() > MAX_NUMBER_BYTES || !(2..=36).contains(&radix) {
        return None;
    }
    i64::from_str_radix(std::str::from_utf8(bytes).ok()?, radix as u32).ok()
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
        Runtime::IntCheckedAdd => value.checked_add(first),
        Runtime::IntCheckedMul => value.checked_mul(first),
        _ => None,
    }
}

pub fn float(function: Runtime, [value, first, second]: [f64; 3]) -> Option<f64> {
    if !value.is_finite() {
        return None;
    }
    match function {
        Runtime::FloatAbs => Some(value.abs()),
        Runtime::FloatFloor => Some(value.floor()),
        Runtime::FloatCeil => Some(value.ceil()),
        Runtime::FloatRound => Some(value.round()),
        Runtime::FloatSqrt if value >= 0.0 => Some(value.sqrt()),
        Runtime::FloatMin if first.is_finite() => Some(if first < value { first } else { value }),
        Runtime::FloatMax if first.is_finite() => Some(if first > value { first } else { value }),
        Runtime::FloatClamp if first.is_finite() && second.is_finite() && first <= second => {
            Some(value.clamp(first, second))
        }
        _ => None,
    }
}

struct SliceWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl core::fmt::Write for SliceWriter<'_> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let end = self.len + text.len();
        if end > self.buf.len() {
            return Err(core::fmt::Error);
        }
        self.buf[self.len..end].copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// Renders a finite-or-special f64 the way users expect a decimal number:
/// fixed-point for exponents in [-4, 15] with a mandatory `.0` suffix on
/// integral values so they cannot be mistaken for integers, and the shortest
/// scientific form (`{:e}`) outside that range. NaN and infinities use the
/// lowercase spellings `nan`/`inf`/`-inf`.
pub fn format_f64(value: f64, out: &mut [u8; 40]) -> &[u8] {
    if value.is_nan() {
        out[..3].copy_from_slice(b"nan");
        return &out[..3];
    }
    if value.is_infinite() {
        let (text, len) = if value.is_sign_negative() {
            (b"-inf".as_slice(), 4)
        } else {
            (b"inf".as_slice(), 3)
        };
        out[..len].copy_from_slice(text);
        return &out[..len];
    }
    let mut writer = SliceWriter { buf: out, len: 0 };
    if core::fmt::write(&mut writer, format_args!("{value:e}")).is_err() {
        return &out[..0];
    }
    let sci_len = writer.len;
    let exponent: i32 = core::str::from_utf8(&out[..sci_len])
        .ok()
        .and_then(|text| text.rsplit_once('e'))
        .and_then(|(_, exp)| exp.parse().ok())
        .unwrap_or(0);
    let mut len = sci_len;
    if (-4..16).contains(&exponent) {
        let mut writer = SliceWriter { buf: out, len: 0 };
        if core::fmt::write(&mut writer, format_args!("{value}")).is_ok() {
            len = writer.len;
        }
    }
    let integral = !out[..len].iter().any(|ch| matches!(ch, b'.' | b'e' | b'E'));
    let len = if integral && len + 2 <= out.len() {
        out[len] = b'.';
        out[len + 1] = b'0';
        len + 2
    } else {
        len
    };
    &out[..len]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radix_and_checked_arithmetic_handle_boundaries() {
        assert_eq!(parse_radix(b"-8000000000000000", 16), Some(i64::MIN));
        assert_eq!(parse_radix(b"8000000000000000", 16), None);
        assert_eq!(parse_radix(b"+Zz", 36), Some(1295));
        assert_eq!(parse_radix(b"101", 2), Some(5));
        for radix in [i64::MIN, -1, 0, 1, 37, (1 << 32) + 2, i64::MAX] {
            assert_eq!(parse_radix(b"1", radix), None);
        }
        for invalid in ["", "+", " 1", "0xff", "1_2", "ff ", "１２"] {
            assert_eq!(parse_radix(invalid.as_bytes(), 16), None);
        }
        assert_eq!(parse_radix(&[b'0'; MAX_NUMBER_BYTES], 2), Some(0));
        assert_eq!(parse_radix(&[b'0'; MAX_NUMBER_BYTES + 1], 2), None);
        assert_eq!(integer(Runtime::IntCheckedAdd, [i64::MAX, 1, 0]), None);
        assert_eq!(integer(Runtime::IntCheckedAdd, [i64::MIN, -1, 0]), None);
        assert_eq!(integer(Runtime::IntCheckedMul, [i64::MIN, -1, 0]), None);
        assert_eq!(integer(Runtime::IntCheckedMul, [i64::MIN, 0, 0]), Some(0));
    }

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
            assert_eq!(float(Runtime::FloatFloor, [value, 0.0, 0.0]), None);
            assert_eq!(float(Runtime::FloatCeil, [value, 0.0, 0.0]), None);
            assert_eq!(float(Runtime::FloatRound, [value, 0.0, 0.0]), None);
            assert_eq!(float(Runtime::FloatSqrt, [value, 0.0, 0.0]), None);
            assert_eq!(float(Runtime::FloatMax, [1.0, value, 0.0]), None);
            assert_eq!(float(Runtime::FloatClamp, [1.0, 1.0, value]), None);
        }
        assert_eq!(float(Runtime::FloatFloor, [2.7, 0.0, 0.0]), Some(2.0));
        assert_eq!(float(Runtime::FloatFloor, [-2.3, 0.0, 0.0]), Some(-3.0));
        assert_eq!(float(Runtime::FloatCeil, [2.1, 0.0, 0.0]), Some(3.0));
        assert_eq!(float(Runtime::FloatCeil, [-2.7, 0.0, 0.0]), Some(-2.0));
        assert_eq!(float(Runtime::FloatRound, [2.5, 0.0, 0.0]), Some(3.0));
        assert_eq!(float(Runtime::FloatRound, [-2.5, 0.0, 0.0]), Some(-3.0));
        assert_eq!(float(Runtime::FloatSqrt, [9.0, 0.0, 0.0]), Some(3.0));
        assert_eq!(float(Runtime::FloatSqrt, [0.0, 0.0, 0.0]), Some(0.0));
        assert_eq!(float(Runtime::FloatSqrt, [-1.0, 0.0, 0.0]), None);
    }
}
