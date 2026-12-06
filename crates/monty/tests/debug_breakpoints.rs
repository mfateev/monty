use monty::{MontyRun, RunProgress};
use monty_types::{CompileOptions, MontyObject, PrintWriter, ResourceTracker};

fn runner(code: &str, line: u32) -> MontyRun {
    let mut run = MontyRun::new(code.to_owned(), "debug.py", vec![], CompileOptions::default()).unwrap();
    assert!(run.set_breakpoint(line));
    run
}

fn start(run: MontyRun) -> RunProgress {
    run.start(vec![], ResourceTracker::default(), PrintWriter::Disabled)
        .unwrap()
}

#[test]
fn stops_before_line_and_inspects_globals() {
    let stop = start(runner("x = 1\ny = x + 1\ny", 2)).into_breakpoint().unwrap();
    assert_eq!(stop.position.filename, "debug.py");
    assert!((6..15).contains(&stop.position.start));
    assert_eq!(stop.locals, stop.globals);
    assert!(format!("{:?}", stop.locals).contains('x'));
    assert_eq!(
        stop.resume(PrintWriter::Disabled).unwrap().into_complete(),
        Some(MontyObject::int(2))
    );
}

#[test]
fn function_frame_and_locals_are_visible() {
    let code = "def add(a):\n    b = a + 1\n    return b\nadd(3)";
    let stop = start(runner(code, 3)).into_breakpoint().unwrap();
    assert_eq!(stop.frames.len(), 2);
    assert_eq!(stop.frames[1].function_name, "add");
    assert_eq!(
        stop.locals,
        MontyObject::dict([
            (MontyObject::string("a"), MontyObject::int(3)),
            (MontyObject::string("b"), MontyObject::int(4)),
        ])
    );
    assert_eq!(
        stop.resume(PrintWriter::Disabled).unwrap().into_complete(),
        Some(MontyObject::int(4))
    );
}

#[test]
fn loop_breakpoint_repeats_and_sessions_are_independent() {
    let code = "x = 0\nwhile x < 2:\n    x += 1\nx";
    let first = start(runner(code, 3)).into_breakpoint().unwrap();
    let second = start(runner("value = 7\nvalue", 2)).into_breakpoint().unwrap();
    assert_eq!(
        second.resume(PrintWriter::Disabled).unwrap().into_complete(),
        Some(MontyObject::int(7))
    );
    let first = first.resume(PrintWriter::Disabled).unwrap().into_breakpoint().unwrap();
    assert_eq!(
        first.resume(PrintWriter::Disabled).unwrap().into_complete(),
        Some(MontyObject::int(2))
    );
}

#[test]
fn single_line_loop_hits_on_each_visit() {
    let mut progress = start(runner("x = 0\nwhile x < 2: x += 1\nx", 2));
    for _ in 0..3 {
        progress = progress
            .into_breakpoint()
            .unwrap()
            .resume(PrintWriter::Disabled)
            .unwrap();
    }
    assert_eq!(progress.into_complete(), Some(MontyObject::int(2)));
}

#[test]
fn standard_run_ignores_breakpoints() {
    let mut run = runner("x = 1\nx + 1", 2);
    assert!(!run.set_breakpoint(0));
    assert_eq!(run.run_no_limits(vec![]).unwrap(), MontyObject::int(2));
}

#[test]
fn breakpoint_dump_resumes_without_immediate_rehit() {
    let progress = start(runner("x = 1\nx + 1", 2));
    let bytes = minicbor_serde::to_vec(&progress).unwrap();
    let progress: RunProgress = minicbor_serde::from_slice(&bytes).unwrap();
    let stop = progress.into_breakpoint().unwrap();
    assert_eq!(
        stop.resume(PrintWriter::Disabled).unwrap().into_complete(),
        Some(MontyObject::int(2))
    );
}

#[test]
fn host_call_still_suspends_after_breakpoint() {
    let mut run = MontyRun::new(
        "x = 1\ny = host(x)\ny".to_owned(),
        "debug.py",
        vec!["host".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    assert!(run.set_breakpoint(2));
    let progress = run
        .start(
            vec![MontyObject::function("host", None)],
            ResourceTracker::default(),
            PrintWriter::Disabled,
        )
        .unwrap();
    let call = progress
        .into_breakpoint()
        .unwrap()
        .resume(PrintWriter::Disabled)
        .unwrap()
        .into_function_call()
        .unwrap();
    assert_eq!(call.function_name, "host");
    assert_eq!(
        call.resume(MontyObject::int(4), PrintWriter::Disabled)
            .unwrap()
            .into_complete(),
        Some(MontyObject::int(4))
    );
}

#[test]
fn inspecting_state_does_not_call_user_repr() {
    let code = "events = []\nclass X:\n    def __repr__(self):\n        events.append('repr')\n        return 'X'\no = X()\nx = 0\nlen(events)";
    let stop = start(runner(code, 7)).into_breakpoint().unwrap();
    assert!(format!("{:?}", stop.globals).contains('o'));
    assert_eq!(
        stop.resume(PrintWriter::Disabled).unwrap().into_complete(),
        Some(MontyObject::int(0))
    );
}

#[test]
fn nested_synchronous_call_runs_without_debugger_error() {
    let code = "class X:\n    def __repr__(self):\n        value = 1\n        return 'x'\nrepr(X())";
    let progress = start(runner(code, 3));
    assert_eq!(progress.into_complete(), Some(MontyObject::string("x")));
}
