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
    /// Object identity is shared across names, including aliases.
    Object(&'a crate::value::BtObject),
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
    /// Skip a conditional block, then resume any unconditional suffix.
    Guard(usize, usize, fn(i64, i64) -> bool, usize),
    /// Execute a local-only function with the current numeric arguments.
    Invoke(usize, &'a FunctionChunk, Box<[usize]>),
    /// Call a validated recurrence with this iteration's numeric inputs.
    Recur(usize, [usize; 2], Box<Recurrence>),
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

/// One existing integer property. An alias uses the same slot, and writes
/// become visible outside this plan only after all iterations succeed.
struct FieldSlot<'a> {
    /// The receiver identity, independent of the variable used to access it.
    receiver: &'a crate::value::BtObject,
    /// Key borrowed from immutable bytecode.
    key: &'a str,
    /// Numeric storage used throughout the loop.
    slot: usize,
    /// A read-only property never needs to expand its compact representation.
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
    /// At most one slot per distinct property in the bounded loop body.
    fields: Vec<FieldSlot<'a>>,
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
            fields: Vec::new(),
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
            Some(Value::Object(obj)) if !write => Input::Object(obj),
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

    /// Resolve an integer field once. Reject writes during array traversal
    /// because the current row may alias an earlier receiver.
    fn field(
        &mut self,
        receiver: &'a crate::value::BtObject,
        key: &'a str,
        write: bool,
    ) -> Option<usize> {
        if write
            && self
                .bindings
                .iter()
                .any(|binding| matches!(binding.input, Input::Row))
        {
            return None;
        }
        if let Some(field) = self
            .fields
            .iter_mut()
            .find(|f| std::ptr::eq(f.receiver, receiver) && f.key == key)
        {
            field.written |= write;
            return Some(field.slot);
        }
        let slot = self.slot(receiver.integer_field(key, &mut 0)?);
        self.fields.push(FieldSlot {
            receiver,
            key,
            slot,
            written: write,
        });
        Some(slot)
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
        let mut instructions = body.iter();
        while let Some(ins) = instructions.next() {
            let (dst, input) = match ins {
                LoadConst { dst, constant } => {
                    let input = match self.chunk.constants.get(*constant as usize)? {
                        Value::Str(text) => Input::Text(text),
                        Value::Int(n) => Input::Number(self.slot(*n)),
                        _ => return None,
                    };
                    (*dst, input)
                }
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
                GetProperty {
                    dst,
                    object,
                    key: BinaryOperand::Register(key),
                } if dst == object => {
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
                        Input::Object(receiver) => {
                            Input::Number(self.field(receiver, name, false)?)
                        }
                        Input::Text(text) if name == "char_code_at" => Input::CodeAt(text),
                        _ => return None,
                    };
                    (*object, result)
                }
                SetProperty {
                    object,
                    key: BinaryOperand::Constant(id),
                    value,
                } => {
                    // A discarded field assignment must consume exactly its own
                    // expression. A live result could observe a later field update.
                    let Input::Object(receiver) = regs.get_mut(*object as usize)?.take()? else {
                        return None;
                    };
                    let rhs = regs.get_mut(*value as usize)?.take()?.number()?;
                    let Value::Str(key) = self.chunk.constants.get(*id as usize)? else {
                        return None;
                    };
                    let (Some(Move { dst, src, .. }), Some(Pop { src: discard })) =
                        (instructions.next(), instructions.next())
                    else {
                        return None;
                    };
                    if dst != object
                        || src != value
                        || discard != object
                        || regs.iter().any(Option::is_some)
                    {
                        return None;
                    }
                    let slot = self.field(receiver, key, true)?;
                    self.ops.push(Operation::Set(slot, rhs));
                    continue;
                }
                Call { dst, callee, args } if dst == callee => {
                    let result = match regs.get_mut(*callee as usize)?.take()? {
                        // A string literal or read-only binding is invariant. Fold only
                        // proven pure pipelines that end in a scalar length. A later
                        // write to the binding invalidates the entire plan.
                        Input::Function(f)
                            if args.len() == 1
                                && matches!(regs.get(args[0] as usize)?, Some(Input::Text(_))) =>
                        {
                            let Input::Text(text) = regs.get_mut(args[0] as usize)?.take()? else {
                                return None;
                            };
                            let chain = super::batch::TextChain::compile(f)?;
                            let Value::Int(n) = chain.eval(Value::Str(text.to_owned()))? else {
                                return None;
                            };
                            self.slot(n)
                        }
                        Input::Function(f) if f.chunk.code.len() <= 5 => {
                            self.leaf(f, args, &mut regs)?
                        }
                        Input::Function(f)
                            if f.params.len() == args.len()
                                && f.chunk.code.len() <= MAX_LOOP_INSTRUCTIONS
                                && (f.chunk.register_count as usize) < CALL_SLOTS
                                && f.chunk.local_symbols.len() <= CALL_SLOTS
                                && f.chunk.code.iter().all(|op| match op {
                                    LoadGlobal { symbol, .. } => f.chunk.is_local(*symbol),
                                    Call { .. } | TryIntegerLoop { .. } => false,
                                    _ => true,
                                }) =>
                        {
                            let inputs = args
                                .iter()
                                .map(|a| regs.get_mut(*a as usize)?.take()?.number())
                                .collect::<Option<Box<[_]>>>()?;
                            let result = self.slot(0);
                            self.ops.push(Operation::Invoke(result, f, inputs));
                            result
                        }
                        Input::Function(f)
                            if f.params.len() == args.len()
                                && f.chunk.code.len() <= MAX_LOOP_INSTRUCTIONS
                                && (f.chunk.register_count as usize) < CALL_SLOTS
                                && f.chunk.local_symbols.len() <= CALL_SLOTS =>
                        {
                            // The plan cannot write a function binding. Reuse its
                            // validated code, never results from another iteration.
                            let plan = Recurrence::compile(self.vm, f)?;
                            let mut inputs = [self.slot(0); 2];
                            for (slot, r) in inputs.iter_mut().zip(args) {
                                *slot = regs.get_mut(*r as usize)?.take()?.number()?;
                            }
                            let result = self.slot(0);
                            self.ops
                                .push(Operation::Recur(result, inputs, Box::new(plan)));
                            result
                        }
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
        let mut ops = self.ops.iter_mut();
        while let Some(op) = ops.next() {
            match *op {
                Operation::Guard(a, b, test, skip) => {
                    if !test(s[a], s[b]) && skip > 0 {
                        ops.nth(skip - 1)?;
                    }
                }
                Operation::Invoke(dst, function, ref inputs) => {
                    let mut locals = [Scalar::Unset; CALL_SLOTS];
                    for (param, slot) in function.params.iter().zip(inputs.iter()) {
                        *locals.get_mut(param.symbol as usize)? = Scalar::Int(s[*slot]);
                    }
                    let mut call = IntegerCall {
                        vm: self.vm,
                        function,
                        recursive: None,
                        remaining: MAX_LOOP_INSTRUCTIONS,
                    };
                    s[dst] = call.run(locals, 0)?.number()?;
                }
                Operation::Field(d, key, ref mut index) => {
                    let Value::Object(fields) = row? else {
                        return None;
                    };
                    s[d] = fields.integer_field(key, index)?;
                }
                Operation::Recur(d, [a, b], ref mut plan) => {
                    plan.memo.fill(None);
                    let mut remaining = CALL_WORK;
                    s[d] = plan.run([s[a], s[b]], CALL_DEPTH, &mut remaining)?;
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

    /// A single forward conditional may skip an update but cannot introduce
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
            let [JumpIfFalse { condition, target }, rest @ ..] = update else {
                return None;
            };
            let tail_len = (end.checked_sub(1)?.checked_sub(*target)?) as usize;
            let (then, tail) = rest.split_at_checked(rest.len().checked_sub(tail_len)?)?;
            let [actions @ .., Jump { target: exit }] = then else {
                return None;
            };
            if lhs != condition
                || exit != target
                || actions.iter().any(|op| matches!(op, StoreMove { .. }))
            {
                return None;
            }
            let a = self.lower(prefix, &[*lhs])?[0];
            let b = self.literal(*id)?;
            let guard = self.ops.len();
            let test = Self::comparison(op)?;
            self.ops.push(Operation::Guard(a, b, test, 0));
            self.lower(actions, &[])?;
            self.ops[guard] = Operation::Guard(a, b, test, self.ops.len() - guard - 1);
            if !tail.is_empty() {
                self.lower(tail, &[])?;
            }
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
        for field in self.fields.into_iter().filter(|field| field.written) {
            // All fields were resolved before execution, and no VM callback
            // or structural mutation can run between resolution and commit.
            field.receiver.borrow_mut()[field.key] = Value::Int(self.slots[field.slot]);
        }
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

/// A private call frame never holds heap values or externally visible bindings.
#[derive(Clone, Copy)]
enum Scalar {
    /// Reading an uninitialized slot requires ordinary empty-value semantics.
    Unset,
    /// An unboxed integer.
    Int(i64),
    /// Keep comparison results distinct from numbers on return.
    Bool(bool),
    /// A resolved call to this exact function, including the defining chunk.
    Recursive,
}

impl Scalar {
    /// Reject coercions before they can change the result of an expression.
    #[inline]
    fn number(self) -> Option<i64> {
        if let Self::Int(n) = self {
            Some(n)
        } else {
            None
        }
    }

    /// Compare in the same numeric domain as the ordinary VM.
    #[inline]
    fn binary(op: &TokenKind, a: i64, b: i64) -> Option<Self> {
        Some(match op {
            TokenKind::Plus => Self::Int(a.checked_add(b)?),
            TokenKind::Minus => Self::Int(a.checked_sub(b)?),
            TokenKind::Multiply => Self::Int(a.checked_mul(b)?),
            TokenKind::Modulo => Self::Int(a.checked_rem(b)?),
            _ => Self::Bool(Plan::comparison(op)?(a, b)),
        })
    }

    /// Materialize a result only when leaving scalar execution.
    #[inline]
    fn value(self) -> Option<Value> {
        match self {
            Self::Int(n) => Some(Value::Int(n)),
            Self::Bool(b) => Some(Value::Bool(b)),
            _ => None,
        }
    }
}

/// Bound scratch space and total speculative work, even for nonterminating
/// bytecode. No validation or resolution survives the outermost invocation.
struct IntegerCall<'a> {
    /// Read-only VM used to resolve the actual target of a recursive call.
    vm: &'a Vm,
    /// The function is never looked up by its declared name alone.
    function: &'a FunctionChunk,
    /// A verified global binding stays stable because no writes can escape.
    recursive: Option<SymbolId>,
    /// Shared across child calls and backwards branches.
    remaining: usize,
}

/// Keep stack use independent of the declared size of a script.
const CALL_SLOTS: usize = 16;
/// Both recursive execution paths fall back before growing beyond this depth.
const CALL_DEPTH: u8 = 24;
/// Bound speculative instructions across all descendants of an outer call.
const CALL_WORK: usize = 1 << 21;
/// A power of two so a collision requires one mask and two equality checks.
const MEMO_CAPACITY: usize = 64;

/// One comparison and its terminal value, all indexed into numeric slots.
struct BaseCase {
    /// Left comparison input.
    left: usize,
    /// Right comparison input.
    right: usize,
    /// Use the ordinary VM's integer comparison rules.
    test: fn(i64, i64) -> bool,
    /// Slot to return on success.
    result: usize,
}

/// Arithmetic and calls consume earlier slots and append a single result.
#[derive(Clone, Copy)]
enum RecStep {
    /// Checked addition.
    Add(usize, usize),
    /// Checked subtraction.
    Sub(usize, usize),
    /// Checked multiplication.
    Mul(usize, usize),
    /// Checked remainder.
    Rem(usize, usize),
    /// A call to this exact function, with one or two integer arguments.
    Call(usize, usize),
}

/// A completed pure call. A hash collision must compare both full arguments.
#[derive(Clone, Copy)]
struct MemoEntry {
    /// Exact values of both inputs, with zero for an absent second argument.
    inputs: [i64; 2],
    /// Remaining depth when the result was proved.
    depth: u8,
    /// No references or runtime objects can escape a speculative frame.
    value: i64,
}

/// Lower a small integer recurrence once per outer invocation. Inputs and
/// literals are immutable, so recursive calls only need a compact value array.
/// No writes, dynamic conversions, closures or back edges are accepted.
struct Recurrence {
    /// Initial values for the parameter, constant and result slots.
    slots: [i64; CALL_SLOTS],
    /// Terminal comparisons, evaluated in source order.
    bases: Vec<BaseCase>,
    /// Straight-line expression after the terminal cases.
    steps: Vec<RecStep>,
    /// Index of the first computed result after parameters and constants.
    start: usize,
    /// The expression's final result slot.
    result: usize,
    /// Bound total work independently of the call-depth limit.
    cost: usize,
    /// One small direct-mapped table only for branching recursion.
    memo: Vec<Option<MemoEntry>>,
}

impl Recurrence {
    /// Require an entire checked instruction sequence, including the owner
    /// of every self call. Unsupported code remains in the scalar interpreter.
    fn compile(vm: &Vm, f: &FunctionChunk) -> Option<Self> {
        use Instruction::*;
        let chunk = &f.chunk;
        let mut code = chunk.code.as_slice();
        if !matches!(f.params.len(), 1 | 2)
            || !matches!(code.get(2), Some(JumpIfFalse { .. }))
            || chunk.constants.len() > 6
            || !code.iter().any(|op| matches!(op, Call { .. }))
        {
            return None;
        }
        let param = |id| f.params.iter().rposition(|p| p.symbol == id);
        let start = 2 + chunk.constants.len();
        let mut slots = [0; CALL_SLOTS];
        for (index, value) in chunk.constants.iter().enumerate() {
            let Value::Int(n) = value else { return None };
            slots[index + 2] = *n;
        }
        let literal = |id: u32| (id < chunk.constants.len() as u32).then_some(id as usize + 2);
        let load = |op: &Instruction, reg| match *op {
            LoadGlobal { dst, symbol } if dst == reg => param(symbol),
            LoadConst { dst, constant } if dst == reg => literal(constant),
            _ => None,
        };
        let mut bases = Vec::with_capacity(2);
        while let [a, Binary {
            op,
            lhs,
            rhs: BinaryOperand::Constant(b),
        }, JumpIfFalse { condition, target }, value, Return { src }, Jump { target: end }, rest @ ..] =
            code
        {
            if lhs != condition || target != end || *end as usize != chunk.code.len() - rest.len() {
                return None;
            }
            bases.push(BaseCase {
                left: load(a, *lhs)?,
                right: literal(*b)?,
                test: Plan::comparison(op)?,
                result: load(value, *src)?,
            });
            code = rest;
        }
        if let [a, b, Binary {
            op,
            lhs,
            rhs: BinaryOperand::Register(rhs),
        }, JumpIfFalse { condition, target }, value, Return { src }, Jump { target: end }, rest @ ..] =
            code
        {
            if lhs != condition
                || lhs == rhs
                || target != end
                || *end as usize != chunk.code.len() - rest.len()
            {
                return None;
            }
            bases.push(BaseCase {
                left: load(a, *lhs)?,
                right: load(b, *rhs)?,
                test: Plan::comparison(op)?,
                result: load(value, *src)?,
            });
            code = rest;
        }
        let [body @ .., Return { src }, Halt] = code else {
            return None;
        };
        if bases.is_empty() || body.len() > 32 {
            return None;
        }
        // Register aliases point at immutable slots. A function marker can
        // only be consumed by a call, never as an ordinary integer operand.
        const SELF: usize = usize::MAX;
        let mut regs = [None; CALL_SLOTS];
        let mut calls = 0;
        let mut steps = Vec::with_capacity(body.len().min(8));
        for op in body {
            let number = |r: Register| regs[r as usize].filter(|&i| i != SELF);
            let (dst, step) = match *op {
                LoadConst { dst, constant } => {
                    regs[dst as usize] = Some(literal(constant)?);
                    continue;
                }
                LoadGlobal { dst, symbol } => {
                    regs[dst as usize] = Some(if chunk.is_local(symbol) {
                        param(symbol)?
                    } else {
                        IntegerCall::verify_owner(vm, f, symbol)?;
                        SELF
                    });
                    continue;
                }
                Binary { ref op, lhs, rhs } => {
                    let a = number(lhs)?;
                    let b = match rhs {
                        BinaryOperand::Constant(c) => literal(c)?,
                        BinaryOperand::Register(r) => number(r)?,
                    };
                    (
                        lhs,
                        match op {
                            TokenKind::Plus => RecStep::Add(a, b),
                            TokenKind::Minus => RecStep::Sub(a, b),
                            TokenKind::Multiply => RecStep::Mul(a, b),
                            TokenKind::Modulo => RecStep::Rem(a, b),
                            _ => return None,
                        },
                    )
                }
                Call {
                    dst,
                    callee,
                    ref args,
                } if regs[callee as usize] == Some(SELF) && args.len() == f.params.len() => {
                    calls += 1;
                    let b = if args.len() == 2 { number(args[1])? } else { 1 };
                    (dst, RecStep::Call(number(args[0])?, b))
                }
                _ => return None,
            };
            regs[dst as usize] = Some(start + steps.len());
            steps.push(step);
        }
        let result = regs[*src as usize]?;
        if calls == 0 || start + steps.len() > CALL_SLOTS || result == SELF {
            return None;
        }
        Some(Self {
            slots,
            bases,
            steps,
            start,
            result,
            cost: chunk.code.len(),
            memo: if calls > 1 {
                vec![None; MEMO_CAPACITY]
            } else {
                Vec::new()
            },
        })
    }

    /// Stay within the scalar interpreter's work and depth limits. A single
    /// recursive edge has no siblings and never needs a lookup or allocation.
    fn run(&mut self, inputs: [i64; 2], depth: u8, remaining: &mut usize) -> Option<i64> {
        *remaining = remaining.checked_sub(self.cost)?;
        let mut s = self.slots;
        [s[0], s[1]] = inputs;
        for base in &self.bases {
            if (base.test)(s[base.left], s[base.right]) {
                return Some(s[base.result]);
            }
        }
        let index =
            (inputs[0] as usize ^ (inputs[1] as usize).wrapping_mul(37)) & (MEMO_CAPACITY - 1);
        // A result computed with a smaller allowance is safe at a larger
        // allowance too. Never let a hit bypass the remaining depth guard.
        if let Some(Some(hit)) = self.memo.get(index) {
            if hit.inputs == inputs && hit.depth <= depth {
                return Some(hit.value);
            }
        }
        for i in 0..self.steps.len() {
            s[self.start + i] = match self.steps[i] {
                RecStep::Add(a, b) => s[a].checked_add(s[b])?,
                RecStep::Sub(a, b) => s[a].checked_sub(s[b])?,
                RecStep::Mul(a, b) => s[a].checked_mul(s[b])?,
                RecStep::Rem(a, b) => s[a].checked_rem(s[b])?,
                RecStep::Call(a, b) => self.run([s[a], s[b]], depth.checked_sub(1)?, remaining)?,
            };
        }
        let value = s[self.result];
        if let Some(slot) = self.memo.get_mut(index) {
            *slot = Some(MemoEntry {
                inputs,
                depth,
                value,
            });
        }
        Some(value)
    }
}

impl IntegerCall<'_> {
    /// Require the original owner even if another script declares an identically named function.
    fn verify_owner(vm: &Vm, function: &FunctionChunk, symbol: SymbolId) -> Option<()> {
        let name = function.chunk.symbols.name(symbol)?;
        let Value::BoundFunction(id, owner) = vm.global_value_for_name(name)? else {
            return None;
        };
        std::ptr::eq(owner.functions.get(id)?, function).then_some(())
    }

    /// Reuse a successful lookup only within this isolated arithmetic frame.
    fn resolve_self(&mut self, symbol: SymbolId) -> Option<Scalar> {
        if self.recursive != Some(symbol) {
            Self::verify_owner(self.vm, self.function, symbol)?;
            self.recursive = Some(symbol);
        }
        Some(Scalar::Recursive)
    }

    /// Interpret only reached instructions. Side effects, dynamic coercions, and
    /// arithmetic errors restart the original frame before any state is published.
    fn run(&mut self, mut locals: [Scalar; CALL_SLOTS], depth: u8) -> Option<Scalar> {
        use Instruction::*;
        let function = self.function;
        let chunk = &function.chunk;
        let code = &chunk.code;
        self.remaining = self.remaining.checked_sub(code.len())?;
        let mut regs = [Scalar::Unset; CALL_SLOTS];
        let mut ip = 0;
        let constant = |id: u32| match chunk.constants.get(id as usize)? {
            Value::Int(n) => Some(*n),
            _ => None,
        };
        loop {
            let op = code.get(ip)?;
            ip += 1;
            match *op {
                LoadConst { dst, constant: id } => regs[dst as usize] = Scalar::Int(constant(id)?),
                LoadGlobal { dst, symbol } => {
                    regs[dst as usize] = if chunk.is_local(symbol) {
                        locals[symbol as usize]
                    } else {
                        self.resolve_self(symbol)?
                    };
                }
                StoreMove { symbol, src } | StoreGlobal { symbol, src }
                    if chunk.is_local(symbol) =>
                {
                    locals[symbol as usize] = regs[src as usize];
                }
                Binary { ref op, lhs, rhs } => {
                    let b = match rhs {
                        BinaryOperand::Register(r) => regs[r as usize].number()?,
                        BinaryOperand::Constant(c) => constant(c)?,
                    };
                    let slot = &mut regs[lhs as usize];
                    *slot = Scalar::binary(op, slot.number()?, b)?;
                }
                AddAssign { symbol, rhs } if chunk.is_local(symbol) => {
                    let n = &mut locals[symbol as usize];
                    *n = Scalar::Int(n.number()?.checked_add(regs[rhs as usize].number()?)?);
                }
                StepBinding { symbol, delta } if chunk.is_local(symbol) => {
                    let n = &mut locals[symbol as usize];
                    *n = Scalar::Int(n.number()?.checked_add(i64::from(delta))?);
                }
                JumpIfFalse { condition, target } if target as usize >= ip => {
                    match regs[condition as usize] {
                        Scalar::Bool(false) | Scalar::Int(0) => ip = target as usize,
                        Scalar::Bool(true) | Scalar::Int(_) => (),
                        _ => return None,
                    }
                }
                Jump { target } => {
                    if (target as usize) < ip {
                        self.remaining = self.remaining.checked_sub(code.len())?;
                    }
                    ip = target as usize;
                }
                TryIntegerLoop { .. } => (),
                Call {
                    callee,
                    ref args,
                    dst,
                } if depth > 0
                    && matches!(regs[callee as usize], Scalar::Recursive)
                    && args.len() == function.params.len() =>
                {
                    let mut child = [Scalar::Unset; CALL_SLOTS];
                    for (param, reg) in function.params.iter().zip(args) {
                        child[param.symbol as usize] = Scalar::Int(regs[*reg as usize].number()?);
                    }
                    regs[dst as usize] = self.run(child, depth - 1)?;
                }
                Return { src } => return Some(regs[src as usize]),
                _ => return None,
            }
        }
    }
}

impl Vm {
    /// Run small local integer functions with branches, loops and direct
    /// recursion. Methods, captures and deadline-bearing calls stay in the VM.
    pub(super) fn integer_function(
        &self,
        function: &FunctionChunk,
        args: &[Value],
    ) -> Option<Value> {
        let chunk = &function.chunk;
        if !matches!(args.first(), Some(Value::Int(_)))
            || args.len() != function.params.len()
            || chunk.register_count as usize >= CALL_SLOTS
            || chunk.local_symbols.len() > CALL_SLOTS
            || chunk.code.len() > 128
        {
            return None;
        }
        if let Some(mut plan) = Recurrence::compile(self, function) {
            let mut inputs = [0; 2];
            for (slot, value) in inputs.iter_mut().zip(args) {
                let Value::Int(n) = value else { return None };
                *slot = *n;
            }
            let mut remaining = CALL_WORK;
            return plan.run(inputs, CALL_DEPTH, &mut remaining).map(Value::Int);
        }
        let mut locals = [Scalar::Unset; CALL_SLOTS];
        for (param, arg) in function.params.iter().zip(args) {
            let Value::Int(n) = arg else { return None };
            *locals.get_mut(param.symbol as usize)? = Scalar::Int(*n);
        }
        IntegerCall {
            vm: self,
            function,
            recursive: None,
            remaining: CALL_WORK,
        }
        .run(locals, CALL_DEPTH)?
        .value()
    }

    /// Reuse the same comparison and arithmetic rules in mixed-value frames.
    #[inline]
    pub(super) fn integer_binary(op: &TokenKind, a: i64, b: i64) -> Option<Value> {
        Scalar::binary(op, a, b)?.value()
    }
}
