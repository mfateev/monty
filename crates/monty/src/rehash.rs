//! Converting a heap from [`HashScheme::Native`] to [`HashScheme::Stable`], the
//! work behind [`crate::dump_rehashed`].
//!
//! Dict, set and `lru_cache` entries keep the hash of their key, so switching a
//! heap's scheme means recomputing every one of them. The recomputation runs
//! each key's `py_hash` on a VM with no program and no re-entry budget: native
//! hashes work, while a key whose hash would run Python code (a user
//! `__hash__`, or a dataclass field read through a property) fails, and the
//! heap is put back exactly as it was.
//!
//! A frozenset hashes as the XOR of its entries' stored hashes, so a key holding
//! a frozenset only hashes right once that frozenset's own entries have been
//! rehashed. Rather than order the tables, passes repeat until one changes
//! nothing; nesting depth bounds the number of passes.

use std::{error::Error, fmt, mem, sync::Arc};

use monty_types::PrintWriter;

use crate::{
    bytecode::{ExecutionState, VM},
    defer_drop, defer_drop_mut,
    hash::HashScheme,
    heap::{HeapId, TrackedHeap},
    heap_data::HeapData,
    intern::Interns,
    name_map::NameMap,
    run::{Program, SessionTables},
    types::{
        dict::DictEntry,
        hash_table::{PyHashTable, TableEntry},
        key_hash::plain_hash,
        lru_cache::CacheEntry,
        set::SetEntry,
    },
    value::Value,
};

/// Why [`crate::dump_rehashed`] left a session's hashes as they were.
///
/// Rehashing never runs Python code, so a dict, set or `lru_cache` key whose
/// hash needs it (a class defining `__hash__`, or a tuple or frozen dataclass
/// holding one) cannot be converted. The session is unchanged and can still be
/// dumped with [`crate::dump`], keeping its old hashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RehashError {
    key_type: String,
}

impl RehashError {
    /// The type of the first key that could not be rehashed.
    #[must_use]
    pub fn key_type(&self) -> &str {
        &self.key_type
    }
}

impl fmt::Display for RehashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot rehash a '{}' key without running Python code", self.key_type)
    }
}

impl Error for RehashError {}

/// Switches `heap` to [`HashScheme::Stable`], recomputing every stored hash.
///
/// A no-op for a heap already on it. On failure nothing changes: the stored
/// hashes and the scheme are restored. `interns` are the ones the heap's
/// values refer to.
pub(crate) fn rehash(heap: &mut TrackedHeap, interns: &mut Interns) -> Result<(), RehashError> {
    if heap.heap.hash_scheme() == HashScheme::Stable {
        return Ok(());
    }
    let original = table_hashes(heap);
    heap.heap.set_hash_scheme(HashScheme::Stable);
    let mut tables = SessionTables {
        global_names: NameMap::new(),
        interns: mem::take(interns),
    };
    let result = converge(heap, &mut tables, &original);
    *interns = tables.interns;
    if result.is_err() {
        heap.heap.set_hash_scheme(HashScheme::Native);
        for (id, hashes) in &original {
            set_hashes(heap, *id, hashes);
        }
    }
    // Hashes cached during the passes used intermediate entry hashes, or the
    // abandoned scheme.
    clear_cached_hashes(heap);
    result
}

/// Recomputes every table's hashes until a pass changes none of them.
fn converge(
    heap: &mut TrackedHeap,
    tables: &mut SessionTables,
    original: &[(HeapId, Vec<u64>)],
) -> Result<(), RehashError> {
    let ids: Vec<HeapId> = original.iter().map(|(id, _)| *id).collect();
    // A pass settles at least one more level of frozenset nesting, and a chain
    // of nested frozensets passes through distinct tables.
    for _ in 0..=ids.len() {
        clear_cached_hashes(heap);
        let changed = recompute(heap, tables, &ids)?;
        if changed.is_empty() {
            return Ok(());
        }
        for (id, hashes) in &changed {
            set_hashes(heap, *id, hashes);
        }
    }
    unreachable!("frozenset nesting is acyclic, so rehashing settles within one pass per table")
}

/// Hashes every key of the tables at `ids` under the heap's current scheme,
/// returning the tables whose stored hashes differ.
fn recompute(
    heap: &mut TrackedHeap,
    tables: &mut SessionTables,
    ids: &[HeapId],
) -> Result<Vec<(HeapId, Vec<u64>)>, RehashError> {
    let program = Program::empty();
    let state = ExecutionState::new(Vec::new(), Arc::clone(&program.cwd));
    defer_drop_mut!(state, heap);
    heap.with(&mut (&program, tables, state), |reader, (program, tables, state)| {
        let vm = &mut VM::new(state, tables, program, reader, PrintWriter::Disabled);
        // Any nested run would be Python code; make it fail instead.
        vm.forbid_reentry();
        let mut changed = Vec::new();
        for &id in ids {
            let (stored, keys) = {
                let table = TableRef::of(vm.heap.get(id)).expect("collected as a table");
                (table.live_hashes(), table.live_keys(vm))
            };
            defer_drop!(keys, vm);
            let mut hashes = Vec::with_capacity(keys.len());
            for key in keys {
                match plain_hash(key, vm) {
                    Ok(hash) => hashes.push(hash.raw()),
                    Err(_) => {
                        return Err(RehashError {
                            key_type: key.py_type_name(vm).into_owned(),
                        });
                    }
                }
            }
            if hashes != stored {
                changed.push((id, hashes));
            }
        }
        Ok(changed)
    })
}

/// Every table on the heap with its stored hashes, in heap order.
fn table_hashes(heap: &mut TrackedHeap) -> Vec<(HeapId, Vec<u64>)> {
    let mut found = Vec::new();
    heap.heap.for_each_data_mut(|id, data| {
        if let Some(table) = TableRef::of(data) {
            found.push((id, table.live_hashes()));
        }
    });
    found
}

/// Stores `hashes` as the live entries' hashes of the table at `id`.
fn set_hashes(heap: &mut TrackedHeap, id: HeapId, hashes: &[u64]) {
    heap.heap.with_data_mut(id, |data| {
        TableMut::of(data)
            .expect("collected as a table")
            .set_live_hashes(hashes);
    });
}

/// Forgets every cached hash, which the scheme or the stored entry hashes
/// they were computed from may have outdated. Strings feed only bytes, so
/// theirs are the same under every scheme and stay.
fn clear_cached_hashes(heap: &mut TrackedHeap) {
    heap.heap.for_each_data_mut(|_, data| match data {
        HeapData::Tuple(tuple) => tuple.clear_cached_hash(),
        HeapData::NamedTuple(tuple) => tuple.clear_cached_hash(),
        HeapData::FrozenSet(set) => set.clear_cached_hash(),
        HeapData::Bytes(bytes) => bytes.clear_cached_hash(),
        HeapData::Path(path) => path.clear_cached_hash(),
        _ => {}
    });
}

/// The hash table inside a heap value, if it has one.
enum TableRef<'a> {
    Dict(&'a PyHashTable<DictEntry>),
    Set(&'a PyHashTable<SetEntry>),
    Cache(&'a PyHashTable<CacheEntry>),
}

impl<'a> TableRef<'a> {
    fn of(data: &'a HeapData) -> Option<Self> {
        Some(match data {
            HeapData::Dict(dict) => Self::Dict(dict.hash_table()),
            HeapData::Instance(instance) => Self::Dict(instance.attrs().hash_table()),
            HeapData::Class(class) => Self::Dict(class.namespace().hash_table()),
            HeapData::Module(module) => Self::Dict(module.attrs().hash_table()),
            HeapData::HostClass(host) => Self::Dict(host.attrs().hash_table()),
            HeapData::HostClassType(host) => Self::Dict(host.attrs().hash_table()),
            HeapData::Set(set) => Self::Set(set.storage().hash_table()),
            HeapData::FrozenSet(set) => Self::Set(set.storage().hash_table()),
            HeapData::LruCache(cache) => Self::Cache(cache.hash_table()),
            _ => return None,
        })
    }

    fn live_hashes(&self) -> Vec<u64> {
        match self {
            Self::Dict(table) => table.live_hashes(),
            Self::Set(table) => table.live_hashes(),
            Self::Cache(table) => table.live_hashes(),
        }
    }

    /// Owned references to the live keys, in iteration order.
    fn live_keys(&self, vm: &VM<'_>) -> Vec<Value> {
        fn keys<E: TableEntry>(table: &PyHashTable<E>, vm: &VM<'_>) -> Vec<Value> {
            table
                .live()
                .map(|entry| entry.probe_key().clone_with_heap(vm.heap))
                .collect()
        }
        match self {
            Self::Dict(table) => keys(table, vm),
            Self::Set(table) => keys(table, vm),
            Self::Cache(table) => keys(table, vm),
        }
    }
}

/// [`TableRef`] for writing.
enum TableMut<'a> {
    Dict(&'a mut PyHashTable<DictEntry>),
    Set(&'a mut PyHashTable<SetEntry>),
    Cache(&'a mut PyHashTable<CacheEntry>),
}

impl<'a> TableMut<'a> {
    fn of(data: &'a mut HeapData) -> Option<Self> {
        Some(match data {
            HeapData::Dict(dict) => Self::Dict(dict.hash_table_mut()),
            HeapData::Instance(instance) => Self::Dict(instance.dict_mut().hash_table_mut()),
            HeapData::Class(class) => Self::Dict(class.dict_mut().hash_table_mut()),
            HeapData::Module(module) => Self::Dict(module.dict_mut().hash_table_mut()),
            HeapData::HostClass(host) => Self::Dict(host.dict_mut().hash_table_mut()),
            HeapData::HostClassType(host) => Self::Dict(host.dict_mut().hash_table_mut()),
            HeapData::Set(set) => Self::Set(set.storage_entries_mut().hash_table_mut()),
            HeapData::FrozenSet(set) => Self::Set(set.storage_entries_mut().hash_table_mut()),
            HeapData::LruCache(cache) => Self::Cache(cache.hash_table_mut()),
            _ => return None,
        })
    }

    fn set_live_hashes(self, hashes: &[u64]) {
        match self {
            Self::Dict(table) => table.set_live_hashes(hashes),
            Self::Set(table) => table.set_live_hashes(hashes),
            Self::Cache(table) => table.set_live_hashes(hashes),
        }
    }
}

#[cfg(test)]
mod tests {
    use monty_types::{CompileOptions, ResourceTracker};

    use super::*;
    use crate::MontyRepl;

    /// Stands in for a dump whose stored hashes are not what this build
    /// computes: one written on a 32-bit target, or with keys an earlier build
    /// hashed with a per-process seed.
    fn store_foreign_hashes(repl: &mut MontyRepl) -> Vec<(HeapId, Vec<u64>)> {
        let (heap, _) = repl.heap_and_interns();
        heap.set_hash_scheme(HashScheme::Native);
        let mut stored = Vec::new();
        heap.for_each_data_mut(|id, data| {
            let Some(hashes) = TableRef::of(data).map(|table| table.live_hashes()) else {
                return;
            };
            let foreign: Vec<u64> = hashes
                .iter()
                .map(|hash| hash.rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15)
                .collect();
            TableMut::of(data).unwrap().set_live_hashes(&foreign);
            stored.push((id, foreign));
        });
        stored
    }

    fn repl_with(code: &str) -> MontyRepl {
        let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
        repl.feed_run(code, vec![], PrintWriter::Disabled).unwrap();
        repl
    }

    #[test]
    fn rehash_recomputes_nested_and_cached_hashes() {
        let mut repl = repl_with(
            "import functools
keys = {frozenset({frozenset({1, 2}), 3}): 'nested', (1, frozenset({4})): 'tuple', range(3): 'range',
        b'k': 'bytes', 2**100: 'big', list[int]: 'alias'}
members = {frozenset({frozenset({5})})}

@functools.lru_cache
def ident(x):
    return x

ident((1, 2))
ident(frozenset({6}))",
        );
        store_foreign_hashes(&mut repl);
        repl.rehash().unwrap();
        assert_eq!(repl.heap_and_interns().0.hash_scheme(), HashScheme::Stable);
        repl.feed_run(
            "assert keys[frozenset({3, frozenset({2, 1})})] == 'nested'
assert keys[(1, frozenset({4}))] == 'tuple' and keys[range(0, 3)] == 'range'
assert keys[b'k'] == 'bytes' and keys[2**100] == 'big' and keys[list[int]] == 'alias'
assert frozenset({frozenset({5})}) in members
ident((1, 2))
ident(frozenset({6}))
assert ident.cache_info().hits == 2",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    }

    #[test]
    fn failed_rehash_leaves_the_heap_unchanged() {
        let mut repl = repl_with(
            "class K:
    def __hash__(self):
        return 7

by_k = {'a': 1, (2, K()): 2}",
        );
        let stored = store_foreign_hashes(&mut repl);
        let err = repl.rehash().unwrap_err();
        assert_eq!(err.key_type(), "tuple");
        let (heap, _) = repl.heap_and_interns();
        assert_eq!(heap.hash_scheme(), HashScheme::Native);
        let mut after = Vec::new();
        heap.for_each_data_mut(|id, data| {
            if let Some(table) = TableRef::of(data) {
                after.push((id, table.live_hashes()));
            }
        });
        assert_eq!(after, stored);
    }
}
