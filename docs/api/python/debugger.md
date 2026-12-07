# Python debugger API

Install matching debugger, client, and runtime packages from a Monty checkout, then import `DebugSession` from
`pydantic_monty_debug`.
For a custom build of the client, worker, and debugger from a fork, see [build from a fork](../../build-from-fork.md).
The package includes a typed stub for editors and agents.
See [debugging](../../debugging.md) for the execution model and limits.

## `DebugSession`

`DebugSession(source: str, *, script_name: str = 'main.py', inputs: dict[str, Any] | None = None, max_duration_secs: float = 30.0, max_resumes: int = 1000, max_memory: int | None = None, binary_path: str | None = None, request_timeout_secs: float = 60.0)` compiles one script in a worker without running it.
`inputs` supplies named Python values and callables.
The duration counts interpreter execution across the run, excluding time suspended in Python; it must be positive and
no greater than 1,000,000,000 seconds.
`max_resumes` must be positive and limits the number of continuations.
`max_memory` is an optional worker allocator limit in bytes. A hard breach ends the worker and loses the session.
`request_timeout_secs` is a per-request wall-clock backstop that kills an unresponsive worker.
`binary_path` selects the matching forked `monty` worker; otherwise the regular client's resolver is used.

| Method                                                  | Result                                                                                                      |
| ------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `set_breakpoint(line: int) -> bool`                     | Register a one-based source line before `start`. Returns `False` for zero. Duplicates have no extra effect. |
| `start() -> DebugEvent`                                 | Begin the run and return its first event. May be called once.                                               |
| `current() -> DebugEvent`                               | Return a fresh view of the current event without running code.                                              |
| `resume(value: Any = None) -> DebugEvent`               | Continue a breakpoint without a value, or return a value for a function, name, or OS call.                  |
| `resume_undefined() -> DebugEvent`                      | Resolve a missing name as absent, or apply the usual no-handler result to an OS call.                       |
| `resume_error(error: BaseException) -> DebugEvent`      | Raise a host exception at a function, name, or OS suspension.                                               |
| `resume_pending() -> DebugEvent`                        | Turn a function call into a pending future.                                                                 |
| `resume_futures(results: dict[int, Any]) -> DebugEvent` | Settle the listed call IDs; exception values become sandbox errors.                                         |

Every method that continues execution returns the next event; an unhandled sandbox exception produces an `error`
event.
Source compilation and Python-to-Monty input conversion can still raise Python exceptions before execution starts.
Use `resume(None)` to supply Python `None` as a host result.
The application handles host calls itself; a captured callable in `inputs` is not invoked automatically.
A complete session cannot resume.
Use each session on its creating thread; several sessions can be stopped in that thread at once.
Each session holds one subprocess until the Python object is released.
Limit the number of concurrent sessions in the application when debugging untrusted code.

## Event fields

All events are dictionaries with a string `kind` field.
Positions are dictionaries with `filename`, `start`, and `end`; the offsets are UTF-8 bytes in the original source.
At a breakpoint, the range identifies the next instruction on that line and can start inside a statement.

| `kind`            | Other fields                                             |
| ----------------- | -------------------------------------------------------- |
| `breakpoint`      | `task_id`, `position`, `frames`, `locals`, `globals`     |
| `complete`        | `value`                                                  |
| `error`           | `exception_type`, `message`, `location`, `frames`        |
| `function_call`   | `function_name`, `call_id`, `position`, `args`, `kwargs` |
| `name_lookup`     | `name`, `object_id`, `position`                          |
| `os_call`         | `function_name`, `call_id`, `position`, `args`, `kwargs` |
| `resolve_futures` | `pending_call_ids`, `position`                           |

Each breakpoint frame has `function_name` and `position`.
Frames run from the module frame to the current frame; `locals` describes the current frame and `globals` the module.
`task_id` is stable during the run: 0 is the main task, and spawned tasks have distinct IDs.
The namespace dictionaries are detached copies, and host objects in them become read-only proxies.
Editing the returned dictionaries cannot change the sandbox state.
The `object_id` in a name lookup is a string for a host-backed attribute lookup, or `None` for a global name.

An `error` event ends the run.
Its `frames` list is the Monty traceback from outermost to innermost.
Each frame has `filename`, `function_name`, and one-based `line`, `column`, `end_line`, and `end_column` fields.
`location` is the innermost frame, so `event['location']['line']` identifies the failing source line.
An error without a source traceback has `frames=[]` and `location=None`.
`current()` returns the terminal error event again; resuming it raises Python `RuntimeError`.

`resume_futures` accepts results for the pending IDs in `pending_call_ids`.
For an unhandled `os_call`, `resume_undefined()` preserves the sandbox's usual behavior, such as denying file access
when no filesystem is mounted.
