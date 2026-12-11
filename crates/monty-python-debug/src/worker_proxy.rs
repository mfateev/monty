//! The public debugger proxy. The VM and stopped snapshots live only in `monty debug-subprocess`.

use std::{
    io::{Read, Write},
    process::{Child, Command as ProcessCommand, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::Duration,
};

use monty_proto::python::{InstanceStore, exc_monty_to_py, exc_py_to_monty, monty_to_py, py_to_monty};
use monty_types::{
    CallArgs, MontyObject,
    debug_protocol::{Answer, Command, DEFAULT_TRACE_PAGE_BYTES, Event, MAX_FRAME, Response, VERSION},
    unstable,
};
use pyo3::{
    exceptions::{PyBaseException, PyMemoryError, PyRuntimeError, PyTypeError, PyValueError},
    prelude::*,
    types::{PyAny, PyDict, PyModule},
};

use crate::{PyTraceOptions, args_to_py, error_to_py, position_to_py};

#[pyclass(name = "DebugSession", module = "pydantic_monty_debug", unsendable)]
pub(super) struct WorkerDebugSession {
    child: Child,
    requests: Sender<Vec<u8>>,
    replies: Receiver<Result<Response, String>>,
    store: InstanceStore,
    inputs: Vec<Py<PyAny>>,
    started: bool,
    dead: bool,
    remaining_resumes: usize,
    last: Option<Event>,
    timeout: Duration,
    trace_enabled: bool,
}

#[pymethods]
impl WorkerDebugSession {
    #[new]
    #[pyo3(signature = (source, *, script_name="main.py", inputs=None, max_duration_secs=30.0, max_resumes=1000, max_memory=None, binary_path=None, request_timeout_secs=60.0, trace=None))]
    #[expect(
        clippy::too_many_arguments,
        reason = "Python constructor exposes independent limits and worker selection"
    )]
    fn new(
        py: Python<'_>,
        source: String,
        script_name: &str,
        inputs: Option<&Bound<'_, PyDict>>,
        max_duration_secs: f64,
        max_resumes: usize,
        max_memory: Option<usize>,
        binary_path: Option<String>,
        request_timeout_secs: f64,
        trace: Option<PyRef<'_, PyTraceOptions>>,
    ) -> PyResult<Self> {
        let trace_options = trace.map(|options| options.to_protocol());
        if !max_duration_secs.is_finite() || max_duration_secs <= 0.0 || max_duration_secs > 1_000_000_000.0 {
            return Err(PyValueError::new_err(
                "max_duration_secs must be a finite positive number no greater than 1,000,000,000",
            ));
        }
        if max_resumes == 0 {
            return Err(PyValueError::new_err("max_resumes must be positive"));
        }
        if !request_timeout_secs.is_finite() || request_timeout_secs <= 0.0 {
            return Err(PyValueError::new_err(
                "request_timeout_secs must be finite and positive",
            ));
        }
        let mut names = Vec::new();
        let mut values = Vec::new();
        if let Some(inputs) = inputs {
            for (key, value) in inputs.iter() {
                names.push(key.extract::<String>()?);
                values.push(value.unbind());
            }
        }
        let path = if let Some(path) = binary_path {
            path
        } else {
            PyModule::import(py, "pydantic_monty._binary")?
                .getattr("find_monty_binary")?
                .call0()?
                .extract::<String>()?
        };
        let mut command = ProcessCommand::new(path);
        command
            .arg("debug-subprocess")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", system_root);
        }
        let mut child = command
            .spawn()
            .map_err(|error| PyRuntimeError::new_err(format!("cannot start Monty debug worker: {error}")))?;
        let mut stdin = child.stdin.take().expect("debug worker stdin piped");
        let mut stdout = child.stdout.take().expect("debug worker stdout piped");
        let (requests, commands) = mpsc::channel::<Vec<u8>>();
        let (sender, replies) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(bytes) = commands.recv() {
                let written = stdin
                    .write_all(
                        &u32::try_from(bytes.len())
                            .expect("request was frame-capped")
                            .to_le_bytes(),
                    )
                    .and_then(|()| stdin.write_all(&bytes));
                if let Err(error) = written {
                    let _ = sender.send(Err(error.to_string()));
                    break;
                }
                let response = read_response(&mut stdout);
                let done = response.is_err();
                if sender.send(response).is_err() || done {
                    break;
                }
            }
        });
        let mut session = Self {
            child,
            requests,
            replies,
            store: InstanceStore::new(py),
            inputs: values,
            started: false,
            dead: false,
            remaining_resumes: max_resumes,
            last: None,
            timeout: Duration::from_secs_f64(request_timeout_secs),
            trace_enabled: trace_options.is_some(),
        };
        match session.rpc(&Command::Init {
            version: VERSION,
            source,
            script_name: script_name.to_owned(),
            input_names: names,
            max_duration_secs,
            max_resumes,
            max_memory,
            trace: trace_options,
        })? {
            Response::Ready => Ok(session),
            Response::CompileError(error) => Err(exc_monty_to_py(py, error)),
            _ => Err(PyRuntimeError::new_err("invalid debug worker initialization response")),
        }
    }

    fn set_breakpoint(&mut self, line: u32) -> PyResult<bool> {
        if self.started {
            return Err(PyRuntimeError::new_err("session has already started"));
        }
        match self.rpc(&Command::SetBreakpoint(line))? {
            Response::Bool(value) => Ok(value),
            _ => Err(PyRuntimeError::new_err("invalid breakpoint response")),
        }
    }

    fn start(&mut self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        if self.started {
            return Err(PyRuntimeError::new_err("session has already started"));
        }
        let inputs = self
            .inputs
            .iter()
            .map(|value| py_to_monty(value.bind(py), &self.store))
            .collect::<PyResult<Vec<_>>>()?;
        let response = self.rpc(&Command::Start(inputs))?;
        self.started = true;
        self.store_response(py, response)
    }

    fn current(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        if self.dead {
            return Err(PyRuntimeError::new_err("debug worker is no longer available"));
        }
        let event = self
            .last
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("session has not started"))?;
        event_to_py(py, event, &self.store)
    }

    #[pyo3(signature = (value=None))]
    fn resume(&mut self, py: Python<'_>, value: Option<Py<PyAny>>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        match self.last.as_ref() {
            Some(Event::Breakpoint { .. }) if value.is_some() => {
                return Err(PyTypeError::new_err("a breakpoint resumes without a value"));
            }
            Some(Event::ResolveFutures { .. }) => {
                return Err(PyTypeError::new_err("use resume_futures for pending futures"));
            }
            Some(Event::Complete(_) | Event::Error(_)) => return Err(PyRuntimeError::new_err("session is complete")),
            None => return Err(PyRuntimeError::new_err("session has not started")),
            _ => {}
        }
        let answer = match value {
            Some(value) => py_to_monty(value.bind(py), &self.store)?,
            None => MontyObject::none(),
        };
        let response = self.rpc(&Command::Resume(answer))?;
        self.remaining_resumes -= 1;
        self.store_response(py, response)
    }

    fn resume_undefined(&mut self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        if !matches!(
            self.last.as_ref(),
            Some(Event::NameLookup { .. } | Event::OsCall { .. })
        ) {
            return Err(PyTypeError::new_err(
                "resume_undefined requires a name or OS suspension",
            ));
        }
        let response = self.rpc(&Command::ResumeUndefined)?;
        self.remaining_resumes -= 1;
        self.store_response(py, response)
    }

    fn resume_error(&mut self, py: Python<'_>, error: &Bound<'_, PyBaseException>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        if !matches!(
            self.last.as_ref(),
            Some(Event::FunctionCall { .. } | Event::NameLookup { .. } | Event::OsCall { .. })
        ) {
            return Err(PyTypeError::new_err("resume_error requires a host suspension"));
        }
        let error = exc_py_to_monty(py, &PyErr::from_value(error.clone().into_any()));
        let response = self.rpc(&Command::ResumeError(error))?;
        self.remaining_resumes -= 1;
        self.store_response(py, response)
    }

    fn resume_pending(&mut self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        if !matches!(self.last.as_ref(), Some(Event::FunctionCall { .. })) {
            return Err(PyTypeError::new_err("resume_pending requires a function call"));
        }
        let response = self.rpc(&Command::ResumePending)?;
        self.remaining_resumes -= 1;
        self.store_response(py, response)
    }

    fn resume_futures(&mut self, py: Python<'_>, results: &Bound<'_, PyDict>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        if !matches!(self.last.as_ref(), Some(Event::ResolveFutures { .. })) {
            return Err(PyTypeError::new_err("resume_futures requires pending futures"));
        }
        let mut answers = Vec::with_capacity(results.len());
        for (key, value) in results.iter() {
            let answer = if value.is_instance_of::<PyBaseException>() {
                Answer::Error(exc_py_to_monty(py, &PyErr::from_value(value)))
            } else {
                Answer::Value(py_to_monty(&value, &self.store)?)
            };
            answers.push((key.extract::<u32>()?, answer));
        }
        let response = self.rpc(&Command::ResumeFutures(answers))?;
        self.remaining_resumes -= 1;
        self.store_response(py, response)
    }

    #[pyo3(signature = (*, after_seq=0, max_bytes=DEFAULT_TRACE_PAGE_BYTES))]
    fn read_trace(&mut self, py: Python<'_>, after_seq: u64, max_bytes: usize) -> PyResult<Py<PyDict>> {
        if !self.trace_enabled {
            return Err(PyRuntimeError::new_err("trace mode is not enabled"));
        }
        let response = self.rpc(&Command::ReadTrace { after_seq, max_bytes })?;
        match response {
            Response::TracePage(page) => {
                let json = PyModule::import(py, "json")?;
                let events = page
                    .events
                    .iter()
                    .map(|event| json.getattr("loads")?.call1((&event.json,)).map(Bound::unbind))
                    .collect::<PyResult<Vec<_>>>()?;
                let result = PyDict::new(py);
                result.set_item("events", events)?;
                result.set_item("last_seq", page.last_seq)?;
                result.set_item("has_more", page.has_more)?;
                Ok(result.unbind())
            }
            Response::PageTooSmall { required_bytes } => Err(PyValueError::new_err(format!(
                "PageTooSmall: requires {required_bytes} bytes"
            ))),
            Response::PageSizeMismatch => Err(PyValueError::new_err(
                "PageSizeMismatch: an unacknowledged page is pinned at another size",
            )),
            _ => Err(PyRuntimeError::new_err("invalid debug trace response")),
        }
    }

    fn ack_trace(&mut self, through_seq: u64) -> PyResult<()> {
        if !self.trace_enabled {
            return Err(PyRuntimeError::new_err("trace mode is not enabled"));
        }
        match self.rpc(&Command::AckTrace { through_seq })? {
            Response::TraceAck => Ok(()),
            _ => Err(PyRuntimeError::new_err("invalid debug trace acknowledgement")),
        }
    }
}

impl Drop for WorkerDebugSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl WorkerDebugSession {
    fn check_resume_budget(&self) -> PyResult<()> {
        if self.remaining_resumes == 0 {
            Err(PyRuntimeError::new_err("debug session resume limit exceeded"))
        } else {
            Ok(())
        }
    }

    fn rpc(&mut self, command: &Command) -> PyResult<Response> {
        if self.dead {
            return Err(PyRuntimeError::new_err("debug worker is no longer available"));
        }
        let bytes = serde_json::to_vec(&command).map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
        if bytes.len() > MAX_FRAME {
            return Err(PyValueError::new_err("debug request too large"));
        }
        if let Err(error) = self.requests.send(bytes) {
            self.dead = true;
            return Err(PyRuntimeError::new_err(format!("debug worker request failed: {error}")));
        }
        match self.replies.recv_timeout(self.timeout) {
            Ok(Ok(Response::ApiError(message))) => Err(PyRuntimeError::new_err(message)),
            Ok(Ok(response)) => Ok(response),
            Ok(Err(message)) => self.worker_failed(&message),
            Err(RecvTimeoutError::Timeout) => {
                self.dead = true;
                let _ = self.child.kill();
                let _ = self.child.wait();
                Err(PyRuntimeError::new_err("debug worker request timed out"))
            }
            Err(RecvTimeoutError::Disconnected) => self.worker_failed("debug worker disconnected"),
        }
    }

    fn worker_failed(&mut self, message: &str) -> PyResult<Response> {
        self.dead = true;
        let status = if let Ok(Some(status)) = self.child.try_wait() {
            Some(status)
        } else {
            let _ = self.child.kill();
            self.child.wait().ok()
        };
        if status.as_ref().and_then(ExitStatus::code) == Some(monty_types::OOM_EXIT_CODE) {
            Err(PyMemoryError::new_err(
                "debug worker exceeded its memory limit; session lost",
            ))
        } else {
            Err(PyRuntimeError::new_err(format!(
                "debug worker exited; session lost: {message}"
            )))
        }
    }

    fn store_response(&mut self, py: Python<'_>, response: Response) -> PyResult<Py<PyDict>> {
        let Response::Event(event) = response else {
            return Err(PyRuntimeError::new_err("invalid debug worker event"));
        };
        validate_event(&event)?;
        self.last = Some(event);
        self.current(py)
    }
}

fn read_response(input: &mut impl Read) -> Result<Response, String> {
    let mut len = [0u8; 4];
    input.read_exact(&mut len).map_err(|error| error.to_string())?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err("debug response exceeds frame limit".into());
    }
    let mut data = vec![0; len];
    input.read_exact(&mut data).map_err(|error| error.to_string())?;
    serde_json::from_slice(&data).map_err(|error| error.to_string())
}

fn validate_object(value: &MontyObject) -> PyResult<()> {
    let (graph, root) = unstable::graph_parts(value);
    unstable::MontyGraph::validate(graph.nodes())
        .and_then(|()| graph.check_root(root))
        .map_err(|error| PyRuntimeError::new_err(format!("invalid debug worker value: {error}")))
}

fn validate_args(args: &CallArgs) -> PyResult<()> {
    let (graph, positional, keywords) = unstable::call_args_parts(args);
    unstable::MontyGraph::validate(graph.nodes())
        .map_err(|error| PyRuntimeError::new_err(format!("invalid debug worker arguments: {error}")))?;
    for root in positional
        .iter()
        .chain(keywords.iter().flat_map(|(key, value)| [key, value]))
    {
        graph
            .check_root(*root)
            .map_err(|error| PyRuntimeError::new_err(format!("invalid debug worker argument: {error}")))?;
    }
    Ok(())
}

fn validate_event(event: &Event) -> PyResult<()> {
    match event {
        Event::Breakpoint { locals, globals, .. } => {
            validate_object(locals)?;
            validate_object(globals)
        }
        Event::Complete(value) => validate_object(value),
        Event::FunctionCall { args, .. } | Event::OsCall { args, .. } => validate_args(args),
        _ => Ok(()),
    }
}

fn event_to_py(py: Python<'_>, event: &Event, store: &InstanceStore) -> PyResult<Py<PyDict>> {
    let result = PyDict::new(py);
    match event {
        Event::Breakpoint {
            task_id,
            position,
            frames,
            locals,
            globals,
        } => {
            result.set_item("kind", "breakpoint")?;
            result.set_item("task_id", task_id)?;
            result.set_item("position", position_to_py(py, position)?)?;
            let frames = frames
                .iter()
                .map(|frame| {
                    let item = PyDict::new(py);
                    item.set_item("function_name", &frame.function_name)?;
                    item.set_item("position", position_to_py(py, &frame.position)?)?;
                    Ok(item)
                })
                .collect::<PyResult<Vec<_>>>()?;
            result.set_item("frames", frames)?;
            let inspection = InstanceStore::new(py);
            result.set_item("locals", monty_to_py(py, locals, &inspection)?)?;
            result.set_item("globals", monty_to_py(py, globals, &inspection)?)?;
        }
        Event::Complete(value) => {
            result.set_item("kind", "complete")?;
            result.set_item("value", monty_to_py(py, value, store)?)?;
        }
        Event::Error(error) => return error_to_py(py, error),
        Event::FunctionCall {
            function_name,
            call_id,
            position,
            args,
        }
        | Event::OsCall {
            function_name,
            call_id,
            position,
            args,
        } => {
            result.set_item(
                "kind",
                if matches!(event, Event::FunctionCall { .. }) {
                    "function_call"
                } else {
                    "os_call"
                },
            )?;
            result.set_item("function_name", function_name)?;
            result.set_item("call_id", call_id)?;
            result.set_item("position", position_to_py(py, position)?)?;
            args_to_py(py, &result, args, store)?;
        }
        Event::NameLookup {
            name,
            object_id,
            position,
        } => {
            result.set_item("kind", "name_lookup")?;
            result.set_item("name", name)?;
            result.set_item("object_id", object_id)?;
            result.set_item("position", position_to_py(py, position)?)?;
        }
        Event::ResolveFutures {
            pending_call_ids,
            position,
        } => {
            result.set_item("kind", "resolve_futures")?;
            result.set_item("pending_call_ids", pending_call_ids)?;
            result.set_item("position", position_to_py(py, position)?)?;
        }
    }
    Ok(result.unbind())
}
