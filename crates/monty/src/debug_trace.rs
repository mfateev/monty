//! Debugger-only, bounded observation buffer. It is never linked into the
//! ordinary runtime build and is deliberately absent from VM snapshots.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
};

use monty_types::{
    SourceRange,
    debug_protocol::{MAX_TRACE_PAGE_BYTES, Response, TraceEvent, TraceOptions, TracePage},
};
use serde_json::{Map, Value, json};

use crate::{
    heap::{HeapData, HeapId, HeapReader},
    intern::Interns,
    value::Value as VmValue,
};

thread_local! {
    static ACTIVE: RefCell<Option<TraceHandle>> = const { RefCell::new(None) };
}

/// A single debugger run's trace state. Clone is cheap; all clones share the
/// same buffer, which stays alive between host suspensions.
#[derive(Clone)]
pub struct TraceHandle(Rc<RefCell<TraceCollector>>);

#[derive(Clone)]
struct Context {
    position: SourceRange,
    task_id: u32,
    frame_id: u64,
}

struct PinnedPage {
    after_seq: u64,
    max_bytes: usize,
    last_seq: u64,
    has_more: bool,
}

struct TraceCollector {
    options: TraceOptions,
    events: VecDeque<TraceEvent>,
    next_seq: u64,
    acked_seq: u64,
    total_events: usize,
    total_bytes: usize,
    stopped: bool,
    pinned: Option<PinnedPage>,
    object_ids: HashMap<HeapId, u64>,
    next_object_id: u64,
    next_frame_id: u64,
    context: Option<Context>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    BadPageSize,
    CursorExpired,
    CursorAhead,
    PagePending,
    PageSizeMismatch,
    PageTooSmall(usize),
}

impl TraceHandle {
    #[must_use]
    pub fn new(options: TraceOptions) -> Self {
        Self(Rc::new(RefCell::new(TraceCollector {
            options,
            events: VecDeque::new(),
            next_seq: 1,
            acked_seq: 0,
            total_events: 0,
            total_bytes: 0,
            stopped: false,
            pinned: None,
            object_ids: HashMap::new(),
            next_object_id: 1,
            next_frame_id: 1,
            context: None,
        })))
    }

    /// Installs this run's collector on the worker thread for one VM turn.
    /// The guard restores the previous collector even if execution unwinds.
    pub fn activate<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<TraceHandle>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.with(|slot| {
                    slot.replace(self.0.take());
                });
            }
        }
        let previous = ACTIVE.with(|slot| slot.replace(Some(self.clone())));
        let _restore = Restore(previous);
        f()
    }

    pub fn record(&self, kind: &str, fields: Map<String, Value>) {
        self.0.borrow_mut().record(kind, fields);
    }

    pub fn record_output(&self, stream: &str, text: &str) {
        if self.0.borrow().stopped {
            return;
        }
        // A single print fragment can be arbitrarily large. Split on UTF-8
        // boundaries before event sizing, keeping writer order intact.
        let chunk = self
            .0
            .borrow()
            .options
            .max_event_bytes
            .saturating_div(8)
            .clamp(1, 32 * 1024);
        let mut start = 0;
        while start < text.len() {
            let mut end = (start + chunk).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let mut fields = Map::new();
            fields.insert("stream".into(), json!(stream));
            fields.insert("text".into(), json!(&text[start..end]));
            self.record("output_chunk", fields);
            start = end;
        }
    }

    pub fn read_page(&self, after_seq: u64, max_bytes: usize) -> Result<TracePage, ReadError> {
        self.0.borrow_mut().read_page(after_seq, max_bytes)
    }

    pub fn ack(&self, through_seq: u64) -> Result<(), &'static str> {
        self.0.borrow_mut().ack(through_seq)
    }
}

pub(crate) fn with_active<R>(f: impl FnOnce(&TraceHandle) -> R) -> Option<R> {
    ACTIVE.with(|slot| slot.borrow().as_ref().map(f))
}

pub(crate) fn is_collecting() -> bool {
    with_active(|handle| !handle.0.borrow().stopped).unwrap_or(false)
}

pub(crate) fn max_event_bytes() -> usize {
    with_active(|handle| handle.0.borrow().options.max_event_bytes).unwrap_or(0)
}

/// Called only from feature-gated heap allocation paths. The allocator's slot
/// may be reused, so each allocation overwrites its old opaque trace identity.
pub(crate) fn on_allocate(id: HeapId) {
    with_active(|handle| {
        let mut collector = handle.0.borrow_mut();
        if !collector.stopped {
            // Only observed slots are tracked. A reused slot loses its old ID;
            // the next observation assigns a fresh one.
            collector.object_ids.remove(&id);
        }
    });
}

pub(crate) fn next_frame_id() -> u64 {
    with_active(|handle| handle.0.borrow_mut().next_frame_id()).unwrap_or(0)
}

pub(crate) fn set_context(position: SourceRange, task_id: u32, frame_id: u64) {
    with_active(|handle| {
        handle.0.borrow_mut().context = Some(Context {
            position,
            task_id,
            frame_id,
        });
    });
}

pub(crate) fn record(kind: &str, fields: Map<String, Value>) {
    with_active(|handle| handle.record(kind, fields));
}

pub(crate) fn object_id(id: HeapId) -> Option<u64> {
    with_active(|handle| handle.0.borrow_mut().object_id(id)).flatten()
}

/// Copies a value without invoking Python code, descriptors, or `__repr__`.
/// The encoder limits its traversal before constructing an unbounded graph.
pub(crate) fn snapshot_value(value: &VmValue, heap: &HeapReader<'_>, interns: &Interns) -> Value {
    let Some(limit) = with_active(|handle| {
        let collector = handle.0.borrow();
        (!collector.stopped).then_some(collector.options.max_value_bytes)
    })
    .flatten() else {
        return json!({"kind": "unavailable", "reason": "trace_inactive"});
    };
    let mut encoder = ValueEncoder {
        heap,
        interns,
        seen: HashSet::new(),
        remaining: limit,
        exceeded: false,
    };
    let result = encoder.encode(value, 0);
    if encoder.exceeded || serde_json::to_vec(&result).is_ok_and(|encoded| encoded.len() > limit) {
        json!({"kind": "unavailable", "reason": "value_limit", "type": value_type(value, heap), "estimated_bytes": limit.saturating_add(1)})
    } else {
        result
    }
}

pub(crate) fn record_object_change(id: HeapId, heap: &HeapReader<'_>, interns: &Interns, operation: &str) {
    if !is_collecting() {
        return;
    }
    let mut fields = Map::new();
    fields.insert("object_id".into(), json!(format!("o{}", object_id(id).unwrap_or(0))));
    fields.insert("operation".into(), json!(operation));
    fields.insert("after".into(), snapshot_value(&VmValue::Ref(id), heap, interns));
    record("object_change", fields);
}

pub(crate) fn record_gap(reason: &str, id: Option<HeapId>) {
    if !is_collecting() {
        return;
    }
    let mut fields = Map::new();
    fields.insert("reason".into(), json!(reason));
    if let Some(id) = id {
        fields.insert("object_id".into(), json!(format!("o{}", object_id(id).unwrap_or(0))));
    }
    record("trace_gap", fields);
}

struct ValueEncoder<'a, 'h> {
    heap: &'a HeapReader<'h>,
    interns: &'a Interns,
    seen: HashSet<HeapId>,
    remaining: usize,
    exceeded: bool,
}

impl ValueEncoder<'_, '_> {
    fn encode(&mut self, value: &VmValue, depth: usize) -> Value {
        if self.remaining < 32 || depth > 64 {
            self.exceeded = true;
            return Value::Null;
        }
        self.remaining = self.remaining.saturating_sub(32);
        match value {
            VmValue::Undefined => json!({"kind": "missing"}),
            VmValue::None => json!({"kind": "scalar", "type": "NoneType", "value": null}),
            VmValue::Bool(b) => json!({"kind": "scalar", "type": "bool", "value": b}),
            VmValue::Int(n) => json!({"kind": "scalar", "type": "int", "value": n}),
            VmValue::Float(n) if n.is_finite() => json!({"kind": "scalar", "type": "float", "value": n}),
            VmValue::Float(n) => {
                json!({"kind": "scalar", "type": "float", "value": if n.is_nan() { "nan" } else if n.is_sign_positive() { "inf" } else { "-inf" }})
            }
            VmValue::InternString(id) => self.text(self.interns.get_str(*id)),
            VmValue::InlineString(text) => self.text(text.as_str()),
            VmValue::InternBytes(id) => self.bytes(self.interns.get_bytes(*id)),
            VmValue::InternLongInt(id) => self.text_number(&self.interns.get_long_int(*id).to_string()),
            VmValue::Ref(id) => self.reference(*id, depth),
            VmValue::Ellipsis => json!({"kind": "scalar", "type": "ellipsis", "value": "Ellipsis"}),
            VmValue::NotImplemented => {
                json!({"kind": "scalar", "type": "NotImplementedType", "value": "NotImplemented"})
            }
            _ => json!({"kind": "unavailable", "reason": "unsupported_type", "type": value_type(value, self.heap)}),
        }
    }

    fn text(&mut self, value: &str) -> Value {
        if value.len() > self.remaining {
            self.exceeded = true;
            Value::Null
        } else {
            self.remaining -= value.len();
            json!({"kind": "scalar", "type": "str", "value": value})
        }
    }

    fn bytes(&mut self, value: &[u8]) -> Value {
        if value.len().saturating_mul(2) > self.remaining {
            self.exceeded = true;
            Value::Null
        } else {
            self.remaining -= value.len() * 2;
            let mut hex = String::with_capacity(value.len() * 2);
            for byte in value {
                use std::fmt::Write as _;
                let _ = write!(hex, "{byte:02x}");
            }
            json!({"kind": "scalar", "type": "bytes", "encoding": "hex", "value": hex})
        }
    }

    fn text_number(&mut self, value: &str) -> Value {
        if value.len() > self.remaining {
            self.exceeded = true;
            Value::Null
        } else {
            self.remaining -= value.len();
            json!({"kind": "scalar", "type": "int", "encoding": "decimal", "value": value})
        }
    }

    fn reference(&mut self, id: HeapId, depth: usize) -> Value {
        let opaque = format!("o{}", object_id(id).unwrap_or(0));
        if !self.seen.insert(id) {
            return json!({"kind": "ref", "object_id": opaque});
        }
        let data = self.heap.get(id);
        match data {
            HeapData::Str(s) => self.text(s.as_str()),
            HeapData::Bytes(b) => self.bytes(b.as_slice()),
            HeapData::LongInt(n) => self.text_number(&n.to_string()),
            HeapData::List(list) => {
                let mut items = Vec::new();
                for index in 0..list.len() {
                    if self.remaining < 32 {
                        self.exceeded = true;
                        break;
                    }
                    items.push(list.items().map_item(index, |item| self.encode(item, depth + 1)));
                }
                json!({"kind": "object", "object_id": opaque, "type": "list", "items": items})
            }
            HeapData::Tuple(tuple) => {
                let mut items = Vec::new();
                for item in tuple.as_slice() {
                    if self.remaining < 32 {
                        self.exceeded = true;
                        break;
                    }
                    items.push(self.encode(item, depth + 1));
                }
                json!({"kind": "object", "object_id": opaque, "type": "tuple", "items": items})
            }
            HeapData::Dict(dict) => {
                let mut entries = Vec::new();
                for (key, value) in dict {
                    if self.remaining < 64 {
                        self.exceeded = true;
                        break;
                    }
                    entries.push(json!([self.encode(key, depth + 1), self.encode(value, depth + 1)]));
                }
                json!({"kind": "object", "object_id": opaque, "type": "dict", "entries": entries})
            }
            HeapData::Set(set) => {
                let mut items = Vec::new();
                for item in set.iter() {
                    if self.remaining < 32 {
                        self.exceeded = true;
                        break;
                    }
                    items.push(self.encode(item, depth + 1));
                }
                json!({"kind": "object", "object_id": opaque, "type": "set", "items": items})
            }
            HeapData::Instance(instance) => {
                let mut attrs = Vec::new();
                for (key, value) in instance.attrs() {
                    if self.remaining < 64 {
                        self.exceeded = true;
                        break;
                    }
                    attrs.push(json!([self.encode(key, depth + 1), self.encode(value, depth + 1)]));
                }
                json!({"kind": "object", "object_id": opaque, "type": "instance", "attrs": attrs})
            }
            HeapData::Class(class) => {
                let mut attrs = Vec::new();
                for (key, value) in class.namespace() {
                    if self.remaining < 64 {
                        self.exceeded = true;
                        break;
                    }
                    attrs.push(json!([self.encode(key, depth + 1), self.encode(value, depth + 1)]));
                }
                json!({"kind": "object", "object_id": opaque, "type": "class", "attrs": attrs})
            }
            HeapData::HostClass(_) | HeapData::HostClassType(_) => {
                json!({"kind": "unavailable", "reason": "host_backed", "type": "host_object"})
            }
            _ => {
                json!({"kind": "unavailable", "reason": "unsupported_type", "type": value_type(&VmValue::Ref(id), self.heap)})
            }
        }
    }
}

fn value_type(value: &VmValue, heap: &HeapReader<'_>) -> &'static str {
    match value {
        VmValue::Undefined => "missing",
        VmValue::None => "NoneType",
        VmValue::Bool(_) => "bool",
        VmValue::Int(_) | VmValue::InternLongInt(_) => "int",
        VmValue::Float(_) => "float",
        VmValue::InternString(_) | VmValue::InlineString(_) => "str",
        VmValue::InternBytes(_) => "bytes",
        VmValue::Ref(id) => match heap.get(*id) {
            HeapData::List(_) => "list",
            HeapData::Dict(_) => "dict",
            HeapData::Set(_) => "set",
            HeapData::Class(_) => "class",
            HeapData::Tuple(_) => "tuple",
            HeapData::Instance(_) => "instance",
            HeapData::Str(_) => "str",
            HeapData::Bytes(_) => "bytes",
            HeapData::LongInt(_) => "int",
            _ => "object",
        },
        _ => "object",
    }
}

impl TraceCollector {
    fn allocate_id(&mut self, id: HeapId) {
        let next = self.next_object_id;
        self.next_object_id = next.saturating_add(1);
        self.object_ids.insert(id, next);
    }

    fn object_id(&mut self, id: HeapId) -> Option<u64> {
        if self.stopped {
            return None;
        }
        if let Some(id) = self.object_ids.get(&id) {
            Some(*id)
        } else {
            // HashMap storage is outside the serialized event budget. Cap it
            // separately so a discarded oversized value cannot grow it without
            // bound across many otherwise small events.
            if self.object_ids.len() >= self.options.max_bytes / 64 {
                self.finish_with("trace_truncated", "object_identity_budget");
                return None;
            }
            self.allocate_id(id);
            Some(self.object_ids[&id])
        }
    }

    fn next_frame_id(&mut self) -> u64 {
        let id = self.next_frame_id;
        self.next_frame_id = id.saturating_add(1);
        id
    }

    fn record(&mut self, kind: &str, mut fields: Map<String, Value>) {
        if self.stopped {
            return;
        }
        if (matches!(kind, "statement_before" | "statement_after") && !self.options.statements)
            || (matches!(kind, "binding_change" | "object_change" | "trace_gap") && !self.options.changes)
            || (kind == "branch" && !self.options.branches)
        {
            return;
        }
        fields.insert("seq".into(), json!(self.next_seq));
        fields.insert("kind".into(), json!(kind));
        if let Some(context) = &self.context {
            fields.entry("position").or_insert_with(|| json!(context.position));
            fields.entry("task_id").or_insert_with(|| json!(context.task_id));
            fields.entry("frame_id").or_insert_with(|| json!(context.frame_id));
        }
        let mut event = Value::Object(fields);
        let cap = self.options.max_event_bytes;
        if encoded_value_len(&event, self.next_seq) > cap
            && let Some(map) = event.as_object_mut()
        {
            for key in [
                "before",
                "after",
                "value",
                "result",
                "args",
                "kwargs",
                "arguments",
                "error",
                "snapshot",
                "outcome",
                "wire_args",
                "text",
            ] {
                if let Some(field) = map.get_mut(key) {
                    *field = json!({"kind": "unavailable", "reason": "event_limit"});
                }
            }
        }
        if encoded_value_len(&event, self.next_seq) > cap {
            self.finish_with("trace_error", "event_metadata_limit");
            return;
        }
        let encoded = serde_json::to_string(&event).expect("JSON trace event serializes");
        let event = TraceEvent {
            seq: self.next_seq,
            json: encoded,
        };
        let bytes = serde_json::to_vec(&event).map_or(usize::MAX, |data| data.len());
        // Reserve one event and a small marker budget so truncation is visible.
        if self.total_events >= self.options.max_events.saturating_sub(1)
            || self.total_bytes.saturating_add(bytes).saturating_add(256) > self.options.max_bytes
        {
            self.finish_with("trace_truncated", "trace_budget");
            return;
        }
        self.push(event, bytes);
    }

    fn finish_with(&mut self, kind: &str, reason: &str) {
        if self.stopped {
            return;
        }
        let body = json!({
            "seq": self.next_seq,
            "kind": kind,
            "reason": reason,
            "last_complete_seq": self.next_seq.saturating_sub(1),
        });
        let event = TraceEvent {
            seq: self.next_seq,
            json: serde_json::to_string(&body).expect("JSON trace marker serializes"),
        };
        let bytes = serde_json::to_vec(&event).map_or(0, |data| data.len());
        self.push(event, bytes);
        self.stopped = true;
        self.object_ids = HashMap::new();
    }

    fn push(&mut self, event: TraceEvent, bytes: usize) {
        self.next_seq = self.next_seq.saturating_add(1);
        self.total_events = self.total_events.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.events.push_back(event);
    }

    fn read_page(&mut self, after_seq: u64, max_bytes: usize) -> Result<TracePage, ReadError> {
        if max_bytes == 0 || max_bytes > MAX_TRACE_PAGE_BYTES {
            return Err(ReadError::BadPageSize);
        }
        if after_seq < self.acked_seq {
            return Err(ReadError::CursorExpired);
        }
        if after_seq >= self.next_seq {
            return Err(ReadError::CursorAhead);
        }
        if let Some(pinned) = &self.pinned {
            if after_seq != pinned.after_seq {
                return Err(ReadError::PagePending);
            }
            if max_bytes != pinned.max_bytes {
                return Err(ReadError::PageSizeMismatch);
            }
            return Ok(TracePage {
                events: self
                    .events
                    .iter()
                    .filter(|event| event.seq > after_seq && event.seq <= pinned.last_seq)
                    .cloned()
                    .collect(),
                last_seq: pinned.last_seq,
                has_more: pinned.has_more,
            });
        }
        let mut page = TracePage {
            events: Vec::new(),
            last_seq: after_seq,
            has_more: false,
        };
        let mut encoded_len = encoded_page_len(&page);
        for event in self.events.iter().filter(|event| event.seq > after_seq) {
            let event_len = serde_json::to_vec(event).map_or(usize::MAX, |data| data.len());
            let candidate_len = encoded_len
                .saturating_add(event_len)
                .saturating_add(usize::from(!page.events.is_empty()))
                .saturating_add(decimal_digits(event.seq))
                .saturating_sub(decimal_digits(page.last_seq));
            if candidate_len > max_bytes {
                if page.events.is_empty() {
                    return Err(ReadError::PageTooSmall(candidate_len));
                }
                page.has_more = true;
                break;
            }
            page.events.push(event.clone());
            page.last_seq = event.seq;
            encoded_len = candidate_len;
        }
        if page.events.is_empty() && encoded_len > max_bytes {
            return Err(ReadError::PageTooSmall(encoded_len));
        }
        if !page.events.is_empty() {
            self.pinned = Some(PinnedPage {
                after_seq,
                max_bytes,
                last_seq: page.last_seq,
                has_more: page.has_more,
            });
        }
        Ok(page)
    }

    fn ack(&mut self, through_seq: u64) -> Result<(), &'static str> {
        if through_seq <= self.acked_seq {
            return Ok(());
        }
        let Some(pinned) = &self.pinned else {
            return Err("no trace page is pending acknowledgement");
        };
        if through_seq > pinned.last_seq {
            return Err("ack_trace cannot acknowledge beyond the returned page");
        }
        while self.events.front().is_some_and(|event| event.seq <= through_seq) {
            self.events.pop_front();
        }
        self.acked_seq = through_seq;
        if through_seq == pinned.last_seq {
            self.pinned = None;
        } else if let Some(pinned) = &mut self.pinned {
            pinned.after_seq = through_seq;
        }
        Ok(())
    }
}

fn decimal_digits(mut value: u64) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

fn encoded_page_len(page: &TracePage) -> usize {
    serde_json::to_vec(&Response::TracePage(page.clone())).map_or(usize::MAX, |data| data.len())
}

fn encoded_single_event_len(event: &TraceEvent) -> usize {
    let page = TracePage {
        events: vec![event.clone()],
        last_seq: event.seq,
        has_more: false,
    };
    encoded_page_len(&page)
}

fn encoded_value_len(value: &Value, seq: u64) -> usize {
    let event = TraceEvent {
        seq,
        json: serde_json::to_string(value).expect("JSON trace event serializes"),
    };
    encoded_single_event_len(&event)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> TraceOptions {
        TraceOptions {
            statements: true,
            changes: true,
            branches: true,
            max_events: 1000,
            max_bytes: 1_000_000,
            max_value_bytes: 1024,
            max_event_bytes: 4096,
        }
    }

    #[test]
    fn pages_pin_retry_and_allow_partial_ack() {
        let trace = TraceHandle::new(options());
        for index in 0..40 {
            let mut fields = Map::new();
            fields.insert("value".into(), json!(format!("{index:04}-{}", "x".repeat(100))));
            trace.record("sample", fields);
        }
        let first = trace.read_page(0, 1024).unwrap();
        assert!(!first.events.is_empty());
        assert!(first.has_more);
        assert!(encoded_page_len(&first) <= 1024);
        assert_eq!(trace.read_page(0, 1024).unwrap().events[0].json, first.events[0].json);
        assert!(matches!(trace.read_page(0, 2048), Err(ReadError::PageSizeMismatch)));
        assert_eq!(trace.ack(first.events[0].seq), Ok(()));
        let remainder = trace.read_page(first.events[0].seq, 1024).unwrap();
        assert_eq!(remainder.events.len(), first.events.len() - 1);
        trace.ack(remainder.last_seq).unwrap();
        let mut cursor = remainder.last_seq;
        while cursor < 40 {
            let page = trace.read_page(cursor, 1024).unwrap();
            assert!(encoded_page_len(&page) <= 1024);
            assert!(page.last_seq > cursor);
            cursor = page.last_seq;
            trace.ack(cursor).unwrap();
        }
        assert_eq!(trace.read_page(40, 1024).unwrap().events.len(), 0);
    }

    #[test]
    fn small_page_does_not_pin_or_consume_event() {
        let trace = TraceHandle::new(options());
        let mut fields = Map::new();
        fields.insert("value".into(), json!("x".repeat(500)));
        trace.record("sample", fields);
        let Err(ReadError::PageTooSmall(required)) = trace.read_page(0, 100) else {
            panic!("expected PageTooSmall")
        };
        let page = trace.read_page(0, required).unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(encoded_page_len(&page), required);
    }

    #[test]
    fn terminal_marker_uses_reserved_event() {
        let mut limits = options();
        limits.max_events = 2;
        let trace = TraceHandle::new(limits);
        for _ in 0..4 {
            trace.record("sample", Map::new());
        }
        let page = trace.read_page(0, 1024).unwrap();
        let kinds = page
            .events
            .iter()
            .map(|e| {
                serde_json::from_str::<Value>(&e.json).unwrap()["kind"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(kinds, ["sample", "trace_truncated"]);
    }

    #[test]
    fn pinned_page_excludes_later_events() {
        let trace = TraceHandle::new(options());
        trace.record("first", Map::new());
        let first = trace.read_page(0, 1024).unwrap();
        trace.record("second", Map::new());
        let retry = trace.read_page(0, 1024).unwrap();
        assert_eq!(retry.events.len(), 1);
        assert_eq!(retry.events[0].json, first.events[0].json);
        assert!(!retry.has_more);
        trace.ack(first.last_seq).unwrap();
        let next = trace.read_page(first.last_seq, 1024).unwrap();
        assert_eq!(next.events.len(), 1);
        assert_eq!(next.events[0].seq, first.last_seq + 1);
    }

    #[test]
    fn reused_heap_slot_gets_new_identity() {
        let trace = TraceHandle::new(options());
        let id = HeapId::from_index(17);
        trace.activate(|| {
            on_allocate(id);
            assert!(trace.0.borrow().object_ids.is_empty());
            assert_eq!(object_id(id), Some(1));
            on_allocate(id);
            assert_eq!(object_id(id), Some(2));
        });
    }

    #[test]
    fn observed_identity_map_obeys_trace_budget() {
        let mut limits = options();
        limits.max_bytes = 512;
        let trace = TraceHandle::new(limits);
        trace.activate(|| {
            for index in 0..9 {
                let _ = object_id(HeapId::from_index(index));
            }
        });
        let page = trace.read_page(0, 1024).unwrap();
        let marker: Value = serde_json::from_str(&page.events[0].json).unwrap();
        assert_eq!(marker["kind"], "trace_truncated");
        assert_eq!(marker["reason"], "object_identity_budget");
        assert!(trace.0.borrow().object_ids.is_empty());
    }

    #[test]
    fn event_limit_replaces_value_and_keeps_later_events() {
        let mut limits = options();
        limits.max_event_bytes = 512;
        let trace = TraceHandle::new(limits);
        let mut fields = Map::new();
        fields.insert("after".into(), json!("x".repeat(1500)));
        trace.record("binding_change", fields);
        trace.record("later", Map::new());
        let page = trace.read_page(0, 2048).unwrap();
        let first: Value = serde_json::from_str(&page.events[0].json).unwrap();
        assert_eq!(first["after"]["reason"], "event_limit");
        assert_eq!(page.events[1].seq, 2);
    }

    #[test]
    fn trace_larger_than_protocol_frame_drains_in_pages() {
        let mut limits = options();
        limits.max_events = 25_000;
        limits.max_bytes = 25_000_000;
        limits.max_event_bytes = 2048;
        let trace = TraceHandle::new(limits);
        let payload = "x".repeat(1000);
        for _ in 0..18_000 {
            let mut fields = Map::new();
            fields.insert("data".into(), json!(&payload));
            trace.record("sample", fields);
        }
        let mut cursor = 0;
        let mut total = 0;
        let mut pages = 0;
        loop {
            let page = trace.read_page(cursor, 1_048_576).unwrap();
            if page.events.is_empty() {
                break;
            }
            total += encoded_page_len(&page);
            pages += 1;
            assert!(encoded_page_len(&page) <= 1_048_576);
            cursor = page.last_seq;
            trace.ack(cursor).unwrap();
        }
        assert_eq!(cursor, 18_000);
        assert!(total > 16 * 1024 * 1024);
        assert!(pages > 16);
    }
}
