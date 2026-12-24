use super::{Function, Operation, Register, RootPlan, operands};

pub(super) fn build(function: &Function) -> RootPlan {
    let registers: Vec<_> = function
        .instructions
        .iter()
        .enumerate()
        .filter_map(|(index, instruction)| instruction.ty.is_reference().then_some(index))
        .collect();
    if registers.is_empty() {
        return RootPlan {
            at: vec![Vec::new(); function.instructions.len() + 1],
            capacity: 0,
        };
    }
    let mut graph = Graph::new(function, registers);
    graph.solve();
    graph.finish()
}

#[derive(Default)]
struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    fn new(word_count: usize) -> Self {
        Self {
            words: vec![0u64; word_count],
        }
    }

    #[inline]
    fn insert(&mut self, ordinal: usize) {
        let word = ordinal >> 6;
        if self.words.len() <= word {
            self.words.resize(word + 1, 0);
        }
        self.words[word] |= 1u64 << (ordinal & 63);
    }

    #[inline]
    fn clear(&mut self) {
        self.words.fill(0);
    }

    #[inline]
    fn union_with(&mut self, other: &Self) {
        for (dst, &src) in self.words.iter_mut().zip(&other.words) {
            *dst |= src;
        }
    }

    #[inline]
    fn difference_with(&mut self, other: &Self) {
        for (dst, &src) in self.words.iter_mut().zip(&other.words) {
            *dst &= !src;
        }
    }

    fn to_vec(&self, registers: &[Register]) -> Vec<Register> {
        let mut out = Vec::new();
        for (w, &word) in self.words.iter().enumerate() {
            let mut bits = word;
            let base = w << 6;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                out.push(registers[base + bit]);
            }
        }
        out
    }
}

struct Edge {
    target: usize,
    phi_inputs: BitSet,
}

struct Node {
    successors: Vec<Edge>,
    uses: BitSet,
    definitions: BitSet,
    defined_before_poll: bool,
    required_in: BitSet,
}

impl Node {
    fn new(word_count: usize) -> Self {
        Self {
            successors: Vec::new(),
            uses: BitSet::default(),
            definitions: BitSet::default(),
            defined_before_poll: false,
            required_in: BitSet::new(word_count),
        }
    }
}

enum Region {
    Branch {
        if_node: usize,
        else_node: Option<(usize, Vec<Register>)>,
    },
    Loop {
        header: usize,
        while_node: Option<(usize, Vec<Register>)>,
        break_edges: Vec<(usize, Vec<Register>)>,
    },
}

struct Graph<'a> {
    function: &'a Function,
    registers: Vec<Register>,
    ordinals: Vec<usize>,
    word_count: usize,
    nodes: Vec<Node>,
}

impl<'a> Graph<'a> {
    fn new(function: &'a Function, registers: Vec<Register>) -> Self {
        let word_count = registers.len().div_ceil(64);
        let mut ordinals = vec![usize::MAX; function.instructions.len()];
        for (ordinal, &register) in registers.iter().enumerate() {
            ordinals[register] = ordinal;
        }
        let mut graph = Self {
            function,
            registers,
            ordinals,
            word_count,
            nodes: (0..=function.instructions.len())
                .map(|_| Node::new(word_count))
                .collect(),
        };
        graph.construct();
        graph
    }

    fn point(&mut self, index: usize, arity: usize) -> usize {
        let instruction = &self.function.instructions[index];
        let before_poll = matches!(
            instruction.operation,
            Operation::Loop(_) | Operation::EndIf(_)
        );
        self.nodes[index].definitions = self.references(index..index + arity);
        self.nodes[index].defined_before_poll = before_poll;
        if !before_poll {
            self.nodes[index].uses = self.references(operands(&instruction.operation));
        }
        index
    }

    fn virtual_node(&mut self, definitions: BitSet) -> usize {
        let index = self.nodes.len();
        let mut node = Node::new(self.word_count);
        node.definitions = definitions;
        self.nodes.push(node);
        index
    }

    fn connect(&mut self, from: usize, target: usize, phi_inputs: &[Register]) {
        let phi_inputs = self.references(phi_inputs.iter().copied());
        self.nodes[from]
            .successors
            .push(Edge { target, phi_inputs });
    }

    fn fallthrough(&mut self, from: Option<usize>, target: usize, phi_inputs: &[Register]) {
        if let Some(from) = from {
            self.connect(from, target, phi_inputs);
        }
    }

    fn references(&self, registers: impl IntoIterator<Item = Register>) -> BitSet {
        let mut set = BitSet::default();
        for register in registers {
            if let Some(&ordinal) = self.ordinals.get(register)
                && ordinal != usize::MAX
            {
                set.insert(ordinal);
            }
        }
        set
    }

    fn construct(&mut self) {
        let mut current = None;
        let mut regions = Vec::new();
        for index in 0..self.function.instructions.len() {
            let operation = &self.function.instructions[index].operation;
            match *operation {
                Operation::PhiValue(_) => {}
                Operation::Loop(ref initials) => {
                    let arity = initials.len();
                    let header = self.point(index, arity);
                    self.fallthrough(current, header, initials);
                    current = Some(header);
                    regions.push(Region::Loop {
                        header,
                        while_node: None,
                        break_edges: Vec::new(),
                    });
                }
                Operation::While(_, ref exit_values) => {
                    let while_node = self.point(index, 1);
                    self.fallthrough(current, while_node, &[]);
                    current = Some(while_node);
                    if let Some(Region::Loop {
                        while_node: tested, ..
                    }) = regions.last_mut()
                    {
                        *tested = Some((while_node, exit_values.clone()));
                    }
                }
                Operation::EndLoop(ref values) => {
                    let arity = values.len();
                    self.nodes[index].uses = self.references(operands(operation));
                    let fallthrough_live = current.is_some();
                    self.fallthrough(current, index, &[]);
                    let Some(Region::Loop {
                        header,
                        while_node,
                        break_edges,
                    }) = regions.pop()
                    else {
                        current = Some(index);
                        continue;
                    };
                    if fallthrough_live {
                        self.connect(index, header, values);
                    }
                    let definitions = self.references(index..index + arity);
                    let after = self.virtual_node(definitions);
                    if let Some((while_node, exit_values)) = while_node {
                        self.connect(while_node, after, &exit_values);
                    }
                    for (break_node, break_values) in break_edges {
                        self.connect(break_node, after, &break_values);
                    }
                    current = Some(after);
                }
                Operation::Break { depth, ref values } => {
                    let point = self.point(index, 1);
                    self.fallthrough(current, point, &[]);
                    if let Some(Region::Loop { break_edges, .. }) = regions
                        .iter_mut()
                        .rev()
                        .filter(|r| matches!(r, Region::Loop { .. }))
                        .nth(depth)
                    {
                        break_edges.push((point, values.clone()));
                    }
                    current = None;
                }
                Operation::Continue { depth, ref values } => {
                    let point = self.point(index, 1);
                    self.fallthrough(current, point, &[]);
                    if let Some(Region::Loop { header, .. }) = regions
                        .iter_mut()
                        .rev()
                        .filter(|r| matches!(r, Region::Loop { .. }))
                        .nth(depth)
                    {
                        let header = *header;
                        self.connect(point, header, values);
                    }
                    current = None;
                }
                Operation::Return { .. } => {
                    let point = self.point(index, 1);
                    self.fallthrough(current, point, &[]);
                    current = None;
                }
                Operation::If(_) => {
                    let if_node = self.point(index, 1);
                    self.fallthrough(current, if_node, &[]);
                    current = Some(if_node);
                    regions.push(Region::Branch {
                        if_node,
                        else_node: None,
                    });
                }
                Operation::Else(ref values) => {
                    let else_node = self.point(index, 1);
                    self.fallthrough(current, else_node, &[]);
                    let after_else = self.virtual_node(BitSet::default());
                    if let Some(Region::Branch {
                        if_node,
                        else_node: slot,
                    }) = regions.last_mut()
                    {
                        self.connect(*if_node, after_else, &[]);
                        *slot = Some((else_node, values.clone()));
                    }
                    current = Some(after_else);
                }
                Operation::EndIf(ref values) => {
                    let merge = self.point(index, values.len());
                    self.fallthrough(current, merge, values);
                    if let Some(Region::Branch {
                        else_node: Some((else_node, else_values)),
                        ..
                    }) = regions.pop()
                    {
                        self.connect(else_node, merge, &else_values);
                    }
                    current = Some(merge);
                }
                _ => {
                    let point = self.point(index, 1);
                    self.fallthrough(current, point, &[]);
                    current = Some(point);
                }
            }
        }

        let final_node = self.function.instructions.len();
        self.nodes[final_node].uses = self.references([self.function.state, self.function.reply]);
        self.fallthrough(current, final_node, &[]);
    }

    fn live_out(&self, node: &Node, output: &mut BitSet) {
        output.clear();
        for edge in &node.successors {
            output.union_with(&self.nodes[edge.target].required_in);
            output.union_with(&edge.phi_inputs);
        }
    }

    fn solve(&mut self) {
        let mut required_in = BitSet::new(self.word_count);
        loop {
            let mut changed = false;
            for index in (0..self.nodes.len()).rev() {
                self.live_out(&self.nodes[index], &mut required_in);
                let node = &mut self.nodes[index];
                required_in.union_with(&node.uses);
                required_in.difference_with(&node.definitions);
                if node.required_in.words != required_in.words {
                    std::mem::swap(&mut node.required_in, &mut required_in);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn finish(self) -> RootPlan {
        let instruction_count = self.function.instructions.len();
        let mut live_out = BitSet::new(self.word_count);
        let at: Vec<Vec<Register>> = self.nodes[..=instruction_count]
            .iter()
            .map(|node| {
                if node.defined_before_poll {
                    debug_assert!(node.uses.words.is_empty());
                    self.live_out(node, &mut live_out);
                    live_out.to_vec(&self.registers)
                } else {
                    node.required_in.to_vec(&self.registers)
                }
            })
            .collect();
        let capacity = at.iter().map(Vec::len).max().unwrap_or(0);
        RootPlan { at, capacity }
    }
}
