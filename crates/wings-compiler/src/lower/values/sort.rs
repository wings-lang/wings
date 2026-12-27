use crate::lower::*;
use wings_sema::stdlib::Runtime;

impl Lowerer<'_> {
    pub(crate) fn sort_list(
        &mut self,
        input: Register,
        item: ValueType,
    ) -> Result<Register, String> {
        let list = self.instructions[input].ty;
        let runs = schema::ensure_list_schema(list, &mut self.list_schemas)?;
        let empty = self.push(list, Operation::EmptyInts)?;
        let none = self.push(runs, Operation::EmptyInts)?;
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        let one = self.push(ValueType::Int, Operation::Constant(1))?;
        let limit = self.push(ValueType::Int, Operation::Constant(256))?;
        let count = self.fresh_temp("run_count");
        let queue = self.fresh_temp("runs");
        self.bindings.insert(count.clone(), zero);
        self.bindings.insert(queue.clone(), none);
        self.walk_list(
            input,
            item,
            None,
            vec![count.clone(), queue.clone()],
            |lower, value| {
                let size = lower.bindings[&count];
                let full = lower.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, size, limit),
                )?;
                lower.lower_branch_with(
                    full,
                    &[],
                    |lower| {
                        let message = lower.push(
                            ValueType::StringRef,
                            Operation::StringLiteral("sort exceeds 256 items".into()),
                        )?;
                        let failure =
                            lower.push(ValueType::Unit, Operation::Fail(Some(message)))?;
                        lower.diverging.insert(failure);
                        Ok(failure)
                    },
                    |lower| lower.default_value_for(ValueType::Unit),
                )?;
                let scalar = if item == ValueType::Float {
                    lower.push(
                        item,
                        Operation::Stdlib {
                            function: Runtime::FloatMin,
                            arguments: vec![value, value],
                        },
                    )?
                } else {
                    value
                };
                let singleton = lower.prepend(scalar, empty)?;
                let next = lower.prepend(singleton, lower.bindings[&queue])?;
                let size =
                    lower.push(ValueType::Int, Operation::Binary(Operator::Add, size, one))?;
                lower.bindings.insert(queue.clone(), next);
                lower.bindings.insert(count.clone(), size);
                Ok(())
            },
        )?;
        let ordered = self.reverse_list(self.bindings[&queue], list)?;
        self.bindings.insert(queue.clone(), ordered);
        self.lower_loop_with(
            None,
            &[count.clone(), queue.clone()],
            |lower| {
                lower.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, lower.bindings[&count], one),
                )
            },
            |lower| {
                let current = lower.bindings[&queue];
                let pending = lower.fresh_temp("pending_run");
                lower.bindings.insert(pending.clone(), empty);
                lower.bindings.insert(queue.clone(), none);
                lower.walk_list(
                    current,
                    list,
                    None,
                    vec![pending.clone(), queue.clone()],
                    |lower, right| {
                        let left = lower.bindings[&pending];
                        let unpaired = lower.push(ValueType::Bool, Operation::IsEmptyInts(left))?;
                        lower.lower_branch_with(
                            unpaired,
                            &[pending.clone(), queue.clone()],
                            |lower| {
                                lower.bindings.insert(pending.clone(), right);
                                lower.default_value_for(ValueType::Unit)
                            },
                            |lower| {
                                let merged = lower.merge_runs(left, right, item)?;
                                let next = lower.prepend(merged, lower.bindings[&queue])?;
                                lower.bindings.insert(queue.clone(), next);
                                lower.bindings.insert(pending.clone(), empty);
                                lower.default_value_for(ValueType::Unit)
                            },
                        )?;
                        Ok(())
                    },
                )?;
                let last = lower
                    .bindings
                    .remove(&pending)
                    .ok_or("missing pending run")?;
                let paired = lower.push(ValueType::Bool, Operation::IsEmptyInts(last))?;
                let next = lower.bindings[&queue];
                let next = lower.lower_branch_with(
                    paired,
                    &[],
                    |_| Ok(next),
                    |lower| lower.prepend(last, next),
                )?;
                let ordered = lower.reverse_list(next, list)?;
                lower.bindings.insert(queue.clone(), ordered);
                let size = lower.push(
                    ValueType::Int,
                    Operation::Binary(Operator::Add, lower.bindings[&count], one),
                )?;
                let half =
                    lower.push(ValueType::Int, Operation::Binary(Operator::Shr, size, one))?;
                lower.bindings.insert(count.clone(), half);
                Ok(())
            },
        )?;
        self.bindings.remove(&count);
        let final_runs = self.bindings.remove(&queue).ok_or("missing sorted runs")?;
        let missing = self.push(ValueType::Bool, Operation::IsEmptyInts(final_runs))?;
        self.lower_branch_with(
            missing,
            &[],
            |_| Ok(empty),
            |lower| lower.push(list, Operation::HeadRef(final_runs)),
        )
    }

    fn merge_runs(
        &mut self,
        first: Register,
        second: Register,
        item: ValueType,
    ) -> Result<Register, String> {
        let list = self.instructions[first].ty;
        let left = self.fresh_temp("left_run");
        let right = self.fresh_temp("right_run");
        let output = self.fresh_temp("reversed_merge");
        let empty = self.push(list, Operation::EmptyInts)?;
        self.bindings.insert(left.clone(), first);
        self.bindings.insert(right.clone(), second);
        self.bindings.insert(output.clone(), empty);
        self.lower_loop_with(
            None,
            &[left.clone(), right.clone(), output.clone()],
            |lower| {
                let done = lower.push(
                    ValueType::Bool,
                    Operation::IsEmptyInts(lower.bindings[&left]),
                )?;
                let no = lower.push(ValueType::Bool, Operation::Constant(0))?;
                lower.lower_branch_with(
                    done,
                    &[],
                    |_| Ok(no),
                    |lower| {
                        let done = lower.push(
                            ValueType::Bool,
                            Operation::IsEmptyInts(lower.bindings[&right]),
                        )?;
                        lower.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, done, no),
                        )
                    },
                )
            },
            |lower| {
                let left_head = lower.push(item, Operation::HeadInt(lower.bindings[&left]))?;
                let right_head = lower.push(item, Operation::HeadInt(lower.bindings[&right]))?;
                let take_left = lower.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::LessEqual, left_head, right_head),
                )?;
                let head = lower.lower_branch_with(
                    take_left,
                    &[left.clone(), right.clone()],
                    |lower| {
                        let tail = lower.push(list, Operation::TailInts(lower.bindings[&left]))?;
                        lower.bindings.insert(left.clone(), tail);
                        Ok(left_head)
                    },
                    |lower| {
                        let tail = lower.push(list, Operation::TailInts(lower.bindings[&right]))?;
                        lower.bindings.insert(right.clone(), tail);
                        Ok(right_head)
                    },
                )?;
                let next = lower.prepend(head, lower.bindings[&output])?;
                lower.bindings.insert(output.clone(), next);
                Ok(())
            },
        )?;
        let first = self.bindings.remove(&left).ok_or("missing left run")?;
        let second = self.bindings.remove(&right).ok_or("missing right run")?;
        let reversed = self.bindings.remove(&output).ok_or("missing merged run")?;
        let done = self.push(ValueType::Bool, Operation::IsEmptyInts(first))?;
        let tail = self.lower_branch_with(done, &[], |_| Ok(second), |_| Ok(first))?;
        self.reduce_list(reversed, item, tail, |lower, acc, value| {
            lower.prepend(value, acc)
        })
    }
}
