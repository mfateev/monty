//! Code object containing compiled bytecode and metadata.
//!
//! A `Code` object represents a compiled function or module. It contains the raw
//! bytecode instructions, a constant pool, source location information for tracebacks,
//! and an exception handler table.

mod location_table;

use std::{ops::Not, ptr};

use crate::{intern::StringId, parse::CodeRange, value::Value};

/// Compiled bytecode for a function or module.
///
/// This is the output of the bytecode compiler and the input to the VM.
/// Each function has its own Code object; module-level code also gets one.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Code {
    /// Variable-width instructions, addressed by body-relative offsets.
    #[serde(with = "serde_bytes")]
    #[serde(rename = "B")]
    bytecode: Vec<u8>,

    /// Immediate constants indexed by `LoadConst`; heap literals live in `Interns`.
    #[serde(rename = "C")]
    constants: Vec<Value>,

    /// Source location table for tracebacks, sorted by bytecode offset.
    ///
    /// Maps bytecode offsets to source locations. Used to generate Python-style
    /// tracebacks with line numbers and caret markers when exceptions occur.
    /// Dumped as one compact byte string, see [`location_table`].
    #[serde(rename = "L", with = "location_table")]
    location_table: Vec<LocationEntry>,

    /// Exception handler table.
    ///
    /// Maps protected bytecode ranges to their exception handlers. Consulted when
    /// an exception is raised to find the appropriate handler. Entries are ordered
    /// innermost-first for nested try blocks.
    #[serde(rename = "E")]
    exception_table: Vec<ExceptionEntry>,

    /// Local variable names for error messages.
    ///
    /// Maps slot indices to variable names. Used to generate proper NameError
    /// messages when accessing undefined local variables (e.g., "name 'x' is not defined").
    #[serde(rename = "N")]
    local_names: Vec<StringId>,

    /// Whether the source ran under `from __future__ import annotations`: its
    /// definitions store PEP 563 strings, and `exec()` here inherits the flag.
    #[serde(rename = "U", default, skip_serializing_if = "Not::not")]
    future_annotations: bool,

    /// Debug-build statement spans, kept out of persisted VM data.
    #[cfg(feature = "debug-trace")]
    #[serde(skip)]
    trace_statements: Vec<TraceStatement>,
    #[cfg(feature = "debug-trace")]
    #[serde(skip)]
    trace_innermost: Vec<u32>,
}

#[cfg(feature = "debug-trace")]
#[derive(Debug, Clone)]
pub(crate) struct TraceStatement {
    pub start: u32,
    pub end: u32,
    pub range: CodeRange,
    pub parent: Option<usize>,
    pub is_loop: bool,
}

impl Code {
    /// Only the function's namespace occupies the stack. Name metadata can
    /// also describe dictionary globals used by a module or its annotations.
    pub(crate) fn same_locals(&self, original: &Self, size: usize) -> bool {
        self.local_names
            .iter()
            .take(size)
            .eq(original.local_names.iter().take(size))
    }

    /// Creates an empty code object for tests that only need VM context.
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self::new(Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new())
    }

    /// Creates a new Code object with all components.
    ///
    /// This is typically called by `CodeBuilder::build()` after compilation.
    #[must_use]
    pub fn new(
        bytecode: Vec<u8>,
        constants: Vec<Value>,
        location_table: Vec<LocationEntry>,
        exception_table: Vec<ExceptionEntry>,
        local_names: Vec<StringId>,
    ) -> Self {
        Self {
            bytecode,
            constants,
            location_table,
            exception_table,
            local_names,
            future_annotations: false,
            #[cfg(feature = "debug-trace")]
            trace_statements: Vec::new(),
            #[cfg(feature = "debug-trace")]
            trace_innermost: Vec::new(),
        }
    }

    #[cfg(feature = "debug-trace")]
    #[must_use]
    pub(crate) fn with_trace_statements(mut self, statements: Vec<TraceStatement>) -> Self {
        self.trace_statements = statements;
        for statement in &mut self.trace_statements {
            let mut range = (statement.range.end_byte > statement.range.start_byte).then_some(statement.range);
            let first = self
                .location_table
                .partition_point(|entry| entry.bytecode_offset < statement.start);
            for entry in self.location_table[first..]
                .iter()
                .take_while(|entry| entry.bytecode_offset < statement.end)
            {
                let next = entry.range();
                range = Some(match range {
                    Some(mut range) if range.filename == next.filename => {
                        range.start_byte = range.start_byte.min(next.start_byte);
                        range.end_byte = range.end_byte.max(next.end_byte);
                        range
                    }
                    Some(range) => range,
                    None => next,
                });
            }
            statement.range = range.unwrap_or_default();
        }
        self.trace_innermost = vec![u32::MAX; self.bytecode.len()];
        for (index, statement) in self.trace_statements.iter().enumerate() {
            let Some(slice) = self
                .trace_innermost
                .get_mut(statement.start as usize..statement.end as usize)
            else {
                continue;
            };
            slice.fill(u32::try_from(index).expect("statement count fits bytecode offset"));
        }
        self
    }

    #[cfg(feature = "debug-trace")]
    pub(crate) fn trace_statement(&self, index: usize) -> &TraceStatement {
        &self.trace_statements[index]
    }

    /// The nested statements whose bytecode contains this instruction.
    #[cfg(feature = "debug-trace")]
    pub(crate) fn trace_statement_path(&self, offset: usize) -> Vec<usize> {
        let Some(&innermost) = self.trace_innermost.get(offset) else {
            return Vec::new();
        };
        if innermost == u32::MAX {
            return Vec::new();
        }
        let mut index = innermost as usize;
        let mut path = Vec::new();
        loop {
            path.push(index);
            match self.trace_statements[index].parent {
                Some(parent) => index = parent,
                None => break,
            }
        }
        path.reverse();
        path
    }

    /// Marks the code as compiled under `from __future__ import annotations`.
    #[must_use]
    pub(crate) fn with_future_annotations(mut self, future_annotations: bool) -> Self {
        self.future_annotations = future_annotations;
        self
    }

    /// Whether the code was compiled under `from __future__ import annotations`.
    #[must_use]
    pub(crate) fn future_annotations(&self) -> bool {
        self.future_annotations
    }

    /// Returns the raw bytecode bytes.
    #[must_use]
    pub fn bytecode(&self) -> &[u8] {
        &self.bytecode
    }

    /// Returns the constant referenced by a `LoadConst` operand.
    /// Panics for an index not produced by this code's compiler.
    #[must_use]
    pub fn constant(&self, index: u16) -> &Value {
        &self.constants[usize::from(index)]
    }

    /// Returns the local variable name for a given slot index.
    ///
    /// Used to generate proper NameError messages when accessing undefined locals.
    #[must_use]
    pub fn local_name(&self, slot: u16) -> Option<StringId> {
        self.local_names.get(slot as usize).copied()
    }

    /// Finds the location entry for a given bytecode offset.
    ///
    /// Location entries are recorded at instruction boundaries. This method finds
    /// the most recent entry at or before the given offset.
    ///
    /// Returns `None` if the location table is empty, the offset is before
    /// the first recorded location, or the offset exceeds `u32::MAX` (an
    /// invariant violation; we degrade gracefully rather than panic since
    /// this is on the traceback hot path).
    #[must_use]
    pub fn location_for_offset(&self, offset: usize) -> Option<&LocationEntry> {
        let offset_u32 = u32::try_from(offset).ok()?;
        // Entries are sorted by bytecode offset: take the last at or before `offset`.
        let after = self
            .location_table
            .partition_point(|entry| entry.bytecode_offset <= offset_u32);
        after.checked_sub(1).map(|index| &self.location_table[index])
    }

    /// Find the same instruction boundary in a recompiled, unchanged statement.
    /// One expression may own several instruction runs (for instance a call
    /// followed by an await). Require the same occurrence and instruction bytes
    /// within that run. Offsets before the statement may change arbitrarily.
    pub(crate) fn relocated_ip(&self, ip: usize, replacement: &Self, range: CodeRange) -> Option<usize> {
        let active = self.location_for_offset(ip.checked_sub(1)?)?;
        let mut candidates = replacement.location_table.iter().filter(|entry| entry.range == range);
        let mut destination = None;
        for entry in self.location_table.iter().filter(|entry| entry.range == active.range) {
            let candidate = candidates.next()?;
            if ptr::eq(entry, active) {
                destination = Some(candidate);
            }
        }
        if candidates.next().is_some() {
            return None;
        }
        let destination = destination?;
        let start = active.bytecode_offset as usize;
        let next_start = destination.bytecode_offset as usize;
        let next_ip = next_start.checked_add(ip - start)?;
        (next_ip < replacement.bytecode.len()
            && ptr::eq(replacement.location_for_offset(next_ip - 1)?, destination)
            && self.bytecode.get(start..ip)? == replacement.bytecode.get(next_start..next_ip)?)
        .then_some(next_ip)
    }

    /// Visits every source range in the location table, for a dump upgrade that rebases positions.
    pub(crate) fn for_each_position_mut(&mut self, mut f: impl FnMut(&mut CodeRange)) {
        for entry in &mut self.location_table {
            f(&mut entry.range);
            if let Some(focus) = &mut entry.focus {
                f(focus);
            }
        }
        #[cfg(feature = "debug-trace")]
        for statement in &mut self.trace_statements {
            f(&mut statement.range);
        }
    }

    /// Finds an exception handler for the given bytecode offset.
    ///
    /// Entries are ordered innermost-first.
    #[must_use]
    pub fn find_exception_handler(&self, offset: u32) -> Option<&ExceptionEntry> {
        self.exception_table.iter().find(|entry| entry.contains(offset))
    }
}

impl Clone for Code {
    /// Constants are immediates, so copying compiled code needs no heap references.
    fn clone(&self) -> Self {
        Self {
            bytecode: self.bytecode.clone(),
            constants: self.constants.iter().map(Value::copy_immediate).collect(),
            location_table: self.location_table.clone(),
            exception_table: self.exception_table.clone(),
            local_names: self.local_names.clone(),
            future_annotations: self.future_annotations,
            #[cfg(feature = "debug-trace")]
            trace_statements: self.trace_statements.clone(),
            #[cfg(feature = "debug-trace")]
            trace_innermost: self.trace_innermost.clone(),
        }
    }
}

/// Source location for a bytecode instruction, used for tracebacks.
///
/// Python 3.11+ tracebacks show carets under the relevant expression:
/// ```text
///    File "test.py", line 2, in foo
///      return a + b + c
///             ~~^~~
/// ```
///
/// The `range` covers the full expression (`a + b`), while `focus` points
/// to the specific operator (`+`) that caused the error.
///
/// Dumps write the table through [`location_table`]; the derived `Deserialize`
/// only reads the per-entry maps that older dumps hold.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LocationEntry {
    /// Bytecode offset this entry applies to.
    ///
    /// The entry applies from this offset until the next entry's offset
    /// (or end of bytecode).
    #[serde(rename = "B")]
    bytecode_offset: u32,

    /// Full source range of the expression (for the underline).
    #[serde(rename = "R")]
    range: CodeRange,

    /// Optional focus point within the range (for the ^ caret).
    ///
    /// If None, the entire range is underlined without a focus caret.
    /// This can be populated later for Python 3.11-style focused tracebacks.
    #[serde(rename = "F")]
    focus: Option<CodeRange>,
}

impl LocationEntry {
    /// Creates a new location entry.
    #[must_use]
    pub fn new(bytecode_offset: u32, range: CodeRange, focus: Option<CodeRange>) -> Self {
        Self {
            bytecode_offset,
            range,
            focus,
        }
    }

    /// Returns the full source range.
    #[must_use]
    pub fn range(&self) -> CodeRange {
        self.range
    }

    /// Whether this entry records exactly `range` and `focus`.
    #[must_use]
    pub fn has_location(&self, range: CodeRange, focus: Option<CodeRange>) -> bool {
        self.range == range && self.focus == focus
    }
}

/// How an exception transfers control to the handler's target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HandlerKind {
    /// `except` dispatch and `with`, which read the value off the stack.
    Consuming,
    /// Only re-raises: the VM skips the push, the compiler the matching `Pop`.
    Cleanup,
}

/// Entry in the exception table - maps a protected bytecode range to its handler.
///
/// Instead of maintaining a runtime stack of handlers (push/pop during execution),
/// we use a static table that's consulted when an exception is raised. This is
/// simpler and matches CPython 3.11+'s approach.
///
/// For nested try blocks, multiple entries may cover the same bytecode offset.
/// Entries are ordered innermost-first, so the VM uses the first matching entry.
///
/// # Example
///
/// For `try: x = bar(); y = baz() except ValueError as e: print(e)`:
/// ```text
/// 0:  LOAD_GLOBAL 'bar'
/// 4:  CALL_FUNCTION 0
/// 8:  STORE_LOCAL 'x'
/// ...
/// 24: JUMP 50              # skip handler if no exception
/// 30: <handler code>       # exception handler starts here
/// ```
/// Entry: `{ start: 0, end: 24, handler: 30, stack_depth: 0 }`
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ExceptionEntry {
    /// Start of protected bytecode range (inclusive).
    #[serde(rename = "S")]
    start: u32,

    /// End of protected bytecode range (exclusive).
    #[serde(rename = "E")]
    end: u32,

    /// Bytecode offset of the exception handler.
    #[serde(rename = "H")]
    handler: u32,

    /// Stack depth when entering the try block.
    ///
    /// Used to unwind the operand stack before jumping to handler.
    /// The VM pops values until the stack reaches this depth, then
    /// pushes the exception value.
    #[serde(rename = "D")]
    stack_depth: u16,

    /// This frame's `exception_stack` depth at region entry.
    /// Unwinding trims later entries so bare `raise` cannot revive exceptions
    /// from abandoned handlers.
    #[serde(rename = "C")]
    exception_stack_count: u16,

    /// Which exceptions this handler accepts and how it receives them.
    kind: HandlerKind,
}

impl ExceptionEntry {
    /// Creates a new exception table entry.
    #[must_use]
    pub fn new(
        start: u32,
        end: u32,
        handler: u32,
        stack_depth: u16,
        exception_stack_count: u16,
        kind: HandlerKind,
    ) -> Self {
        Self {
            start,
            end,
            handler,
            stack_depth,
            exception_stack_count,
            kind,
        }
    }

    /// How the target receives the exception after stack cleanup.
    #[must_use]
    pub fn kind(&self) -> HandlerKind {
        self.kind
    }

    /// Returns the handler bytecode offset.
    #[must_use]
    pub fn handler(&self) -> u32 {
        self.handler
    }

    /// Returns the stack depth to unwind to.
    #[must_use]
    pub fn stack_depth(&self) -> u16 {
        self.stack_depth
    }

    /// Returns this frame's exception-stack depth at region entry.
    #[must_use]
    pub fn exception_stack_count(&self) -> u16 {
        self.exception_stack_count
    }

    /// Returns true if the given bytecode offset is within this entry's protected range.
    #[must_use]
    pub fn contains(&self, offset: u32) -> bool {
        offset >= self.start && offset < self.end
    }
}
