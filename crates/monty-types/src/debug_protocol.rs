//! Bounded, versioned messages for the opt-in debugger subprocess.

use serde::{Deserialize, Serialize};

use crate::{CallArgs, MontyException, MontyObject, SourceRange};

pub const VERSION: u32 = 2;
pub const MAX_FRAME: usize = 16 * 1024 * 1024;
pub const DEFAULT_TRACE_PAGE_BYTES: usize = 1024 * 1024;
pub const MAX_TRACE_PAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_TRACE_EVENT_BYTES: usize = 512 * 1024;

/// Debugger-only collection limits. None of these affect sandbox resource limits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceOptions {
    pub statements: bool,
    pub changes: bool,
    pub branches: bool,
    pub max_events: usize,
    pub max_bytes: usize,
    pub max_value_bytes: usize,
    pub max_event_bytes: usize,
}

impl TraceOptions {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_events == 0 || self.max_bytes < 512 || self.max_value_bytes == 0 || self.max_event_bytes < 512 {
            return Err(
                "trace budgets must reserve space for a terminal marker (at least 512 bytes per trace and event)",
            );
        }
        if self.max_event_bytes > MAX_TRACE_EVENT_BYTES {
            return Err("max_event_bytes exceeds the debugger protocol limit");
        }
        Ok(())
    }
}

/// One immutable JSON observation. Keeping the encoded body here avoids adding
/// a JSON dependency to `monty-types` or the ordinary production worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    pub seq: u64,
    pub json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TracePage {
    pub events: Vec<TraceEvent>,
    pub last_seq: u64,
    pub has_more: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Command {
    Init {
        version: u32,
        source: String,
        script_name: String,
        input_names: Vec<String>,
        max_duration_secs: f64,
        max_resumes: usize,
        max_memory: Option<usize>,
        trace: Option<TraceOptions>,
    },
    SetBreakpoint(u32),
    Start(Vec<MontyObject>),
    Resume(MontyObject),
    ResumeUndefined,
    ResumeError(MontyException),
    ResumePending,
    ResumeFutures(Vec<(u32, Answer)>),
    ReadTrace {
        after_seq: u64,
        max_bytes: usize,
    },
    AckTrace {
        through_seq: u64,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Answer {
    Value(MontyObject),
    Error(MontyException),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Ready,
    Bool(bool),
    Event(Event),
    CompileError(MontyException),
    ApiError(String),
    TracePage(TracePage),
    TraceAck,
    PageTooSmall { required_bytes: usize },
    PageSizeMismatch,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Frame {
    pub function_name: String,
    pub position: SourceRange,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Event {
    Breakpoint {
        task_id: u32,
        position: SourceRange,
        frames: Vec<Frame>,
        locals: MontyObject,
        globals: MontyObject,
    },
    Complete(MontyObject),
    Error(MontyException),
    FunctionCall {
        function_name: String,
        call_id: u32,
        position: SourceRange,
        args: CallArgs,
    },
    NameLookup {
        name: String,
        object_id: Option<String>,
        position: SourceRange,
    },
    OsCall {
        function_name: String,
        call_id: u32,
        position: SourceRange,
        args: CallArgs,
    },
    ResolveFutures {
        pending_call_ids: Vec<u32>,
        position: SourceRange,
    },
}
