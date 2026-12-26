#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    Lower,
    Upper,
}

pub fn inspect_case_chunk(case: Case, chunk: &str) -> (usize, usize, bool) {
    if chunk.is_ascii() {
        let changed = match case {
            Case::Lower => chunk.bytes().any(|b| b.is_ascii_uppercase()),
            Case::Upper => chunk.bytes().any(|b| b.is_ascii_lowercase()),
        };
        return (chunk.len(), chunk.len(), changed);
    }
    let mut bytes = 0usize;
    let mut scalars = 0usize;
    let mut changed = false;
    for character in chunk.chars() {
        match case {
            Case::Lower => {
                for (count, ch) in character.to_lowercase().enumerate() {
                    if count > 0 || ch != character {
                        changed = true;
                    }
                    bytes += ch.len_utf8();
                    scalars += 1;
                }
            }
            Case::Upper => {
                for (count, ch) in character.to_uppercase().enumerate() {
                    if count > 0 || ch != character {
                        changed = true;
                    }
                    bytes += ch.len_utf8();
                    scalars += 1;
                }
            }
        }
    }
    (bytes, scalars, changed)
}

pub fn measure_case_chunk(case: Case, chunk: &str) -> (usize, usize) {
    let (bytes, scalars, _) = inspect_case_chunk(case, chunk);
    (bytes, scalars)
}

pub fn write_case_chunk(case: Case, chunk: &str, mut emit: impl FnMut(&[u8])) {
    if chunk.is_ascii() {
        let mut buf = [0u8; 256];
        for part in chunk.as_bytes().chunks(buf.len()) {
            match case {
                Case::Lower => {
                    for (dst, &src) in buf.iter_mut().zip(part) {
                        *dst = src.to_ascii_lowercase();
                    }
                }
                Case::Upper => {
                    for (dst, &src) in buf.iter_mut().zip(part) {
                        *dst = src.to_ascii_uppercase();
                    }
                }
            }
            emit(&buf[..part.len()]);
        }
        return;
    }
    let mut encoded = [0u8; 4];
    for character in chunk.chars() {
        match case {
            Case::Lower => {
                for mapped in character.to_lowercase() {
                    emit(mapped.encode_utf8(&mut encoded).as_bytes());
                }
            }
            Case::Upper => {
                for mapped in character.to_uppercase() {
                    emit(mapped.encode_utf8(&mut encoded).as_bytes());
                }
            }
        }
    }
}

pub fn convert_case(case: Case, input: &str, max_bytes: usize) -> Option<String> {
    let (bytes, _) = measure_case_chunk(case, input);
    if bytes > max_bytes {
        return None;
    }
    let mut output = Vec::with_capacity(bytes);
    write_case_chunk(case, input, |part| output.extend_from_slice(part));
    String::from_utf8(output).ok()
}

#[derive(Default)]
pub struct Trim {
    start: Option<(usize, usize)>,
    end: usize,
    position: usize,
    scalars: usize,
    kept: usize,
}

impl Trim {
    pub fn push(&mut self, chunk: &str) {
        for character in chunk.chars() {
            let next = self.position + character.len_utf8();
            if !character.is_whitespace() {
                self.start.get_or_insert((self.position, self.scalars));
                self.end = next;
                self.kept = self.scalars + 1;
            }
            self.scalars += 1;
            self.position = next;
        }
    }

    pub fn finish(&self) -> (std::ops::Range<usize>, usize) {
        let (start, skipped) = self.start.unwrap_or_default();
        (start..self.end, self.kept - skipped)
    }

    pub fn finish_start(&self) -> (std::ops::Range<usize>, usize) {
        let (start, skipped) = self.start.unwrap_or((self.position, self.scalars));
        (start..self.position, self.scalars - skipped)
    }

    pub fn finish_end(&self) -> (std::ops::Range<usize>, usize) {
        (0..self.end, self.kept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_ranges_survive_every_utf8_chunk_boundary() {
        for input in [
            "",
            " \t\r\n",
            "\u{3000}abc\n",
            " \u{e9} \u{2603} \u{a0}",
            "abc",
        ] {
            for split in (0..=input.len()).filter(|index| input.is_char_boundary(*index)) {
                let mut scan = Trim::default();
                scan.push(&input[..split]);
                scan.push(&input[split..]);
                for ((range, scalars), expected) in [
                    (scan.finish(), input.trim()),
                    (scan.finish_start(), input.trim_start()),
                    (scan.finish_end(), input.trim_end()),
                ] {
                    assert_eq!(&input[range], expected);
                    assert_eq!(scalars, expected.chars().count());
                }
            }
        }
    }

    #[test]
    fn case_conversion_is_scalar_and_chunk_invariant() {
        assert_eq!(
            convert_case(Case::Lower, "ΟΣ", 65536).as_deref(),
            Some("οσ")
        );
        assert_eq!(
            convert_case(Case::Lower, "İ", 65536).as_deref(),
            Some("i\u{307}")
        );
        assert_eq!(convert_case(Case::Upper, "ß", 65536).as_deref(), Some("SS"));
        assert_eq!(convert_case(Case::Lower, &"İ".repeat(32768), 65536), None);
        assert_eq!(convert_case(Case::Upper, &"ΐ".repeat(16385), 65536), None);
        let text = format!("{}ΟΣİß{}", "a".repeat(255), "b".repeat(255));
        for case in [Case::Lower, Case::Upper] {
            let expected = convert_case(case, &text, 65536).unwrap();
            let mut out = Vec::new();
            let mut total_bytes = 0;
            let mut total_scalars = 0;
            let mut offset = 0;
            while offset < text.len() {
                let mut end = (offset + 256).min(text.len());
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                let chunk = &text[offset..end];
                let (b, s) = measure_case_chunk(case, chunk);
                total_bytes += b;
                total_scalars += s;
                write_case_chunk(case, chunk, |part| out.extend_from_slice(part));
                offset = end;
            }
            assert_eq!(total_bytes, expected.len());
            assert_eq!(total_scalars, expected.chars().count());
            assert_eq!(String::from_utf8(out).unwrap(), expected);
        }
    }

    #[test]
    fn ascii_case_fast_path_tracks_changes_and_handles_large_chunks() {
        assert_eq!(
            inspect_case_chunk(Case::Lower, "content-type"),
            (12, 12, false)
        );
        assert_eq!(
            inspect_case_chunk(Case::Lower, "Content-Type"),
            (12, 12, true)
        );
        assert_eq!(inspect_case_chunk(Case::Upper, "HTTP/1.1"), (8, 8, false));
        assert_eq!(inspect_case_chunk(Case::Upper, "http/1.1"), (8, 8, true));
        assert_eq!(inspect_case_chunk(Case::Lower, "οσ"), (4, 2, false));
        assert_eq!(inspect_case_chunk(Case::Lower, "ΟΣ"), (4, 2, true));
        assert_eq!(inspect_case_chunk(Case::Upper, "ß"), (2, 2, true));

        let large = "AbCdEf0123".repeat(60);
        let mut lower = Vec::new();
        write_case_chunk(Case::Lower, &large, |part| lower.extend_from_slice(part));
        assert_eq!(
            String::from_utf8(lower).unwrap(),
            large.to_ascii_lowercase()
        );

        let mut upper = Vec::new();
        write_case_chunk(Case::Upper, &large, |part| upper.extend_from_slice(part));
        assert_eq!(
            String::from_utf8(upper).unwrap(),
            large.to_ascii_uppercase()
        );
    }
}
