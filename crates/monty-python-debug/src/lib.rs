//! Opt-in Python binding for in-process Monty debugger sessions.

use std::time::Duration;

use monty::{MontyRun, RunProgress};
use monty_proto::python::{InstanceStore, exc_monty_to_py, exc_py_to_monty, monty_to_py, py_to_monty};
use monty_types::{
    CallArgs, CompileOptions, ExtFunctionResult, MontyException, MontyObject, NameLookupResult, PrintWriter,
    ResourceLimits, ResourceTracker, SourceRange, StackFrame,
};
use pyo3::{
    exceptions::{PyBaseException, PyRuntimeError, PyTypeError, PyValueError},
    prelude::*,
    types::{PyAny, PyDict},
};

/// One in-process execution that can stop at source breakpoints.
#[pyclass(name = "DebugSession", module = "pydantic_monty_debug", unsendable)]
struct DebugSession {
    runner: Option<MontyRun>,
    progress: Option<RunProgress>,
    terminal_error: Option<MontyException>,
    inputs: Vec<Py<PyAny>>,
    store: InstanceStore,
    max_duration: Duration,
    remaining_resumes: usize,
}

#[pymethods]
impl DebugSession {
    /// Compile source and capture named inputs without running it.
    #[new]
    #[pyo3(signature = (source, *, script_name="main.py", inputs=None, max_duration_secs=30.0, max_resumes=1000))]
    fn new(
        py: Python<'_>,
        source: String,
        script_name: &str,
        inputs: Option<&Bound<'_, PyDict>>,
        max_duration_secs: f64,
        max_resumes: usize,
    ) -> PyResult<Self> {
        if !max_duration_secs.is_finite() || max_duration_secs <= 0.0 || max_duration_secs > 1_000_000_000.0 {
            return Err(PyValueError::new_err(
                "max_duration_secs must be a finite positive number no greater than 1,000,000,000",
            ));
        }
        if max_resumes == 0 {
            return Err(PyValueError::new_err("max_resumes must be positive"));
        }
        let mut names = Vec::new();
        let mut values = Vec::new();
        if let Some(inputs) = inputs {
            for (key, value) in inputs.iter() {
                names.push(key.extract::<String>()?);
                values.push(value.unbind());
            }
        }
        let runner = MontyRun::new(source, script_name, names, CompileOptions::default())
            .map_err(|err| exc_monty_to_py(py, err))?;
        Ok(Self {
            runner: Some(runner),
            progress: None,
            terminal_error: None,
            inputs: values,
            store: InstanceStore::new(py),
            max_duration: Duration::from_secs_f64(max_duration_secs),
            remaining_resumes: max_resumes,
        })
    }

    /// Add a one-based source line breakpoint before calling `start`.
    fn set_breakpoint(&mut self, line: u32) -> PyResult<bool> {
        let runner = self
            .runner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("session has already started"))?;
        Ok(runner.set_breakpoint(line))
    }

    /// Run until a breakpoint, host suspension, completion, or terminal error.
    fn start(&mut self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        if self.runner.is_none() {
            return Err(PyRuntimeError::new_err("session has already started"));
        }
        let inputs = self
            .inputs
            .iter()
            .map(|value| py_to_monty(value.bind(py), &self.store))
            .collect::<PyResult<Vec<_>>>()?;
        let limits = ResourceLimits {
            max_feed_duration: Some(self.max_duration),
            ..ResourceLimits::default()
        };
        let runner = self.runner.take().expect("checked above");
        let result = runner.start(inputs, ResourceTracker::new(limits), PrintWriter::Disabled);
        self.store_result(py, result)
    }

    /// Return the current event without advancing the program.
    fn current(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        if let Some(error) = &self.terminal_error {
            return error_to_py(py, error);
        }
        let progress = self
            .progress
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("session has not started"))?;
        event_to_py(py, progress, &self.store)
    }

    /// Continue a breakpoint, or answer a function, name, or OS suspension.
    #[pyo3(signature = (value=None))]
    fn resume(&mut self, py: Python<'_>, value: Option<Py<PyAny>>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        let progress = self
            .progress
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("session has not started"))?;
        if matches!(progress, RunProgress::Breakpoint(_)) && value.is_some() {
            return Err(PyTypeError::new_err("a breakpoint resumes without a value"));
        }
        if matches!(progress, RunProgress::Complete(_)) {
            return Err(PyRuntimeError::new_err("session is complete"));
        }
        if matches!(progress, RunProgress::ResolveFutures(_)) {
            return Err(PyTypeError::new_err("use resume_futures for pending futures"));
        }
        let answer = match value {
            Some(value) => py_to_monty(value.bind(py), &self.store)?,
            None => MontyObject::none(),
        };
        let progress = self.progress.take().expect("checked above");
        let result = match progress {
            RunProgress::Breakpoint(stop) => stop.resume(PrintWriter::Disabled),
            RunProgress::FunctionCall(call) => call.resume(answer, PrintWriter::Disabled),
            RunProgress::NameLookup(lookup) => lookup.resume(answer, PrintWriter::Disabled),
            RunProgress::OsCall(call) => call.resume(answer, PrintWriter::Disabled),
            RunProgress::ResolveFutures(_) | RunProgress::Complete(_) => unreachable!("checked above"),
        };
        self.remaining_resumes -= 1;
        self.store_result(py, result)
    }

    /// Resume an unresolved name as absent, or an OS call with its default no-handler result.
    fn resume_undefined(&mut self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        let progress = self
            .progress
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("session has not started"))?;
        if !matches!(progress, RunProgress::NameLookup(_) | RunProgress::OsCall(_)) {
            return Err(PyTypeError::new_err(
                "resume_undefined requires a name or OS suspension",
            ));
        }
        let progress = self.progress.take().expect("checked above");
        let result = match progress {
            RunProgress::NameLookup(lookup) => lookup.resume(NameLookupResult::Undefined, PrintWriter::Disabled),
            RunProgress::OsCall(call) => {
                let answer = call.function_call.no_handler_result();
                call.resume(answer, PrintWriter::Disabled)
            }
            _ => unreachable!("checked above"),
        };
        self.remaining_resumes -= 1;
        self.store_result(py, result)
    }

    /// Raise a host exception at a function, name, or OS suspension.
    fn resume_error(&mut self, py: Python<'_>, error: &Bound<'_, PyBaseException>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        let progress = self
            .progress
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("session has not started"))?;
        if !matches!(
            progress,
            RunProgress::FunctionCall(_) | RunProgress::NameLookup(_) | RunProgress::OsCall(_)
        ) {
            return Err(PyTypeError::new_err("resume_error requires a host suspension"));
        }
        let error = exc_py_to_monty(py, &PyErr::from_value(error.clone().into_any()));
        let progress = self.progress.take().expect("checked above");
        let result = match progress {
            RunProgress::FunctionCall(call) => call.resume(ExtFunctionResult::Error(error), PrintWriter::Disabled),
            RunProgress::NameLookup(lookup) => lookup.resume(NameLookupResult::Error(error), PrintWriter::Disabled),
            RunProgress::OsCall(call) => call.resume(ExtFunctionResult::Error(error), PrintWriter::Disabled),
            _ => unreachable!("checked above"),
        };
        self.remaining_resumes -= 1;
        self.store_result(py, result)
    }

    /// Continue a host function as a pending async future.
    fn resume_pending(&mut self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        if !matches!(self.progress, Some(RunProgress::FunctionCall(_))) {
            return Err(PyTypeError::new_err("resume_pending requires a function call"));
        }
        let Some(RunProgress::FunctionCall(call)) = self.progress.take() else {
            unreachable!("checked above")
        };
        let result = call.resume_pending(PrintWriter::Disabled);
        self.remaining_resumes -= 1;
        self.store_result(py, result)
    }

    /// Supply settled future results by call ID.
    fn resume_futures(&mut self, py: Python<'_>, results: &Bound<'_, PyDict>) -> PyResult<Py<PyDict>> {
        self.check_resume_budget()?;
        if !matches!(self.progress, Some(RunProgress::ResolveFutures(_))) {
            return Err(PyTypeError::new_err("resume_futures requires pending futures"));
        }
        let mut answers = Vec::with_capacity(results.len());
        for (key, value) in results.iter() {
            let answer = if value.is_instance_of::<PyBaseException>() {
                ExtFunctionResult::Error(exc_py_to_monty(py, &PyErr::from_value(value)))
            } else {
                ExtFunctionResult::Return(py_to_monty(&value, &self.store)?)
            };
            answers.push((key.extract::<u32>()?, answer));
        }
        let Some(RunProgress::ResolveFutures(state)) = self.progress.take() else {
            unreachable!("checked above")
        };
        let result = state.resume(answers, PrintWriter::Disabled);
        self.remaining_resumes -= 1;
        self.store_result(py, result)
    }
}

impl DebugSession {
    fn check_resume_budget(&self) -> PyResult<()> {
        if self.terminal_error.is_some() {
            Err(PyRuntimeError::new_err("session is complete"))
        } else if self.remaining_resumes == 0 {
            Err(PyRuntimeError::new_err("debug session resume limit exceeded"))
        } else {
            Ok(())
        }
    }

    fn store_progress(&mut self, py: Python<'_>, progress: RunProgress) -> PyResult<Py<PyDict>> {
        self.progress = Some(progress);
        self.terminal_error = None;
        self.current(py)
    }

    fn store_result(&mut self, py: Python<'_>, result: Result<RunProgress, MontyException>) -> PyResult<Py<PyDict>> {
        match result {
            Ok(progress) => self.store_progress(py, progress),
            Err(error) => {
                self.progress = None;
                self.terminal_error = Some(error);
                self.current(py)
            }
        }
    }
}

fn error_to_py(py: Python<'_>, error: &MontyException) -> PyResult<Py<PyDict>> {
    let event = PyDict::new(py);
    event.set_item("kind", "error")?;
    event.set_item("exception_type", error.exc_type().to_string())?;
    event.set_item("message", error.message())?;
    let frames = error
        .traceback()
        .iter()
        .map(|frame| error_frame_to_py(py, frame))
        .collect::<PyResult<Vec<_>>>()?;
    event.set_item("location", frames.last())?;
    event.set_item("frames", frames)?;
    Ok(event.unbind())
}

fn error_frame_to_py<'py>(py: Python<'py>, frame: &StackFrame) -> PyResult<Bound<'py, PyDict>> {
    let item = PyDict::new(py);
    item.set_item("filename", &frame.filename)?;
    item.set_item("function_name", frame.frame_name.as_deref().unwrap_or("<module>"))?;
    item.set_item("line", frame.start.line)?;
    item.set_item("column", frame.start.column)?;
    item.set_item("end_line", frame.end.line)?;
    item.set_item("end_column", frame.end.column)?;
    Ok(item)
}

fn event_to_py(py: Python<'_>, progress: &RunProgress, store: &InstanceStore) -> PyResult<Py<PyDict>> {
    let event = PyDict::new(py);
    match progress {
        RunProgress::Breakpoint(stop) => {
            event.set_item("kind", "breakpoint")?;
            event.set_item("task_id", stop.task_id)?;
            event.set_item("position", position_to_py(py, &stop.position)?)?;
            let frames = stop
                .frames
                .iter()
                .map(|frame| {
                    let item = PyDict::new(py);
                    item.set_item("function_name", &frame.function_name)?;
                    item.set_item("position", position_to_py(py, &frame.position)?)?;
                    Ok(item)
                })
                .collect::<PyResult<Vec<_>>>()?;
            event.set_item("frames", frames)?;
            // Use a fresh store so inspection never returns a live host object.
            let inspection_store = InstanceStore::new(py);
            event.set_item("locals", monty_to_py(py, &stop.locals, &inspection_store)?)?;
            event.set_item("globals", monty_to_py(py, &stop.globals, &inspection_store)?)?;
        }
        RunProgress::Complete(value) => {
            event.set_item("kind", "complete")?;
            event.set_item("value", monty_to_py(py, value, store)?)?;
        }
        RunProgress::FunctionCall(call) => {
            event.set_item("kind", "function_call")?;
            event.set_item("function_name", &call.function_name)?;
            event.set_item("call_id", call.call_id)?;
            event.set_item("position", position_to_py(py, &call.position)?)?;
            args_to_py(py, &event, &call.args, store)?;
        }
        RunProgress::NameLookup(lookup) => {
            event.set_item("kind", "name_lookup")?;
            event.set_item("name", &lookup.name)?;
            event.set_item("position", position_to_py(py, &lookup.position)?)?;
            event.set_item("object_id", lookup.object_id().map(|id| id.to_string()))?;
        }
        RunProgress::OsCall(call) => {
            event.set_item("kind", "os_call")?;
            event.set_item("function_name", call.function_call.name())?;
            event.set_item("call_id", call.call_id)?;
            event.set_item("position", position_to_py(py, &call.position)?)?;
            args_to_py(py, &event, &call.function_call.clone().to_args(), store)?;
        }
        RunProgress::ResolveFutures(state) => {
            event.set_item("kind", "resolve_futures")?;
            event.set_item("pending_call_ids", state.pending_call_ids())?;
            event.set_item("position", position_to_py(py, state.position())?)?;
        }
    }
    Ok(event.unbind())
}

fn position_to_py<'py>(py: Python<'py>, position: &SourceRange) -> PyResult<Bound<'py, PyDict>> {
    let item = PyDict::new(py);
    item.set_item("filename", &position.filename)?;
    item.set_item("start", position.start)?;
    item.set_item("end", position.end)?;
    Ok(item)
}

fn args_to_py(py: Python<'_>, event: &Bound<'_, PyDict>, args: &CallArgs, store: &InstanceStore) -> PyResult<()> {
    let positional = args
        .args()
        .map(|value| monty_to_py(py, &value.to_owned(), store))
        .collect::<PyResult<Vec<_>>>()?;
    let keywords = PyDict::new(py);
    for (key, value) in args.kwargs() {
        let key = key
            .as_str()
            .ok_or_else(|| PyTypeError::new_err("host call keyword is not a string"))?;
        keywords.set_item(key, monty_to_py(py, &value.to_owned(), store)?)?;
    }
    event.set_item("args", positional)?;
    event.set_item("kwargs", keywords)?;
    Ok(())
}

/// The opt-in debugger extension module.
#[pymodule(name = "_debug")]
fn debug(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<DebugSession>()?;
    Ok(())
}
