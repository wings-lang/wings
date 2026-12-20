use super::assigned::collect_pattern_bindings;
use super::match_ops::expand_or_with_bindings;
use super::*;

type Guards = [(Option<MatchPattern>, Expr)];

pub(super) struct Branches<'ast> {
    success: &'ast Block,
    fallback: Option<&'ast Block>,
    mutated: &'ast [String],
    target: Option<ValueType>,
    depth: usize,
}

impl Lowerer<'_> {
    pub(super) fn lower_if_let_expr(
        &mut self,
        pattern: &MatchPattern,
        value: &Expr,
        guards: &Guards,
        then_branch: &Block,
        else_branch: &Option<Block>,
        span: Span,
    ) -> Result<Register, String> {
        let target = self.resolve_branch_target_span(span)?;
        let input = self.expression(value)?;
        let mut mutated = BTreeSet::new();
        let mut shadowed = BTreeSet::new();
        collect_pattern_bindings(pattern, &mut shadowed);
        for (pattern, guard) in guards {
            collect_assigned_expr(guard, &shadowed, &mut mutated);
            if let Some(pattern) = pattern {
                collect_pattern_bindings(pattern, &mut shadowed);
            }
        }
        collect_assigned_block(then_branch, &mut shadowed, &mut mutated);
        if let Some(block) = else_branch {
            collect_assigned_block(block, &mut BTreeSet::new(), &mut mutated);
        }
        let keys: Vec<_> = mutated
            .into_iter()
            .filter(|key| self.bindings.contains_key(key))
            .collect();
        Branches::new(self, then_branch, else_branch.as_ref(), &keys, target).patterns(
            self,
            input,
            &expand_or_with_bindings(pattern),
            guards,
        )
    }
}

impl<'ast> Branches<'ast> {
    pub(super) fn new(
        lower: &Lowerer<'_>,
        success: &'ast Block,
        fallback: Option<&'ast Block>,
        mutated: &'ast [String],
        target: Option<ValueType>,
    ) -> Self {
        Self {
            success,
            fallback,
            mutated,
            target,
            depth: lower.shadow_scopes.len(),
        }
    }

    fn finish(&self, lower: &mut Lowerer<'_>, matched: bool) -> Result<Register, String> {
        let success = if matched {
            Some(lower.block(self.success)?)
        } else {
            None
        };
        let scopes = lower.shadow_scopes.split_off(self.depth);
        for scope in scopes.iter().rev() {
            for (name, previous) in scope {
                if let Some(value) = previous {
                    lower.bindings.insert(name.clone(), *value);
                } else {
                    lower.bindings.remove(name);
                }
            }
        }
        let result = match (success, self.fallback) {
            (Some(value), _) => value,
            (None, Some(block)) => lower.block(block)?,
            (None, None) => lower.default_value_for(ValueType::Unit)?,
        };
        lower.shadow_scopes.extend(scopes);
        match self.target {
            Some(ty) => lower.coerce_value(result, ty),
            None => Ok(result),
        }
    }

    fn next(&self, lower: &mut Lowerer<'_>, guards: &Guards) -> Result<Register, String> {
        let Some(((pattern, value), rest)) = guards.split_first() else {
            return self.finish(lower, true);
        };
        let test = lower.expression(value)?;
        if let Some(pattern) = pattern {
            return self.patterns(lower, test, &expand_or_with_bindings(pattern), rest);
        }
        lower.lower_branch_with(
            test,
            self.mutated,
            |lower| self.next(lower, rest),
            |lower| self.finish(lower, false),
        )
    }

    pub(super) fn patterns(
        &self,
        lower: &mut Lowerer<'_>,
        value: Register,
        patterns: &[MatchPattern],
        guards: &Guards,
    ) -> Result<Register, String> {
        let Some((first, rest)) = patterns.split_first() else {
            return self.finish(lower, false);
        };
        let matches = lower.lower_pattern_test(value, first, true)?;
        lower.lower_branch_with(
            matches,
            self.mutated,
            |lower| {
                let mut saved = Vec::new();
                lower.bind_pattern(value, first, true, &mut saved)?;
                lower.shadow_scopes.push(saved.into_iter().collect());
                let result = self.next(lower, guards);
                lower.shadow_scopes.pop();
                result
            },
            |lower| self.patterns(lower, value, rest, guards),
        )
    }
}
