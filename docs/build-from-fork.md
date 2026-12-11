# Build Monty from your fork

Build from the [mfateev/monty fork](https://github.com/mfateev/monty) when your Python application needs a custom
Monty interpreter or the subprocess debugger.
Use a pushed branch or commit containing the changes you want; `codex/debugger-api` is the branch for the debugger
work in this fork.

## Install into a Python environment

Install Rust 1.98 or newer and Python 3.11 or newer, then clone your fork and activate the Python environment used by
your application.
The commands below create a fresh environment on macOS or Linux; on Windows, use your shell's activation script in
`.venv\Scripts`.

```bash
git clone https://github.com/mfateev/monty.git
cd monty
git switch codex/debugger-api
python3 -m venv .venv
source .venv/bin/activate
python -m pip install 'maturin>=1.15,<2' 'typing_extensions>=4.5'
```

From the repository root, build wheels for the active Python interpreter:

```bash
maturin build --release -i python -m crates/monty-runtime/Cargo.toml -o dist
maturin build --release -i python -m crates/monty-python/Cargo.toml -o dist
maturin build --release -i python -m crates/monty-python-debug/Cargo.toml -o dist
```

Install those wheels into the active environment:

```bash
python -m pip install --force-reinstall \
  dist/pydantic_monty_runtime-*.whl \
  dist/pydantic_monty_client-*.whl \
  dist/pydantic_monty_debug-*.whl
```

`pydantic-monty-runtime` installs the `monty` worker executable, `pydantic-monty-client` provides `pydantic_monty`,
and `pydantic-monty-debug` provides `pydantic_monty_debug`.
The debugger uses the `monty debug-subprocess` worker from the matching runtime build.
Run the installation command in your application's environment so it imports the forked packages.
The `pydantic-monty` metapackage pins the published client and runtime versions; installing it afterward may replace
these local builds.
Keep the forked wheel paths in your application's dependency configuration; a later dependency sync against PyPI can
replace the local builds with published wheels.

Run the [fork build check](quickstart/python.md#verify-a-fork-build) to exercise both Python APIs.
It passes the worker path explicitly, so the regular client uses the binary installed in this environment.
Run `python examples/debugger_python_spike.py` for a shorter breakpoint check using only `pydantic_monty_debug`.

## Use the wheels in another environment

Copy the wheels in `dist/` to the application's environment and install them with `python -m pip install` using their
file paths.
Select wheels whose Python and platform tags match the application's environment.
Rebuild after changing Rust or Python sources in the fork.
The wheels are platform specific; build them for each platform and Python version your application uses.

For the standalone CLI binary, run `cargo build --release -p monty-runtime --bin monty` and use
`target/release/monty` (or `monty.exe` on Windows).

## Build a trace worker

State-change tracing needs a separate worker built from the same checkout as `pydantic-monty-debug`:

```bash
cargo build --release -p monty-runtime --features debug-trace --bin monty
```

Pass the resulting `target/release/monty` as `binary_path` when constructing `DebugSession(..., trace=TraceOptions())`.
Keep the ordinary runtime wheel build above for `MontySession` and the production subprocess path. The `debug-trace`
feature adds VM observation hooks and an allocation identity hook only to the feature-enabled binary; it does not
change the normal runtime build's per-object memory layout, production wire protocol, or persisted snapshot format.
