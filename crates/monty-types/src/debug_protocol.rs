//! Bounded, versioned messages for the opt-in debugger subprocess.

use serde::{Deserialize, Serialize};

use crate::{CallArgs, MontyException, MontyObject, SourceRange};

pub const VERSION: u32 = 1;
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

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
    },
    SetBreakpoint(u32),
    Start(Vec<MontyObject>),
    Resume(MontyObject),
    ResumeUndefined,
    ResumeError(MontyException),
    ResumePending,
    ResumeFutures(Vec<(u32, Answer)>),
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
