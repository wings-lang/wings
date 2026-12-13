use super::*;
use crate::{Reference, Symbol, SymbolKind};

#[derive(Default)]
pub struct EditorIndex {
    pub paths: Vec<PathBuf>,
    pub files: HashMap<PathBuf, ModuleSymbols>,
}

pub struct ModuleSymbols {
    pub source: SourceId,
    pub symbols: Vec<Symbol>,
    pub references: Vec<Reference>,
    pub shorthand_spans: HashSet<(usize, usize)>,
    imported: HashSet<usize>,
}

impl ModuleSymbols {
    pub fn symbol_at(&self, offset: usize) -> Option<&Symbol> {
        let end = self
            .references
            .partition_point(|reference| reference.span.start <= offset);
        if let Some(reference) = self.references[..end].last() {
            if reference.span.contains(offset) {
                return self.symbols.get(reference.symbol);
            }
        }
        self.symbols
            .iter()
            .find(|symbol| symbol.source == self.source && symbol.span.contains(offset))
    }

    pub fn visible_symbols(&self, offset: usize) -> impl Iterator<Item = &Symbol> {
        self.symbols
            .iter()
            .enumerate()
            .filter_map(move |(index, symbol)| {
                let visible = if symbol.source == self.source {
                    symbol.kind == SymbolKind::Actor || symbol.scope.contains(offset)
                } else {
                    self.imported.contains(&index)
                };
                visible.then_some(symbol)
            })
    }
}

impl EditorIndex {
    pub(super) fn insert(
        &mut self,
        module: &LoadedModule,
        modules: &HashMap<PathBuf, LoadedModule>,
        analysis: &mut Analysis,
    ) {
        let source = module.source;
        let symbols = std::mem::take(&mut analysis.symbols);
        let mut references = std::mem::take(&mut analysis.references);
        references.retain(|reference| reference.source == source);
        let mut imported = HashSet::new();
        let declarations: HashMap<_, _> = symbols
            .iter()
            .enumerate()
            .filter(|(_, symbol)| symbol.source != source)
            .map(|(index, symbol)| ((symbol.source, symbol.span.start, symbol.span.end), index))
            .collect();
        for (import, target) in module
            .parsed
            .program
            .imports
            .iter()
            .zip(&module.resolved_imports)
        {
            let Some(target) = target.as_ref().and_then(|path| modules.get(path)) else {
                continue;
            };
            for item in &import.items {
                let Some((_, true, span)) = target.exports.get(&item.text) else {
                    continue;
                };
                if let Some(&symbol) = declarations.get(&(target.source, span.start, span.end)) {
                    imported.insert(symbol);
                    references.push(Reference {
                        source,
                        span: item.span,
                        symbol,
                    });
                }
            }
        }
        references.sort_by_key(|reference| (reference.span.start, reference.span.end));
        references.dedup_by_key(|reference| (reference.span, reference.symbol));
        self.files.insert(
            module.path.clone(),
            ModuleSymbols {
                source,
                symbols,
                references,
                imported,
                shorthand_spans: std::mem::take(&mut analysis.shorthand_spans),
            },
        );
    }
}
