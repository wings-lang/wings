//! Pure Safe Rust reference interpreter (semantic oracle) for `wings-ir`.
//!
//! Executes unoptimized, validated `wings-ir` actor programs directly from
//! structured IR semantics with zero `unsafe` code, providing a golden oracle
//! for differential testing against the mid-end passes, LLVM codegen, C ABI,
//! and managed runtime heap.

#![forbid(unsafe_code)]

mod json;
mod pure;
mod stdlib;
mod value;

use std::collections::HashMap;

pub use self::json::JsonValue;
pub(crate) use self::value::default_value_for_type;
pub use self::value::{EvalFault, MapEntryList, MapKey, Value};
use crate::{Function, Operation, Program};

#[derive(Clone, Copy, Debug)]
pub struct EvalLimits {
    pub max_steps: u64,
    pub max_call_depth: usize,
}

impl Default for EvalLimits {
    fn default() -> Self {
        Self {
            max_steps: 200_000,
            max_call_depth: 128,
        }
    }
}

/// Pure single-actor state machine backed by the `wings-ir` reference interpreter.
pub struct ActorInstance {
    program: Program,
    state: Value,
    limits: EvalLimits,
}

impl ActorInstance {
    pub fn new(program: Program, init_args: &[Value], limits: EvalLimits) -> Result<Self, String> {
        program.validate()?;
        let mut steps = 0u64;
        let (state, _) = eval_function(
            &program,
            &program.initializer,
            None,
            init_args,
            0,
            &mut steps,
            limits,
        )
        .map_err(|fault| format!("initializer fault: {fault:?}"))?;
        Ok(Self {
            program,
            state,
            limits,
        })
    }

    pub fn state(&self) -> &Value {
        &self.state
    }

    pub fn call_by_name(&mut self, name: &str, args: &[Value]) -> Result<Value, EvalFault> {
        let index = self
            .program
            .handlers
            .iter()
            .position(|handler| handler.name == name)
            .ok_or(EvalFault::InvalidIr("unknown handler name"))?;
        self.call_handler(index, args)
    }

    pub fn call_handler(
        &mut self,
        handler_index: usize,
        args: &[Value],
    ) -> Result<Value, EvalFault> {
        let handler = self
            .program
            .handlers
            .get(handler_index)
            .ok_or(EvalFault::InvalidIr("handler index out of bounds"))?;
        let mut steps = 0u64;
        let (next_state, reply) = eval_function(
            &self.program,
            &handler.function,
            Some(&self.state),
            args,
            0,
            &mut steps,
            self.limits,
        )?;
        // Commit state strictly on normal return (faults leave `self.state` rolled back).
        self.state = next_state;
        Ok(reply)
    }
}

struct ControlIndex {
    if_to_else: HashMap<usize, usize>,
    else_to_end: HashMap<usize, usize>,
    loop_to_end: HashMap<usize, usize>,
    phi_counts: HashMap<usize, usize>,
}

fn index_control_flow(function: &Function) -> Result<ControlIndex, EvalFault> {
    let mut if_to_else = HashMap::new();
    let mut else_to_end = HashMap::new();
    let mut loop_to_end = HashMap::new();
    let mut phi_counts = HashMap::new();

    enum Frame {
        Branch {
            if_pc: usize,
            else_pc: Option<usize>,
        },
        Loop {
            loop_pc: usize,
        },
    }
    let mut stack = Vec::new();
    for (pc, inst) in function.instructions.iter().enumerate() {
        match &inst.operation {
            Operation::If(_) => stack.push(Frame::Branch {
                if_pc: pc,
                else_pc: None,
            }),
            Operation::Else(_) => {
                let Some(Frame::Branch { if_pc, else_pc }) = stack.last_mut() else {
                    return Err(EvalFault::InvalidIr("unmatched Else"));
                };
                if_to_else.insert(*if_pc, pc);
                *else_pc = Some(pc);
            }
            Operation::EndIf(values) => {
                let Some(Frame::Branch {
                    else_pc: Some(else_pc),
                    ..
                }) = stack.pop()
                else {
                    return Err(EvalFault::InvalidIr("unmatched EndIf"));
                };
                else_to_end.insert(else_pc, pc);
                phi_counts.insert(pc, values.len());
            }
            Operation::Loop(initials) => {
                stack.push(Frame::Loop { loop_pc: pc });
                phi_counts.insert(pc, initials.len());
            }
            Operation::EndLoop(values) => {
                let Some(Frame::Loop { loop_pc }) = stack.pop() else {
                    return Err(EvalFault::InvalidIr("unmatched EndLoop"));
                };
                loop_to_end.insert(loop_pc, pc);
                phi_counts.insert(pc, values.len());
            }
            _ => {}
        }
    }
    Ok(ControlIndex {
        if_to_else,
        else_to_end,
        loop_to_end,
        phi_counts,
    })
}

fn assign_phis(
    regs: &mut [Option<Value>],
    base_pc: usize,
    source_regs: &[usize],
) -> Result<(), EvalFault> {
    let mut values = Vec::with_capacity(source_regs.len());
    for &src in source_regs {
        values.push(
            regs.get(src)
                .and_then(|v| v.as_ref())
                .cloned()
                .ok_or(EvalFault::InvalidIr("uninitialized phi operand"))?,
        );
    }
    for (offset, val) in values.into_iter().enumerate() {
        regs[base_pc + offset] = Some(val);
    }
    Ok(())
}

fn eval_function(
    program: &Program,
    function: &Function,
    state: Option<&Value>,
    args: &[Value],
    depth: usize,
    steps: &mut u64,
    limits: EvalLimits,
) -> Result<(Value, Value), EvalFault> {
    if depth > limits.max_call_depth {
        return Err(EvalFault::StackExhausted);
    }
    let cfg = index_control_flow(function)?;
    let mut regs: Vec<Option<Value>> = vec![None; function.instructions.len()];
    let mut loop_stack: Vec<usize> = Vec::new();
    let mut pc = 0usize;

    while pc < function.instructions.len() {
        *steps = steps.saturating_add(1);
        if *steps > limits.max_steps {
            return Err(EvalFault::BudgetExhausted);
        }
        let inst = &function.instructions[pc];
        match &inst.operation {
            Operation::PhiValue(_) => {
                pc += 1;
            }
            Operation::If(cond) => {
                let taken = regs[*cond]
                    .as_ref()
                    .ok_or(EvalFault::InvalidIr("missing If condition"))?
                    .as_bool()?;
                if taken {
                    pc += 1;
                } else {
                    pc = cfg.if_to_else[&pc] + 1;
                }
            }
            Operation::Else(then_values) => {
                let end_pc = cfg.else_to_end[&pc];
                assign_phis(&mut regs, end_pc, then_values)?;
                pc = end_pc + cfg.phi_counts[&end_pc];
            }
            Operation::EndIf(else_values) => {
                assign_phis(&mut regs, pc, else_values)?;
                pc += cfg.phi_counts[&pc];
            }
            Operation::Loop(initials) => {
                assign_phis(&mut regs, pc, initials)?;
                loop_stack.push(pc);
                pc += cfg.phi_counts[&pc];
            }
            Operation::While(cond, exit_values) => {
                let keep = regs[*cond]
                    .as_ref()
                    .ok_or(EvalFault::InvalidIr("missing While condition"))?
                    .as_bool()?;
                if keep {
                    pc += 1;
                } else {
                    let loop_pc = loop_stack
                        .pop()
                        .ok_or(EvalFault::InvalidIr("While outside loop"))?;
                    let end_pc = cfg.loop_to_end[&loop_pc];
                    assign_phis(&mut regs, end_pc, exit_values)?;
                    pc = end_pc + cfg.phi_counts[&end_pc];
                }
            }
            Operation::EndLoop(next_values) => {
                let &loop_pc = loop_stack
                    .last()
                    .ok_or(EvalFault::InvalidIr("EndLoop outside loop"))?;
                assign_phis(&mut regs, loop_pc, next_values)?;
                pc = loop_pc + cfg.phi_counts[&loop_pc];
            }
            Operation::Break {
                depth: break_depth,
                values,
            } => {
                if *break_depth >= loop_stack.len() {
                    return Err(EvalFault::InvalidIr("Break depth exceeds loop stack"));
                }
                let target_idx = loop_stack.len() - 1 - *break_depth;
                let loop_pc = loop_stack[target_idx];
                loop_stack.truncate(target_idx);
                let end_pc = cfg.loop_to_end[&loop_pc];
                assign_phis(&mut regs, end_pc, values)?;
                pc = end_pc + cfg.phi_counts[&end_pc];
            }
            Operation::Continue {
                depth: cont_depth,
                values,
            } => {
                if *cont_depth >= loop_stack.len() {
                    return Err(EvalFault::InvalidIr("Continue depth exceeds loop stack"));
                }
                let target_idx = loop_stack.len() - 1 - *cont_depth;
                let loop_pc = loop_stack[target_idx];
                loop_stack.truncate(target_idx + 1);
                assign_phis(&mut regs, loop_pc, values)?;
                pc = loop_pc + cfg.phi_counts[&loop_pc];
            }
            Operation::Return {
                state: ret_state,
                reply: ret_reply,
            } => {
                let next_state = regs[*ret_state]
                    .clone()
                    .ok_or(EvalFault::InvalidIr("uninitialized return state"))?;
                let reply = regs[*ret_reply]
                    .clone()
                    .ok_or(EvalFault::InvalidIr("uninitialized return reply"))?;
                return Ok((next_state, reply));
            }
            Operation::Fail(message) => {
                let text = match message {
                    Some(reg) => Some(
                        regs[*reg]
                            .as_ref()
                            .ok_or(EvalFault::InvalidIr("missing fail message"))?
                            .as_str()?
                            .to_owned(),
                    ),
                    None => None,
                };
                return Err(EvalFault::ExplicitFail(text));
            }
            Operation::Call {
                function: proc_idx,
                arguments,
            } => {
                let procedure = program
                    .functions
                    .get(*proc_idx)
                    .ok_or(EvalFault::InvalidIr("unknown procedure index"))?;
                let mut call_args = Vec::with_capacity(arguments.len());
                for &reg in arguments {
                    call_args.push(
                        regs[reg]
                            .clone()
                            .ok_or(EvalFault::InvalidIr("uninitialized call argument"))?,
                    );
                }
                let (_, result) = eval_function(
                    program,
                    &procedure.function,
                    None,
                    &call_args,
                    depth + 1,
                    steps,
                    limits,
                )?;
                regs[pc] = Some(result);
                pc += 1;
            }
            op if op.is_effect() => {
                return Err(EvalFault::UnsupportedEffect("actor runtime effect"));
            }
            _ => {
                let val = pure::eval_pure(program, inst, &regs, state, args)?;
                regs[pc] = Some(val);
                pc += 1;
            }
        }
    }

    let final_state = regs[function.state]
        .clone()
        .ok_or(EvalFault::InvalidIr("uninitialized final state"))?;
    let final_reply = regs[function.reply]
        .clone()
        .ok_or(EvalFault::InvalidIr("uninitialized final reply"))?;
    Ok((final_state, final_reply))
}
