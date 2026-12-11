# Python debugger API

Install matching debugger, client, and runtime packages from a Monty checkout, then import `DebugSession` from
`pydantic_monty_debug`.
For a custom build of the client, worker, and debugger from a fork, see [build from a fork](../../build-from-fork.md).
The package includes a typed stub for editors and agents.
See [debugging](../../debugging.md) for the execution model and limits.

## `DebugSession`

`DebugSession(source: str, *, script_name: str = 'main.py', inputs: dict[str, Any] | None = None, max_duration_secs: float = 30.0, max_resumes: int = 1000, max_memory: int | None = None, binary_path: str | None = None, request_timeout_secs: float = 60.0, trace: TraceOptions | None = None)` compiles one script in a worker without running it.
`inputs` supplies named Python values and callables.
The duration counts interpreter execution across the run, excluding time suspended in Python; it must be positive and
no greater than 1,000,000,000 seconds.
`max_resumes` must be positive and limits the number of continuations.
`max_memory` is an optional worker allocator limit in bytes. A hard breach ends the worker and loses the session.
`request_timeout_secs` is a per-request wall-clock backstop that kills an unresponsive worker.
`binary_path` selects the matching forked `monty` worker; otherwise the regular client's resolver is used.
`trace` enables state-change collection and requires a worker built with `--features debug-trace` from the same checkout.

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
| `read_trace(*, after_seq: int = 0, max_bytes: int = 1_048_576) -> TracePage` | Read a bounded page without advancing the VM. Requires trace mode. |
| `ack_trace(through_seq: int) -> None` | Release persisted events through a returned sequence number. Requires trace mode. |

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

## Trace options and pages

`TraceOptions(*, statements=True, changes=True, branches=True, max_events=100_000, max_bytes=32_000_000, max_value_bytes=65_536, max_event_bytes=524_288)` is frozen. The three booleans select statement, change, and branch observations. Frame, host, lookup, and output events are always recorded in trace mode. `max_bytes` is the total retained trace budget. The largest encoded event is 512 KiB, including its one-event response envelope. A read page defaults to 1 MiB and has an 8 MiB ceiling.

`read_trace` returns a detached dictionary with `events`, `last_seq`, and `has_more`. Each event has an increasing `seq`
and a `kind`. A successful nonempty page is pinned in the worker until acknowledged. Reading it again with the same
`after_seq` and `max_bytes` returns the same event values; changing its size raises `ValueError` with
`PageSizeMismatch`. A page too small for one event raises `ValueError` with `PageTooSmall` and the required byte count.
It does not pin or acknowledge an event. `ack_trace` accepts a partial acknowledgement; acknowledging a sequence twice
has no additional effect. Acknowledging beyond the last returned event raises an error. Reads and acknowledgements do
not resume code, count against `max_resumes`, or consume interpreter execution time. Trace events remain readable after
the terminal debugger event.

Persist events before acknowledging them. Keep `last_seq` as the next `after_seq`, and drain pages while `has_more` is
true. After a host suspension, reads on the idle session produce no new events. The next `resume*()` appends to the
same sequence. A worker crash, timeout, or hard memory-limit exit can lose unacknowledged events.

| Trace `kind` | Main fields |
| --- | --- |
| `frame_enter`, `frame_exit` | `function_name`, detached `arguments`; `result` or `error` on exit |
| `statement_before`, `statement_after` | Source `position`; `exit_kind` on exit (`normal`, `return`, `break`, `continue`, `raised`) |
| `binding_change` | `scope`, `name`, `before`, `after` |
| `object_change` | `object_id`, `operation`, detached `after` snapshot |
| `branch` | `reason`, `outcome` when Boolean, optional tested `value`, `target_offset`, optional `target_position` |
| `host_call_start`, `host_call_settle` | `call_id`, `function_name`, `call_type`, detached `wire_args` at start; `outcome` at settlement |
| `name_lookup_start`, `name_lookup_settle` | `suspension_id`, `name`, `object_id` at start; `outcome` at settlement |
| `output_chunk` | `stream` (`stdout` or `stderr`), `text` |
| `trace_gap`, `trace_truncated`, `trace_error` | `reason`; truncation/error also give `last_complete_seq` |

VM events also carry `task_id`, `frame_id`, and `position` with UTF-8 byte offsets. Frame IDs identify calls, including
recursive calls; task IDs distinguish concurrent coroutines. `host_call_settle` correlates a `resume()` result or a
`resume_futures()` result with its call ID. `resume_pending()` does not settle a call. A trace is partial after
`trace_gap`, `trace_truncated`, or `trace_error` for the affected values or subsequent events.

Detached values use tagged JSON forms: `missing`, `scalar` with an explicit type, `object` with an opaque session-local
`object_id`, `ref` to an already named object, or `unavailable` with a reason. Bytes use hex and non-finite floats use
`nan`, `inf`, or `-inf`. The worker does not call sandbox `__repr__`, getters, or descriptors while copying a value.
Host-backed objects remain unavailable. `wire_args` and `wire_value` carry the debugger protocol's detached Monty
graph for host suspensions and settlements; their node IDs are local to that export and are not trace object IDs.
The corresponding tagged `outcome.value` is present for scalar host results. A large value may be replaced with
`unavailable(reason="value_limit")`; an event field may be replaced with `unavailable(reason="event_limit")`.

See [state-change trace](../../debugging.md#state-change-trace) for the covered mutators and build command.
