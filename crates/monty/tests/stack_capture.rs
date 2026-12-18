//! The Monty-only stack API returns inert locations, including across a dump.

use std::fmt::Write;

use monty::{Dump, MontyRepl, MontyRun, Session, SessionRef, dump};
use monty_types::{CompileOptions, PrintWriter, ResourceTracker};

#[test]
fn stack_ranges_are_call_sites_without_host_paths_or_locals() {
    let source = r"import sys
def leaf(secret):
    return sys.capture_stack()
def caller():
    return leaf('private')
frames = caller()
assert [f[:2] for f in frames] == [('test.py', '<module>'), ('test.py', 'caller'), ('test.py', 'leaf')]
assert 'private' not in str(frames)
assert all(len(f) == 4 for f in frames)
";
    let mut code = source.to_owned();
    for (i, expr) in ["caller()", "leaf('private')", "sys.capture_stack()"]
        .iter()
        .enumerate()
    {
        let start = source.rfind(expr).unwrap();
        writeln!(code, "assert frames[{i}][2:] == ({start}, {})", start + expr.len()).unwrap();
    }
    MontyRun::new(code, "/host/private/test.py", vec![], CompileOptions::default())
        .unwrap()
        .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
}

#[test]
fn bounded_async_stack_after_restore() {
    let mut repl = MontyRepl::new("stack.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("from sys import capture_stack", vec![], PrintWriter::Stdout)
        .unwrap();
    let bytes = dump("stack.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected an idle session");
    };
    restored
        .feed_run(
            r"import asyncio
def recurse(n):
    return recurse(n - 1) if n else capture_stack()
async def inner():
    return capture_stack()
async def outer():
    return await inner()
assert [f[1] for f in asyncio.run(outer())][-2:] == ['outer', 'inner']
frames = recurse(40)
assert len(frames) == 32 and all(f[1] == 'recurse' for f in frames)
",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
}
