#[derive(Default)]
pub struct Matches {
    position: usize,
    matched: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Scan {
    Found(usize),
    Pending,
    Done,
}

impl Matches {
    pub fn advance(&mut self, source: &[u8], pattern: &[u8]) -> Scan {
        if pattern.is_empty() || self.matched >= pattern.len() {
            return Scan::Done;
        }
        let mut remaining = 256;
        while remaining > 0 && source.len().saturating_sub(self.position) >= pattern.len() {
            let offset = self.position + self.matched;
            let take = remaining.min(pattern.len() - self.matched);
            if source[offset..offset + take] == pattern[self.matched..self.matched + take] {
                self.matched += take;
                if self.matched == pattern.len() {
                    let start = self.position;
                    self.position += self.matched;
                    self.matched = 0;
                    return Scan::Found(start);
                }
                return Scan::Pending;
            }
            self.position += 1;
            self.matched = 0;
            remaining -= take;
        }
        if remaining == 0 {
            Scan::Pending
        } else {
            Scan::Done
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_search_agrees_with_non_overlapping_matches() {
        for (source, pattern) in [
            ("abababa".to_owned(), "aba".to_owned()),
            ("a".repeat(511) + "b", "a".repeat(256) + "b"),
            ("é".repeat(400) + "!", "é".repeat(129)),
            ("abc".to_owned(), "abcd".to_owned()),
        ] {
            let mut search = Matches::default();
            let mut found = Vec::new();
            loop {
                match search.advance(source.as_bytes(), pattern.as_bytes()) {
                    Scan::Pending => continue,
                    Scan::Found(index) => found.push(index),
                    Scan::Done => break,
                }
            }
            assert_eq!(
                found,
                source
                    .match_indices(&pattern)
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>()
            );
        }
    }
}
