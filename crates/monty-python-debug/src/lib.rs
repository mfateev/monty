//! Python binding for debugger sessions in a Monty worker subprocess.

mod worker_proxy;

use monty_proto::python::{InstanceStore, monty_to_py};
use monty_types::{CallArgs, MontyException, SourceRange, StackFrame};
use pyo3::{exceptions::PyTypeError, prelude::*, types::PyDict};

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
    m.add_class::<worker_proxy::WorkerDebugSession>()?;
    Ok(())
}
