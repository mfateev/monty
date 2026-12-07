# Debugging Monty code

Debugging uses the same Rust VM as ordinary Monty execution, with source breakpoints enabled for one run.
Each debug session owns its breakpoints and suspended state in a dedicated worker subprocess.
One Python process can manage several stopped sessions.
The API has no evaluate, variable mutation, instruction stepping, or manual pause operation.

## Python

The separate `pydantic-monty-debug` extension provides [`DebugSession`](api/python/debugger.md).
Install it with matching `pydantic-monty-client` and `pydantic-monty-runtime` builds from this repository.
For a complete source build from your fork, follow [build from a fork](build-from-fork.md).
It is not part of the `pydantic-monty` metapackage.
The regular `pydantic_monty.Monty` client continues to execute code in worker processes.

Construct `DebugSession(source, inputs={...})`, call `set_breakpoint(line)` before `start()`, and inspect the returned
event dictionary.
`set_breakpoint` uses one-based lines, returns `False` for zero, and accepts a duplicate without adding another stop.
`current()` returns another copy of the current event without advancing execution.

| `event["kind"]`     | Data                                                     | Continue with                                                           |
| ------------------- | -------------------------------------------------------- | ----------------------------------------------------------------------- |
| `"breakpoint"`      | `task_id`, `position`, `frames`, `locals`, `globals`     | `session.resume()`                                                      |
| `"complete"`        | `value`                                                  | The run is finished                                                     |
| `"error"`           | `exception_type`, `message`, `location`, `frames`        | The run failed                                                          |
| `"function_call"`   | `function_name`, `args`, `kwargs`, `call_id`, `position` | `session.resume(value)` or `resume_error(error)`                        |
| `"name_lookup"`     | `name`, `object_id`, `position`                          | `session.resume(value)`, `resume_undefined()`, or `resume_error(error)` |
| `"os_call"`         | `function_name`, `args`, `kwargs`, `call_id`, `position` | `session.resume(value)`, `resume_undefined()`, or `resume_error(error)` |
| `"resolve_futures"` | `pending_call_ids`, `position`                           | `session.resume_futures({call_id: result})`                             |

`resume(None)` supplies Python `None` as a host result; `resume_undefined()` reports a missing name or an unhandled OS
operation.
`resume_pending()` turns a function call into a future; values in `resume_futures` can be results or Python exceptions.
Host calls are explicit: the application dispatches a `function_call` event to its own handler and passes the result to
`resume`; the debugger does not invoke the captured Python callable on its own.
The dictionaries in a breakpoint event are detached copies; changing them does not change the sandbox namespace.
Inspection uses read-only proxies for host-backed objects, rather than returning the original Python objects.
`position` holds a filename and UTF-8 byte offsets into the original source.
Those offsets identify the next instruction on the breakpoint line; they can start inside a statement.
`frames` runs from the module frame to the current frame.
`task_id` is stable within the run: task 0 is the main task, and spawned tasks have distinct IDs.
An unhandled sandbox error returns a terminal `error` event.
Its `location` contains the innermost Monty traceback frame, including the one-based source line and column; its
`frames` list contains the full Monty traceback.
Errors without a source traceback have `location=None`.

The default `max_duration_secs=30` bounds total interpreter execution time, excluding time spent stopped in Python.
The default `max_resumes=1000` bounds host round trips, including breakpoint resumes.
Set `max_memory` to enable the worker's allocator-backed memory cap; it is not a strict process RSS cap.
`request_timeout_secs` defaults to 60 and kills a worker that does not answer a request in time.
Sandbox `print()` output is suppressed in this debug API.
The interpreter runs in a dedicated subprocess; an abort loses that session but does not end Python.
Use each session on the thread that created it; sessions can coexist in that thread.
See the [Python debugger reference](api/python/debugger.md) for method signatures and event fields.

## Rust

Call [`MontyRun::set_breakpoint`](api/rust/monty.md#montyrun) before `start`.
The [Rust quickstart](quickstart/rust.md#debugger-breakpoints) shows how to read locals and resume.
Ordinary `run` calls ignore breakpoints.
[`RunProgress::Breakpoint`](api/rust/monty.md#runprogress) owns the stopped VM state and exposes exported copies of
locals and globals.
The breakpoint's `task_id` identifies the task that stopped.
`Breakpoint::resume` consumes the stop and returns the next breakpoint, host suspension, or result.

The VM stops before the first instruction mapped to a selected source line.
A loop can hit the same breakpoint on a later visit.
Breakpoints apply to the original script and functions called through the normal run loop.
Synchronous nested calls such as a user `__repr__` invoked by a builtin cannot return a resumable stop and skip
breakpoint checks.
