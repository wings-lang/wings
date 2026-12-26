use super::*;
use crate::{Reference, Symbol, SymbolKind};

#[derive(Default)]
pub struct EditorIndex {
    pub paths: Vec<PathBuf>,
    pub files: HashMap<PathBuf, ModuleSymbols>,
}

pub struct ModuleSymbols {
    pub builtins: HashMap<Span, &'static wings_stdlib::Builtin>,
    pub source: SourceId,
    pub symbols: Vec<Symbol>,
    pub references: Vec<Reference>,
    pub shorthand_spans: HashSet<(usize, usize)>,
    pub handler_effects: Vec<crate::HandlerEffectSummary>,
    imported: HashSet<usize>,
    names: DisplayNames,
}

impl ModuleSymbols {
    pub fn receiver_kind(&self, offset: usize) -> Option<wings_stdlib::Kind> {
        self.symbol_at(offset)
            .and_then(|symbol| crate::builtins::receiver_kind(&symbol.ty))
    }

    pub fn type_detail(&self, symbol: &Symbol) -> String {
        self.names.render(symbol.ty.to_string())
    }

    pub fn symbol_at(&self, offset: usize) -> Option<&Symbol> {
        let end = self
            .references
            .partition_point(|reference| reference.span.start <= offset);
        if let Some(reference) = self.references[..end].last()
            && reference.span.contains(offset)
        {
            return self.symbols.get(reference.symbol);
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
                    matches!(symbol.kind, SymbolKind::Actor | SymbolKind::Service)
                        || symbol.scope.contains(offset)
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
        state: &LoaderState<'_>,
        analysis: &mut Analysis,
        names: DisplayNames,
    ) {
        let source = module.source;
        let mut symbols = std::mem::take(&mut analysis.symbols);
        let mut references = std::mem::take(&mut analysis.references);
        references.retain(|reference| reference.source == source);
        let mut imported = HashSet::new();
        let mut templates = HashSet::new();
        let template_start = symbols.len();
        for binding in module.bindings.values() {
            let ExportKind::Template(index) = binding.id.kind else {
                continue;
            };
            if !templates.insert(binding.id) {
                continue;
            }
            let owner = state.owner(binding.id.source);
            let (name, _, kind) = &owner.generics.declarations[index];
            symbols.push(Symbol {
                source: owner.source,
                span: name.span,
                name: binding.internal.clone(),
                scope: Span::new(0, owner.text.len()),
                kind: match kind {
                    wings_syntax::TokenKind::Fn => SymbolKind::Function,
                    wings_syntax::TokenKind::Enum => SymbolKind::Enum,
                    _ => SymbolKind::Struct,
                },
                ty: crate::Type::Unknown,
            });
        }
        symbols[template_start..].sort_by_key(|symbol| (symbol.source.0, symbol.span.start));
        let declarations: HashMap<_, _> = symbols
            .iter()
            .enumerate()
            .filter(|(_, symbol)| symbol.source != source && symbol.kind != SymbolKind::Parameter)
            .map(|(index, symbol)| ((symbol.source, symbol.name.clone()), index))
            .collect();
        let mut aliases = HashMap::new();
        let mut alias_symbols = HashMap::new();
        let mut imports = Vec::new();
        for (import, target) in module
            .parsed
            .program
            .imports
            .iter()
            .zip(&module.resolved_imports)
        {
            let Some(target) = target.as_ref().and_then(|path| state.modules.get(path)) else {
                continue;
            };
            for item in &import.items {
                let Some(binding) = target
                    .bindings
                    .get(&item.name.text)
                    .filter(|binding| binding.public)
                else {
                    continue;
                };
                let Some(&original) =
                    declarations.get(&(binding.id.source, binding.internal.clone()))
                else {
                    continue;
                };
                let mut alias_symbol = |name: &str, owner: SourceId, span: Span| {
                    *alias_symbols
                        .entry((owner, span.start, span.end))
                        .or_insert_with(|| {
                            let index = symbols.len();
                            symbols.push(Symbol {
                                source: owner,
                                span,
                                name: name.to_owned(),
                                scope: Span::new(0, state.owner(owner).text.len()),
                                ..symbols[original].clone()
                            });
                            index
                        })
                };
                let (owner, span) = binding.symbol;
                let symbol = if owner == binding.id.source {
                    original
                } else {
                    alias_symbol(&item.name.text, owner, span)
                };
                imports.push(Reference {
                    source,
                    span: item.name.span,
                    symbol,
                });
                let local = item.alias.as_ref().map_or(symbol, |alias| {
                    alias_symbol(&alias.text, source, alias.span)
                });
                if local != original {
                    aliases.insert((original, item.binding().text.as_str()), local);
                }
                imported.insert(local);
            }
        }
        for reference in &mut references {
            if symbols[reference.symbol].name.contains("$gx")
                && let Some(text) = module.text.get(reference.span.start..reference.span.end)
                && let Some(end) = text.find(['<', ':'])
            {
                reference.span.end = reference.span.start + end;
            }
            if let Some(text) = module.text.get(reference.span.start..reference.span.end) {
                if let Some(binding) = module.bindings.get(text)
                    && matches!(binding.id.kind, ExportKind::Template(_))
                    && symbols[reference.symbol].name.contains("$gx")
                    && let Some(original) =
                        declarations.get(&(binding.id.source, binding.internal.clone()))
                {
                    reference.symbol = *original;
                }
                if let Some(&index) = aliases.get(&(reference.symbol, text)) {
                    reference.symbol = index;
                }
            }
        }
        references.extend(imports);
        for symbol in &mut symbols {
            if let Some((name, suffix)) = symbol.name.split_once('$') {
                symbol.name = match suffix.split_once("::") {
                    Some((_, member)) => format!("{name}::{member}"),
                    None => state
                        .owner(symbol.source)
                        .text
                        .get(symbol.span.start..symbol.span.end)
                        .unwrap_or(name)
                        .to_owned(),
                };
            }
        }
        references.sort_by_key(|reference| (reference.span.start, reference.span.end));
        references.dedup_by_key(|reference| (reference.span, reference.symbol));
        let has_unresolved_imports = module.resolved_imports.iter().any(|imp| imp.is_none());
        let handler_effects: Vec<_> = crate::summarize_analysis(analysis, has_unresolved_imports)
            .into_iter()
            .filter(|summary| summary.source == source)
            .collect();
        self.files.insert(
            module.path.clone(),
            ModuleSymbols {
                builtins: analysis
                    .builtin_calls
                    .iter()
                    .filter_map(|(&(file, span), &entry)| (file == source).then_some((span, entry)))
                    .collect(),
                source,
                symbols,
                references,
                imported,
                names,
                shorthand_spans: std::mem::take(&mut analysis.shorthand_spans),
                handler_effects,
            },
        );
    }
}

pub(super) struct DisplayNames(HashMap<String, String>);

impl DisplayNames {
    pub(super) fn new(module: &LoadedModule) -> Self {
        let mut names = HashMap::new();
        let mut bindings: Vec<_> = module
            .bindings
            .iter()
            .filter(|(_, binding)| binding.internal.contains('$'))
            .collect();
        bindings.sort_by_key(|(_, binding)| binding.span.start);
        for (local, binding) in bindings {
            names
                .entry(binding.internal.clone())
                .or_insert_with(|| local.clone());
        }
        Self(names)
    }

    pub(super) fn render(&self, text: String) -> String {
        if !text.contains('$') {
            return text;
        }
        let mut output = String::with_capacity(text.len());
        let mut cursor = 0;
        for (offset, separator) in
            text.match_indices(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '$'))
        {
            output.push_str(self.spelling(&text[cursor..offset]));
            output.push_str(separator);
            cursor = offset + separator.len();
        }
        output.push_str(self.spelling(&text[cursor..]));
        output
    }

    fn spelling<'name>(&'name self, token: &'name str) -> &'name str {
        if let Some((name, suffix)) = token.split_once('$')
            && suffix.len() == 16
            && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return self.0.get(token).map_or(name, String::as_str);
        }
        token
    }
}
