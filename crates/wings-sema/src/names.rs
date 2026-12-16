pub fn is_pascal_case(text: &str) -> bool {
    text.as_bytes().first().is_some_and(u8::is_ascii_uppercase) && !text.contains('_')
}

pub fn is_snake_case(text: &str) -> bool {
    !text.chars().any(|ch| ch.is_ascii_uppercase())
}
