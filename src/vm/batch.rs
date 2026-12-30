//! Execute short, forward-only array bodies with private scalar bindings.
//!
//! No arbitrary calls, property writes or mutable references enter this evaluator.
//! A failed guard drops the speculative results before ordinary execution starts.

use super::{
    BinaryOperand, Chunk, Instruction, LocalCell, LocalScope, LocalSlot, SymbolId, TokenKind,
    Value, Vm,
};
use std::cell::RefCell;
use std::rc::Rc;

/// Pure operations that can consume a temporary string without cloning it.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum TextOp {
    /// Remove leading and trailing Unicode whitespace.
    Trim,
    /// Remove leading whitespace.
    Start,
    /// Remove trailing whitespace.
    End,
    /// Convert to lowercase using Unicode semantics.
    Lower,
    /// Convert to uppercase using Unicode semantics.
    Upper,
    /// Count Unicode scalar values and finish the chain.
    Len,
}

impl TextOp {
    /// Resolve only known, side-effect-free methods with no supplied arguments.
    #[inline]
    pub(super) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "trim" => Self::Trim,
            "trim_start" => Self::Start,
            "trim_end" => Self::End,
            "to_lowercase" => Self::Lower,
            "to_uppercase" => Self::Upper,
            "len" => Self::Len,
            _ => return None,
        })
    }

    /// Reuse the temporary's allocation. Unicode case conversion can change
    /// the number of bytes or characters and must use the full conversion.
    #[inline]
    pub(super) fn apply(self, value: &mut Value) -> Option<()> {
        let Value::Str(s) = value else { return None };
        match self {
            Self::Trim | Self::Start | Self::End => {
                if self != Self::Start {
                    s.truncate(s.trim_end().len());
                }
                if self != Self::End {
                    let start = s.len() - s.trim_start().len();
                    if start > 0 {
                        s.drain(..start);
                    }
                }
            }
            Self::Lower if s.is_ascii() => s.make_ascii_lowercase(),
            Self::Upper if s.is_ascii() => s.make_ascii_uppercase(),
            Self::Lower => *s = s.to_lowercase(),
            Self::Upper => *s = s.to_uppercase(),
            Self::Len => *value = Value::Int(s.chars().count() as i64),
        }
        Some(())
    }
}

/// Select output storage without allocating a result array for each().
#[derive(Clone, Copy)]
pub(super) enum Transform {
    /// Return the mapped values.
    Map,
    /// Preserve selected source values.
    Filter,
    /// Return the original array after committing captured writes.
    Each,
}

impl Transform {
    /// Avoid preallocating a full array for an empty or sparse filter.
    fn output(self, len: usize) -> Vec<Value> {
        Vec::with_capacity(match self {
            Self::Map => len,
            Self::Filter => len.min(64),
            Self::Each => 0,
        })
    }

    /// Estimate selectivity once after observing the first 64 matches.
    #[inline]
    fn select(output: &mut Vec<Value>, item: &Value, index: usize, len: usize) {
        if output.len() == 64 {
            let estimate = len.saturating_mul(65) / (index + 1);
            output.reserve(estimate.saturating_sub(64).min(8192));
        }
        output.push(match item {
            Value::Object(obj) => Value::Object(Rc::clone(obj)),
            _ => item.clone(),
        });
    }
}

/// The same symbol may be read repeatedly but only needs one frame lookup.
struct Batch<'a> {
    /// Owner of the immutable constants and instructions.
    chunk: &'a Chunk,
    /// Instruction positions of this body in the original chunk.
    start: usize,
    /// Exclusive end, omitting the back edge or terminal return.
    end: usize,
    /// Parameter or induction variable borrowed directly from the source array.
    row: SymbolId,
    /// Private registers reused on each invocation.
    regs: Vec<Value>,
    /// Primitive local, captured and global inputs indexed by symbol ID.
    vars: Vec<Option<Value>>,
    /// Record actual writes, including those behind conditional branches.
    dirty: Vec<bool>,
    /// Reset callback locals between invocations, never the captured cells.
    reset: Vec<usize>,
    /// Last successful position of each field, verified on every row.
    positions: Vec<usize>,
    /// Pure global string functions resolved for this invocation alone.
    functions: Vec<(SymbolId, TextChain)>,
}

/// A prepared batch can only observe ordinary scalar values or strings.
fn primitive(value: &Value) -> Option<Value> {
    match value {
        Value::Str(s) => Some(Value::Str(s.clone())),
        _ => value.copy_scalar(),
    }
}

impl<'a> Batch<'a> {
    /// Bind variables once. Callback writes must be local or captured, while
    /// loop writes must target ordinary slots for which delayed assignment is safe.
    fn prepare(
        vm: &Vm,
        chunk: &'a Chunk,
        range: std::ops::Range<usize>,
        row: SymbolId,
        locals: Option<&LocalScope>,
        callback: Option<&[Option<LocalCell>]>,
    ) -> Option<Self> {
        use Instruction::*;
        let len = chunk.symbols.len();
        if len > 256 || chunk.register_count > 128 || range.len() > 64 {
            return None;
        }
        let mut vars = vec![None; len];
        let mut reset = Vec::new();
        let mut functions = Vec::new();
        let mut seen = vec![false; len];
        let mut cells = Vec::new();
        for (offset, op) in chunk.code.get(range.clone())?.iter().enumerate() {
            let (symbol, write) = match op {
                LoadGlobal { symbol, .. } => (*symbol, false),
                StoreMove { symbol, .. }
                | StoreGlobal { symbol, .. }
                | AddAssign { symbol, .. }
                | StepBinding { symbol, .. } => (*symbol, true),
                Jump { target }
                | JumpIfFalse { target, .. }
                | KeepIfFalse { target, .. }
                | KeepIfTrue { target, .. }
                | KeepIfNotNullish { target, .. } => {
                    if *target as usize <= range.start + offset || *target as usize > range.end {
                        return None;
                    }
                    continue;
                }
                LoadConst { .. } | GetConstProperty { .. } | Binary { .. } | Call { .. } => {
                    continue
                }
                _ => return None,
            };
            let i = symbol as usize;
            if symbol == row {
                if write {
                    return None;
                }
                continue;
            }
            let name = chunk.symbols.name(symbol)?;
            let local = locals.is_some_and(|l| Vm::resolves_local(chunk, l, symbol));
            let capture = callback.and_then(|c| c.get(i)).and_then(Option::as_ref);
            let private = callback.is_some() && chunk.is_local(symbol);
            // A bounded request must expose the exact prefix of a stateful
            // callback if it is interrupted. Keep those calls in the VM.
            if write && !private && capture.is_some() && vm.execution_budget.is_some() {
                return None;
            }
            if write
                && !private
                && capture.is_none()
                && !local
                && (callback.is_some()
                    || vm.global_constants.contains(name)
                    || Vm::is_native_constant_name(name)
                    || Vm::native_function(name).is_some())
            {
                return None;
            }
            if std::mem::replace(&mut seen[i], true) {
                if write && functions.iter().any(|(id, _)| *id == symbol) {
                    return None;
                }
                continue;
            }
            vars[i] = if private {
                reset.push(i);
                Some(Value::Empty)
            } else if let Some(cell) = capture {
                // Distinct symbol IDs must not hide aliases to the same cell.
                if cells.contains(&Rc::as_ptr(cell)) {
                    return None;
                }
                cells.push(Rc::as_ptr(cell));
                Some(primitive(cell.try_borrow().ok()?.as_ref()?)?)
            } else if local {
                match locals?.get(i) {
                    Some(LocalSlot::Inline(v)) => Some(primitive(v)?),
                    Some(LocalSlot::Shared(_)) => return None,
                    _ => None,
                }
            } else {
                match vm.globals.get(name) {
                    Some(
                        v @ (Value::Function(_) | Value::BoundFunction(..) | Value::Closure(..)),
                    ) if !write && vm.execution_budget.is_none() => {
                        // Resolve the defining file even when an include reuses a function ID.
                        let owner = vm
                            .global_function_chunks
                            .get(name)
                            .map_or(chunk, |o| o.as_ref());
                        let (target, _) = vm.batch_target(owner, v)?;
                        functions.push((symbol, TextChain::compile(target)?));
                        None
                    }
                    Some(v) => Some(primitive(v)?),
                    None if name == "int" => Some(Value::NativeFunction(name.to_owned())),
                    None => None,
                }
            };
        }
        Some(Self {
            chunk,
            start: range.start,
            end: range.end,
            row,
            regs: vec![Value::Empty; chunk.register_count as usize + 1],
            vars,
            dirty: vec![false; len],
            reset,
            positions: vec![0; range.len()],
            functions,
        })
    }

    /// Use checked arithmetic for integer speculation and the VM's conversions
    /// for comparisons and mixed numbers. String concatenation stays in the VM.
    #[inline]
    fn binary(op: &TokenKind, a: &Value, b: &Value) -> Option<Value> {
        use TokenKind::*;
        match (op, a, b) {
            (Divide, Value::Int(x), Value::Int(y)) if *y != 0 => {
                Some(Value::Float(*x as f64 / *y as f64))
            }
            (_, Value::Int(x), Value::Int(y)) => Vm::integer_binary(op, *x, *y),
            (Plus | Minus | Multiply | Divide | Modulo, _, _) => {
                let (x, y) = match (a, b) {
                    (Value::Float(x), Value::Int(y)) => (*x, *y as f64),
                    (Value::Int(x), Value::Float(y)) => (*x as f64, *y),
                    (Value::Float(x), Value::Float(y)) => (*x, *y),
                    _ => return None,
                };
                Some(Value::Float(match op {
                    Plus => x + y,
                    Minus => x - y,
                    Multiply => x * y,
                    Divide if y != 0.0 => x / y,
                    Modulo if y != 0.0 => x % y,
                    _ => return None,
                }))
            }
            (StrictEqual | StrictNotEqual, _, Value::Null | Value::Empty) => {
                let equal = matches!(
                    (a, b),
                    (Value::Null, Value::Null) | (Value::Empty, Value::Empty)
                );
                Some(Value::Bool(equal == matches!(op, StrictEqual)))
            }
            (
                Equal | NotEqual | StrictEqual | StrictNotEqual | Less | LessEqual | Greater
                | GreaterEqual,
                _,
                _,
            ) => Vm::eval_binary(op, a, b).ok(),
            _ => None,
        }
    }

    /// Execute one row. Direct property reads check the key at the hinted
    /// position so reordered or heterogeneous records remain safe.
    fn run(&mut self, item: &Value, budget: Option<&crate::io::ExecutionBudget>) -> Option<()> {
        use Instruction::*;
        for i in &self.reset {
            self.vars[*i] = Some(Value::Empty);
        }
        let code = &self.chunk.code;
        let constants = &self.chunk.constants;
        let regs = &mut self.regs;
        let mut ip = self.start;
        while ip < self.end {
            let op = &code[ip];
            ip += 1;
            match *op {
                LoadGlobal { dst, symbol } => {
                    let v = if symbol == self.row {
                        if let Value::Object(obj) = item {
                            let GetConstProperty { object, key } = code[ip] else {
                                return None;
                            };
                            if object != dst || ip >= self.end {
                                return None;
                            }
                            let Value::Str(key) = &constants[key as usize] else {
                                return None;
                            };
                            let hint = &mut self.positions[ip - self.start];
                            ip += 1;
                            obj.scalar_field(key, hint)?
                        } else {
                            primitive(item)?
                        }
                    } else {
                        let value = self.vars[symbol as usize].as_ref();
                        // A direct field argument can be read into the result slot. No
                        // function name or intermediate argument vector needs cloning.
                        if value.is_none()
                            || matches!(value, Some(Value::NativeFunction(name)) if name=="int")
                        {
                            if let (
                                Value::Object(obj),
                                [LoadGlobal {
                                    dst: arg,
                                    symbol: row,
                                }, GetConstProperty { object, key }, Call {
                                    dst: result,
                                    callee,
                                    args,
                                }, ..],
                            ) = (item, &code[ip..self.end])
                            {
                                if *row == self.row
                                    && dst == *callee
                                    && dst == *result
                                    && dst != *arg
                                    && arg == object
                                    && args.as_slice() == [*arg]
                                {
                                    let Value::Str(name) = &constants[*key as usize] else {
                                        return None;
                                    };
                                    let hint = &mut self.positions[ip + 1 - self.start];
                                    if let Some(b) = budget {
                                        b.check().ok()?;
                                    }
                                    regs[dst as usize] = if value.is_some() {
                                        Value::Int(obj.converted_integer_field(name, hint)?)
                                    } else {
                                        let (_, chain) =
                                            self.functions.iter().find(|(id, _)| *id == symbol)?;
                                        let text = obj.scalar_field(name, hint)?;
                                        if !matches!(text, Value::Str(_)) {
                                            return None;
                                        }
                                        chain.eval(text)?
                                    };
                                    ip += 3;
                                    continue;
                                }
                            }
                        }
                        let value = value?;
                        // A length or code point read does not retain the receiver.
                        // Borrow the slot directly instead of copying the entire string.
                        if let Value::Str(text) = value {
                            if let [GetConstProperty { object, key }, tail @ ..] =
                                &code[ip..self.end]
                            {
                                if *object == dst {
                                    let Value::Str(name) = &constants[*key as usize] else {
                                        return None;
                                    };
                                    let result = match (name.as_str(), tail) {
                                        (
                                            "len",
                                            [Call {
                                                dst: out,
                                                callee,
                                                args,
                                            }, ..],
                                        ) if *out == dst && *callee == dst && args.is_empty() => {
                                            Some((Value::Int(text.chars().count() as i64), 2))
                                        }
                                        (
                                            "char_code_at",
                                            [LoadConst { dst: arg, constant }, Call {
                                                dst: out,
                                                callee,
                                                args,
                                            }, ..],
                                        ) if *out == dst
                                            && *callee == dst
                                            && *arg != dst
                                            && args.as_slice() == [*arg] =>
                                        {
                                            let Value::Int(index) = constants[*constant as usize]
                                            else {
                                                return None;
                                            };
                                            Some((
                                                Vm::string_code_at(text, index.max(0) as usize),
                                                3,
                                            ))
                                        }
                                        _ => None,
                                    };
                                    if let Some((v, consumed)) = result {
                                        if let Some(b) = budget {
                                            b.check().ok()?;
                                        }
                                        regs[dst as usize] = v;
                                        ip += consumed;
                                        continue;
                                    }
                                }
                            }
                        }
                        match value {
                            Value::Int(n) => Value::Int(*n),
                            Value::Float(n) => Value::Float(*n),
                            _ => value.clone(),
                        }
                    };
                    regs[dst as usize] = v;
                }
                LoadConst { dst, constant } => {
                    regs[dst as usize] = primitive(&constants[constant as usize])?
                }
                GetConstProperty { object, key } => {
                    // Fuse only zero-argument methods on actual strings.
                    let Call {
                        dst,
                        callee,
                        ref args,
                    } = code[ip]
                    else {
                        return None;
                    };
                    if ip >= self.end || object != callee || dst != object || !args.is_empty() {
                        return None;
                    }
                    if let Some(b) = budget {
                        b.check().ok()?;
                    }
                    ip += 1;
                    let Value::Str(name) = &constants[key as usize] else {
                        return None;
                    };
                    TextOp::parse(name)?.apply(&mut regs[object as usize])?;
                }
                Call {
                    dst,
                    callee,
                    ref args,
                } => {
                    if let Some(b) = budget {
                        b.check().ok()?;
                    }
                    let [arg] = args.as_slice() else {
                        return None;
                    };
                    if !matches!(&regs[callee as usize],Value::NativeFunction(n) if n=="int") {
                        return None;
                    }
                    regs[dst as usize] = Value::Int(regs[*arg as usize].to_i64_lossy());
                }
                Binary { ref op, lhs, rhs } => {
                    let right = match rhs {
                        BinaryOperand::Constant(c) => &constants[c as usize],
                        BinaryOperand::Register(r) => &regs[r as usize],
                    };
                    regs[lhs as usize] = Self::binary(op, &regs[lhs as usize], right)?;
                }
                StoreMove { symbol, src } | StoreGlobal { symbol, src } => {
                    let slot = &mut regs[src as usize];
                    let v = if matches!(op, StoreMove { .. }) {
                        std::mem::replace(slot, Value::Empty)
                    } else {
                        primitive(slot)?
                    };
                    if matches!(v, Value::NativeFunction(_)) {
                        return None;
                    }
                    self.vars[symbol as usize] = Some(v);
                    self.dirty[symbol as usize] = true;
                }
                AddAssign { symbol, rhs } => {
                    let i = symbol as usize;
                    self.vars[i] = Some(Self::binary(
                        &TokenKind::Plus,
                        self.vars[i].as_ref()?,
                        &regs[rhs as usize],
                    )?);
                    self.dirty[i] = true;
                }
                StepBinding { symbol, delta } => {
                    let i = symbol as usize;
                    let Value::Int(n) = self.vars[i].as_mut()? else {
                        return None;
                    };
                    *n = n.checked_add(i64::from(delta))?;
                    self.dirty[i] = true;
                }
                Jump { target } => ip = target as usize,
                JumpIfFalse { condition, target } | KeepIfFalse { condition, target } => {
                    if !regs[condition as usize].is_truthy() {
                        ip = target as usize;
                    }
                }
                KeepIfTrue { condition, target } => {
                    if regs[condition as usize].is_truthy() {
                        ip = target as usize;
                    }
                }
                KeepIfNotNullish { condition, target } => {
                    if !matches!(regs[condition as usize], Value::Null | Value::Empty) {
                        ip = target as usize;
                    }
                }
                _ => return None,
            }
        }
        Some(())
    }
}

/// Scratch values for scalar and record loops. They have no destructor and
/// cannot alias mutable VM state. A string pipeline retains only the position
/// of its source, so overwritten results never need their own allocation.
#[derive(Clone, Copy)]
enum Cell {
    /// Undeclared binding or consumed temporary.
    Unset,
    /// Explicit empty value.
    Empty,
    /// Explicit JSON or BT null.
    Null,
    /// Boolean result or input.
    Bool(bool),
    /// Exact integer.
    Int(i64),
    /// Floating-point number.
    Float(f64),
    /// Source row, field offset and validated chain to apply on export.
    Text(usize, u16, u16),
}

impl Cell {
    /// Refuse implicit conversions or references when copying an input.
    #[inline]
    fn read(value: &Value) -> Option<Self> {
        Some(match value {
            Value::Int(n) => Self::Int(*n),
            Value::Float(n) => Self::Float(*n),
            Value::Bool(b) => Self::Bool(*b),
            Value::Null => Self::Null,
            Value::Empty => Self::Empty,
            _ => return None,
        })
    }

    /// Restore the precise scalar type. Missing bindings must re-enter the VM.
    #[inline]
    fn value(self) -> Option<Value> {
        Some(match self {
            Self::Int(n) => Value::Int(n),
            Self::Float(n) => Value::Float(n),
            Self::Bool(b) => Value::Bool(b),
            Self::Null => Value::Null,
            Self::Empty => Value::Empty,
            _ => return None,
        })
    }

    /// Apply the normal scalar truth table without materializing a VM value.
    #[inline]
    fn truth(self) -> Option<bool> {
        Some(match self {
            Self::Bool(b) => b,
            Self::Int(n) => n != 0,
            Self::Float(n) => n != 0.0,
            Self::Null | Self::Empty => false,
            _ => return None,
        })
    }

    /// Keep checked integer arithmetic and the VM's comparison/coercion rules.
    #[inline]
    fn binary(self, op: &TokenKind, rhs: Self) -> Option<Self> {
        use TokenKind::*;
        Some(match (op, self, rhs) {
            (Plus, Self::Int(a), Self::Int(b)) => Self::Int(a.checked_add(b)?),
            (Minus, Self::Int(a), Self::Int(b)) => Self::Int(a.checked_sub(b)?),
            (Multiply, Self::Int(a), Self::Int(b)) => Self::Int(a.checked_mul(b)?),
            (Greater, Self::Int(a), Self::Int(b)) => Self::Bool(a as f64 > b as f64),
            (GreaterEqual, Self::Int(a), Self::Int(b)) => Self::Bool(a as f64 >= b as f64),
            (Multiply, Self::Int(a), Self::Float(b)) => Self::Float(a as f64 * b),
            (Plus, Self::Float(a), Self::Float(b)) => Self::Float(a + b),
            (StrictEqual | StrictNotEqual, a, Self::Null) if !matches!(a, Self::Unset) => {
                Self::Bool(matches!(a, Self::Null) == matches!(op, StrictEqual))
            }
            _ => Self::read(&Batch::binary(op, &self.value()?, &rhs.value()?)?)?,
        })
    }
}

/// Short forward-only operations over private registers and binding slots.
/// All offsets and field names are resolved before the first row runs.
#[derive(Clone, Copy)]
enum RecordOp<'a> {
    /// Copy a scalar from the current row.
    Field(u16, u16),
    /// Invoke the known native int conversion on a borrowed field.
    Integer(u16, u16),
    /// Retain a source for a non-escaping, pure text chain.
    Text(u16, u16, u16),
    /// Load a binding or constant into a register.
    Load(u16, u16),
    /// Store a register into a binding, optionally consuming it.
    Store(u16, u16, bool),
    /// Compute into the left register.
    Binary(u16, &'a TokenKind, u16),
    /// Accumulate into a binding.
    Add(u16, u16),
    /// Apply a checked increment or decrement.
    Step(u16, i64),
    /// Branch on a scalar condition, preserving short-circuit operands.
    Branch(u16, bool, usize),
    /// Unconditional forward branch.
    Jump(usize),
}

/// Per-traversal code and scratch space. Replacing or expanding a decoded
/// object invalidates the layout guard without changing any saved indices.
struct RecordPlan<'a> {
    /// Keep the key list stable, or bind the scalar parameter directly.
    keys: Option<Rc<[String]>>,
    /// Register slots, symbol slots, then immutable literals.
    slots: Vec<Cell>,
    /// Validated operations with jump targets in operation coordinates.
    ops: Vec<RecordOp<'a>>,
    /// Pure pipelines indexed by deferred string results.
    chains: Vec<TextChain>,
    /// First binding after the private registers.
    base: usize,
}

impl<'a> RecordPlan<'a> {
    /// Lower only already validated batches. Reject branches into the middle
    /// of fused field accesses, calls or string operations.
    fn compile(batch: &Batch<'a>, items: &[Value]) -> Option<Self> {
        use Instruction::*;
        if items.len() < 32 {
            return None;
        }
        let keys = match items.first()? {
            Value::Object(first) => Some(first.record_layout()?),
            value => {
                Cell::read(value)?;
                None
            }
        };
        let chunk = batch.chunk;
        let base = batch.regs.len();
        let mut slots = vec![Cell::Unset; base];
        slots.extend(
            batch
                .vars
                .iter()
                .map(|v| v.as_ref().and_then(Cell::read).unwrap_or(Cell::Unset)),
        );
        let code = &chunk.code[batch.start..batch.end];
        let binding = |symbol| (base + symbol as usize) as u16;
        let name = |id: u32| match chunk.constants.get(id as usize)? {
            Value::Str(s) => Some(s.as_str()),
            _ => None,
        };
        let field = |id| {
            let key = name(id)?;
            keys.as_ref()?
                .iter()
                .position(|s| s == key)
                .and_then(|i| u16::try_from(i).ok())
        };
        let literal = |id: u32, slots: &mut Vec<Cell>| {
            slots.push(Cell::read(chunk.constants.get(id as usize)?)?);
            Some((slots.len() - 1) as u16)
        };
        let mut positions = [usize::MAX; 65];
        let mut ops = Vec::with_capacity(code.len());
        let mut chains = Vec::new();
        let mut ip = 0;
        while ip < code.len() {
            positions[ip] = ops.len();
            let op = &code[ip];
            ip += 1;
            let step = match *op {
                LoadGlobal { dst, symbol } if symbol == batch.row && keys.is_some() => {
                    let GetConstProperty { object, key } = *code.get(ip)? else {
                        return None;
                    };
                    if object != dst {
                        return None;
                    }
                    ip += 1;
                    let col = field(key)?;
                    let mut chain = TextChain {
                        ops: [TextOp::Trim; 16],
                        len: 0,
                    };
                    while let [GetConstProperty { object, key }, Call {
                        dst: out,
                        callee,
                        args,
                    }, ..] = &code[ip..]
                    {
                        if *object != dst || *out != dst || *callee != dst || !args.is_empty() {
                            break;
                        }
                        let method = TextOp::parse(name(*key)?)?;
                        if method == TextOp::Len {
                            return None;
                        }
                        *chain.ops.get_mut(chain.len)? = method;
                        chain.len += 1;
                        ip += 2;
                    }
                    if chain.len == 0 {
                        RecordOp::Field(dst as u16, col)
                    } else {
                        // Only scans without a deadline may defer string work.
                        // Leave callback return values and budget checks in Batch.
                        if !matches!(code.get(ip), Some(StoreMove { src, .. }) if *src == dst) {
                            return None;
                        }
                        chains.push(chain);
                        RecordOp::Text(dst as u16, col, (chains.len() - 1) as u16)
                    }
                }
                LoadGlobal { dst, symbol } => {
                    if matches!(&batch.vars[symbol as usize], Some(Value::NativeFunction(n)) if n == "int")
                    {
                        let [LoadGlobal {
                            dst: arg,
                            symbol: row,
                        }, GetConstProperty { object, key }, Call {
                            dst: out,
                            callee,
                            args,
                        }, ..] = &code[ip..]
                        else {
                            return None;
                        };
                        if *row != batch.row
                            || *callee != dst
                            || *out != dst
                            || *arg == dst
                            || object != arg
                            || args.as_slice() != [*arg]
                        {
                            return None;
                        }
                        ip += 3;
                        RecordOp::Integer(dst as u16, field(*key)?)
                    } else {
                        RecordOp::Load(dst as u16, binding(symbol))
                    }
                }
                LoadConst { dst, constant } => {
                    RecordOp::Load(dst as u16, literal(constant, &mut slots)?)
                }
                StoreMove { symbol, src } | StoreGlobal { symbol, src } => {
                    RecordOp::Store(binding(symbol), src as u16, matches!(op, StoreMove { .. }))
                }
                Binary { ref op, lhs, rhs } => RecordOp::Binary(
                    lhs as u16,
                    op,
                    match rhs {
                        BinaryOperand::Register(r) => r as u16,
                        BinaryOperand::Constant(c) => literal(c, &mut slots)?,
                    },
                ),
                StepBinding { symbol, delta } => RecordOp::Step(binding(symbol), i64::from(delta)),
                AddAssign { symbol, rhs } => RecordOp::Add(binding(symbol), rhs as u16),
                JumpIfFalse { condition, target }
                | KeepIfFalse { condition, target }
                | KeepIfTrue { condition, target } => RecordOp::Branch(
                    condition as u16,
                    matches!(op, KeepIfTrue { .. }),
                    target as usize - batch.start,
                ),
                Jump { target } if target as usize == ip + batch.start => continue,
                Jump { target } => RecordOp::Jump(target as usize - batch.start),
                _ => return None,
            };
            ops.push(step);
        }
        positions[code.len()] = ops.len();
        for op in &mut ops {
            if let RecordOp::Branch(_, _, to) | RecordOp::Jump(to) = op {
                *to = *positions.get(*to)?;
                if *to == usize::MAX {
                    return None;
                }
            }
        }
        Some(Self {
            keys,
            slots,
            ops,
            chains,
            base,
        })
    }

    /// Run the same compact program for every guarded row. All writes stay
    /// private until the last row and every result passes its type checks.
    fn execute(
        mut self,
        batch: &mut Batch<'_>,
        items: &[Value],
        transform: Option<(Transform, usize)>,
        budget: Option<&crate::io::ExecutionBudget>,
    ) -> Option<Vec<Value>> {
        use RecordOp::*;
        if !self.chains.is_empty() && (budget.is_some() || transform.is_some()) {
            return None;
        }
        let mut dirty = vec![false; batch.vars.len()];
        let mut output = transform.map_or_else(Vec::new, |(kind, _)| kind.output(items.len()));
        let slots = &mut self.slots;
        for (row, item) in items.iter().enumerate() {
            if let Some(b) = budget {
                b.check().ok()?;
            }
            let record = if let Some(keys) = &self.keys {
                let Value::Object(obj) = item else {
                    return None;
                };
                Some(obj.record_values(keys)?)
            } else {
                slots[self.base + batch.row as usize] = Cell::read(item)?;
                None
            };
            // A scalar plan cannot contain field operations.
            let fields = record.as_deref().unwrap_or_default();
            for &i in &batch.reset {
                slots[self.base + i] = Cell::Empty;
            }
            let mut ip = 0;
            while let Some(&op) = self.ops.get(ip) {
                ip += 1;
                match op {
                    Field(d, i) => slots[d as usize] = Cell::read(&fields[i as usize])?,
                    Integer(d, i) => {
                        if let Some(b) = budget {
                            b.check().ok()?;
                        }
                        let value = &fields[i as usize];
                        if !matches!(
                            value,
                            Value::Int(_)
                                | Value::Float(_)
                                | Value::Str(_)
                                | Value::Bool(_)
                                | Value::Null
                                | Value::Empty
                        ) {
                            return None;
                        }
                        slots[d as usize] = Cell::Int(value.to_i64_lossy());
                    }
                    Text(d, i, chain) => {
                        if !matches!(fields[i as usize], Value::Str(_)) {
                            return None;
                        }
                        slots[d as usize] = Cell::Text(row, i, chain);
                    }
                    Load(d, i) => {
                        let v = slots[i as usize];
                        if matches!(v, Cell::Unset) {
                            return None;
                        }
                        slots[d as usize] = v;
                    }
                    Binary(d, op, r) => {
                        slots[d as usize] = slots[d as usize].binary(op, slots[r as usize])?
                    }
                    Store(d, r, take) => {
                        slots[d as usize] = slots[r as usize];
                        dirty[d as usize - self.base] = true;
                        if take {
                            slots[r as usize] = Cell::Unset;
                        }
                    }
                    Add(d, r) => {
                        slots[d as usize] =
                            slots[d as usize].binary(&TokenKind::Plus, slots[r as usize])?;
                        dirty[d as usize - self.base] = true;
                    }
                    Step(d, delta) => {
                        let Cell::Int(n) = slots[d as usize] else {
                            return None;
                        };
                        slots[d as usize] = Cell::Int(n.checked_add(delta)?);
                        dirty[d as usize - self.base] = true;
                    }
                    Branch(r, when, to) => {
                        if slots[r as usize].truth()? == when {
                            ip = to;
                        }
                    }
                    Jump(to) => ip = to,
                }
            }
            if let Some((kind, src)) = transform {
                match kind {
                    Transform::Map => output.push(slots[src].value()?),
                    Transform::Filter if slots[src].truth()? => {
                        Transform::select(&mut output, item, row, items.len());
                    }
                    _ => (),
                }
            }
        }
        // Collect first: a late guard failure must leave Batch ready to retry
        // from the original bindings, even with captured or aliased objects.
        let mut writes = Vec::new();
        for (i, changed) in dirty.iter().enumerate() {
            if !changed {
                continue;
            }
            let value = match slots[self.base + i] {
                Cell::Text(row, col, chain) => {
                    let Value::Object(obj) = &items[row] else {
                        return None;
                    };
                    let fields = obj.record_values(self.keys.as_ref()?)?;
                    self.chains[chain as usize].eval(fields[col as usize].clone())?
                }
                v => v.value()?,
            };
            writes.push((i, value));
        }
        for (i, v) in writes {
            batch.vars[i] = Some(v);
        }
        batch.dirty = dirty;
        Some(output)
    }
}

/// A validated string pipeline can be reused for an entire record scan.
/// The fixed limit also bounds speculation on user-defined functions.
pub(super) struct TextChain {
    /// Only the last operation may change the result type.
    ops: [TextOp; 16],
    /// Number of initialized operations.
    len: usize,
}

impl TextChain {
    /// Validate the complete function before consuming any arguments. Only
    /// consecutive local stores and loads can be omitted without observable writes.
    pub(super) fn compile(function: &super::FunctionChunk) -> Option<Self> {
        use Instruction::*;
        let [param] = function.params.as_slice() else {
            return None;
        };
        let chunk = &function.chunk;
        let [LoadGlobal { dst, symbol }, body @ .., Return { src }, Halt] = chunk.code.as_slice()
        else {
            return None;
        };
        if param.symbol != *symbol || dst != src || body.len() > 32 {
            return None;
        }
        let mut chain = [TextOp::Trim; 16];
        let mut n = 0;
        let mut code = body;
        while !code.is_empty() {
            code = match code {
                [GetConstProperty { object, key }, Call {
                    dst: out,
                    callee,
                    args,
                }, rest @ ..]
                    if dst == object && object == callee && callee == out && args.is_empty() =>
                {
                    if n > 0 && chain[n - 1] == TextOp::Len {
                        return None;
                    }
                    let Value::Str(name) = chunk.constants.get(*key as usize)? else {
                        return None;
                    };
                    chain[n] = TextOp::parse(name)?;
                    n += 1;
                    rest
                }
                [StoreMove { symbol, src }, LoadGlobal {
                    dst: out,
                    symbol: read,
                }, rest @ ..]
                    if src == dst && out == dst && read == symbol && chunk.is_local(*symbol) =>
                {
                    rest
                }
                _ => return None,
            };
        }
        Some(Self { ops: chain, len: n })
    }

    /// Apply a validated pipeline to an owned temporary, preserving the source.
    pub(super) fn eval(&self, mut value: Value) -> Option<Value> {
        for op in &self.ops[..self.len] {
            op.apply(&mut value)?;
        }
        Some(value)
    }
}

impl Vm {
    /// Transfer a string only after validation, keeping fallback arguments intact.
    pub(super) fn text_leaf(function: &super::FunctionChunk, args: &mut [Value]) -> Option<Value> {
        let chain = TextChain::compile(function)?;
        let value = args.first_mut()?;
        if !matches!(value, Value::Str(_)) {
            return None;
        }
        chain.eval(std::mem::replace(value, Value::Empty))
    }

    /// Resolve a script callback in its defining chunk, including included files.
    fn batch_target<'a>(
        &self,
        chunk: &'a Chunk,
        callback: &'a Value,
    ) -> Option<(&'a super::FunctionChunk, &'a [Option<LocalCell>])> {
        if self.active_frames == 0 {
            return None;
        }
        match callback {
            Value::Function(id) => Some((chunk.functions.get(*id)?, &[])),
            Value::BoundFunction(id, owner) => Some((owner.functions.get(*id)?, &[])),
            Value::Closure(id, owner, cells) => Some((owner.functions.get(*id)?, cells)),
            _ => None,
        }
    }

    /// Transform without snapshotting the array or constructing a function frame
    /// per element. Until the final commit, no script-visible state is changed.
    pub(super) fn batch_transform(
        &self,
        chunk: &Chunk,
        callback: &Value,
        receiver: &Rc<RefCell<Vec<Value>>>,
        transform: Transform,
    ) -> Option<Value> {
        let source = receiver.try_borrow().ok()?;
        if source.len() < 8 {
            return None;
        }
        let (function, captures) = self.batch_target(chunk, callback)?;
        let [param] = function.params.as_slice() else {
            return None;
        };
        let chunk = &function.chunk;
        let [body @ .., Instruction::Return { src }, Instruction::Halt] = chunk.code.as_slice()
        else {
            return None;
        };
        let mut batch = Batch::prepare(
            self,
            chunk,
            0..body.len(),
            param.symbol,
            None,
            Some(captures),
        )?;
        let budget = self.execution_budget.as_deref();
        let output = if let Some(output) = RecordPlan::compile(&batch, &source).and_then(|plan| {
            plan.execute(
                &mut batch,
                &source,
                Some((transform, *src as usize)),
                budget,
            )
        }) {
            output
        } else {
            let mut output = transform.output(source.len());
            for (index, item) in source.iter().enumerate() {
                if let Some(b) = budget {
                    b.check().ok()?;
                }
                batch.run(item, budget)?;
                let result = &mut batch.regs[*src as usize];
                if matches!(result, Value::NativeFunction(_)) {
                    return None;
                }
                match transform {
                    Transform::Map => output.push(std::mem::replace(result, Value::Empty)),
                    Transform::Filter if result.is_truthy() => {
                        Transform::select(&mut output, item, index, source.len());
                    }
                    _ => (),
                }
            }
            output
        };
        for (i, cell) in captures.iter().enumerate() {
            if batch.dirty.get(i) == Some(&true) && !chunk.is_local(i as SymbolId) {
                if let Some(cell) = cell {
                    *cell.borrow_mut() = batch.vars[i].take();
                }
            }
        }
        Some(Value::Array(match transform {
            Transform::Each => receiver.clone(),
            _ => Rc::new(RefCell::new(output)),
        }))
    }

    /// Reduce integer inputs with a two-parameter arithmetic leaf in argument order.
    pub(super) fn batch_reduce(
        &self,
        chunk: &Chunk,
        callback: &Value,
        source: &RefCell<Vec<Value>>,
        initial: Option<&Value>,
    ) -> Option<Value> {
        use Instruction::*;
        let source = source.try_borrow().ok()?;
        if source.len() < 8 {
            return None;
        }
        let (f, _) = self.batch_target(chunk, callback)?;
        let [a, b] = f.params.as_slice() else {
            return None;
        };
        let [LoadGlobal {
            dst: x,
            symbol: left,
        }, LoadGlobal {
            dst: y,
            symbol: right,
        }, Binary {
            op,
            lhs,
            rhs: BinaryOperand::Register(rhs),
        }, Return { src }, Halt] = f.chunk.code.as_slice()
        else {
            return None;
        };
        if left != &a.symbol
            || right != &b.symbol
            || left == right
            || x != lhs
            || y != rhs
            || src != lhs
            || x == y
        {
            return None;
        }
        let mut iter = source.iter();
        let Value::Int(mut total) = *initial.or_else(|| iter.next())? else {
            return None;
        };
        for item in iter {
            if let Some(b) = &self.execution_budget {
                b.check().ok()?;
            }
            let Value::Int(n) = item else {
                return None;
            };
            total = match op {
                TokenKind::Plus => total.checked_add(*n)?,
                TokenKind::Minus => total.checked_sub(*n)?,
                TokenKind::Multiply => total.checked_mul(*n)?,
                _ => return None,
            };
        }
        Some(Value::Int(total))
    }

    /// Evaluate a read-only record scan using the same private scalar slots as callbacks.
    pub(super) fn batch_scan(
        &self,
        chunk: &Chunk,
        locals: Option<&LocalScope>,
        items: &[Value],
        row: SymbolId,
        start: usize,
        end: usize,
    ) -> Option<Vec<(SymbolId, Value)>> {
        if items.len() < 8 || !matches!(items.first(), Some(Value::Object(_))) {
            return None;
        }
        let name = chunk.symbols.name(row)?;
        if locals.is_some_and(|scope| matches!(scope.get(row as usize), Some(LocalSlot::Shared(_))))
            || (!locals.is_some_and(|l| Self::resolves_local(chunk, l, row))
                && (self.global_constants.contains(name) || Self::is_native_constant_name(name)))
        {
            return None;
        }
        let mut batch = Batch::prepare(self, chunk, start..end, row, locals, None)?;
        if RecordPlan::compile(&batch, items)
            .and_then(|plan| plan.execute(&mut batch, items, None, None))
            .is_none()
        {
            for item in items {
                if !matches!(item, Value::Object(_)) {
                    return None;
                }
                batch.run(item, None)?;
            }
        }
        let mut writes = vec![(row, items.last()?.clone())];
        for (i, dirty) in batch.dirty.into_iter().enumerate() {
            if dirty {
                writes.push((i as SymbolId, batch.vars[i].take()?));
            }
        }
        Some(writes)
    }
}
