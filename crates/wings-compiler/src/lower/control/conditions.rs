use crate::lower::control::assigned::collect_pattern_bindings;
use crate::lower::control::match_ops::expand_or_with_bindings;
use crate::lower::values::list::DirectListIndex;
use crate::lower::*;

type Guards = [(Option<MatchPattern>, Expr)];

pub(crate) struct Branches<'ast> {
    success: &'ast Block,
    fallback: Option<&'ast Block>,
    mutated: &'ast [String],
    target: Option<ValueType>,
    depth: usize,
}

impl Lowerer<'_> {
    pub(crate) fn lower_if_let_expr(
        &mut self,
        pattern: &MatchPattern,
        value: &Expr,
        guards: &Guards,
        then_branch: &Block,
        else_branch: &Option<Block>,
        span: Span,
    ) -> Result<Register, String> {
        let target = self.resolve_branch_target_span(span)?;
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
        let branches = Branches::new(self, then_branch, else_branch.as_ref(), &keys, target);
        if let MatchPattern::Binding(name) = pattern {
            match self.eval_or_probe_int_list_index(value)? {
                DirectListIndex::Int { found, item } => {
                    return branches.direct_int_binding(self, found, item, name, guards);
                }
                DirectListIndex::Value(input) => {
                    return branches.patterns(
                        self,
                        input,
                        &expand_or_with_bindings(pattern),
                        guards,
                    );
                }
            }
        }
        let input = self.expression(value)?;
        branches.patterns(self, input, &expand_or_with_bindings(pattern), guards)
    }

    pub(crate) fn lower_conditions_unit<F>(
        &mut self,
        conditions: &Guards,
        mutated: &[String],
        on_match: &F,
    ) -> Result<(), String>
    where
        F: Fn(&mut Self) -> Result<(), String>,
    {
        let depth = self.shadow_scopes.len();
        let _ = self.lower_conditions_step(conditions, mutated, depth, on_match)?;
        Ok(())
    }

    fn lower_conditions_step<F>(
        &mut self,
        conditions: &Guards,
        mutated: &[String],
        depth: usize,
        on_match: &F,
    ) -> Result<Register, String>
    where
        F: Fn(&mut Self) -> Result<(), String>,
    {
        let Some(((pattern, value), rest)) = conditions.split_first() else {
            on_match(self)?;
            let scopes = self.shadow_scopes.split_off(depth);
            for scope in scopes.iter().rev() {
                for (name, previous) in scope {
                    if let Some(val) = previous {
                        self.bindings.insert(name.clone(), *val);
                    } else {
                        self.bindings.remove(name);
                    }
                }
            }
            self.shadow_scopes.extend(scopes);
            return self.push(ValueType::Unit, Operation::Constant(0));
        };
        if let Some(MatchPattern::Binding(name)) = pattern {
            match self.eval_or_probe_int_list_index(value)? {
                DirectListIndex::Int { found, item } => {
                    return self.lower_branch_with(
                        found,
                        mutated,
                        |lower| {
                            let mut saved = BTreeMap::new();
                            if name.text != "_" && !name.text.is_empty() {
                                saved.insert(
                                    name.text.clone(),
                                    lower.bindings.get(&name.text).copied(),
                                );
                                lower.bindings.insert(name.text.clone(), item);
                            }
                            lower.shadow_scopes.push(saved);
                            let res = lower.lower_conditions_step(rest, mutated, depth, on_match);
                            lower.shadow_scopes.pop();
                            res
                        },
                        |lower| {
                            let scopes = lower.shadow_scopes.split_off(depth);
                            for scope in scopes.iter().rev() {
                                for (name, previous) in scope {
                                    if let Some(val) = previous {
                                        lower.bindings.insert(name.clone(), *val);
                                    } else {
                                        lower.bindings.remove(name);
                                    }
                                }
                            }
                            lower.shadow_scopes.extend(scopes);
                            lower.push(ValueType::Unit, Operation::Constant(0))
                        },
                    );
                }
                DirectListIndex::Value(test) => {
                    return self.lower_conditions_patterns(
                        test,
                        &expand_or_with_bindings(pattern.as_ref().unwrap()),
                        rest,
                        mutated,
                        depth,
                        on_match,
                    );
                }
            }
        }
        let test = self.expression(value)?;
        if let Some(pattern) = pattern {
            return self.lower_conditions_patterns(
                test,
                &expand_or_with_bindings(pattern),
                rest,
                mutated,
                depth,
                on_match,
            );
        }
        self.lower_branch_with(
            test,
            mutated,
            |lower| lower.lower_conditions_step(rest, mutated, depth, on_match),
            |lower| {
                let scopes = lower.shadow_scopes.split_off(depth);
                for scope in scopes.iter().rev() {
                    for (name, previous) in scope {
                        if let Some(val) = previous {
                            lower.bindings.insert(name.clone(), *val);
                        } else {
                            lower.bindings.remove(name);
                        }
                    }
                }
                lower.shadow_scopes.extend(scopes);
                lower.push(ValueType::Unit, Operation::Constant(0))
            },
        )
    }

    fn lower_conditions_patterns<F>(
        &mut self,
        value: Register,
        patterns: &[MatchPattern],
        rest: &Guards,
        mutated: &[String],
        depth: usize,
        on_match: &F,
    ) -> Result<Register, String>
    where
        F: Fn(&mut Self) -> Result<(), String>,
    {
        let Some((first, tail)) = patterns.split_first() else {
            let scopes = self.shadow_scopes.split_off(depth);
            for scope in scopes.iter().rev() {
                for (name, previous) in scope {
                    if let Some(val) = previous {
                        self.bindings.insert(name.clone(), *val);
                    } else {
                        self.bindings.remove(name);
                    }
                }
            }
            self.shadow_scopes.extend(scopes);
            return self.push(ValueType::Unit, Operation::Constant(0));
        };
        let matches = self.lower_pattern_test(value, first, true)?;
        self.lower_branch_with(
            matches,
            mutated,
            |lower| {
                let mut saved = Vec::new();
                lower.bind_pattern(value, first, true, &mut saved)?;
                lower.shadow_scopes.push(saved.into_iter().collect());
                let res = lower.lower_conditions_step(rest, mutated, depth, on_match);
                lower.shadow_scopes.pop();
                res
            },
            |lower| lower.lower_conditions_patterns(value, tail, rest, mutated, depth, on_match),
        )
    }
}

impl<'ast> Branches<'ast> {
    pub(crate) fn new(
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
            None if self.fallback.is_none() => lower.coerce_value(result, ValueType::Unit),
            None => Ok(result),
        }
    }

    fn next(&self, lower: &mut Lowerer<'_>, guards: &Guards) -> Result<Register, String> {
        let Some(((pattern, value), rest)) = guards.split_first() else {
            return self.finish(lower, true);
        };
        if let Some(MatchPattern::Binding(name)) = pattern {
            match lower.eval_or_probe_int_list_index(value)? {
                DirectListIndex::Int { found, item } => {
                    return self.direct_int_binding(lower, found, item, name, rest);
                }
                DirectListIndex::Value(test) => {
                    return self.patterns(
                        lower,
                        test,
                        &expand_or_with_bindings(pattern.as_ref().unwrap()),
                        rest,
                    );
                }
            }
        }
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

    pub(crate) fn direct_int_binding(
        &self,
        lower: &mut Lowerer<'_>,
        found: Register,
        item: Register,
        name: &Name,
        guards: &Guards,
    ) -> Result<Register, String> {
        lower.lower_branch_with(
            found,
            self.mutated,
            |lower| {
                let mut saved = BTreeMap::new();
                if name.text != "_" && !name.text.is_empty() {
                    saved.insert(name.text.clone(), lower.bindings.get(&name.text).copied());
                    lower.bindings.insert(name.text.clone(), item);
                }
                lower.shadow_scopes.push(saved);
                let result = self.next(lower, guards);
                lower.shadow_scopes.pop();
                result
            },
            |lower| self.finish(lower, false),
        )
    }

    pub(crate) fn patterns(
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
