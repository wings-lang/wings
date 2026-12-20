#[derive(Default)]
pub struct Trim {
    start: Option<usize>,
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
                self.start.get_or_insert(self.position);
                self.end = next;
                self.kept = self.scalars + 1;
            }
            self.scalars += usize::from(self.start.is_some());
            self.position = next;
        }
    }

    pub fn finish(self) -> (std::ops::Range<usize>, usize) {
        (self.start.unwrap_or(0)..self.end, self.kept)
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
                let (range, scalars) = scan.finish();
                assert_eq!(&input[range], input.trim());
                assert_eq!(scalars, input.trim().chars().count());
            }
        }
    }
}
