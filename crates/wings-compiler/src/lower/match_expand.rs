use super::assigned::collect_pattern_bindings;
use super::*;

pub(super) fn pattern_has_bindings(pattern: &MatchPattern) -> bool {
    let mut set = BTreeSet::new();
    collect_pattern_bindings(pattern, &mut set);
    !set.is_empty()
}

pub(super) fn expand_or_with_bindings(pattern: &MatchPattern) -> Vec<MatchPattern> {
    match pattern {
        MatchPattern::Or { patterns, .. } if pattern_has_bindings(pattern) => {
            patterns.iter().flat_map(expand_or_with_bindings).collect()
        }
        MatchPattern::ConsList { head, tail, span } => {
            let heads = expand_or_with_bindings(head);
            let tails = expand_or_with_bindings(tail);
            if heads.len() == 1 && tails.len() == 1 {
                return vec![pattern.clone()];
            }
            let mut out = Vec::with_capacity(heads.len() * tails.len());
            for h in &heads {
                for t in &tails {
                    out.push(MatchPattern::ConsList {
                        head: Box::new(h.clone()),
                        tail: Box::new(t.clone()),
                        span: *span,
                    });
                }
            }
            out
        }
        MatchPattern::EnumVariant {
            enum_name,
            variant,
            args,
            span,
        } => match args {
            wings_syntax::ast::EnumPatternArgs::Unit => vec![pattern.clone()],
            wings_syntax::ast::EnumPatternArgs::Tuple(subpats) => {
                let expanded_subs: Vec<Vec<MatchPattern>> =
                    subpats.iter().map(expand_or_with_bindings).collect();
                if expanded_subs.iter().all(|v| v.len() == 1) {
                    return vec![pattern.clone()];
                }
                let mut combos: Vec<Vec<MatchPattern>> = vec![Vec::new()];
                for sub_alts in expanded_subs {
                    let mut next = Vec::new();
                    for prefix in &combos {
                        for alt in &sub_alts {
                            let mut row = prefix.clone();
                            row.push(alt.clone());
                            next.push(row);
                        }
                    }
                    combos = next;
                }
                combos
                    .into_iter()
                    .map(|tuple_pats| MatchPattern::EnumVariant {
                        enum_name: enum_name.clone(),
                        variant: variant.clone(),
                        args: wings_syntax::ast::EnumPatternArgs::Tuple(tuple_pats),
                        span: *span,
                    })
                    .collect()
            }
            wings_syntax::ast::EnumPatternArgs::Named(fields) => {
                let expanded_subs: Vec<(&Name, Vec<MatchPattern>)> = fields
                    .iter()
                    .map(|(n, p)| (n, expand_or_with_bindings(p)))
                    .collect();
                if expanded_subs.iter().all(|(_, v)| v.len() == 1) {
                    return vec![pattern.clone()];
                }
                let mut combos: Vec<Vec<(Name, MatchPattern)>> = vec![Vec::new()];
                for (name, sub_alts) in expanded_subs {
                    let mut next = Vec::new();
                    for prefix in &combos {
                        for alt in &sub_alts {
                            let mut row = prefix.clone();
                            row.push((name.clone(), alt.clone()));
                            next.push(row);
                        }
                    }
                    combos = next;
                }
                combos
                    .into_iter()
                    .map(|named_pats| MatchPattern::EnumVariant {
                        enum_name: enum_name.clone(),
                        variant: variant.clone(),
                        args: wings_syntax::ast::EnumPatternArgs::Named(named_pats),
                        span: *span,
                    })
                    .collect()
            }
        },
        _ => vec![pattern.clone()],
    }
}
