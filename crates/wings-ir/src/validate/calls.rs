use super::*;

impl Program {
    pub(super) fn validate_call_signatures(
        &self,
        function: &Function,
    ) -> Result<Vec<usize>, String> {
        let mut callees = Vec::new();
        for instruction in &function.instructions {
            if let Operation::Call {
                function: target,
                arguments,
            } = &instruction.operation
            {
                let procedure = self
                    .functions
                    .get(*target)
                    .ok_or("unknown managed function call")?;
                if instruction.ty != procedure.result
                    || arguments.len() != procedure.parameters.len()
                    || arguments
                        .iter()
                        .zip(&procedure.parameters)
                        .any(|(register, (_, ty))| function.instructions[*register].ty != *ty)
                {
                    return Err("managed function call signature mismatch".into());
                }
                callees.push(*target);
            }
        }
        Ok(callees)
    }

    pub(super) fn validate_entry_calls(
        &self,
        function: &Function,
        acyclic_paths: &[(usize, usize)],
    ) -> Result<(), String> {
        let callees = self.validate_call_signatures(function)?;
        let mut child_roots = 0usize;
        for target in callees {
            child_roots = child_roots.max(acyclic_paths[target].1);
        }
        if function.root_plan().capacity + child_roots > MAX_SHADOW_ROOTS {
            return Err("managed call path exceeds 64 shadow roots".into());
        }
        Ok(())
    }
}

pub(super) fn compute_static_call_paths(
    edges: &[Vec<usize>],
    own_roots: &[usize],
) -> Vec<(usize, usize)> {
    let unit_weights = vec![1usize; edges.len()];
    let depths = wings_analysis::calls::acyclic_chain_costs(edges, &unit_weights);
    let roots = wings_analysis::calls::acyclic_chain_costs(edges, own_roots);
    depths.into_iter().zip(roots).collect()
}
