# Debugging an in-process run

The Rust `monty` crate can stop before executing selected source lines.
Call [`MontyRun::set_breakpoint`](api/rust/monty.md#montyrun) with a one-based line number before `start`.
The [Rust quickstart](quickstart/rust.md#debugger-breakpoints) shows a complete example.
Each run owns its breakpoints and VM state, so one process can keep several runs stopped at once.
Ordinary `run` calls ignore breakpoints.

`set_breakpoint` returns `false` for line zero and accepts a duplicate without adding another breakpoint.
The VM stops before the first instruction mapped to a selected line.
[`RunProgress::Breakpoint`](api/rust/monty.md#runprogress) carries the instruction's filename and UTF-8 byte offsets.
Its `frames` list runs from the module frame to the current frame.
`locals` and `globals` are exported copies of the stopped state; inspecting them cannot change the VM.
`Breakpoint::resume` consumes the stop and returns the next breakpoint, host suspension, or result.
A loop can hit the same breakpoint on a later visit to its line.

The API has no evaluate, variable mutation, step, or manual pause operation.
It is available through the in-process Rust crate; Python, JavaScript, worker protocol, and MCP bindings do not expose it.
Breakpoints apply to the original script and functions called through the normal run loop.
The VM skips stops in synchronous nested calls such as a user `__repr__` invoked by a builtin: those calls cannot return
a resumable suspension to the host.

The in-process crate shares a process with its host.
For untrusted programs, the normal worker process is the crash isolation boundary.
