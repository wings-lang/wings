use crate::lower::*;

impl Lowerer<'_> {
    pub(crate) fn normal_return(&mut self, reply: Register) -> Result<Register, String> {
        let state = self.build_current_state()?;
        let returned = self.push(ValueType::Unit, Operation::Return { state, reply })?;
        self.diverging.insert(returned);
        Ok(returned)
    }

    pub(crate) fn result_payload(
        &self,
        schema: u16,
        variant: &str,
    ) -> Result<(i64, usize, ValueType), String> {
        let layout = self.enum_layout(&self.schemas.records[usize::from(schema)].name)?;
        let branch = layout
            .variants
            .iter()
            .find(|entry| entry.name == variant)
            .ok_or("invalid Result variant")?;
        let [(_, field, ty)] = branch.fields.as_slice() else {
            return Err("invalid Result layout".into());
        };
        Ok((branch.tag, *field, *ty))
    }

    pub(crate) fn propagate(&mut self, value: Register) -> Result<Register, String> {
        let target = self.return_reply_ty.ok_or("missing propagation target")?;
        if self.opt_inner_type(target).is_some()
            || matches!(target, ValueType::Pid | ValueType::RequestId)
        {
            let present = self.lower_opt_is_present(value)?;
            return self.lower_branch_with(
                present,
                &[],
                |lower| lower.lower_opt_unwrap(value),
                |lower| {
                    let absent = if target == lower.instructions[value].ty {
                        value
                    } else {
                        lower.default_value_for(target)?
                    };
                    lower.normal_return(absent)
                },
            );
        }
        let ValueType::RecordRef(source) = self.instructions[value].ty else {
            return Err("expected a Result operand".into());
        };
        let ValueType::RecordRef(destination) = target else {
            return Err("expected a Result return type".into());
        };
        let (ok_tag, field, success) = self.result_payload(source, "Ok")?;
        let tag = self.push(ValueType::Int, Operation::RecordField { value, field: 0 })?;
        let ok = self.push(ValueType::Int, Operation::Constant(ok_tag))?;
        let present = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, tag, ok),
        )?;
        self.lower_branch_with(
            present,
            &[],
            |lower| lower.push(success, Operation::RecordField { value, field }),
            |lower| {
                if source == destination {
                    return lower.normal_return(value);
                }
                let (_, field, failure) = lower.result_payload(source, "Err")?;
                let (_, slot, _) = lower.result_payload(destination, "Err")?;
                let error = lower.push(failure, Operation::RecordField { value, field })?;
                let name = lower.schemas.records[usize::from(destination)].name.clone();
                let reply = lower.lower_enum_variant(&name, "Err", vec![(slot, failure, error)])?;
                lower.normal_return(reply)
            },
        )
    }
}
