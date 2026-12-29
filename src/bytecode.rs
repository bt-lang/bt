//! BT bytecode definition.
//!
//! BT uses register-based bytecode: expression results are written directly to virtual registers, avoiding frequent push/pop operations in a stack VM.
//! This layout also makes future quickening and inline caches easier to implement by replacing generic instructions with specialized ones.

use crate::lexer::TokenKind;
use crate::value::Value;
use std::collections::HashMap;
use std::mem;
use std::sync::Arc;

/// The current in-process bytecode format version.
///
/// This value invalidates in-process compilation caches. Increment it whenever the
/// layout or semantics of `Instruction`, `Chunk`, the constant pool, or function
/// blocks change, so long-running processes cannot reuse stale bytecode.
pub const BYTECODE_FORMAT_VERSION: u32 = 5;

/// Constant pool index.
pub type ConstId = u32;
/// Index into the symbol pool, used for variable and attribute names.
pub type SymbolId = u32;
/// Virtual register number.
pub type Register = u32;

/// Source location associated with a bytecode instruction.
///
/// The VM uses this information to map an instruction back to a user-facing file,
/// line, and column when reporting an error.
#[derive(Debug, Clone)]
pub struct SourceSpan {
    /// Shared source name; cloning a runtime location never copies the path text.
    pub file: Arc<str>,
    /// Starting line number, starting from 1.
    pub line: usize,
    /// Starting column number, starting from 1.
    pub column: usize,
}

/// Compiled bytecode block.
#[derive(Debug, Clone)]
pub struct Chunk {
    /// Source file that produced this bytecode block.
    ///
    /// Runtime path resolution uses this field to recover the defining location of
    /// functions, included files, and template fragments. Instruction spans alone
    /// are not enough to reconstruct that context reliably.
    pub source_file: String,
    /// Directory containing the source for this bytecode block.
    ///
    /// Relative paths are resolved from this directory. The VM stores the project
    /// root once rather than duplicating it in every `Chunk`.
    pub source_dir: String,
    /// Constant pool, which stores immutable constants such as numbers and strings.
    pub constants: Vec<Value>,
    /// Symbol pool for variable and attribute names.
    pub symbols: SymbolPool,
    /// Instruction sequence.
    pub code: Vec<Instruction>,
    /// The source code location corresponding to each instruction; the length is always consistent with `code`.
    pub spans: Vec<Option<SourceSpan>>,
    /// Function bytecode table, function expressions and function declarations will be compiled here.
    pub functions: Vec<FunctionChunk>,
    /// Symbols local to this bytecode block.
    ///
    /// `let` bindings, function parameters, `this`, and loop bindings are marked
    /// here. Unmarked symbols fall through to the enclosing closure or global
    /// environment, preserving JavaScript-style scoping.
    pub local_symbols: Vec<bool>,
    /// The peak number of temporary slots needed at any point in this block.
    pub register_count: Register,
}

impl Chunk {
    /// Creates an empty bytecode block.
    pub fn new() -> Self {
        Self {
            source_file: String::new(),
            source_dir: String::new(),
            constants: Vec::new(),
            symbols: SymbolPool::new(),
            code: Vec::new(),
            spans: Vec::new(),
            functions: Vec::new(),
            local_symbols: Vec::new(),
            register_count: 0,
        }
    }

    /// Marks a symbol as local to this bytecode block.
    pub fn mark_local(&mut self, symbol: SymbolId) {
        let index = symbol as usize;
        if index >= self.local_symbols.len() {
            self.local_symbols.resize(index + 1, false);
        }
        self.local_symbols[index] = true;
    }

    /// Returns whether a symbol is local to this bytecode block.
    pub fn is_local(&self, symbol: SymbolId) -> bool {
        self.local_symbols
            .get(symbol as usize)
            .copied()
            .unwrap_or(false)
    }

    /// Adds a constant and returns its pool index.
    pub fn add_constant(&mut self, value: Value) -> ConstId {
        let id = self.constants.len() as ConstId;
        self.constants.push(value);
        id
    }

    /// Write command.
    pub fn emit(&mut self, instruction: Instruction) {
        self.code.push(instruction);
        self.spans.push(None);
    }

    /// Writes an instruction and shares adjacent source names without changing diagnostics.
    ///
    /// The compiler should give priority to calling this method so that runtime errors can accurately fall back to the user source code.
    pub fn emit_at(&mut self, instruction: Instruction, mut span: SourceSpan) {
        if let Some(previous) = self.spans.last().and_then(Option::as_ref) {
            if previous.file == span.file {
                span.file = previous.file.clone();
            }
        }
        self.code.push(instruction);
        self.spans.push(Some(span));
    }

    /// Writes a function and returns the function number.
    pub fn add_function(&mut self, function: FunctionChunk) -> u32 {
        let id = self.functions.len() as u32;
        self.functions.push(function);
        id
    }

    /// Estimates the number of bytes of heap memory held by the current bytecode block.
    ///
    /// This estimate bounds the in-process compilation cache rather than mirroring allocator metadata. It counts strings, Vec capacity,
    /// nested function blocks, and constant literals owned directly by the `Chunk`, preventing cache entries from growing without limit in a resident process.
    pub fn estimated_heap_bytes(&self) -> usize {
        let mut bytes = mem::size_of::<Self>()
            .saturating_add(self.source_file.len())
            .saturating_add(self.source_dir.len())
            .saturating_add(self.constants.capacity() * mem::size_of::<Value>())
            .saturating_add(self.symbols.estimated_heap_bytes())
            .saturating_add(self.code.capacity() * mem::size_of::<Instruction>())
            .saturating_add(self.spans.capacity() * mem::size_of::<Option<SourceSpan>>())
            .saturating_add(self.functions.capacity() * mem::size_of::<FunctionChunk>())
            .saturating_add(self.local_symbols.capacity() * mem::size_of::<bool>());
        for instruction in &self.code {
            if let Instruction::TrySum { terms, .. } = instruction {
                bytes = bytes.saturating_add(terms.capacity() * mem::size_of::<SumTerm>());
            }
        }
        for value in &self.constants {
            bytes = bytes.saturating_add(value.estimated_literal_heap_bytes());
        }
        for span in self.spans.iter().flatten() {
            bytes = bytes.saturating_add(span.file.len());
        }
        for function in &self.functions {
            bytes = bytes.saturating_add(function.estimated_heap_bytes());
        }
        bytes
    }
}

/// Compiled function block.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct FunctionChunk {
    /// Shared diagnostic name. Anonymous functions use the empty string.
    pub name: Arc<str>,
    /// Parameter definition.
    pub params: Vec<FunctionParam>,
    /// Function body bytecode.
    pub chunk: Box<Chunk>,
}

impl FunctionChunk {
    /// Estimates the number of bytes of heap memory held by a function bytecode block.
    ///
    /// The function name, parameter list and function body all belong to the cache cost of the parent `Chunk` and need to be included in the estimate when the cache is eliminated.
    pub fn estimated_heap_bytes(&self) -> usize {
        mem::size_of::<Self>()
            .saturating_add(self.name.len())
            .saturating_add(self.params.capacity() * mem::size_of::<FunctionParam>())
            .saturating_add(self.chunk.estimated_heap_bytes())
    }
}

/// Compiled function parameters.
///
/// Default values are currently stored as evaluated literals, which covers common
/// forms such as `a=1`, `name='bt'`, and `flag=true`. If defaults later need to
/// reference earlier parameters, this can be extended to store bytecode instead.
#[derive(Debug, Clone)]
pub struct FunctionParam {
    /// Parameter name symbol number.
    pub symbol: SymbolId,
    /// The default value used when no parameters are passed.
    pub default: Option<Value>,
}

/// Symbol pool.
///
/// Variable names are interned as integers so runtime lookup can avoid repeated
/// string comparisons on hot paths.
#[derive(Debug, Clone)]
pub struct SymbolPool {
    /// Symbol text list.
    names: Vec<String>,
    /// Symbol text-to-number index.
    index: HashMap<String, SymbolId>,
}

impl SymbolPool {
    /// Creates an empty symbol pool.
    pub fn new() -> Self {
        Self {
            names: Vec::new(),
            index: HashMap::new(),
        }
    }

    /// Interns a symbol or reuses its existing index.
    pub fn intern(&mut self, name: &str) -> SymbolId {
        if let Some(id) = self.index.get(name) {
            return *id;
        }
        let id = self.names.len() as SymbolId;
        self.names.push(name.to_string());
        self.index.insert(name.to_string(), id);
        id
    }

    /// Reads symbol text by index.
    #[allow(dead_code)]
    pub fn name(&self, id: SymbolId) -> Option<&str> {
        self.names.get(id as usize).map(String::as_str)
    }

    /// Looks up the index of an existing symbol.
    ///
    /// The VM uses this when binding `this` and initializing local variables. The
    /// lookup never interns new symbols, so runtime execution cannot mutate the
    /// compiled bytecode structure.
    pub fn id(&self, name: &str) -> Option<SymbolId> {
        self.index.get(name).copied()
    }

    /// Returns the number of symbols.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    /// Estimates the heap memory held by the symbol pool.
    ///
    /// The pool lives as long as its `Chunk` after a cache hit, so cache accounting includes
    /// both symbol text and index-table capacity.
    pub fn estimated_heap_bytes(&self) -> usize {
        let names_bytes = self
            .names
            .iter()
            .fold(0usize, |total, name| total.saturating_add(name.len()));
        self.names
            .capacity()
            .saturating_mul(mem::size_of::<String>())
            .saturating_add(names_bytes)
            .saturating_add(
                self.index
                    .capacity()
                    .saturating_mul(mem::size_of::<(String, SymbolId)>()),
            )
    }
}

/// Integer sequences that can be summed without enumerating a finite loop.
#[derive(Debug, Clone, Copy)]
pub enum SumInput {
    /// A constant contribution on each iteration.
    One,
    /// The loop key, which is the ordinal for ranges and the value for counts.
    Key,
    /// The loop value, including its step and direction.
    Value,
    /// Remainders of the loop value by a positive literal divisor.
    Remainder(i64),
}

/// One signed contribution to a side-effect-free integer reduction.
#[derive(Debug, Clone, Copy)]
pub struct SumTerm {
    /// Sequence before scaling.
    pub input: SumInput,
    /// Signed multiplier, including the direction of the assignment.
    pub factor: i64,
}

/// A binary operand or property key held in a register or the constant pool.
#[derive(Debug, Clone, Copy)]
pub enum BinaryOperand {
    /// A temporary consumed by the operation.
    Register(Register),
    /// An immutable literal read in place from the constant pool.
    Constant(ConstId),
}

/// Bytecode instructions.
#[derive(Debug, Clone)]
pub enum Instruction {
    /// Loads a constant into a register.
    LoadConst {
        /// Destination register.
        dst: Register,
        /// Constant pool number.
        constant: ConstId,
    },
    /// Expands a template string in its source slot.
    ///
    /// The compiler keeps the original backtick text because interpolation reads
    /// variables from the current runtime scope. This instruction evaluates each
    /// `${...}` placeholder and assembles the final string.
    ExpandTemplate {
        /// Destination register.
        dst: Register,
        /// The register where the template original text is located.
        src: Register,
    },
    /// Moves an assignment result and its origin below its consumed target operands.
    Move {
        /// Destination register.
        dst: Register,
        /// Source register.
        src: Register,
        /// Exclusive end of the consumed slots above the destination.
        end: Register,
    },
    /// Loads a variable from the global environment.
    LoadGlobal {
        /// Destination register.
        dst: Register,
        /// Variable symbol number.
        symbol: SymbolId,
    },
    /// Writes a register value to the global environment.
    StoreGlobal {
        /// Variable symbol number.
        symbol: SymbolId,
        /// Source register.
        src: Register,
    },
    /// Transfers a discarded assignment result directly into its binding.
    StoreMove {
        /// Destination binding.
        symbol: SymbolId,
        /// Consumed source register.
        src: Register,
    },
    /// Adds a side-effect-free operand to a binding whose result is discarded.
    AddAssign {
        /// Binding read and written at this source location.
        symbol: SymbolId,
        /// Consumed right operand, evaluated before borrowing the binding.
        rhs: Register,
    },
    /// Reads a literal property key directly from the constant pool.
    GetConstProperty {
        /// Receiver register replaced by the result.
        object: Register,
        /// Index of the immutable property key.
        key: ConstId,
    },
    /// Defines a constant binding.
    ///
    /// A constant may only be written once. Top-level constants go to the global constant table;
    /// constants inside functions go to a local slot in the current function.
    /// Executing this instruction again within the same function call will trigger a runtime error.
    StoreConst {
        /// Constant symbol number.
        symbol: SymbolId,
        /// Source register.
        src: Register,
    },
    /// Performs destructuring assignment by array index or matching object field.
    DestructureAssign {
        /// The register where the value on the right side is located.
        src: Register,
        /// Left-hand variable symbol list.
        symbols: Vec<SymbolId>,
        /// Matches `symbols` and marks which bindings are constants.
        constants: Vec<bool>,
    },
    /// Evaluates a binary operation, replacing the left operand and consuming any right temporary.
    Binary {
        /// Operator.
        op: TokenKind,
        /// Left operand and result register.
        lhs: Register,
        /// Consumed register or borrowed literal.
        rhs: BinaryOperand,
    },
    /// Replaces the pattern with its loose equality result while retaining the match target.
    MatchEqual {
        /// Target shared by successive match arms.
        target: Register,
        /// Pattern operand and result register.
        pattern: Register,
    },
    /// Performs increment or decrement on the value.
    ///
    /// This instruction accepts only integers and floating-point numbers. It deliberately does not reuse binary `+`, which also performs string concatenation,
    /// so `text++` cannot be mistaken for a string append. `delta` can currently only be `1` or `-1`.
    Increment {
        /// Destination register.
        dst: Register,
        /// Original value register.
        src: Register,
        /// Increment, `1` means self-increment, `-1` means self-decrement.
        delta: i8,
    },
    /// Logical NOT operation.
    ///
    /// `!value` directly reuses the unified truth value rules at runtime without numerical operations, ensuring that `null`, `empty`,
    /// `0`, blank strings, empty arrays and empty objects can naturally participate in judgment as condition values.
    Not {
        /// Destination register.
        dst: Register,
        /// Source register.
        src: Register,
    },
    /// Bitwise negation operation.
    ///
    /// `~value` uses runtime integer conversion rules and results remain as integer values.
    BitNot {
        /// Destination register.
        dst: Register,
        /// Source register.
        src: Register,
    },
    /// Creates an array and consumes the element registers.
    MakeArray {
        /// Destination register.
        dst: Register,
        /// Element register list.
        items: Vec<Register>,
    },
    /// Creates an object from symbol-pool keys and consumes the value registers.
    MakeObject {
        /// Destination register.
        dst: Register,
        /// List of object properties.
        entries: Vec<(SymbolId, Register)>,
    },
    /// Reads an attribute or subscript. If `dst` is `object`, both operands are consumed.
    GetProperty {
        /// Destination register.
        dst: Register,
        /// Object register.
        object: Register,
        /// A dynamic index or a borrowed literal key.
        key: BinaryOperand,
    },
    /// Write attributes or subscripts.
    SetProperty {
        /// Object register.
        object: Register,
        /// A dynamic index or a borrowed literal key.
        key: BinaryOperand,
        /// New value register.
        value: Register,
    },
    /// Creates a function value.
    MakeFunction {
        /// Destination register.
        dst: Register,
        /// Function table number.
        function: u32,
    },
    /// Creates a class and consumes the member registers.
    MakeClass {
        /// Destination register.
        dst: Register,
        /// Class name symbol.
        name: SymbolId,
        /// Member name, member value register and public flag.
        members: Vec<(SymbolId, Register, bool)>,
    },
    /// Replaces an iterable value with a VM-internal iterator.
    ///
    /// Arrays, objects, and strings maintain existing snapshot semantics; integers are converted to lazy iterators, and elements are not preallocated.
    IterInit {
        /// Destination register.
        dst: Register,
        /// The register where the value to be traversed is located.
        iterable: Register,
    },
    /// Creates a strict integer iterator and consumes the count and step operands.
    CountInit {
        /// Destination register.
        dst: Register,
        /// The register where the times value is located.
        count: Register,
        /// Optional positive integer step size register; when empty, the default step size `1` is used.
        step: Option<Register>,
    },
    /// Creates a closed range or endless range iterator, consuming its operands.
    RangeInit {
        /// Destination register.
        dst: Register,
        /// The register where the starting point value is located.
        start: Register,
        /// The register where the optional end point value is located; empty means there is no end point increment interval.
        end: Option<Register>,
        /// Register where the positive integer step size is located.
        step: Register,
    },
    /// Increment a variable when neither the new nor the previous value escapes.
    StepBinding {
        /// Writable variable in the current scope.
        symbol: SymbolId,
        /// One for increment, negative one for decrement.
        delta: i8,
    },
    /// Attempt to execute a straight-line numeric loop in private integer slots.
    TryIntegerLoop {
        /// The original loop's exit, immediately after the back edge.
        end: u32,
    },
    /// Attempts a checked reduction before the ordinary IterNext fallback.
    TrySum {
        /// The only binding updated by the loop body.
        symbol: SymbolId,
        /// Bounded linear combination of integer sequences.
        terms: Vec<SumTerm>,
    },
    /// Reads the next item of the iterator and writes it to the loop variable.
    IterNext {
        /// Iterator register.
        iterator: Register,
        /// Key variable symbol, `None` when there is no key variable.
        key_symbol: Option<SymbolId>,
        /// Value variable symbol, `None` when dropped without a value variable or using `_`.
        value_symbol: Option<SymbolId>,
        /// The instruction index to jump to at the end of the iteration.
        jump_to_end: u32,
    },
    /// Reads the next iterator item and destructures it into the listed variables.
    IterNextDestructure {
        /// Iterator register.
        iterator: Register,
        /// Deconstructs the list of bind variable symbols.
        symbols: Vec<SymbolId>,
        /// The instruction index to jump to at the end of the iteration.
        jump_to_end: u32,
    },
    /// Imports object fields into the current scope and consumes the source object.
    UseFields {
        /// Source object register.
        object: Register,
        /// Fields to import; an empty list imports every field.
        fields: Vec<SymbolId>,
    },
    /// Calls a function or method, consuming the callee and arguments.
    Call {
        /// Destination register.
        dst: Register,
        /// Called value register.
        callee: Register,
        /// Parameter register list.
        args: Vec<Register>,
    },
    /// Unconditional jump.
    Jump {
        /// Target instruction index.
        target: u32,
    },
    /// Consumes the condition and jumps if it was false.
    JumpIfFalse {
        /// Condition register.
        condition: Register,
        /// Target instruction index.
        target: u32,
    },
    /// Jumps on a false value, keeping it only when taking the jump.
    KeepIfFalse {
        /// Condition and potential result register.
        condition: Register,
        /// Target instruction index.
        target: u32,
    },
    /// Jumps on a true value, keeping it only when taking the jump.
    KeepIfTrue {
        /// Condition register.
        condition: Register,
        /// Target instruction index.
        target: u32,
    },
    /// Jumps on a non-nullish value, keeping it only when taking the jump.
    KeepIfNotNullish {
        /// Condition register.
        condition: Register,
        /// Target instruction index.
        target: u32,
    },
    /// Enters a try/catch scope.
    EnterTry {
        /// First instruction of the catch block.
        catch_target: u32,
        /// Symbol bound to the caught error.
        error_symbol: SymbolId,
    },
    /// Leaves a try/catch scope.
    LeaveTry,
    /// Output register contents.
    Print {
        /// Source register.
        src: Register,
        /// Whether to append newlines.
        newline: bool,
    },
    /// Discards a register value, primarily for unused expression statements.
    Pop {
        /// Source register.
        src: Register,
    },
    /// Drops abandoned temporary values and clears their diagnostic origins.
    ClearRegisters {
        /// First slot to clear, inclusive.
        start: Register,
        /// Exclusive end of the abandoned slots.
        end: Register,
    },
    /// Returns from the current function.
    Return {
        /// Return value register.
        src: Register,
    },
    /// Throws an error and interrupts the current flow of execution.
    Throw {
        /// Error value register.
        src: Register,
    },
    /// The program ends.
    Halt,
}
