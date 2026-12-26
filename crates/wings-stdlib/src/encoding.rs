use crate::Runtime;

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const HEX: &[u8; 16] = b"0123456789abcdef";

fn sextet(byte: u8) -> Option<u8> {
    Some(match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    })
}

fn unhex(input: &[u8]) -> Option<u8> {
    let high = char::from(*input.first()?).to_digit(16)?;
    let low = char::from(*input.get(1)?).to_digit(16)?;
    Some((high * 16 + low) as u8)
}

fn decode_group(input: &[u8], emit: &mut impl FnMut(&[u8])) -> Option<()> {
    let &[first, second, third, fourth] = input.get(..4)? else {
        return None;
    };
    let first = sextet(first)?;
    let second = sextet(second)?;
    let head = first << 2 | second >> 4;
    if third == b'=' {
        if input.len() != 4 || fourth != b'=' || second & 15 != 0 {
            return None;
        }
        emit(&[head]);
    } else {
        let third = sextet(third)?;
        let middle = second << 4 | third >> 2;
        if fourth == b'=' {
            if input.len() != 4 || third & 3 != 0 {
                return None;
            }
            emit(&[head, middle]);
        } else {
            emit(&[head, middle, third << 6 | sextet(fourth)?]);
        }
    }
    Some(())
}

pub const fn exact_encoded_len(function: Runtime, input_len: usize) -> Option<usize> {
    match function {
        Runtime::Hex => input_len.checked_mul(2),
        Runtime::Base64 => {
            let Some(padded) = input_len.checked_add(2) else {
                return None;
            };
            (padded / 3).checked_mul(4)
        }
        _ => None,
    }
}

pub fn chunk(function: Runtime, mut input: &[u8], mut emit: impl FnMut(&[u8])) -> Option<usize> {
    let initial = input.len();
    for _ in 0..64 {
        let Some(&byte) = input.first() else { break };
        let consumed = match function {
            Runtime::Hex => {
                emit(&[HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]]);
                1
            }
            Runtime::Url => {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    emit(&[byte]);
                } else {
                    emit(&[
                        b'%',
                        HEX[usize::from(byte >> 4)].to_ascii_uppercase(),
                        HEX[usize::from(byte & 15)].to_ascii_uppercase(),
                    ]);
                }
                1
            }
            Runtime::FromUrl if byte != b'%' => {
                emit(&[byte]);
                1
            }
            Runtime::FromUrl | Runtime::FromHex => {
                let skip = usize::from(function == Runtime::FromUrl);
                emit(&[unhex(&input[skip..])?]);
                skip + 2
            }
            Runtime::Base64 => {
                let second = input.get(1).copied().unwrap_or(0);
                let third = input.get(2).copied().unwrap_or(0);
                emit(&[
                    BASE64[usize::from(byte >> 2)],
                    BASE64[usize::from((byte & 3) << 4 | second >> 4)],
                    if input.len() > 1 {
                        BASE64[usize::from((second & 15) << 2 | third >> 6)]
                    } else {
                        b'='
                    },
                    if input.len() > 2 {
                        BASE64[usize::from(third & 63)]
                    } else {
                        b'='
                    },
                ]);
                input.len().min(3)
            }
            Runtime::FromBase64 => {
                decode_group(input, &mut emit)?;
                4
            }
            _ => return None,
        };
        input = input.get(consumed..)?;
    }
    Some(initial - input.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Runtime::*;

    fn transform(function: Runtime, mut input: &[u8]) -> Option<Vec<u8>> {
        let mut output = Vec::new();
        while !input.is_empty() {
            let used = chunk(function, input, |bytes| output.extend_from_slice(bytes))?;
            assert!((1..=256).contains(&used));
            input = &input[used..];
        }
        Some(output)
    }

    #[test]
    fn canonical_encodings_and_malformed_tails() {
        for (raw, encoded) in [
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(
                transform(Base64, raw.as_bytes()).unwrap(),
                encoded.as_bytes()
            );
        }
        for invalid in [
            "A", "AA", "Zm8", "====", "AA=A", "AB==", "AAB=", "AA==AAAA", "_w==", "Zm9v\n",
        ] {
            assert_eq!(transform(FromBase64, invalid.as_bytes()), None, "{invalid}");
        }
        assert_eq!(transform(Url, b"a /+~").unwrap(), b"a%20%2F%2B~");
        assert_eq!(transform(FromUrl, b"+%2f").unwrap(), b"+/");
        for (function, input) in [
            (FromUrl, "%"),
            (FromUrl, "%1"),
            (FromUrl, "%xx"),
            (FromHex, "AAf"),
            (FromHex, "zz"),
        ] {
            assert_eq!(transform(function, input.as_bytes()), None);
        }
    }

    #[test]
    fn every_byte_and_chunk_boundary_round_trip() {
        let data: Vec<u8> = (0..=255).collect();
        for (encode, decode) in [(Hex, FromHex), (Base64, FromBase64), (Url, FromUrl)] {
            for end in 0..=data.len() {
                let text = transform(encode, &data[..end]).unwrap();
                if let Some(exact) = exact_encoded_len(encode, end) {
                    assert_eq!(exact, text.len());
                } else {
                    assert_eq!(encode, Url);
                }
                assert_eq!(exact_encoded_len(decode, text.len()), None);
                assert_eq!(transform(decode, &text).unwrap(), data[..end]);
            }
        }
    }
}
