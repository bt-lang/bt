//! Specialize straight-line integer loops using the bindings visible at entry.
//!
//! Numeric writes stay in private slots. Appends hold an exclusive borrow and
//! roll back their suffix on a miss. The ordinary bytecode can then start from
//! the original state and report errors at their original source positions.

use super::{
    Chunk, FunctionChunk, Instruction, LocalScope, LocalSlot, Register, SymbolId, TokenKind, Value,
    Vm,
};
use crate::bytecode::BinaryOperand;
use std::cell::RefCell;

/// Limit speculative work at a single loop entry, excluding the final jump.
const MAX_LOOP_INSTRUCTIONS: usize = 64;
/// Bound the temporary register table independently of the enclosing script.
const MAX_PLAN_REGISTERS: usize = 128;

/// A resolved operand. Arrays are read-only, and calls must reduce to pure arithmetic.
#[derive(Clone, Copy)]
enum Input<'a> {
    /// Current object of a read-only array traversal.
    Row,
    /// Index into the private integer slots.
    Number(usize),
    /// Original array storage, never copied or written by this loop.
    Array(&'a RefCell<Vec<Value>>),
    /// Original immutable string, valid until the writeback phase.
    Text(&'a str),
    /// A bound string method, consumed only by a one-index call.
    CodeAt(&'a str),
    /// Resolved against the defining chunk, including functions from includes.
    Function(&'a FunctionChunk),
}

impl Input<'_> {
    /// Reject dynamic conversions and non-numeric operands before running.
    fn number(self) -> Option<usize> {
        match self {
            Self::Number(slot) => Some(slot),
            _ => None,
        }
    }
}

/// One operation on unboxed integers. Operands name slots, never VM registers.
enum Operation<'a> {
    /// Read an integer field, verifying the cached position against each key.
    Field(usize, &'a str, usize),
    /// Skip the remainder of this iteration if the final top-level condition fails.
    Guard(usize, usize, fn(i64, i64) -> bool),
    /// Compute a checked sum.
    Add(usize, usize, usize),
    /// Compute a checked difference.
    Sub(usize, usize, usize),
    /// Compute a checked product.
    Mul(usize, usize, usize),
    /// Reject zero divisors and signed overflow.
    Rem(usize, usize, usize),
    /// Read an integer element at the current index.
    Read(usize, &'a RefCell<Vec<Value>>, usize),
    /// A UTF-8 cursor local to one read site. A backwards seek resets it.
    Code(usize, &'a str, usize, usize, usize),
    /// Update an existing binding.
    Set(usize, usize),
    /// Increment or decrement a discarded variable expression.
    Step(usize, i64),
}

/// A variable resolved once for the lifetime of this loop entry.
struct Binding<'a> {
    /// Symbol in the caller's chunk.
    symbol: SymbolId,
    /// Resolved numeric slot or immutable input.
    input: Input<'a>,
    /// Only store modified bindings back to the VM.
    written: bool,
}

/// Transient state bounded by the size of one short loop, with no cross-call cache.
struct Plan<'a> {
    /// Caller state is borrowed immutably until every operation has succeeded.
    vm: &'a Vm,
    /// Source of names, constants and local scope information.
    chunk: &'a Chunk,
    /// The current frame, absent for top-level scripts.
    locals: Option<&'a LocalScope>,
    /// Current values, constants and temporary results.
    slots: Vec<i64>,
    /// Static binding resolution in first-use order.
    bindings: Vec<Binding<'a>>,
    /// A non-integer result (final row or accumulated string) for writeback.
    result: Option<(SymbolId, Value)>,
    /// Arithmetic and array reads in source order.
    ops: Vec<Operation<'a>>,
}

impl<'a> Plan<'a> {
    /// Keep all speculative data local to one loop or callback invocation.
    fn new(vm: &'a Vm, chunk: &'a Chunk, locals: Option<&'a LocalScope>) -> Self {
        Self {
            vm,
            chunk,
            locals,
            result: None,
            slots: Vec::new(),
            bindings: Vec::new(),
            ops: Vec::new(),
        }
    }

    /// Allocate a slot once, outside the loop.
    fn slot(&mut self, value: i64) -> usize {
        let index = self.slots.len();
        self.slots.push(value);
        index
    }

    /// Resolve an integer literal without converting floats, strings or empty.
    fn literal(&mut self, id: u32) -> Option<usize> {
        let Value::Int(value) = self.chunk.constants.get(id as usize)? else {
            return None;
        };
        Some(self.slot(*value))
    }

    /// A new write-only slot is legal for a loop variable or a direct assignment.
    /// Reads before writes must resolve to real inputs, including on the first pass.
    fn binding(&mut self, symbol: SymbolId, write: bool, initialize: bool) -> Option<Input<'a>> {
        let name = self.chunk.symbols.name(symbol)?;
        let local = self
            .locals
            .filter(|slots| Vm::resolves_local(self.chunk, slots, symbol));
        if write
            && local.is_none()
            && (self.vm.global_constants.contains(name) || Vm::is_native_constant_name(name))
        {
            return None;
        }
        if let Some(binding) = self.bindings.iter_mut().find(|b| b.symbol == symbol) {
            if write {
                binding.input.number()?;
                binding.written = true;
            }
            return Some(binding.input);
        }
        let value = match local {
            Some(slots) => match slots.get(symbol as usize) {
                Some(LocalSlot::Inline(value)) => Some(value),
                Some(LocalSlot::Shared(_)) => return None,
                _ => None,
            },
            None => self.vm.globals.get(name),
        };
        let input = match value {
            Some(Value::Int(value)) => Input::Number(self.slot(*value)),
            None | Some(Value::Empty) if initialize => Input::Number(self.slot(0)),
            Some(Value::Str(text)) if !write => Input::Text(text),
            Some(Value::Array(items)) if !write => Input::Array(items),
            Some(Value::Function(id)) if !write => {
                let owner = if local.is_none() {
                    self.vm.global_function_chunks.get(name)
                } else {
                    None
                };
                Input::Function(
                    owner
                        .map_or(self.chunk, |o| o.as_ref())
                        .functions
                        .get(*id)?,
                )
            }
            Some(Value::BoundFunction(id, owner)) if !write => {
                Input::Function(owner.functions.get(*id)?)
            }
            _ => return None,
        };
        self.bindings.push(Binding {
            symbol,
            input,
            written: write,
        });
        Some(input)
    }

    /// Lower a checked integer expression and give the result a fresh slot.
    fn binary(&mut self, op: &TokenKind, left: usize, right: usize) -> Option<usize> {
        let dst = self.slot(0);
        self.ops.push(match op {
            TokenKind::Plus => Operation::Add(dst, left, right),
            TokenKind::Minus => Operation::Sub(dst, left, right),
            TokenKind::Multiply => Operation::Mul(dst, left, right),
            TokenKind::Modulo => Operation::Rem(dst, left, right),
            _ => return None,
        });
        Some(dst)
    }

    /// Inline only a complete two-operand function that reads its supplied arguments.
    /// No names, callbacks, captures, default evaluation or writes can escape.
    fn leaf(
        &mut self,
        function: &FunctionChunk,
        args: &[Register],
        regs: &mut [Option<Input<'a>>],
    ) -> Option<usize> {
        use Instruction::*;
        let [LoadGlobal { dst: a, symbol: x }, LoadGlobal { dst: b, symbol: y }, Binary {
            op,
            lhs,
            rhs: BinaryOperand::Register(rhs),
        }, Return { src }, Halt] = function.chunk.code.as_slice()
        else {
            return None;
        };
        if a != lhs || b != rhs || a != src || a == b || function.params.len() != args.len() {
            return None;
        }
        let param = |symbol| {
            let i = function.params.iter().rposition(|p| p.symbol == symbol)?;
            regs.get(*args.get(i)? as usize)?.as_ref()?.number()
        };
        let result = self.binary(op, param(*x)?, param(*y)?)?;
        for arg in args {
            regs.get_mut(*arg as usize)?.take()?.number()?;
        }
        Some(result)
    }

    /// Simulate register lifetimes once. A write is only safe between expressions
    /// because a pending operand may still refer to the previous variable value.
    fn lower(&mut self, body: &[Instruction], outputs: &[Register]) -> Option<Vec<usize>> {
        use Instruction::*;
        let mut regs: Vec<Option<Input<'a>>> = vec![None; self.chunk.register_count as usize + 1];
        for ins in body {
            let (dst, input) = match ins {
                LoadConst { dst, constant } => (*dst, Input::Number(self.literal(*constant)?)),
                LoadGlobal { dst, symbol } => (*dst, self.binding(*symbol, false, false)?),
                Binary { op, lhs, rhs } => {
                    let l = regs.get_mut(*lhs as usize)?.take()?.number()?;
                    let r = match rhs {
                        BinaryOperand::Constant(id) => self.literal(*id)?,
                        BinaryOperand::Register(reg) => {
                            regs.get_mut(*reg as usize)?.take()?.number()?
                        }
                    };
                    (*lhs, Input::Number(self.binary(op, l, r)?))
                }
                GetProperty { dst, object, key } if dst == object => {
                    let Input::Array(array) = regs.get_mut(*object as usize)?.take()? else {
                        return None;
                    };
                    let index = regs.get_mut(*key as usize)?.take()?.number()?;
                    let result = self.slot(0);
                    self.ops.push(Operation::Read(result, array, index));
                    (*dst, Input::Number(result))
                }
                GetConstProperty { object, key } => {
                    let Value::Str(name) = self.chunk.constants.get(*key as usize)? else {
                        return None;
                    };
                    let input = regs.get_mut(*object as usize)?.take()?;
                    let result = match input {
                        Input::Row => {
                            let slot = self.slot(0);
                            self.ops.push(Operation::Field(slot, name, 0));
                            Input::Number(slot)
                        }
                        Input::Text(text) if name == "char_code_at" => Input::CodeAt(text),
                        _ => return None,
                    };
                    (*object, result)
                }
                Call { dst, callee, args } if dst == callee => {
                    let result = match regs.get_mut(*callee as usize)?.take()? {
                        Input::Function(f) => self.leaf(f, args, &mut regs)?,
                        Input::CodeAt(text) if args.len() == 1 => {
                            let index = regs.get_mut(args[0] as usize)?.take()?.number()?;
                            let result = self.slot(0);
                            self.ops.push(Operation::Code(result, text, index, 0, 0));
                            result
                        }
                        _ => return None,
                    };
                    (*dst, Input::Number(result))
                }
                StoreMove { symbol, src } | AddAssign { symbol, rhs: src } => {
                    let rhs = regs.get_mut(*src as usize)?.take()?.number()?;
                    if regs.iter().any(Option::is_some) {
                        return None;
                    }
                    let assign = matches!(ins, StoreMove { .. });
                    let dst = self.binding(*symbol, true, assign)?.number()?;
                    self.ops.push(if assign {
                        Operation::Set(dst, rhs)
                    } else {
                        Operation::Add(dst, dst, rhs)
                    });
                    continue;
                }
                StepBinding { symbol, delta } if regs.iter().all(Option::is_none) => {
                    let dst = self.binding(*symbol, true, false)?.number()?;
                    self.ops.push(Operation::Step(dst, i64::from(*delta)));
                    continue;
                }
                _ => return None,
            };
            if regs.get_mut(dst as usize)?.replace(input).is_some() {
                return None;
            }
        }
        let slots = outputs
            .iter()
            .map(|r| regs.get_mut(*r as usize)?.take()?.number())
            .collect::<Option<Vec<_>>>()?;
        (regs.iter().all(Option::is_none) && (!self.ops.is_empty() || !slots.is_empty()))
            .then_some(slots)
    }

    /// Execute one iteration with no hash lookups, argument vectors or temporary Values.
    #[inline]
    fn run(&mut self, row: Option<&Value>) -> Option<()> {
        let s = &mut self.slots;
        for op in &mut self.ops {
            match *op {
                Operation::Guard(a, b, test) => {
                    if !test(s[a], s[b]) {
                        return Some(());
                    }
                }
                Operation::Field(d, key, ref mut index) => {
                    let Value::Object(fields) = row? else {
                        return None;
                    };
                    s[d] = fields.integer_field(key, index)?;
                }
                Operation::Code(d, text, i, ref mut next, ref mut offset) => {
                    let index = usize::try_from(s[i].max(0)).ok()?;
                    if index < *next {
                        *next = 0;
                        *offset = 0;
                    }
                    let (skip, ch) = text[*offset..].char_indices().nth(index - *next)?;
                    *offset += skip + ch.len_utf8();
                    *next = index + 1;
                    s[d] = ch as i64;
                }
                Operation::Add(d, a, b) => s[d] = s[a].checked_add(s[b])?,
                Operation::Sub(d, a, b) => s[d] = s[a].checked_sub(s[b])?,
                Operation::Mul(d, a, b) => s[d] = s[a].checked_mul(s[b])?,
                Operation::Rem(d, a, b) => s[d] = s[a].checked_rem(s[b])?,
                Operation::Read(d, array, i) => {
                    let values = array.try_borrow().ok()?;
                    let Value::Int(n) = values.get(usize::try_from(s[i]).ok()?)? else {
                        return None;
                    };
                    s[d] = *n;
                }
                Operation::Set(d, a) => s[d] = s[a],
                Operation::Step(d, delta) => s[d] = s[d].checked_add(delta)?,
            }
        }
        Some(())
    }

    /// Preserve BT's numeric coercion for ordering and loose integer equality,
    /// even above the range where every integer has an exact f64 representation.
    fn comparison(op: &TokenKind) -> Option<fn(i64, i64) -> bool> {
        Some(match op {
            TokenKind::Equal => |a, b| a as f64 == b as f64,
            TokenKind::NotEqual => |a, b| a as f64 != b as f64,
            TokenKind::StrictEqual => |a, b| a == b,
            TokenKind::StrictNotEqual => |a, b| a != b,
            TokenKind::Less => |a, b| (a as f64) < b as f64,
            TokenKind::LessEqual => |a, b| (a as f64) <= b as f64,
            TokenKind::Greater => |a, b| a as f64 > b as f64,
            TokenKind::GreaterEqual => |a, b| a as f64 >= b as f64,
            _ => return None,
        })
    }

    /// A single trailing conditional may skip an update but cannot introduce
    /// a binding: its value would be undefined on a path that skips the write.
    fn lower_body(&mut self, body: &[Instruction], end: u32) -> Option<()> {
        use Instruction::*;
        if let Some(branch) = body.iter().position(|op| matches!(op, JumpIfFalse { .. })) {
            let (condition, update) = body.split_at(branch);
            let [prefix @ .., Binary {
                op,
                lhs,
                rhs: BinaryOperand::Constant(id),
            }] = condition
            else {
                return None;
            };
            let [JumpIfFalse { condition, target }, actions @ .., Jump { target: exit }] = update
            else {
                return None;
            };
            if lhs != condition
                || *target != end - 1
                || exit != target
                || actions.iter().any(|op| matches!(op, StoreMove { .. }))
            {
                return None;
            }
            let a = self.lower(prefix, &[*lhs])?[0];
            let b = self.literal(*id)?;
            self.ops.push(Operation::Guard(a, b, Self::comparison(op)?));
            self.lower(actions, &[])?;
        } else {
            self.lower(body, &[])?;
        }
        Some(())
    }

    /// Scan an immutably borrowed array. Reject unsupported reads before
    /// publishing any writes, including the final value visible after loop exit.
    fn scan(
        &mut self,
        items: &[Value],
        row: SymbolId,
        body: &[Instruction],
        end: u32,
    ) -> Option<()> {
        if items.len() < 8 {
            return None;
        }
        let slot = self.binding(row, true, true)?.number()?;
        match items.first()? {
            Value::Int(_) => {
                self.lower_body(body, end)?;
                for item in items {
                    let Value::Int(n) = item else {
                        return None;
                    };
                    self.slots[slot] = *n;
                    self.run(None)?;
                }
            }
            Value::Object(_) => {
                let binding = self.bindings.last_mut()?;
                binding.input = Input::Row;
                binding.written = false;
                self.lower_body(body, end)?;
                for item in items {
                    if !matches!(item, Value::Object(_)) {
                        return None;
                    }
                    self.run(Some(item))?;
                }
                self.result = Some((row, items.last()?.clone()));
            }
            _ => return None,
        }
        Some(())
    }

    /// Only publish results once the entire loop has succeeded.
    fn writes(self) -> Vec<(SymbolId, Value)> {
        self.bindings
            .iter()
            .filter(|b| b.written)
            .filter_map(|b| Some((b.symbol, Value::Int(self.slots[b.input.number()?]))))
            .chain(self.result)
            .collect()
    }

    /// Run a finite iterator or a simple comparison-controlled while loop.
    /// Never consume the real iterator: success jumps to its normal cleanup,
    /// failure leaves it at its original position for the ordinary VM.
    fn execute(&mut self, code: &[Instruction], registers: &[Value], end: u32) -> Option<()> {
        use Instruction::*;
        match code {
            [IterNext {
                iterator,
                key_symbol,
                value_symbol,
                jump_to_end,
            }, body @ ..]
                if *jump_to_end == end =>
            {
                let Value::Iterator(state) = registers.get(*iterator as usize)? else {
                    return None;
                };
                let state = state.try_borrow().ok()?;
                let ordinal = matches!(*state, super::IterState::Range(_));
                let seq = super::IntegerProgression::from_iterator(&state)?;
                let mut induction = |symbol| self.binding(symbol, true, true)?.number();
                let key = match key_symbol {
                    Some(id) => Some(induction(*id)?),
                    None => None,
                };
                let value = match value_symbol {
                    Some(id) => Some(induction(*id)?),
                    None => None,
                };
                // Repeat one literal suffix without a temporary string per iteration.
                // Cap speculative allocation and reject assignments to protected names.
                if let [LoadConst { dst, constant }, AddAssign { symbol, rhs }] = body {
                    if dst == rhs {
                        if let Value::Str(suffix) = self.chunk.constants.get(*constant as usize)? {
                            let name = self.chunk.symbols.name(*symbol)?;
                            if self.vm.global_constants.contains(name)
                                || Vm::is_native_constant_name(name)
                            {
                                return None;
                            }
                            let Input::Text(prefix) = self.binding(*symbol, false, false)? else {
                                return None;
                            };
                            let n = usize::try_from(seq.count).ok()?;
                            let bytes = suffix.len().checked_mul(n)?.checked_add(prefix.len())?;
                            if bytes > 8 * 1024 * 1024 {
                                return None;
                            }
                            let mut text = suffix.repeat(n);
                            if !prefix.is_empty() {
                                text.reserve(bytes - text.len());
                                text.insert_str(0, prefix);
                            }
                            self.result = Some((*symbol, Value::Str(text)));
                            if let Some(slot) = key {
                                self.slots[slot] = seq.last_key as i64;
                            }
                            if let Some(slot) = value {
                                self.slots[slot] = seq.last as i64;
                            }
                            return Some(());
                        }
                    }
                }
                // A single array append can consume any supported numeric expression
                // or an object of such expressions. Only freshly created numbers
                // and records can enter the suffix, so rollback never drops a handle.
                let mut output = None;
                let mut fields = Vec::new();
                let slots = match body {
                    [LoadGlobal { dst, symbol }, GetConstProperty { object, key }, expr @ .., Call {
                        dst: result,
                        callee,
                        args,
                    }, Pop { src }]
                        if dst == object
                            && object == callee
                            && result == src
                            && args.len() == 1 =>
                    {
                        let Value::Str(name) = self.chunk.constants.get(*key as usize)? else {
                            return None;
                        };
                        if name != "push" {
                            return None;
                        }
                        let Input::Array(items) = self.binding(*symbol, false, false)? else {
                            return None;
                        };
                        let slots = if let [init @ .., MakeObject { dst, entries }] = expr {
                            if *dst != args[0] || entries.is_empty() {
                                return None;
                            }
                            let mut outputs = Vec::with_capacity(entries.len());
                            for (key, reg) in entries {
                                fields.push(self.chunk.symbols.name(*key)?);
                                outputs.push(*reg);
                            }
                            self.lower(init, &outputs)?
                        } else {
                            self.lower(expr, args)?
                        };
                        // Reject aliasing reads, even when two names refer to the
                        // same array. In that case each append must be visible immediately.
                        if self.ops.iter().any(
                            |op| matches!(op, Operation::Read(_, a, _) if std::ptr::eq(*a, items)),
                        ) {
                            return None;
                        }
                        let mut dest = items.try_borrow_mut().ok()?;
                        // Bound speculative capacity even for a huge count that
                        // may immediately fail a type or subscript guard.
                        dest.reserve(seq.count.min(65_536) as usize);
                        output = Some((dest.len(), dest));
                        slots
                    }
                    _ => {
                        self.lower_body(body, end)?;
                        Vec::new()
                    }
                };
                // Intern the ordered shape once per batch. Duplicate fields need
                // IndexMap's usual last-write-wins behavior and first key order.
                let layout: Option<super::Rc<[String]>> = if !fields.is_empty()
                    && fields.len() <= crate::value::INLINE_FIELDS
                    && fields
                        .iter()
                        .enumerate()
                        .all(|(i, key)| !fields[..i].contains(key))
                {
                    Some(fields.iter().map(|key| (*key).to_owned()).collect())
                } else {
                    None
                };
                let step = (seq.last - seq.first) / (seq.count - 1);
                let mut current = seq.first as i64;
                for i in 0..seq.count as i64 {
                    if let Some(slot) = key {
                        self.slots[slot] = if ordinal { i } else { current };
                    }
                    if let Some(slot) = value {
                        self.slots[slot] = current;
                    }
                    if self.run(None).is_none() {
                        if let Some((start, values)) = &mut output {
                            values.truncate(*start);
                        }
                        return None;
                    }
                    if let Some((_, values)) = &mut output {
                        let value = if fields.is_empty() {
                            Value::Int(self.slots[slots[0]])
                        } else if let Some(keys) = &layout {
                            Value::integer_record(keys, &slots, &self.slots)
                        } else {
                            let mut obj = super::IndexMap::with_capacity(fields.len());
                            for (key, slot) in fields.iter().zip(&slots) {
                                obj.insert((*key).to_owned(), Value::Int(self.slots[*slot]));
                            }
                            Value::object(obj)
                        };
                        values.push(value);
                    }
                    // Both endpoints fit i64. The last increment is never observed.
                    current = current.wrapping_add(step as i64);
                }
            }
            [LoadGlobal { dst, symbol }, rest @ ..] => {
                let left = self.binding(*symbol, false, false)?.number()?;
                let (op, right, body) = match rest {
                    [Binary {
                        op,
                        lhs,
                        rhs: BinaryOperand::Constant(id),
                    }, JumpIfFalse { condition, target }, body @ ..]
                        if dst == lhs && lhs == condition && *target == end =>
                    {
                        (op, self.literal(*id)?, body)
                    }
                    [LoadGlobal {
                        dst: r,
                        symbol: other,
                    }, Binary {
                        op,
                        lhs,
                        rhs: BinaryOperand::Register(rhs),
                    }, JumpIfFalse { condition, target }, body @ ..]
                        if dst == lhs && lhs == condition && r == rhs && *target == end =>
                    {
                        (op, self.binding(*other, false, false)?.number()?, body)
                    }
                    _ => return None,
                };
                let test = Self::comparison(op)?;
                if !test(self.slots[left], self.slots[right]) {
                    return None;
                }
                self.lower_body(body, end)?;
                while test(self.slots[left], self.slots[right]) {
                    self.run(None)?;
                }
            }
            _ => return None,
        }
        Some(())
    }
}

impl Vm {
    /// Resolve a pure callback once per array. Only parameter reads, integer
    /// captures and arithmetic are allowed, so no callback can observe the
    /// partial output or change a captured value while the plan is executing.
    pub(super) fn integer_transform(
        &self,
        function: &FunctionChunk,
        captures: Option<&[Option<super::LocalCell>]>,
        source: &[Value],
        filter: bool,
    ) -> Option<Vec<Value>> {
        use Instruction::*;
        let chunk = &function.chunk;
        if source.len() < 8
            || !matches!(source.first(), Some(Value::Int(_)))
            || chunk.register_count as usize > MAX_PLAN_REGISTERS
        {
            return None;
        }
        let [param] = function.params.as_slice() else {
            return None;
        };
        let [body @ .., Return { src }, Halt] = chunk.code.as_slice() else {
            return None;
        };
        let mut plan = Plan::new(self, chunk, None);
        let input = plan.slot(0);
        for ins in body {
            match ins {
                LoadGlobal { symbol, .. } => {
                    let slot = if *symbol == param.symbol {
                        input
                    } else if !chunk.is_local(*symbol) {
                        let cell = captures?
                            .get(*symbol as usize)?
                            .as_ref()?
                            .try_borrow()
                            .ok()?;
                        let Value::Int(value) = cell.as_ref()? else {
                            return None;
                        };
                        plan.slot(*value)
                    } else {
                        return None;
                    };
                    plan.bindings.push(Binding {
                        symbol: *symbol,
                        input: Input::Number(slot),
                        written: false,
                    });
                }
                LoadConst { .. } | Binary { .. } => {}
                _ => return None,
            }
        }

        // Keep the final comparison separate so map returns real booleans.
        let comparison = match body {
            [prefix @ .., Binary { op, lhs, rhs }] if lhs == src => {
                Plan::comparison(op).map(|test| (prefix, rhs, test))
            }
            _ => None,
        };
        let (left, predicate) = if let Some((prefix, rhs, test)) = comparison {
            let (a, b) = match rhs {
                BinaryOperand::Constant(id) => {
                    (plan.lower(prefix, &[*src])?[0], plan.literal(*id)?)
                }
                BinaryOperand::Register(r) => {
                    let slots = plan.lower(prefix, &[*src, *r])?;
                    (slots[0], slots[1])
                }
            };
            (a, Some((test, b)))
        } else {
            (plan.lower(body, &[*src])?[0], None)
        };
        let mut output = Vec::with_capacity(if filter { 0 } else { source.len() });
        for item in source {
            let Value::Int(value) = item else {
                return None;
            };
            plan.slots[input] = *value;
            plan.run(None)?;
            let n = plan.slots[left];
            let result = predicate.map(|(test, right)| test(n, plan.slots[right]));
            if !filter {
                output.push(result.map_or(Value::Int(n), Value::Bool));
            } else if result.unwrap_or(n != 0) {
                output.push(Value::Int(*value));
            }
        }
        Some(output)
    }

    /// Try a read-only array loop before constructing the iterator snapshot.
    /// Both guard kinds retain the original bytecode for dynamic input, mutation,
    /// unsupported calls, overflow or a change of type partway through the array.
    pub(super) fn array_loop_writes(
        &self,
        chunk: &Chunk,
        locals: Option<&LocalScope>,
        array: &RefCell<Vec<Value>>,
        dst: Register,
        ip: usize,
    ) -> Option<(usize, Vec<(SymbolId, Value)>)> {
        use Instruction::*;
        let [guard, IterNext {
            iterator,
            key_symbol: None,
            value_symbol: Some(row),
            jump_to_end,
        }] = chunk.code.get(ip + 1..ip + 3)?
        else {
            return None;
        };
        let end = *jump_to_end as usize;
        if *iterator != dst || chunk.register_count as usize > MAX_PLAN_REGISTERS {
            return None;
        }
        match guard {
            TrySum { .. } => {}
            TryIntegerLoop { end } if end == jump_to_end => {}
            _ => return None,
        }
        let [body @ .., Jump { target }] = chunk.code.get(ip + 3..end)? else {
            return None;
        };
        if *target as usize != ip + 2 || body.len() + 1 > MAX_LOOP_INSTRUCTIONS {
            return None;
        }
        let mut plan = Plan::new(self, chunk, locals);
        let items = array.try_borrow().ok()?;
        if plan.scan(&items, *row, body, *jump_to_end).is_none() {
            let writes = self.batch_scan(chunk, locals, &items, *row, ip + 3, end - 1)?;
            return Some((end, writes));
        }
        Some((end, plan.writes()))
    }

    /// Produce validated writes only after all iterations have succeeded.
    /// Request frames retain the normal dispatcher's precise deadline checkpoints.
    pub(super) fn integer_loop_writes(
        &self,
        chunk: &Chunk,
        locals: Option<&LocalScope>,
        registers: &[Value],
        ip: usize,
        end: u32,
    ) -> Option<Vec<(SymbolId, Value)>> {
        let code = chunk.code.get(ip + 1..end as usize)?;
        let (Instruction::Jump { target }, code) = code.split_last()? else {
            return None;
        };
        // Limit speculative work and temporary storage independently of script size.
        if *target as usize != ip + 1
            || code.len() > MAX_LOOP_INSTRUCTIONS
            || chunk.register_count as usize > MAX_PLAN_REGISTERS
        {
            return None;
        }
        let mut plan = Plan::new(self, chunk, locals);
        plan.execute(code, registers, end)?;
        Some(plan.writes())
    }
}
