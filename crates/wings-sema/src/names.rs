pub fn is_pascal_case(text: &str) -> bool {
    text.as_bytes().first().is_some_and(u8::is_ascii_uppercase) && !text.contains('_')
}

pub fn is_snake_case(text: &str) -> bool {
    !text.chars().any(|ch| ch.is_ascii_uppercase())
}

pub fn is_upper_snake_case(text: &str) -> bool {
    let mut has_upper = false;
    for byte in text.bytes() {
        if byte.is_ascii_uppercase() {
            has_upper = true;
        } else if !(byte.is_ascii_digit() || byte == b'_') {
            return false;
        }
    }
    has_upper
}
