//! Recompile a suspended program and relocate each saved instruction pointer
//! to its corresponding expression inside an unchanged statement.

use std::{collections::BTreeMap, error::Error, fmt, mem, sync::Arc};

use monty_types::MontyException;
use ruff_python_ast::{ModModule, Stmt};
use ruff_python_parser::{Mode, Parsed};
use ruff_text_size::{Ranged, TextRange};

use crate::{
    Dump, DumpEncodeError, DumpError, RunProgress, Session, SessionRef,
    asyncio::CoroutineState,
    builtins::eval_exec::snippet_function,
    bytecode::{Code, Compiler, ExecutionState, VMSnapshot},
    dump,
    function::Function,
    heap::{ContainsHeap, DropWithContext, Heap, HeapData, HeapReadOutput, TrackedHeap},
    intern::{CompileInterns, FunctionId, Interns, StringId},
    name_map::NameMap,
    parse::{CodeRange, parse_module_with_filename_id},
    prepare::{SnippetNames, prepare_snippet, prepare_with_existing_names},
    run::Executor,
    source_nesting::parse_shallow,
    value::Value,
};

/// Why a suspended program could not be recovered on replacement source.
#[derive(Debug)]
pub enum SnapshotPatchError {
    /// The input could not be decoded by this build.
    Load(DumpError),
    /// An idle or finished session has no continuation.
    NotSuspended,
    /// A checked host session would also need its type-checking state updated.
    TypeChecked,
    /// Source breakpoints refer to the original program's line numbers.
    DebugSession,
    /// The named file module is absent or still initializing.
    ModuleUnavailable,
    /// The supplied old source does not exactly match the saved source.
    SourceMismatch,
    /// The replacement failed normal Monty compilation.
    Compile(MontyException),
    /// The edit changes a suspended statement or leaves its identity ambiguous.
    UnmatchedStatement,
    /// A callable, local slot, closure or generator would require state migration.
    IncompatibleLayout,
    /// Initializers must each name one newly introduced ordinary local.
    InvalidInitializer,
    /// A saved instruction pointer cannot be reused in the new bytecode.
    IncompatibleInstruction,
    /// The new snapshot could not be encoded.
    Encode(DumpEncodeError),
}

impl fmt::Display for SnapshotPatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(e) => write!(f, "could not load snapshot: {e}"),
            Self::NotSuspended => f.write_str("snapshot has no suspended execution"),
            Self::TypeChecked => f.write_str("cannot patch a type-checked session"),
            Self::DebugSession => f.write_str("cannot patch a session with source breakpoints"),
            Self::ModuleUnavailable => f.write_str("file module is not loaded or is still initializing"),
            Self::SourceMismatch => f.write_str("old source does not match the snapshot"),
            Self::Compile(e) => write!(f, "replacement failed to compile: {e}"),
            Self::UnmatchedStatement => f.write_str("cannot match the suspended statements in one edited body"),
            Self::IncompatibleLayout => f.write_str("incompatible function or local variable layout"),
            Self::InvalidInitializer => {
                f.write_str("expected a unique initializer for a new local in the edited function")
            }
            Self::IncompatibleInstruction => f.write_str("incompatible saved instruction position"),
            Self::Encode(e) => write!(f, "could not encode patched snapshot: {e}"),
        }
    }
}

impl Error for SnapshotPatchError {}

/// A scalar supplied by the host. Importing these values never invokes Python.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum SnapshotValue {
    /// Python `None`.
    None,
    /// A boolean.
    Bool(bool),
    /// A signed integer.
    Int(i64),
    /// A floating-point value.
    Float(f64),
    /// A Unicode string.
    String(String),
}

/// An initial value for a new local in the edited function. Each suspended
/// activation is considered separately. New calls and unstarted coroutines
/// always enter the function normally.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotLocal {
    /// Name in the replacement source.
    pub name: String,
    /// Value to install without evaluating a Python expression.
    pub value: SnapshotValue,
    /// If set, only initialize frames suspended at or beyond this UTF-8 byte
    /// offset in the replacement source, e.g. the end of a skipped assignment.
    pub after: Option<u32>,
}

/// Recover a trusted, suspended [`dump`] on new source without executing either
/// program. Returns another ordinary dump, paused on the **same** host request.
///
/// Pass `None` for a one-shot program or the current REPL feed, or `Some("orders")`
/// for a previously imported file module. Supply the *entire* old and new source
/// of that unit. Edit complete statements before or after a suspension in one
/// active body. Each suspended statement must still be identifiable unchanged,
/// including those of parked tasks. Earlier edits are skipped on this restore.
/// Ordinary locals follow their names when slots change. New locals start
/// unbound and removed locals release their references. Function
/// identities, closure layouts and pending instructions must remain compatible.
/// No initializers or host calls are replayed.
///
/// # Errors
/// Returns [`SnapshotPatchError`] if compatibility cannot be proved. The input
/// bytes remain available for a normal restore even on failure.
///
/// # Snapshot trust
/// The same requirements as [`Dump::load`] apply. Only use authentic snapshots
/// and replacement code authorized by the host.
pub fn patch_snapshot(
    snapshot: &[u8],
    module: Option<&str>,
    old_source: &str,
    new_source: &str,
) -> Result<Vec<u8>, SnapshotPatchError> {
    patch_snapshot_with_locals(snapshot, module, old_source, new_source, &[])
}

/// Like [`patch_snapshot`], with host-provided values for newly introduced
/// function locals. Existing values cannot be overwritten, including an
/// existing name which happens to be unbound in a particular frame.
///
/// # Errors
/// In addition to the compatibility checks in [`patch_snapshot`], duplicate,
/// unknown and existing names are rejected. The same snapshot trust rules apply.
pub fn patch_snapshot_with_locals(
    snapshot: &[u8],
    module: Option<&str>,
    old_source: &str,
    new_source: &str,
    locals: &[SnapshotLocal],
) -> Result<Vec<u8>, SnapshotPatchError> {
    let mut saved = Dump::load(snapshot).map_err(SnapshotPatchError::Load)?;
    let patch = Patch {
        module,
        old: old_source,
        new: new_source,
        locals,
    };
    let result = patch.transform(&mut saved);
    // The temporary copy owns heap references even if validation failed.
    match saved.state {
        Session::Running(progress) => progress.abandon(),
        Session::Suspended(progress) => drop(progress.into_repl()),
        Session::Idle(_) => {}
    }
    result
}

/// A proposed replacement of one compilation unit.
pub(crate) struct Patch<'a> {
    pub(crate) module: Option<&'a str>,
    old: &'a str,
    new: &'a str,
    locals: &'a [SnapshotLocal],
}

impl Patch<'_> {
    /// Work exclusively on a decoded copy. Only the final encode publishes a change.
    fn transform(&self, saved: &mut Dump) -> Result<Vec<u8>, SnapshotPatchError> {
        if saved.type_check.is_some() {
            return Err(SnapshotPatchError::TypeChecked);
        }
        let state = match &mut saved.state {
            Session::Idle(_) => return Err(SnapshotPatchError::NotSuspended),
            Session::Suspended(progress) => {
                progress.patch_source(self)?;
                SessionRef::Suspended(progress)
            }
            Session::Running(progress) => {
                let main = matches!(progress.as_ref(), RunProgress::ResolveFutures(_));
                let (executor, vm, heap, position) =
                    progress.suspended_program().ok_or(SnapshotPatchError::NotSuspended)?;
                if !executor.program.debug_breakpoints.is_empty() {
                    return Err(SnapshotPatchError::DebugSession);
                }
                let name = Arc::clone(&executor.program.script_name);
                self.apply(executor, &mut vm.state, &mut vm.snapshot, heap, &name)?;
                if let Some(range) =
                    vm.snapshot
                        .suspended_position(&executor.tables.interns, &executor.program.module_code, main)
                {
                    *position = range;
                }
                SessionRef::Running(progress)
            }
        };
        dump(&saved.script_name, None, &saved.module_stubs, state).map_err(SnapshotPatchError::Encode)
    }

    /// Match the precise loaded file, then compile into its original ID space.
    pub(crate) fn apply(
        &self,
        executor: &mut Executor,
        state: &mut ExecutionState,
        vm: &mut VMSnapshot,
        heap: &mut TrackedHeap,
        script_name: &str,
    ) -> Result<(), SnapshotPatchError> {
        let interns = &executor.tables.interns;
        let (file, source) = if let Some(name) = self.module {
            let file = module_file(name, state, heap, vm, interns)?;
            (
                file,
                interns.file_source(file).ok_or(SnapshotPatchError::ModuleUnavailable)?,
            )
        } else {
            let file = interns
                .get_string_id_by_name(script_name)
                .ok_or(SnapshotPatchError::SourceMismatch)?;
            (file, executor.program.code.as_ref())
        };
        if source != self.old {
            return Err(SnapshotPatchError::SourceMismatch);
        }
        if self.old == self.new {
            return if self.locals.is_empty() {
                Ok(())
            } else {
                Err(SnapshotPatchError::InvalidInitializer)
            };
        }

        let mut indices = interns
            .functions()
            .enumerate()
            .filter_map(|(i, f)| (f.name.position.filename == file).then_some(i));
        let start = indices.next();
        let first = start.unwrap_or_else(|| interns.functions().len());
        let mut end = first + usize::from(start.is_some());
        for index in indices {
            if index != end {
                return Err(SnapshotPatchError::IncompatibleLayout);
            }
            end += 1;
        }
        let compiled = self.compile(executor, file, first)?;
        let interns = &mut executor.tables.interns;
        if compiled.functions.len() != end - first {
            return Err(SnapshotPatchError::IncompatibleLayout);
        }
        let target = self.validate_positions(vm, interns, &executor.program.module_code, &compiled)?;
        if target.is_none() && !self.locals.is_empty() {
            return Err(SnapshotPatchError::InvalidInitializer);
        }
        for (offset, (old, new)) in interns.functions().skip(first).zip(&compiled.functions).enumerate() {
            if !compatible_layout(old, new) {
                return Err(SnapshotPatchError::IncompatibleLayout);
            }
            if let Some(id) = target.filter(|id| id.index() == first + offset) {
                let layout = LocalLayout::new(old, new, interns, self.new, self.locals)?;
                layout.apply(vm, heap, id, new)?;
            } else if old.namespace_size != new.namespace_size || !new.code.same_locals(&old.code, old.namespace_size) {
                return Err(SnapshotPatchError::IncompatibleLayout);
            }
        }
        interns.replace_functions(first, compiled.functions);
        if let Some(code) = compiled.module {
            executor.program.module_code = Arc::new(code);
            executor.program.code = Arc::from(self.new);
            let slots = executor.tables.global_names.len();
            if slots > state.globals.len() {
                state.globals.resize_with(slots, || Value::Undefined);
            }
        } else {
            interns.replace_file_source(file, Arc::from(self.new));
        }
        Ok(())
    }

    /// Compile exactly as the original unit was compiled. Imported file globals
    /// are dictionary lookups. Script globals use the saved append-only slots.
    fn compile(
        &self,
        executor: &mut Executor,
        file: StringId,
        first: usize,
    ) -> Result<Replacement, SnapshotPatchError> {
        let options = executor.program.options;
        let tables = &mut executor.tables;
        let mut overlay = CompileInterns::for_replacement(&tables.interns, first);
        let filename = tables.interns.get_filename(file);
        let inherited = self.module.is_none() && executor.program.module_code.future_annotations();
        let parsed =
            parse_module_with_filename_id(self.new, file, &mut overlay, options.source_scan_threshold, inherited)
                .map_err(|e| SnapshotPatchError::Compile(e.into_python_exc(filename, self.new)))?;
        let module = if self.module.is_some() {
            let mut globals = NameMap::new();
            let nodes = prepare_snippet(parsed.nodes, &overlay, &mut globals, SnippetNames::NameOverDict)
                .map_err(|e| SnapshotPatchError::Compile(e.into_python_exc(filename, self.new)))?;
            let code =
                Compiler::compile_snippet(&nodes, &mut overlay, &globals, options, true, parsed.future_annotations)
                    .map_err(|e| SnapshotPatchError::Compile(e.into_python_exc(filename, self.new)))?;
            let body = snippet_function(&mut overlay, file, self.new, code);
            overlay.push_function(body);
            None
        } else {
            let globals = &mut tables.global_names;
            let nodes = prepare_with_existing_names(parsed.nodes, &overlay, globals)
                .map_err(|e| SnapshotPatchError::Compile(e.into_python_exc(filename, self.new)))?;
            Some(
                Compiler::compile_module(&nodes, &mut overlay, globals, options, parsed.future_annotations)
                    .map_err(|e| SnapshotPatchError::Compile(e.into_python_exc(filename, self.new)))?,
            )
        };
        Ok(Replacement {
            first,
            functions: overlay.finish_replacement(),
            module,
        })
    }
}

/// Identify one exact import, including when the module cache omits its
/// optional source ID. The globals dictionary distinguishes different loads
/// of the same path or the same text.
fn module_file(
    name: &str,
    state: &ExecutionState,
    heap: &TrackedHeap,
    vm: &VMSnapshot,
    interns: &Interns,
) -> Result<StringId, SnapshotPatchError> {
    let modules = &state.modules;
    let id = modules.get_id(name).ok_or(SnapshotPatchError::ModuleUnavailable)?;
    if modules.is_initializing(name, id) {
        return Err(SnapshotPatchError::ModuleUnavailable);
    }
    let HeapData::Module(module) = heap.heap.get(id) else {
        return Err(SnapshotPatchError::ModuleUnavailable);
    };
    let globals = module.namespace().ok_or(SnapshotPatchError::ModuleUnavailable)?;
    let mut file = modules.source(name);
    for (function, _, scope) in vm.resume_points() {
        let Some(function) = function.filter(|_| scope == Some(globals)) else {
            continue;
        };
        let candidate = interns.get_function(function).name.position.filename;
        if interns.file_source(candidate).is_some() {
            if file.is_some_and(|cached| cached != candidate)
                || Some(interns.get_filename(candidate)) != module.origin()
            {
                return Err(SnapshotPatchError::ModuleUnavailable);
            }
            file = Some(candidate);
        }
    }
    file.ok_or(SnapshotPatchError::ModuleUnavailable)
}

/// Replacement bytecode in the original ID range. File module initializers
/// are functions, while a script's root frame has no function ID.
struct Replacement {
    first: usize,
    functions: Vec<Function>,
    module: Option<Code>,
}

/// Heap function objects, bound methods and unstarted coroutines can all refer
/// to these slots even when there is no corresponding active frame.
fn compatible_layout(old: &Function, new: &Function) -> bool {
    old.name.name_id == new.name.name_id
        && old.signature == new.signature
        && old.free_var_enclosing_slots == new.free_var_enclosing_slots
        && old.free_var_slots == new.free_var_slots
        && old.cell_var_slots == new.cell_var_slots
        && old.cell_param_indices == new.cell_param_indices
        && old.defaults_count == new.defaults_count
        && old.is_async == new.is_async
        && old.is_generator == new.is_generator
        && old.annotate == new.annotate
        && old.code.future_annotations() == new.code.future_annotations()
        && (!old.is_generator || old.code.bytecode() == new.code.bytecode())
}

/// Source slots for each destination, computed once for the whole function.
/// Closure cells can share a spelling with a parameter. Keep their identity
/// and the compiler's unnamed slots separate from the ordinary name map.
pub(crate) struct LocalLayout<'a> {
    pub(crate) old_size: usize,
    pub(crate) size: u16,
    sources: Vec<Option<usize>>,
    initial: Vec<(usize, &'a SnapshotLocal)>,
}

impl<'a> LocalLayout<'a> {
    fn new(
        old: &Function,
        new: &Function,
        interns: &Interns,
        source: &str,
        locals: &'a [SnapshotLocal],
    ) -> Result<Self, SnapshotPatchError> {
        let size = u16::try_from(new.namespace_size).map_err(|_| SnapshotPatchError::IncompatibleLayout)?;
        let old_size = u16::try_from(old.namespace_size).map_err(|_| SnapshotPatchError::IncompatibleLayout)?;
        let mut sources = vec![None; new.namespace_size];
        let mut named = BTreeMap::new();
        let mut fresh = BTreeMap::new();
        let mut fixed = vec![false; new.namespace_size.max(old.namespace_size)];
        for slot in old.cell_var_slots.iter().chain(&old.free_var_slots) {
            if slot.index() >= old.namespace_size.min(new.namespace_size)
                || old.code.local_name(slot.as_u16()) != new.code.local_name(slot.as_u16())
            {
                return Err(SnapshotPatchError::IncompatibleLayout);
            }
            fixed[slot.index()] = true;
        }
        for slot in 0..old_size.max(size) {
            let index = usize::from(slot);
            let name = |code: &Code| code.local_name(slot).filter(|id| *id != StringId::default());
            let before = (slot < old_size).then(|| name(&old.code)).flatten();
            let after = (slot < size).then(|| name(&new.code)).flatten();
            if fixed[index] || (slot < old_size && before.is_none()) || (slot < size && after.is_none()) {
                if before != after || slot >= old_size.min(size) {
                    return Err(SnapshotPatchError::IncompatibleLayout);
                }
                sources[index] = Some(index);
                continue;
            }
            if let Some(name) = before
                && named.insert(interns.get_str(name), index).is_some()
            {
                return Err(SnapshotPatchError::IncompatibleLayout);
            }
            if let Some(name) = after
                && fresh.insert(interns.get_str(name), index).is_some()
            {
                return Err(SnapshotPatchError::IncompatibleLayout);
            }
        }
        fresh.retain(|name, index| {
            sources[*index] = named.get(name).copied();
            sources[*index].is_none()
        });
        let mut initial = Vec::with_capacity(locals.len());
        for local in locals {
            let slot = fresh
                .remove(local.name.as_str())
                .ok_or(SnapshotPatchError::InvalidInitializer)?;
            if local
                .after
                .is_some_and(|offset| !source.is_char_boundary(offset as usize))
            {
                return Err(SnapshotPatchError::InvalidInitializer);
            }
            initial.push((slot, local));
        }
        Ok(Self {
            old_size: old.namespace_size,
            size,
            sources,
            initial,
        })
    }

    /// Transfer ownership exactly once, including object aliases. The caller
    /// releases the remaining values from deleted locals.
    pub(crate) fn remap(&self, values: &mut [Value], position: Option<u32>, heap: &Heap) -> Vec<Value> {
        let mut result: Vec<_> = self
            .sources
            .iter()
            .map(|source| {
                source.map_or(Value::Undefined, |index| {
                    mem::replace(&mut values[index], Value::Undefined)
                })
            })
            .collect();
        if let Some(position) = position {
            for &(slot, local) in &self.initial {
                if position >= local.after.unwrap_or(0) {
                    result[slot] = match &local.value {
                        SnapshotValue::None => Value::None,
                        SnapshotValue::Bool(v) => Value::Bool(*v),
                        SnapshotValue::Int(v) => Value::Int(*v),
                        SnapshotValue::Float(v) => Value::Float(*v),
                        SnapshotValue::String(s) => Value::from_str(s.as_str(), heap),
                    };
                }
            }
        }
        result
    }

    fn apply(
        &self,
        vm: &mut VMSnapshot,
        heap: &mut TrackedHeap,
        id: FunctionId,
        new: &Function,
    ) -> Result<(), SnapshotPatchError> {
        vm.remap_locals(id, self, &new.code, heap)
            .ok_or(SnapshotPatchError::IncompatibleLayout)?;
        // A coroutine binds arguments when created. Only unstarted ones still
        // own a namespace. They enter at the beginning with no skipped code.
        if new.is_async {
            let coroutines = heap.heap.ids_where(
                |data| matches!(data, HeapData::Coroutine(c) if c.func_id == id && c.state == CoroutineState::New),
            );
            heap.with(&mut (), |heap, ()| {
                for coroutine in coroutines {
                    let HeapReadOutput::Coroutine(coro) = heap.read(coroutine) else {
                        unreachable!("filtered to coroutines")
                    };
                    let mut values = mem::take(&mut coro.get_mut(heap).namespace);
                    let namespace = &mut values;
                    if namespace.len() != self.old_size {
                        coro.get_mut(heap).namespace = values;
                        return Err(SnapshotPatchError::IncompatibleLayout);
                    }
                    let locals = self.remap(namespace, None, heap.heap());
                    coro.get_mut(heap).namespace = locals;
                    drop(coro);
                    values.drop_with(heap);
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}

impl Patch<'_> {
    /// Locate every live continuation, including recursive calls and parked
    /// tasks. Only one body may change. Other callers keep their byte offsets
    /// even when the source of a preceding definition changes length.
    fn validate_positions(
        &self,
        vm: &mut VMSnapshot,
        interns: &Interns,
        root: &Code,
        compiled: &Replacement,
    ) -> Result<Option<FunctionId>, SnapshotPatchError> {
        let old_tree = syntax(self.old)?;
        let new_tree = syntax(self.new)?;
        let mut points = BTreeMap::<_, Vec<_>>::new();
        for (id, ip, _) in vm.resume_points() {
            if ip != 0 && id.map_or(compiled.module.is_some(), |id| compiled.function(id).is_some()) {
                points.entry(id).or_default().push(ip);
            }
        }
        for (&id, positions) in &points {
            // A generator may also have detached yield frames on the heap.
            if id.is_some_and(|id| interns.get_function(id).is_generator) {
                continue;
            }
            let name = id.map(|id| interns.get_function(id).name.position);
            let Some(body) = Body::find(&old_tree, name, self.old.len()) else {
                continue;
            };
            let Some(next) = Body::find(&new_tree, name, self.new.len()) else {
                continue;
            };
            if !self.isolated(&body, &next, interns, compiled) {
                continue;
            }

            let (old, new) = compiled.codes(id, root, interns);
            let mut offsets = BTreeMap::new();
            for &ip in positions {
                let location = old
                    .location_for_offset(ip - 1)
                    .ok_or(SnapshotPatchError::IncompatibleInstruction)?
                    .range();
                let statement = body.statement(location).ok_or(SnapshotPatchError::UnmatchedStatement)?;
                let moved = self
                    .match_statement(&body, &next, statement)
                    .ok_or(SnapshotPatchError::UnmatchedStatement)?;
                // Identical source can still change binding if a later assignment
                // makes a previously global name local.
                if self.old[..statement.end().to_usize()] == self.new[..moved.end().to_usize()]
                    && old.bytecode().get(..ip) != new.bytecode().get(..ip)
                {
                    return Err(SnapshotPatchError::IncompatibleInstruction);
                }
                let shift = |at| moved.start().to_u32() + (at - statement.start().to_u32());
                let range = CodeRange {
                    filename: location.filename,
                    start_byte: shift(location.start_byte),
                    end_byte: shift(location.end_byte),
                };
                let destination = old
                    .relocated_ip(ip, new, range)
                    .ok_or(SnapshotPatchError::IncompatibleInstruction)?;
                offsets.insert(ip, destination);
            }
            if !offsets.values().is_sorted() {
                return Err(SnapshotPatchError::UnmatchedStatement);
            }
            for (&other, ips) in &points {
                if other != id {
                    let (old, new) = compiled.codes(other, root, interns);
                    if ips
                        .iter()
                        .any(|&ip| ip >= new.bytecode().len() || old.bytecode().get(..ip) != new.bytecode().get(..ip))
                    {
                        return Err(SnapshotPatchError::IncompatibleInstruction);
                    }
                }
            }
            vm.relocate(id, &offsets)
                .ok_or(SnapshotPatchError::IncompatibleInstruction)?;
            return Ok(id);
        }
        Err(SnapshotPatchError::UnmatchedStatement)
    }

    /// Protect the signature and all other definitions, even ones with no
    /// live frame. In particular a module frame cannot stand in for a change
    /// inside a function that it called.
    fn isolated(&self, body: &Body<'_>, next: &Body<'_>, interns: &Interns, compiled: &Replacement) -> bool {
        if self.old[body.end..] != self.new[next.end..] || self.old[..body.start] != self.new[..next.start] {
            return false;
        }
        interns
            .functions()
            .skip(compiled.first)
            .zip(&compiled.functions)
            .all(|(old, new)| {
                let start = old.name.position.start_byte as usize;
                let new_start = new.name.position.start_byte as usize;
                if start >= body.end {
                    new_start >= next.end && start - body.end == new_start - next.end
                } else if start < body.start {
                    start == new_start
                } else {
                    // A nested callable must be wholly unchanged, including its
                    // body. Both sides of a suspended lambda's statement may move.
                    let Some(stmt) = body.statement(old.name.position) else {
                        return false;
                    };
                    let Some(other) = next.statement(new.name.position) else {
                        return false;
                    };
                    (start == new_start && self.old[..stmt.end().to_usize()] == self.new[..other.end().to_usize()])
                        || (body.end - start == next.end.saturating_sub(new_start)
                            && self.old[stmt.start().to_usize()..] == self.new[other.start().to_usize()..])
                        || (start - stmt.start().to_usize() == new_start - other.start().to_usize()
                            && self.match_statement(body, next, stmt) == Some(other))
                }
            })
    }

    /// Match complete direct statements. A loop, try block or partially
    /// evaluated expression is indivisible. Never guess which of two identical
    /// statements moved when the preceding code changed.
    fn match_statement(&self, body: &Body<'_>, next: &Body<'_>, statement: TextRange) -> Option<TextRange> {
        let text = &self.old[statement];
        let count = body
            .statements
            .iter()
            .filter(|stmt| &self.old[stmt.range()] == text)
            .count();
        let mut matches = next.statements.iter().filter(|stmt| &self.new[stmt.range()] == text);
        if count == 1 {
            let found = matches.next()?.range();
            return matches.next().is_none().then_some(found);
        }
        let end = statement.end().to_usize();
        (matches.count() == count
            && self.new.get(..end) == Some(&self.old[..end])
            && next.statements.iter().any(|stmt| stmt.range() == statement))
        .then_some(statement)
    }
}

impl Replacement {
    /// The original and replacement bytecode for a frame in this unit.
    fn codes<'a>(&'a self, id: Option<FunctionId>, root: &'a Code, interns: &'a Interns) -> (&'a Code, &'a Code) {
        match id {
            Some(id) => (
                &interns.get_function(id).code,
                &self.function(id).expect("frame in replacement").code,
            ),
            None => (root, self.module.as_ref().expect("replaced module frame")),
        }
    }

    /// A frame in another source file has no replacement.
    fn function(&self, id: FunctionId) -> Option<&Function> {
        self.functions.get(id.index().checked_sub(self.first)?)
    }
}

/// Parse already compiled sources with the same AST depth protection as Monty.
fn syntax(source: &str) -> Result<ModModule, SnapshotPatchError> {
    parse_shallow(source, Mode::Module)
        .map_err(|_| SnapshotPatchError::UnmatchedStatement)?
        .try_into_module()
        .map(Parsed::into_syntax)
        .ok_or(SnapshotPatchError::UnmatchedStatement)
}

/// The direct statements of a script, function or method.
struct Body<'a> {
    statements: &'a [Stmt],
    start: usize,
    end: usize,
}

impl<'a> Body<'a> {
    /// Match by the definition's exact name token, never just by its spelling.
    fn find(module: &'a ModModule, name: Option<CodeRange>, length: usize) -> Option<Self> {
        match name {
            None => Some(Self {
                statements: &module.body,
                start: 0,
                end: length,
            }),
            Some(name) => Self::definition(&module.body, name),
        }
    }

    /// Follow lexical scopes, including class methods and nested functions.
    fn definition(statements: &'a [Stmt], name: CodeRange) -> Option<Self> {
        let statement = statements
            .iter()
            .find(|stmt| stmt.start().to_u32() <= name.start_byte && stmt.end().to_u32() >= name.end_byte)?;
        match statement {
            Stmt::FunctionDef(def) => {
                if def.name.start().to_u32() == name.start_byte && def.name.end().to_u32() == name.end_byte {
                    // A context manager wrapping the function may stay open.
                    // Its entire header remains part of the protected prefix.
                    let statements = match def.body.as_slice() {
                        [Stmt::With(scope)] | [Stmt::Expr(_), Stmt::With(scope)] => &scope.body,
                        _ => &def.body,
                    };
                    Some(Self {
                        statements,
                        start: statements.first()?.start().to_usize(),
                        end: def.end().to_usize(),
                    })
                } else {
                    Self::definition(&def.body, name)
                }
            }
            Stmt::ClassDef(class) => Self::definition(&class.body, name),
            _ => None,
        }
    }

    /// The outermost statement covering the saved instruction in this body.
    fn statement(&self, position: CodeRange) -> Option<TextRange> {
        self.statements
            .iter()
            .find(|stmt| stmt.start().to_u32() <= position.start_byte && stmt.end().to_u32() >= position.end_byte)
            .map(Ranged::range)
    }
}
