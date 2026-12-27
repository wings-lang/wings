pub(super) mod assigned;
mod coalesce;
pub(super) mod conditions;
mod match_expand;
pub(super) mod match_ops;
mod propagate;

use super::*;
use crate::lower::values::list::DirectListIndex;
use assigned::collect_pattern_bindings;
use match_ops::expand_or_with_bindings;

impl Lowerer<'_> {
    pub(super) fn resolve_binding_at_depth(&self, key: &str, min_shadow_depth: usize) -> Register {
        for scope in self.shadow_scopes.iter().skip(min_shadow_depth) {
            if let Some(Some(reg)) = scope.get(key) {
                return *reg;
            }
        }
        self.bindings[key]
    }

    pub(super) fn build_current_state(&mut self) -> Result<Register, String> {
        match &self.state_layout {
            StateLayout::None => self.push(ValueType::Unit, Operation::Constant(0)),
            StateLayout::Fixed(reg) => Ok(*reg),
            StateLayout::Single(name) => Ok(self.resolve_binding_at_depth(name, 0)),
            StateLayout::Multi {
                schema,
                fields,
                initial_regs,
                raw_state,
            } => {
                let schema = *schema;
                let raw_state = *raw_state;
                let current_regs: Vec<Register> = fields
                    .iter()
                    .map(|name| self.resolve_binding_at_depth(name, 0))
                    .collect();
                if current_regs == *initial_regs {
                    Ok(raw_state)
                } else {
                    self.push(
                        ValueType::RecordRef(schema),
                        Operation::RecordNew {
                            schema,
                            arguments: current_regs,
                        },
                    )
                }
            }
        }
    }

    pub(super) fn block(&mut self, block: &Block) -> Result<Register, String> {
        let previous_offset = self.current_offset;
        self.current_offset = Some(block.span.start);
        let result = self.lower_block_slice(&block.statements, block.tail.as_deref());
        self.current_offset = previous_offset;
        result
    }

    pub(super) fn lower_block_slice(
        &mut self,
        statements: &[Statement],
        tail: Option<&Expr>,
    ) -> Result<Register, String> {
        self.shadow_scopes.push(BTreeMap::new());
        let outcome = self.statements_with_tail(statements, tail);
        self.pop_shadow_scope();
        outcome
    }

    pub(super) fn unit_block(&mut self, block: &Block) -> Result<(), String> {
        let _ = self.block(block)?;
        Ok(())
    }

    pub(super) fn collect_loop_jump_values(
        &self,
        label: Option<&Name>,
    ) -> Result<(usize, Vec<Register>), String> {
        let depth = match label {
            Some(name) => self
                .loop_stack
                .iter()
                .rev()
                .position(|ctx| ctx.label.as_deref() == Some(name.text.as_str()))
                .ok_or_else(|| format!("unknown loop label '{}'", name.text))?,
            None => 0,
        };
        let ctx = self
            .loop_stack
            .len()
            .checked_sub(depth + 1)
            .and_then(|index| self.loop_stack.get(index))
            .ok_or("break/continue outside loop")?;
        if let Some(dummy) = ctx.empty_dummy {
            return Ok((depth, vec![dummy]));
        }
        Ok((
            depth,
            ctx.carried_keys
                .iter()
                .map(|k| self.resolve_binding_at_depth(k, ctx.shadow_depth))
                .collect(),
        ))
    }

    pub(super) fn lower_let_else(
        &mut self,
        pattern: &MatchPattern,
        value: &Expr,
        guards: &[(Option<MatchPattern>, Expr)],
        else_branch: &Block,
        rest_statements: &[Statement],
        tail: Option<&Expr>,
    ) -> Result<Register, String> {
        let mut mutated = BTreeSet::new();
        let mut shadowed = BTreeSet::new();
        collect_pattern_bindings(pattern, &mut shadowed);
        for (guard_pat, guard_expr) in guards {
            collect_assigned_expr(guard_expr, &shadowed, &mut mutated);
            if let Some(guard_pat) = guard_pat {
                collect_pattern_bindings(guard_pat, &mut shadowed);
            }
        }
        let rest_block = Block {
            statements: rest_statements.to_vec(),
            tail: tail.cloned().map(Box::new),
            span: else_branch.span,
        };
        collect_assigned_block(&rest_block, &mut shadowed, &mut mutated);
        collect_assigned_block(else_branch, &mut BTreeSet::new(), &mut mutated);
        let mutated_keys: Vec<String> = mutated
            .into_iter()
            .filter(|k| self.bindings.contains_key(k))
            .collect();
        let branches =
            conditions::Branches::new(self, &rest_block, Some(else_branch), &mutated_keys, None);
        if let MatchPattern::Binding(name) = pattern {
            match self.eval_or_probe_int_list_index(value)? {
                DirectListIndex::Int { found, item } => {
                    return branches.direct_int_binding(self, found, item, name, guards);
                }
                DirectListIndex::Value(val_reg) => {
                    let expanded = expand_or_with_bindings(pattern);
                    return branches.patterns(self, val_reg, &expanded, guards);
                }
            }
        }
        let val_reg = self.expression(value)?;
        let expanded = expand_or_with_bindings(pattern);
        branches.patterns(self, val_reg, &expanded, guards)
    }

    pub(super) fn lower_loop_with<FCond, FBody>(
        &mut self,
        label: Option<&Name>,
        carried_keys: &[String],
        mut emit_cond: FCond,
        mut emit_body: FBody,
    ) -> Result<(), String>
    where
        FCond: FnMut(&mut Self) -> Result<Register, String>,
        FBody: FnMut(&mut Self) -> Result<(), String>,
    {
        let outer = self.bindings.clone();
        let shadow_depth = self.shadow_scopes.len();
        if carried_keys.is_empty() {
            let dummy = self.push(ValueType::Unit, Operation::Constant(0))?;
            let header = self.push(ValueType::Unit, Operation::Loop(vec![dummy]))?;
            let cond = emit_cond(self)?;
            self.push(ValueType::Unit, Operation::While(cond, vec![header]))?;
            self.loop_stack.push(LoopContext {
                carried_keys: Vec::new(),
                empty_dummy: Some(header),
                shadow_depth,
                label: label.map(|name| name.text.clone()),
            });
            let body_res = emit_body(self);
            self.loop_stack.pop();
            body_res?;
            self.push(ValueType::Unit, Operation::EndLoop(vec![header]))?;
            self.bindings = outer;
            return Ok(());
        }

        let initials: Vec<Register> = carried_keys.iter().map(|k| self.bindings[k]).collect();
        let initial_functions: Vec<Option<String>> = initials
            .iter()
            .map(|reg| self.function_bindings.get(reg).cloned())
            .collect();
        let phi_types: Vec<ValueType> = initials
            .iter()
            .map(|&reg| self.instructions[reg].ty)
            .collect();
        let header = self.push(phi_types[0], Operation::Loop(initials))?;
        for (idx, &ty) in phi_types.iter().enumerate().skip(1) {
            self.push(ty, Operation::PhiValue(idx))?;
        }
        for (idx, key) in carried_keys.iter().enumerate() {
            self.bindings.insert(key.clone(), header + idx);
            if let Some(signature) = &initial_functions[idx] {
                self.function_bindings
                    .insert(header + idx, signature.clone());
            }
        }

        let cond = emit_cond(self)?;
        let exit_vals: Vec<Register> = carried_keys.iter().map(|k| self.bindings[k]).collect();
        self.push(ValueType::Unit, Operation::While(cond, exit_vals))?;
        self.loop_stack.push(LoopContext {
            carried_keys: carried_keys.to_vec(),
            empty_dummy: None,
            shadow_depth,
            label: label.map(|name| name.text.clone()),
        });
        let body_res = emit_body(self);
        self.loop_stack.pop();
        body_res?;

        let next_vals: Vec<Register> = carried_keys.iter().map(|k| self.bindings[k]).collect();
        let next_functions: Vec<Option<String>> = next_vals
            .iter()
            .map(|reg| self.function_bindings.get(reg).cloned())
            .collect();
        let after = self.push(phi_types[0], Operation::EndLoop(next_vals))?;
        for (idx, &ty) in phi_types.iter().enumerate().skip(1) {
            self.push(ty, Operation::PhiValue(idx))?;
        }
        self.bindings = outer;
        for (idx, key) in carried_keys.iter().enumerate() {
            self.bindings.insert(key.clone(), after + idx);
            if let (Some(initial), Some(next)) = (&initial_functions[idx], &next_functions[idx])
                && initial == next
            {
                self.function_bindings.insert(after + idx, initial.clone());
            }
        }
        Ok(())
    }
}
