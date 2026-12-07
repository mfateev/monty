# pydantic-monty-debug

An opt-in Python extension for debugging Monty code in a worker subprocess.
Each `DebugSession` owns a worker; several sessions can be stopped from one Python process.
A worker crash loses only its session and leaves the Python process running.

Install this package with the matching `pydantic-monty-client` and `pydantic-monty-runtime` builds from the same checkout.
The extension requires a native build toolchain when installed from source.
See the [fork build guide](../../docs/build-from-fork.md) to build this extension alongside the normal Python client and
worker from the same checkout.

```python
from pydantic_monty_debug import DebugSession

def my_host_function(x: int) -> int:
    return x * 2


session = DebugSession("x = 1\ny = host(x)\ny", script_name="example.py", inputs={"host": my_host_function})
session.set_breakpoint(2)

event = session.start()
while event["kind"] not in {"complete", "error"}:
    if event["kind"] == "breakpoint":
        print(event["position"], event["frames"])
        print(event["locals"], event["globals"])
        event = session.resume()
    elif event["kind"] == "function_call":
        event = session.resume(my_host_function(*event["args"], **event["kwargs"]))
    elif event["kind"] in {"name_lookup", "os_call"}:
        event = session.resume_undefined()
    else:
        raise RuntimeError(f"Unhandled event: {event['kind']}")
if event["kind"] == "error":
    print(event["exception_type"], event["message"], event["location"])
else:
    print(event["value"])
```

`set_breakpoint` takes a one-based line and returns `False` for zero.
`start` consumes the compiled run, while `current` reads the last event without advancing it.
`resume` consumes one suspension and returns the next event.
For a name lookup, `resume(None)` resolves the name to Python `None`; `resume_undefined()` reports it absent.
For an OS call, `resume_undefined()` applies Monty's usual no-handler behavior.
`resume_error(exception)` raises a host exception inside the sandbox at a host suspension.
`resume_pending()` turns a function call into a pending future; `resume_futures({call_id: result})` settles futures.
An unhandled sandbox exception returns a terminal `error` event with Monty traceback frames; `location` is the
innermost frame and includes a one-based source line and column.

Breakpoint events contain `task_id`, `position` with a filename and UTF-8 byte offsets, `frames` from outermost to
current, and detached copies of `locals` and `globals` converted to Python values.
Task 0 is the main task; spawned tasks receive distinct IDs that remain stable during the run.
The debugger does not evaluate code, mutate sandbox variables, step instructions, or pause an already running program.
Synchronous nested calls such as a user `__repr__` invoked by a builtin do not yield debugger stops.

`max_duration_secs` (30 by default) limits time spent executing Monty code across the run.
`max_resumes` (1000 by default) caps the number of times the host can resume a suspended session.
`max_memory` optionally caps allocator-backed memory in the worker; a hard breach ends that worker and loses its session.
`request_timeout_secs` (60 by default) bounds each request, including compilation, and kills an unresponsive worker.
`binary_path` selects the matching `monty` executable; without it, the regular client's binary resolver is used.
The extension suppresses sandbox `print()` output.
The interpreter and its stopped state remain in the worker process.
Use each session on the thread that created it; several sessions can coexist there.
