use std::collections::HashMap;
use std::path::{Path, PathBuf};

use wings_syntax::{Generics, Parse, parse_module};

const DEFAULT_PARSE_CACHE_ENTRIES: usize = 256;

struct CachedModuleParse {
    hash: u64,
    text: String,
    parsed: Parse,
    generics: Generics,
    last_used: u64,
}

/// Bounded AST parse cache keyed by normalized module path and exact source
/// contents so incremental editor refreshes skip re-lexing and re-parsing
/// unchanged modules.
pub struct ModuleParseCache {
    max_entries: usize,
    tick: u64,
    entries: HashMap<PathBuf, CachedModuleParse>,
    hits: u64,
    misses: u64,
}

impl Default for ModuleParseCache {
    fn default() -> Self {
        Self::new(DEFAULT_PARSE_CACHE_ENTRIES)
    }
}

impl ModuleParseCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            tick: 0,
            entries: HashMap::new(),
            hits: 0,
            misses: 0,
        }
    }

    pub fn parse(&mut self, path: &Path, text: &str) -> (Parse, Generics) {
        let hash = fnv64_source(text.as_bytes());
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(entry) = self.entries.get_mut(path)
            && entry.hash == hash
            && entry.text == text
        {
            entry.last_used = tick;
            self.hits += 1;
            return (entry.parsed.clone(), entry.generics.clone());
        }
        self.misses += 1;
        let (parsed, generics) = parse_module(text);
        if self.max_entries > 0 {
            if !self.entries.contains_key(path)
                && self.entries.len() >= self.max_entries
                && let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
            self.entries.insert(
                path.to_path_buf(),
                CachedModuleParse {
                    hash,
                    text: text.to_owned(),
                    parsed: parsed.clone(),
                    generics: generics.clone(),
                    last_used: tick,
                },
            );
        }
        (parsed, generics)
    }

    pub fn hits(&self) -> u64 {
        self.hits
    }

    pub fn misses(&self) -> u64 {
        self.misses
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn fnv64_source(bytes: &[u8]) -> u64 {
    let mut state = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        state ^= u64::from(byte);
        state = state.wrapping_mul(0x0000_0100_0000_01b3);
    }
    state
}
