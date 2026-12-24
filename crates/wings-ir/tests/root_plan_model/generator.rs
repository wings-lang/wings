use wings_abi::ValueType;
use wings_ir::{Function, Instruction, Operation, Operator, Register};

pub struct GeneratedCase {
    pub function: Function,
    pub state_ty: ValueType,
    pub reply_ty: ValueType,
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.range(den) < num
    }
}

#[derive(Clone)]
struct Scope {
    ints: Vec<Register>,
    bools: Vec<Register>,
    refs: Vec<Register>,
}

struct LoopCtx {
    phi_types: Vec<ValueType>,
}

struct Builder {
    rng: Rng,
    instructions: Vec<Instruction>,
    state_ty: ValueType,
    reply_ty: ValueType,
    loop_stack: Vec<LoopCtx>,
}

impl Builder {
    fn emit(&mut self, ty: ValueType, operation: Operation) -> Register {
        let reg = self.instructions.len();
        self.instructions.push(Instruction {
            ty,
            operation,
            source: None,
        });
        reg
    }

    fn record_int(&mut self, int_reg: Register) -> Register {
        self.emit(
            ValueType::RecordRef(0),
            Operation::RecordNew {
                schema: 0,
                arguments: vec![int_reg],
            },
        )
    }

    fn read_int(&mut self, ref_reg: Register) -> Register {
        self.emit(
            ValueType::Int,
            Operation::RecordField {
                value: ref_reg,
                field: 0,
            },
        )
    }

    fn pick_int(&mut self, scope: &Scope) -> Register {
        scope.ints[self.rng.range(scope.ints.len())]
    }

    fn pick_bool(&mut self, scope: &Scope) -> Register {
        scope.bools[self.rng.range(scope.bools.len())]
    }

    fn pick_ref(&mut self, scope: &mut Scope) -> Register {
        if scope.refs.is_empty() {
            let i = self.pick_int(scope);
            let r = self.record_int(i);
            scope.refs.push(r);
            r
        } else {
            scope.refs[self.rng.range(scope.refs.len())]
        }
    }

    fn pick_of_type(&mut self, scope: &mut Scope, ty: ValueType) -> Register {
        match ty {
            ValueType::Int => self.pick_int(scope),
            ValueType::Bool => self.pick_bool(scope),
            ValueType::RecordRef(0) => self.pick_ref(scope),
            _ => unreachable!(),
        }
    }

    fn push_to_scope(scope: &mut Scope, reg: Register, ty: ValueType) {
        match ty {
            ValueType::Int => scope.ints.push(reg),
            ValueType::Bool => scope.bools.push(reg),
            ValueType::RecordRef(0) => scope.refs.push(reg),
            _ => {}
        }
    }

    fn emit_straight(&mut self, scope: &mut Scope, count: usize) {
        for _ in 0..count {
            match self.rng.range(5) {
                0 => {
                    let i = self.pick_int(scope);
                    let r = self.record_int(i);
                    scope.refs.push(r);
                }
                1 => {
                    if !scope.refs.is_empty() {
                        let r = self.pick_ref(scope);
                        let v = self.read_int(r);
                        scope.ints.push(v);
                    }
                }
                2 => {
                    let a = self.pick_int(scope);
                    let b = self.pick_int(scope);
                    let v = self.emit(ValueType::Int, Operation::Binary(Operator::Add, a, b));
                    scope.ints.push(v);
                }
                3 => {
                    self.emit(ValueType::Unit, Operation::Collect);
                }
                _ => {
                    let val = self.rng.range(2) as i64;
                    let b = self.emit(ValueType::Bool, Operation::Constant(val));
                    scope.bools.push(b);
                }
            }
        }
    }

    fn random_phi_types(&mut self) -> Vec<ValueType> {
        let arity = 1 + self.rng.range(3);
        (0..arity)
            .map(|_| {
                if self.rng.chance(2, 3) {
                    ValueType::RecordRef(0)
                } else {
                    ValueType::Int
                }
            })
            .collect()
    }

    fn emit_block(&mut self, scope: &mut Scope, depth: usize, allow_early_exit: bool) {
        let steps = 1 + self.rng.range(3);
        for _ in 0..steps {
            if depth > 0 && self.rng.chance(1, 2) {
                if self.rng.chance(1, 2) {
                    self.emit_branch(scope, depth - 1);
                } else {
                    self.emit_loop(scope, depth - 1);
                }
            } else {
                let n = 1 + self.rng.range(2);
                self.emit_straight(scope, n);
            }
        }
        if allow_early_exit && self.rng.chance(1, 4) {
            match self.rng.range(3) {
                0 => {
                    let s = self.pick_of_type(scope, self.state_ty);
                    let r = self.pick_of_type(scope, self.reply_ty);
                    self.emit(ValueType::Unit, Operation::Return { state: s, reply: r });
                }
                1 if !self.loop_stack.is_empty() => {
                    let depth = self.rng.range(self.loop_stack.len());
                    let phi_types = self.loop_stack[self.loop_stack.len() - 1 - depth]
                        .phi_types
                        .clone();
                    let vals: Vec<Register> = phi_types
                        .iter()
                        .map(|&ty| self.pick_of_type(scope, ty))
                        .collect();
                    self.emit(
                        ValueType::Unit,
                        Operation::Break {
                            depth,
                            values: vals,
                        },
                    );
                }
                _ if !self.loop_stack.is_empty() => {
                    let depth = self.rng.range(self.loop_stack.len());
                    let phi_types = self.loop_stack[self.loop_stack.len() - 1 - depth]
                        .phi_types
                        .clone();
                    let vals: Vec<Register> = phi_types
                        .iter()
                        .map(|&ty| self.pick_of_type(scope, ty))
                        .collect();
                    self.emit(
                        ValueType::Unit,
                        Operation::Continue {
                            depth,
                            values: vals,
                        },
                    );
                }
                _ => {}
            }
        }
    }

    fn emit_branch(&mut self, scope: &mut Scope, depth: usize) {
        let cond = self.pick_bool(scope);
        let phi_types = self.random_phi_types();
        self.emit(ValueType::Unit, Operation::If(cond));

        let mut then_scope = scope.clone();
        self.emit_block(&mut then_scope, depth, true);
        let then_vals: Vec<Register> = phi_types
            .iter()
            .map(|&ty| self.pick_of_type(&mut then_scope, ty))
            .collect();
        self.emit(ValueType::Unit, Operation::Else(then_vals));

        let mut else_scope = scope.clone();
        self.emit_block(&mut else_scope, depth, true);
        let else_vals: Vec<Register> = phi_types
            .iter()
            .map(|&ty| self.pick_of_type(&mut else_scope, ty))
            .collect();
        let base = self.emit(phi_types[0], Operation::EndIf(else_vals));
        Self::push_to_scope(scope, base, phi_types[0]);
        for (i, &ty) in phi_types.iter().enumerate().skip(1) {
            let r = self.emit(ty, Operation::PhiValue(i));
            Self::push_to_scope(scope, r, ty);
        }
    }

    fn emit_loop(&mut self, scope: &mut Scope, depth: usize) {
        let phi_types = self.random_phi_types();
        let initials: Vec<Register> = phi_types
            .iter()
            .map(|&ty| self.pick_of_type(scope, ty))
            .collect();
        let header = self.emit(phi_types[0], Operation::Loop(initials));

        let mut body_scope = scope.clone();
        Self::push_to_scope(&mut body_scope, header, phi_types[0]);
        for (i, &ty) in phi_types.iter().enumerate().skip(1) {
            let r = self.emit(ty, Operation::PhiValue(i));
            Self::push_to_scope(&mut body_scope, r, ty);
        }

        // Allow zero-iteration loops (Constant(0)) as well as dynamic bools.
        let cond = if self.rng.chance(1, 3) {
            let c = self.emit(ValueType::Bool, Operation::Constant(0));
            body_scope.bools.push(c);
            c
        } else {
            self.pick_bool(&body_scope)
        };
        let exit_vals: Vec<Register> = phi_types
            .iter()
            .map(|&ty| self.pick_of_type(&mut body_scope, ty))
            .collect();
        self.emit(ValueType::Unit, Operation::While(cond, exit_vals));

        self.loop_stack.push(LoopCtx {
            phi_types: phi_types.clone(),
        });
        self.emit_block(&mut body_scope, depth, true);
        self.loop_stack.pop();

        let backedge_vals: Vec<Register> = phi_types
            .iter()
            .map(|&ty| self.pick_of_type(&mut body_scope, ty))
            .collect();
        let end_reg = self.emit(phi_types[0], Operation::EndLoop(backedge_vals));
        Self::push_to_scope(scope, end_reg, phi_types[0]);
        for (i, &ty) in phi_types.iter().enumerate().skip(1) {
            let r = self.emit(ty, Operation::PhiValue(i));
            Self::push_to_scope(scope, r, ty);
        }
    }
}

pub fn generate_function(seed: u64) -> GeneratedCase {
    let mut rng = Rng::new(seed);
    let state_ty = if rng.chance(1, 2) {
        ValueType::RecordRef(0)
    } else {
        ValueType::Int
    };
    let reply_ty = if rng.chance(1, 2) {
        ValueType::RecordRef(0)
    } else {
        ValueType::Int
    };
    let mut builder = Builder {
        rng,
        instructions: Vec::new(),
        state_ty,
        reply_ty,
        loop_stack: Vec::new(),
    };
    let mut scope = Scope {
        ints: Vec::new(),
        bools: Vec::new(),
        refs: Vec::new(),
    };
    let s = builder.emit(state_ty, Operation::State);
    Builder::push_to_scope(&mut scope, s, state_ty);
    let arg = builder.emit(ValueType::Int, Operation::Argument(0));
    scope.ints.push(arg);
    let b0 = builder.emit(ValueType::Bool, Operation::Constant(1));
    scope.bools.push(b0);
    let r0 = builder.record_int(arg);
    scope.refs.push(r0);

    let depth = 1 + builder.rng.range(3);
    builder.emit_block(&mut scope, depth, false);
    builder.emit(ValueType::Unit, Operation::Collect);

    // Read several live references to exercise multi-root liveness after control flow.
    let reads = 1 + builder.rng.range(3);
    for _ in 0..reads {
        let r = builder.pick_ref(&mut scope);
        let v = builder.read_int(r);
        scope.ints.push(v);
    }

    // Occasionally alias state and reply to the same reference register.
    let (state, reply) = if state_ty == reply_ty && builder.rng.chance(1, 3) {
        let shared = builder.pick_of_type(&mut scope, state_ty);
        (shared, shared)
    } else {
        let st = builder.pick_of_type(&mut scope, state_ty);
        let rep = builder.pick_of_type(&mut scope, reply_ty);
        (st, rep)
    };

    GeneratedCase {
        function: Function {
            instructions: builder.instructions,
            state,
            reply,
        },
        state_ty,
        reply_ty,
    }
}

/// Shrinks a failing function by removing unreferenced pure instructions without
/// ever filtering candidates through `Program::validate()`.
pub fn shrink_without_validate(
    function: &Function,
    mut fails: impl FnMut(&Function) -> bool,
) -> Function {
    let mut best = function.clone();
    loop {
        let mut improved = false;
        for idx in (1..best.instructions.len()).rev() {
            if idx == best.state || idx == best.reply {
                continue;
            }
            let op = &best.instructions[idx].operation;
            let removable = matches!(
                op,
                Operation::Constant(_)
                    | Operation::Collect
                    | Operation::Binary(..)
                    | Operation::RecordNew { .. }
                    | Operation::RecordField { .. }
            );
            if !removable {
                continue;
            }
            if let Some(candidate) = try_remove_instruction(&best, idx)
                && fails(&candidate)
            {
                best = candidate;
                improved = true;
                break;
            }
        }
        if !improved {
            break;
        }
    }
    best
}

fn try_remove_instruction(function: &Function, remove_idx: usize) -> Option<Function> {
    // Only remove if no instruction (nor state/reply) references `remove_idx`.
    let remap = |reg: Register| -> Option<Register> {
        if reg == remove_idx {
            None
        } else if reg > remove_idx {
            Some(reg - 1)
        } else {
            Some(reg)
        }
    };
    let remap_vec =
        |regs: &[Register]| -> Option<Vec<Register>> { regs.iter().map(|&r| remap(r)).collect() };
    let new_state = remap(function.state)?;
    let new_reply = remap(function.reply)?;
    let mut new_insts = Vec::with_capacity(function.instructions.len() - 1);
    for (i, inst) in function.instructions.iter().enumerate() {
        if i == remove_idx {
            continue;
        }
        let op = match &inst.operation {
            Operation::Constant(v) => Operation::Constant(*v),
            Operation::State => Operation::State,
            Operation::Argument(a) => Operation::Argument(*a),
            Operation::Collect => Operation::Collect,
            Operation::PhiValue(k) => Operation::PhiValue(*k),
            Operation::Binary(op, a, b) => Operation::Binary(*op, remap(*a)?, remap(*b)?),
            Operation::RecordNew { schema, arguments } => Operation::RecordNew {
                schema: *schema,
                arguments: remap_vec(arguments)?,
            },
            Operation::RecordField { value, field } => Operation::RecordField {
                value: remap(*value)?,
                field: *field,
            },
            Operation::If(c) => Operation::If(remap(*c)?),
            Operation::Else(v) => Operation::Else(remap_vec(v)?),
            Operation::EndIf(v) => Operation::EndIf(remap_vec(v)?),
            Operation::Loop(v) => Operation::Loop(remap_vec(v)?),
            Operation::While(c, v) => Operation::While(remap(*c)?, remap_vec(v)?),
            Operation::EndLoop(v) => Operation::EndLoop(remap_vec(v)?),
            Operation::Break { depth, values } => Operation::Break {
                depth: *depth,
                values: remap_vec(values)?,
            },
            Operation::Continue { depth, values } => Operation::Continue {
                depth: *depth,
                values: remap_vec(values)?,
            },
            Operation::Return { state, reply } => Operation::Return {
                state: remap(*state)?,
                reply: remap(*reply)?,
            },
            _ => return None,
        };
        new_insts.push(Instruction {
            ty: inst.ty,
            source: None,
            operation: op,
        });
    }
    Some(Function {
        instructions: new_insts,
        state: new_state,
        reply: new_reply,
    })
}
