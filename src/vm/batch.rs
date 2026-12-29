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
        let mut seen = vec![false; len];
        let mut cells = Vec::new();
        for (offset, op) in chunk.code.get(range.clone())?.iter().enumerate() {
            let (symbol, write) = match op {
                LoadGlobal { symbol, .. } => (*symbol, false),
                StoreMove { symbol, .. }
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
        })
    }

    /// Use checked arithmetic for integer speculation and the VM's conversions
    /// for comparisons and mixed numbers. String concatenation stays in the VM.
    #[inline]
    fn binary(op: &TokenKind, a: &Value, b: &Value) -> Option<Value> {
        use TokenKind::*;
        match (op, a, b) {
            (Plus, Value::Int(x), Value::Int(y)) => Some(Value::Int(x.checked_add(*y)?)),
            (Minus, Value::Int(x), Value::Int(y)) => Some(Value::Int(x.checked_sub(*y)?)),
            (Multiply, Value::Int(x), Value::Int(y)) => Some(Value::Int(x.checked_mul(*y)?)),
            (Modulo, Value::Int(x), Value::Int(y)) => Some(Value::Int(x.checked_rem(*y)?)),
            (
                Plus | Minus | Multiply | Divide | Modulo,
                Value::Float(_) | Value::Int(_),
                Value::Float(_) | Value::Int(_),
            )
            | (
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
                        let value = self.vars[symbol as usize].as_ref()?;
                        // A validated int binding and a direct field argument can
                        // consume the source string without allocating either name.
                        if matches!(value,Value::NativeFunction(name) if name=="int") {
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
                                    regs[dst as usize] =
                                        Value::Int(obj.converted_integer_field(name, hint)?);
                                    ip += 3;
                                    continue;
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
                    let Value::Str(s) = &mut regs[object as usize] else {
                        return None;
                    };
                    match name.as_str() {
                        "trim" => {
                            let start = s.len() - s.trim_start().len();
                            s.truncate(s.trim_end().len());
                            if start > 0 {
                                s.drain(..start.min(s.len()));
                            }
                        }
                        "to_lowercase" if s.is_ascii() => s.make_ascii_lowercase(),
                        "to_uppercase" if s.is_ascii() => s.make_ascii_uppercase(),
                        "to_lowercase" => *s = s.to_lowercase(),
                        "to_uppercase" => *s = s.to_uppercase(),
                        _ => return None,
                    }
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
                StoreMove { symbol, src } => {
                    let v = std::mem::replace(&mut regs[src as usize], Value::Empty);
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

impl Vm {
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
        source: &RefCell<Vec<Value>>,
        filter: bool,
    ) -> Option<Value> {
        let source = source.try_borrow().ok()?;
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
        let mut output = Vec::with_capacity(if filter { 0 } else { source.len() });
        let budget = self.execution_budget.as_deref();
        for item in source.iter() {
            if let Some(b) = budget {
                b.check().ok()?;
            }
            batch.run(item, budget)?;
            let result = std::mem::replace(&mut batch.regs[*src as usize], Value::Empty);
            if matches!(result, Value::NativeFunction(_)) {
                return None;
            }
            if !filter {
                output.push(result);
            } else if result.is_truthy() {
                output.push(item.clone());
            }
        }
        for (i, cell) in captures.iter().enumerate() {
            if batch.dirty.get(i) == Some(&true) && !chunk.is_local(i as SymbolId) {
                if let Some(cell) = cell {
                    *cell.borrow_mut() = batch.vars[i].take();
                }
            }
        }
        Some(Value::Array(Rc::new(RefCell::new(output))))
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
        for item in items {
            if !matches!(item, Value::Object(_)) {
                return None;
            }
            batch.run(item, None)?;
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
