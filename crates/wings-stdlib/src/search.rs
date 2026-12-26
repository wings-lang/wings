const STEP_BUDGET: usize = 256;

#[derive(Debug, PartialEq, Eq)]
pub enum Scan {
    Found(usize),
    Pending,
    Done,
}

#[derive(Clone, Copy, Debug)]
struct MaxSuffix {
    ms: usize,
    cur: usize,
    offset: usize,
    period: usize,
}

impl MaxSuffix {
    fn new() -> Self {
        Self {
            ms: 0,
            cur: 1,
            offset: 0,
            period: 1,
        }
    }

    fn step(
        &mut self,
        pattern: &[u8],
        reverse: bool,
        remaining: &mut usize,
        comparisons: &mut usize,
    ) -> bool {
        let len = pattern.len();
        while *remaining > 0 && self.cur + self.offset < len {
            let a = pattern[self.cur + self.offset];
            let b = pattern[self.ms + self.offset];
            *remaining -= 1;
            *comparisons += 1;
            let less = if reverse { a > b } else { a < b };
            if less {
                self.cur += self.offset + 1;
                self.offset = 0;
                self.period = self.cur - self.ms;
            } else if a == b {
                if self.offset + 1 != self.period {
                    self.offset += 1;
                } else {
                    self.cur += self.period;
                    self.offset = 0;
                }
            } else {
                self.ms = self.cur;
                self.cur = self.ms + 1;
                self.offset = 0;
                self.period = 1;
            }
        }
        self.cur + self.offset >= len
    }
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Init,
    SingleByte {
        needle: u8,
        pos: usize,
    },
    Short {
        pos: usize,
        false_positives: u8,
    },
    MaxSuffixNormal(MaxSuffix),
    MaxSuffixReverse {
        first: (usize, usize),
        state: MaxSuffix,
    },
    VerifyPeriod {
        crit_pos: usize,
        period: usize,
        index: usize,
    },
    ScanRight {
        crit_pos: usize,
        period: usize,
        is_periodic: bool,
        pos: usize,
        memory: usize,
        index: usize,
    },
    ScanLeft {
        crit_pos: usize,
        period: usize,
        is_periodic: bool,
        pos: usize,
        memory: usize,
        index: usize,
    },
    Done,
}

#[derive(Debug)]
pub struct Matches {
    phase: Phase,
    start_pos: usize,
    comparisons: usize,
}

impl Default for Matches {
    fn default() -> Self {
        Self {
            phase: Phase::Init,
            start_pos: 0,
            comparisons: 0,
        }
    }
}

impl Matches {
    #[cfg(test)]
    pub(crate) fn comparisons(&self) -> usize {
        self.comparisons
    }

    #[cfg(test)]
    fn two_way() -> Self {
        Self {
            phase: Phase::MaxSuffixNormal(MaxSuffix::new()),
            start_pos: 0,
            comparisons: 0,
        }
    }

    pub fn advance(&mut self, source: &[u8], pattern: &[u8]) -> Scan {
        if pattern.is_empty() || pattern.len() > source.len() {
            self.phase = Phase::Done;
            return Scan::Done;
        }
        let m = pattern.len();
        let n = source.len();
        let mut remaining = STEP_BUDGET;

        loop {
            match self.phase {
                Phase::Done => return Scan::Done,
                Phase::Init => {
                    if m == 1 {
                        self.phase = Phase::SingleByte {
                            needle: pattern[0],
                            pos: 0,
                        };
                    } else if m <= 32 {
                        self.phase = Phase::Short {
                            pos: 0,
                            false_positives: 0,
                        };
                    } else {
                        self.phase = Phase::MaxSuffixNormal(MaxSuffix::new());
                    }
                }
                Phase::SingleByte { needle, mut pos } => {
                    if pos >= n {
                        self.phase = Phase::Done;
                        return Scan::Done;
                    }
                    let scan_end = (pos + remaining).min(n);
                    if let Some(rel) = source[pos..scan_end].iter().position(|&b| b == needle) {
                        let found = pos + rel;
                        self.comparisons += rel + 1;
                        let next_pos = found + 1;
                        self.phase = if next_pos >= n {
                            Phase::Done
                        } else {
                            Phase::SingleByte {
                                needle,
                                pos: next_pos,
                            }
                        };
                        return Scan::Found(found);
                    }
                    self.comparisons += scan_end - pos;
                    pos = scan_end;
                    if pos >= n {
                        self.phase = Phase::Done;
                        return Scan::Done;
                    }
                    self.phase = Phase::SingleByte { needle, pos };
                    return Scan::Pending;
                }
                Phase::Short {
                    mut pos,
                    mut false_positives,
                } => {
                    let last_start = n - m;
                    let first = pattern[0];
                    let last = pattern[m - 1];
                    let middle = &pattern[1..m - 1];
                    while remaining >= m && pos <= last_start {
                        let scan_budget = remaining - (m - 1);
                        let scan_end = (pos + scan_budget).min(last_start + 1);
                        let Some(rel) = source[pos..scan_end].iter().position(|&b| b == first)
                        else {
                            let scanned = scan_end - pos;
                            remaining -= scanned;
                            self.comparisons += scanned;
                            pos = scan_end;
                            continue;
                        };
                        let cand = pos + rel;
                        let scanned = rel + 1;
                        remaining -= scanned + 1;
                        self.comparisons += scanned + 1;
                        if source[cand + m - 1] == last {
                            let mid_match =
                                middle.is_empty() || &source[cand + 1..cand + m - 1] == middle;
                            remaining -= middle.len();
                            self.comparisons += middle.len();
                            if mid_match {
                                let next_pos = cand + m;
                                self.phase = if next_pos > last_start {
                                    Phase::Done
                                } else {
                                    Phase::Short {
                                        pos: next_pos,
                                        false_positives,
                                    }
                                };
                                return Scan::Found(cand);
                            }
                        }
                        pos = cand + 1;
                        false_positives = false_positives.saturating_add(1);
                        if m > 2 && false_positives >= 32 && pos <= last_start {
                            self.start_pos = pos;
                            self.phase = Phase::MaxSuffixNormal(MaxSuffix::new());
                            break;
                        }
                    }
                    if matches!(self.phase, Phase::MaxSuffixNormal(_)) {
                        continue;
                    }
                    if pos > last_start {
                        self.phase = Phase::Done;
                        return Scan::Done;
                    }
                    self.phase = Phase::Short {
                        pos,
                        false_positives,
                    };
                    return Scan::Pending;
                }
                Phase::MaxSuffixNormal(mut state) => {
                    if state.step(pattern, false, &mut remaining, &mut self.comparisons) {
                        self.phase = Phase::MaxSuffixReverse {
                            first: (state.ms, state.period),
                            state: MaxSuffix::new(),
                        };
                    } else {
                        self.phase = Phase::MaxSuffixNormal(state);
                        return Scan::Pending;
                    }
                }
                Phase::MaxSuffixReverse { first, mut state } => {
                    if state.step(pattern, true, &mut remaining, &mut self.comparisons) {
                        let (crit_pos, period) = if first.0 >= state.ms {
                            first
                        } else {
                            (state.ms, state.period)
                        };
                        if crit_pos == 0 {
                            self.phase = Phase::ScanRight {
                                crit_pos: 0,
                                period,
                                is_periodic: true,
                                pos: self.start_pos,
                                memory: 0,
                                index: 0,
                            };
                        } else if period + crit_pos > m {
                            let fallback_period = crit_pos.max(m - crit_pos) + 1;
                            self.phase = Phase::ScanRight {
                                crit_pos,
                                period: fallback_period,
                                is_periodic: false,
                                pos: self.start_pos,
                                memory: 0,
                                index: crit_pos,
                            };
                        } else {
                            self.phase = Phase::VerifyPeriod {
                                crit_pos,
                                period,
                                index: 0,
                            };
                        }
                    } else {
                        self.phase = Phase::MaxSuffixReverse { first, state };
                        return Scan::Pending;
                    }
                }
                Phase::VerifyPeriod {
                    crit_pos,
                    period,
                    mut index,
                } => {
                    let mut matched = true;
                    while remaining > 0 && index < crit_pos {
                        remaining -= 1;
                        self.comparisons += 1;
                        if pattern[index] != pattern[period + index] {
                            matched = false;
                            break;
                        }
                        index += 1;
                    }
                    if !matched {
                        let fallback_period = crit_pos.max(m - crit_pos) + 1;
                        self.phase = Phase::ScanRight {
                            crit_pos,
                            period: fallback_period,
                            is_periodic: false,
                            pos: self.start_pos,
                            memory: 0,
                            index: crit_pos,
                        };
                    } else if index == crit_pos {
                        self.phase = Phase::ScanRight {
                            crit_pos,
                            period,
                            is_periodic: true,
                            pos: self.start_pos,
                            memory: 0,
                            index: crit_pos,
                        };
                    } else {
                        self.phase = Phase::VerifyPeriod {
                            crit_pos,
                            period,
                            index,
                        };
                        return Scan::Pending;
                    }
                }
                Phase::ScanRight {
                    crit_pos,
                    period,
                    is_periodic,
                    mut pos,
                    mut memory,
                    mut index,
                } => {
                    if pos + m > n {
                        self.phase = Phase::Done;
                        return Scan::Done;
                    }
                    while remaining > 0 && index < m {
                        remaining -= 1;
                        self.comparisons += 1;
                        if source[pos + index] == pattern[index] {
                            index += 1;
                        } else {
                            pos += index - crit_pos + 1;
                            memory = 0;
                            index = crit_pos;
                            if pos + m > n {
                                self.phase = Phase::Done;
                                return Scan::Done;
                            }
                        }
                    }
                    if index == m {
                        self.phase = Phase::ScanLeft {
                            crit_pos,
                            period,
                            is_periodic,
                            pos,
                            memory,
                            index: crit_pos,
                        };
                    } else {
                        self.phase = Phase::ScanRight {
                            crit_pos,
                            period,
                            is_periodic,
                            pos,
                            memory,
                            index,
                        };
                        return Scan::Pending;
                    }
                }
                Phase::ScanLeft {
                    crit_pos,
                    period,
                    is_periodic,
                    mut pos,
                    mut memory,
                    mut index,
                } => {
                    let mut mismatched = false;
                    while remaining > 0 && index > memory {
                        remaining -= 1;
                        self.comparisons += 1;
                        if source[pos + index - 1] == pattern[index - 1] {
                            index -= 1;
                        } else {
                            pos += period;
                            memory = if is_periodic { m - period } else { 0 };
                            mismatched = true;
                            break;
                        }
                    }
                    if mismatched {
                        if pos + m > n {
                            self.phase = Phase::Done;
                            return Scan::Done;
                        }
                        self.phase = Phase::ScanRight {
                            crit_pos,
                            period,
                            is_periodic,
                            pos,
                            memory,
                            index: crit_pos.max(memory),
                        };
                    } else if index <= memory {
                        let found = pos;
                        let next_pos = pos + m;
                        if next_pos + m > n {
                            self.phase = Phase::Done;
                        } else {
                            self.phase = Phase::ScanRight {
                                crit_pos,
                                period,
                                is_periodic,
                                pos: next_pos,
                                memory: 0,
                                index: crit_pos,
                            };
                        }
                        return Scan::Found(found);
                    } else {
                        self.phase = Phase::ScanLeft {
                            crit_pos,
                            period,
                            is_periodic,
                            pos,
                            memory,
                            index,
                        };
                        return Scan::Pending;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_all(source: &[u8], pattern: &[u8]) -> (Vec<usize>, usize, usize) {
        let mut search = Matches::default();
        let mut found = Vec::new();
        let mut yields = 0;
        loop {
            match search.advance(source, pattern) {
                Scan::Pending => yields += 1,
                Scan::Found(index) => found.push(index),
                Scan::Done => break,
            }
        }
        (found, search.comparisons(), yields)
    }

    #[test]
    fn streaming_search_agrees_with_non_overlapping_matches() {
        for (source, pattern) in [
            ("abababa".to_owned(), "aba".to_owned()),
            ("aaaaaa".to_owned(), "aa".to_owned()),
            ("a".repeat(511) + "b", "a".repeat(256) + "b"),
            ("a".repeat(512) + "c", "a".repeat(256) + "b"),
            ("é".repeat(400) + "!", "é".repeat(129)),
            ("abc".to_owned(), "abcd".to_owned()),
            ("abc".to_owned(), "a".to_owned()),
            ("abc".to_owned(), "c".to_owned()),
            ("ababa".repeat(100), "ababa".to_owned()),
            ("ba".repeat(200) + "b", "ba".repeat(65) + "b"),
            ("ab".repeat(300), "aba".to_owned()),
            (
                "x".repeat(300) + "y" + &"x".repeat(300) + "y",
                "x".repeat(150) + "y",
            ),
        ] {
            let (found, _, _) = collect_all(source.as_bytes(), pattern.as_bytes());
            assert_eq!(
                found,
                source
                    .match_indices(&pattern)
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>(),
                "mismatch for source len {}, pattern len {}",
                source.len(),
                pattern.len()
            );
        }
    }

    #[test]
    fn pathological_prefixes_scale_linearly_and_yield_during_preprocessing() {
        let mut prev_comparisons = None;
        for scale in [1024usize, 2048, 4096, 8192] {
            let pattern = format!("{}b", "a".repeat(scale / 2));
            let source = format!("{}b", "a".repeat(scale * 2));
            let (found, comparisons, yields) = collect_all(source.as_bytes(), pattern.as_bytes());
            assert_eq!(found, vec![source.len() - pattern.len()]);
            assert!(yields > 0, "expected resumable yields for scale {scale}");
            assert!(
                comparisons <= 3 * source.len() + 6 * pattern.len(),
                "non-linear comparisons {comparisons} for n={}, m={}",
                source.len(),
                pattern.len()
            );
            if let Some(prev) = prev_comparisons {
                assert!(
                    comparisons <= prev * 2 + 32,
                    "comparisons did not scale linearly: prev={prev}, cur={comparisons}"
                );
            }
            prev_comparisons = Some(comparisons);
        }

        // Pure miss with long repeating prefix.
        let mut prev_miss = None;
        for scale in [1024usize, 2048, 4096, 8192] {
            let pattern = format!("{}b", "a".repeat(scale / 2));
            let source = "a".repeat(scale * 2);
            let (found, comparisons, yields) = collect_all(source.as_bytes(), pattern.as_bytes());
            assert!(found.is_empty());
            assert!(yields > 0);
            if let Some(prev) = prev_miss {
                assert!(
                    comparisons <= prev * 2 + 32,
                    "miss comparisons did not scale linearly: prev={prev}, cur={comparisons}"
                );
            }
            prev_miss = Some(comparisons);
        }

        // Preprocessing itself must yield when pattern > STEP_BUDGET.
        let long_pattern = "a".repeat(1024) + "b";
        let long_source = "a".repeat(1024) + "b";
        let mut search = Matches::default();
        assert_eq!(
            search.advance(long_source.as_bytes(), long_pattern.as_bytes()),
            Scan::Pending
        );
    }

    fn collect_with(mut search: Matches, source: &[u8], pattern: &[u8]) -> (Vec<usize>, usize) {
        let mut found = Vec::new();
        let mut yields = 0;
        let limit = source.len() * 4 + pattern.len() * 4 + 32;
        for _ in 0..limit {
            let before = search.comparisons();
            let result = search.advance(source, pattern);
            let spent = search.comparisons() - before;
            assert!(
                spent <= STEP_BUDGET,
                "spent {spent} comparisons on {result:?}"
            );
            match result {
                Scan::Pending => yields += 1,
                Scan::Found(index) => found.push(index),
                Scan::Done => return (found, yields),
            }
        }
        panic!(
            "search stalled for source={:?}, pattern={:?}",
            String::from_utf8_lossy(source),
            String::from_utf8_lossy(pattern)
        );
    }

    #[test]
    fn short_search_respects_step_budget_at_candidate_boundaries() {
        for len in (2..=32).rev() {
            let pattern = vec![b'a'; len];
            let last_fit = STEP_BUDGET - len;
            for start in [STEP_BUDGET - 1, last_fit, last_fit + 1] {
                let mut source = vec![b'x'; start];
                source.extend_from_slice(&pattern);
                let (found, yields) = collect_with(Matches::default(), &source, &pattern);
                assert_eq!(found, vec![start]);
                assert_eq!(yields, usize::from(start > last_fit));

                for offset in [len - 1, len / 2] {
                    source[start + offset] = b'x';
                    let (found, _) = collect_with(Matches::default(), &source, &pattern);
                    assert!(found.is_empty());
                    source[start + offset] = b'a';
                }
            }
        }
    }

    #[test]
    fn periodic_two_way_never_stalls_and_exhaustive_binary_alphabet_matches() {
        let (found, _) = collect_with(Matches::two_way(), b"bbabab", b"abab");
        assert_eq!(found, vec![2]);
        let (found, _) = collect_with(Matches::default(), b"bbabab", b"abab");
        assert_eq!(found, vec![2]);

        for n in 1..=8usize {
            for s_bits in 0..(1usize << n) {
                let source: String = (0..n)
                    .map(|i| if (s_bits >> i) & 1 == 0 { 'a' } else { 'b' })
                    .collect();
                for m in 1..=n.min(6) {
                    for p_bits in 0..(1usize << m) {
                        let pattern: String = (0..m)
                            .map(|i| if (p_bits >> i) & 1 == 0 { 'a' } else { 'b' })
                            .collect();
                        let expected: Vec<usize> =
                            source.match_indices(&pattern).map(|(idx, _)| idx).collect();
                        let (fast_found, _) =
                            collect_with(Matches::default(), source.as_bytes(), pattern.as_bytes());
                        assert_eq!(fast_found, expected, "fast: {source:?} / {pattern:?}");
                        let (tw_found, _) =
                            collect_with(Matches::two_way(), source.as_bytes(), pattern.as_bytes());
                        assert_eq!(tw_found, expected, "two_way: {source:?} / {pattern:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn single_byte_and_short_fallback_yield_and_match_accurately() {
        let hay = format!(
            "{}x{}x{}",
            "a".repeat(300),
            "b".repeat(300),
            "c".repeat(300)
        );
        let (found, yields) = collect_with(Matches::default(), hay.as_bytes(), b"x");
        assert_eq!(found, vec![300, 601]);
        assert!(yields >= 2);

        // Trigger Short -> Two-Way fallback via >= 32 false positives on m > 2.
        let source = format!("{}ab{}ab", "a".repeat(120), "a".repeat(120));
        let pattern = "aaaaaab";
        let expected: Vec<usize> = source.match_indices(pattern).map(|(idx, _)| idx).collect();
        let (found, _) = collect_with(Matches::default(), source.as_bytes(), pattern.as_bytes());
        assert_eq!(found, expected);
    }
}
