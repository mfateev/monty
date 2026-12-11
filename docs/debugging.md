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
Sandbox `print()` output is suppressed unless tracing is enabled; traced runs record stdout and stderr fragments as
`output_chunk` events.
The interpreter runs in a dedicated subprocess; an abort loses that session but does not end Python.
Use each session on the thread that created it; sessions can coexist in that thread.
See the [Python debugger reference](api/python/debugger.md) for method signatures and event fields.

## State-change trace

Pass `trace=TraceOptions()` to record one run without setting breakpoints. Use a worker built from the same checkout
with the `debug-trace` Cargo feature, selected through `binary_path`:

```bash
cargo build --release -p monty-runtime --features debug-trace --bin monty
```

```python
from pydantic_monty_debug import DebugSession, TraceOptions

session = DebugSession("x = 1; x = 2\nx", trace=TraceOptions(), binary_path="target/release/monty")
event = session.start()
cursor = 0
while True:
    page = session.read_trace(after_seq=cursor)
    if not page["events"]:
        break
    persist_idempotently(page["events"])
    session.ack_trace(page["last_seq"])
    cursor = page["last_seq"]
    if not page["has_more"]:
        break
```

Read after each `start()` or `resume*()` result. `read_trace` and `ack_trace` leave a stopped VM paused and do not count
against `max_resumes` or interpreter execution time. The trace remains readable after `complete` or `error`. A page is
pinned until acknowledged: retrying with the same cursor and size returns the same events. A different size returns
`PageSizeMismatch`; a page too small for its next event returns `PageTooSmall` with the required byte count and pins
nothing. Acknowledge only events already stored by the caller. Sequence numbers, task IDs, frame IDs, object IDs, and
pending host call IDs continue across suspensions. A worker crash or timeout loses the unacknowledged tail.

`TraceOptions` defaults to 100,000 events, 32,000,000 retained event bytes, 65,536 bytes per detached value, and
524,288 bytes per event. A read defaults to 1 MiB and cannot exceed 8 MiB. Per-value and per-event overflows replace
the affected value with `unavailable`. Exhausting the total budget emits one `trace_truncated` event; execution
continues. A collector failure emits `trace_error` and leaves the captured prefix readable.

Trace events include frame entry and exit, statement entry and exit, bindings, object changes, branches, host call and
name lookup suspension and settlement, and stdout/stderr fragments. Each VM event carries a source byte range,
`task_id`, and `frame_id`. A binding's `before` or `after` is `missing` when unbound. Mutable snapshots carry a
session-local `object_id`; repeated references use `ref`. Values are copied without calling user code or exporting
host objects. `object_change` covers list item and slice edits, append, insert, pop, remove, clear, extend, reverse,
sort, and in-place add/multiply; dict item edits, update, pop, clear, setdefault, and popitem; set add, remove,
discard, pop, clear, intersection/difference updates and in-place set algebra; and instance/class attribute writes.
Other native mutable types, descriptor effects, and opaque item or attribute writes can emit `trace_gap` and should be
treated as a partial value timeline. In-memory stream writes are not stdout/stderr events.

Tracing is compiled out of normal `monty` builds. The normal worker, `MontySession` client, production subprocess
protocol, and persisted VM snapshot format do not gain per-object trace fields or trace dispatch hooks.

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
