//! Recover genuine suspensions on new code, without replay or host callbacks.

use std::slice;

use monty::{
    Dump, MontyRepl, MontyRun, ReplProgress, RunProgress, Session, SessionRef, SnapshotLocal, SnapshotPatchError,
    SnapshotValue, dump, patch_snapshot, patch_snapshot_with_locals,
};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, ModuleFile, MontyException, MontyObject, PrintWriter, ResourceTracker,
};

/// Run to the next host call, supplying only the requested external function names.
fn external(mut progress: RunProgress) -> monty::FunctionCall {
    while let RunProgress::NameLookup(lookup) = progress {
        let name = lookup.name.clone();
        progress = lookup
            .resume(MontyObject::function(name, None), PrintWriter::Stdout)
            .unwrap();
    }
    progress.into_function_call().expect("host call")
}

/// Start an isolated script.
fn start(source: &str) -> RunProgress {
    MontyRun::new(source.to_owned(), "order.py", vec![], CompileOptions::default())
        .unwrap()
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap()
}

/// Load the ordinary dump format after patching.
fn load(bytes: &[u8]) -> RunProgress {
    let Session::Running(progress) = Dump::load(bytes).unwrap().state else {
        panic!("expected one-shot execution")
    };
    *progress
}

/// Save the suspension and drive the original to completion as a control.
fn save(progress: RunProgress, expected: i64) -> Vec<u8> {
    let bytes = dump("order.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let result = progress
        .into_function_call()
        .unwrap()
        .resume(MontyObject::int(5), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(result.into_complete().unwrap(), MontyObject::int(expected));
    bytes
}

#[test]
fn completed_charge_is_not_repeated_and_future_call_uses_new_code() {
    let old = "paid = charge()\nreceipt = [paid]\namount = wait()\nrefund_a(receipt[0] - amount)";
    let new = old.replace(
        "refund_a(receipt[0] - amount)",
        "remainder = receipt[0] - amount\nrefund_b(remainder)",
    );
    let charge = external(start(old));
    assert_eq!(charge.function_name, "charge");
    let wait = external(charge.resume(MontyObject::int(30), PrintWriter::Stdout).unwrap());
    let id = wait.call_id;
    let waiting = RunProgress::FunctionCall(wait);
    let original = dump("order.py", None, &[], SessionRef::Running(&waiting)).unwrap();
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    for (progress, expected) in [(waiting, "refund_a"), (load(&patched), "refund_b")] {
        let wait = progress.into_function_call().unwrap();
        assert_eq!(wait.function_name, "wait");
        assert_eq!(wait.call_id, id);
        let refund = external(wait.resume(MontyObject::int(5), PrintWriter::Stdout).unwrap());
        assert_eq!(refund.function_name, expected);
        assert_eq!(refund.args.arg(0).unwrap().as_int(), Some(25));
        let done = refund.resume(MontyObject::int(42), PrintWriter::Stdout).unwrap();
        assert_eq!(done.into_complete().unwrap(), MontyObject::int(42));
    }
}

#[test]
fn existing_method_and_its_local_objects_resume_in_place() {
    let old = "class Order:\n    def run(self, n):\n        self.x = [n]\n        amount = wait()\n        return self.x[0] + amount\norder = Order()\nmethod = order.run\nmethod(10)";
    let new = old.replace("+ amount", "* amount");
    let original = save(RunProgress::FunctionCall(external(start(old))), 15);
    let bytes = patch_snapshot(&original, None, old, &new).unwrap();
    let next = new.replace("* amount", "- amount");
    let twice = patch_snapshot(&bytes, None, &new, &next).unwrap();
    for (snapshot, expected) in [(&original, 15), (&bytes, 50), (&twice, 5)] {
        save(load(snapshot), expected);
    }
}

#[test]
fn rejected_edits_do_not_damage_the_original() {
    let old = "def run(n):\n    paid = [n + 1]\n    amount = wait()\n    return paid[0] + amount\nrun(4)";
    let original = save(RunProgress::FunctionCall(external(start(old))), 10);
    assert!(matches!(
        patch_snapshot(&original, None, "stale", old),
        Err(SnapshotPatchError::SourceMismatch)
    ));
    assert!(matches!(
        patch_snapshot(&original, None, old, "x = "),
        Err(SnapshotPatchError::Compile(_))
    ));
    for (from, to) in [
        ("wait()", "wait() + 1"),
        ("paid[0] + amount", "0\n    def nested():\n        return paid"),
        ("run(4)", "run(5)"),
        ("def run(n)", "def run(n, extra=2)"),
        ("amount = wait()", "cost = wait()"),
    ] {
        assert!(
            patch_snapshot(&original, None, old, &old.replace(from, to)).is_err(),
            "{from} -> {to}"
        );
    }
    save(load(&original), 10);
}

#[test]
fn changing_completed_work_preserves_the_saved_value() {
    let old = "def run(n):\n    paid = [n + 1]\n    amount = wait()\n    return paid[0] + amount\nrun(4)";
    let new = old.replace("n + 1", "n + 2");
    let original = save(RunProgress::FunctionCall(external(start(old))), 10);
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    save(load(&patched), 10);
    save(RunProgress::FunctionCall(external(start(&new))), 11);
}

/// Import an async method from a file in a suspended REPL feed.
/// The old module initializer must not run again on restore.
#[test]
fn imported_async_method_resumes_the_same_pending_future() {
    let old = r"
calls = []
class Order:
    async def run(self, wait) -> int:
        calls.append(self.price())
        amount = await wait()
        return calls[0] + amount

    def price(self) -> int:
        return 6
";
    let new = old.replace(
        "return calls[0] + amount",
        "total = calls[0] * amount\n        return total",
    );
    let mut repl = MontyRepl::new("worker.py", ResourceTracker::default(), CompileOptions::default());
    repl.set_cwd("/proj");
    let progress = repl
        .feed_start(
            "import orders\nawait orders.Order().run(wait)",
            vec![("wait".to_owned(), MontyObject::function("wait", None))],
            PrintWriter::Stdout,
        )
        .unwrap();
    let ReplProgress::OsCall(import) = progress else {
        panic!("expected module request")
    };
    let loaded = import
        .resume(
            ExtFunctionResult::ModuleFile(ModuleFile {
                path: "/proj/orders.py".to_owned(),
                source: old.to_owned(),
            }),
            PrintWriter::Stdout,
        )
        .unwrap();
    let call = loaded.into_function_call().unwrap();
    let id = call.call_id;
    let pending = call.resume_pending(PrintWriter::Stdout).unwrap();
    let original = dump("worker.py", None, &[], SessionRef::Suspended(&pending)).unwrap();
    drop(pending.into_repl());
    assert!(matches!(
        patch_snapshot(&original, Some("other"), old, &new),
        Err(SnapshotPatchError::ModuleUnavailable)
    ));
    let patched = patch_snapshot(&original, Some("orders"), old, &new).unwrap();
    for (snapshot, expected) in [(&original, 11), (&patched, 30)] {
        let Session::Suspended(progress) = Dump::load(snapshot).unwrap().state else {
            panic!("expected REPL")
        };
        let pending = progress.into_resolve_futures().expect("parked method");
        assert_eq!(pending.pending_call_ids(), &[id]);
        let result = pending
            .resume(vec![(id, MontyObject::int(5).into())], PrintWriter::Stdout)
            .unwrap();
        let (_, value) = result.into_complete().unwrap();
        assert_eq!(value, MontyObject::int(expected));
    }
}

/// Drive all calls asynchronously. Every wait returns 5, irrespective of task order.
fn finish_async(mut progress: RunProgress) -> MontyObject {
    loop {
        progress = match progress {
            RunProgress::Complete(value) => return value,
            RunProgress::ResolveFutures(pending) => {
                let results = pending
                    .pending_call_ids()
                    .iter()
                    .map(|&id| (id, MontyObject::int(5).into()))
                    .collect();
                pending.resume(results, PrintWriter::Stdout).unwrap()
            }
            next => external(next).resume_pending(PrintWriter::Stdout).unwrap(),
        };
    }
}

#[test]
fn parked_tasks_keep_their_own_positions_and_new_locals_reach_unstarted_coroutines() {
    let old = r"
import asyncio
async def work(n):
    if n == 1:
        await wait(n)
    amount = await wait(n)
    return n + amount
later = work(3)
results = await asyncio.gather(work(1), work(2))
sum(results) + await later
";
    let first = external(start(old)).resume_pending(PrintWriter::Stdout).unwrap();
    let pending = external(first).resume_pending(PrintWriter::Stdout).unwrap();
    let original = dump("order.py", None, &[], SessionRef::Running(&pending)).unwrap();
    assert_eq!(finish_async(pending), MontyObject::int(21));
    let stale = old.replace("amount = await wait(n)", "amount = await wait(9)");
    assert!(patch_snapshot(&original, None, old, &stale).is_err());
    // Task 1 will execute the insertion. Task 2 has already passed it.
    // The unstarted coroutine (n=3) will run it as well.
    let new = old
        .replace("amount = await wait(n)", "n += 10\n    amount = await wait(n)")
        .replace("return n + amount", "total = n + amount\n    return 2 * total");
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    assert_eq!(finish_async(load(&patched)), MontyObject::int(82));
}

#[test]
fn extending_a_caller_preserves_live_operands_and_the_callees_stack() {
    let old = r"
def child():
    data = [4]
    amount = wait()
    return amount + data[0]
def run():
    items = [2]
    result = items[0] + child()
    return result
run()
";
    let original = save(RunProgress::FunctionCall(external(start(old))), 11);
    let new = old.replace("return result", "double = result * 2\n    return double + items[0]");
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    save(load(&patched), 24);
}

#[test]
fn changing_the_scope_of_an_earlier_read_is_incompatible() {
    let old = "price = 7\ndef run():\n    n = price\n    amount = wait()\n    return n + amount\nrun()";
    let original = save(RunProgress::FunctionCall(external(start(old))), 12);
    // The text up to the call matches, but the later assignment makes the prior read local.
    let new = old.replace("return n", "price = 9\n    return n");
    assert!(matches!(
        patch_snapshot(&original, None, old, &new),
        Err(SnapshotPatchError::IncompatibleInstruction)
    ));
}

#[test]
fn an_enclosing_loop_is_one_statement() {
    let old = "total = 1\nfor i in [2]:\n    n = wait()\n    total += n\ntotal";
    let original = save(RunProgress::FunctionCall(external(start(old))), 6);
    let inside = old.replace("total += n", "total *= n");
    assert!(matches!(
        patch_snapshot(&original, None, old, &inside),
        Err(SnapshotPatchError::UnmatchedStatement)
    ));
    let patched = patch_snapshot(&original, None, old, &format!("{old} * 7")).unwrap();
    save(load(&patched), 42);
}

#[test]
fn patches_the_current_repl_feed_and_preserves_previous_feeds() {
    let mut repl = MontyRepl::new("worker.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "state = ['π']\ndef other():\n    return len(state)",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    let old = "state.append('ß')\namount = wait()\namount + other()";
    let new = old
        .replace("amount = wait()", "state.append('💳')\namount = wait()")
        .replace("amount + other()", "result = amount * other()\nresult");
    let progress = repl
        .feed_start(
            old,
            vec![("wait".to_owned(), MontyObject::function("wait", None))],
            PrintWriter::Stdout,
        )
        .unwrap();
    let original = dump("worker.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
    drop(progress.into_repl());
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    let Session::Suspended(progress) = Dump::load(&patched).unwrap().state else {
        panic!("expected REPL")
    };
    let call = progress.into_function_call().unwrap();
    assert_eq!(&new[call.position.start as usize..call.position.end as usize], "wait()");
    let (mut repl, value) = call
        .resume(MontyObject::int(21), PrintWriter::Stdout)
        .unwrap()
        .into_complete()
        .unwrap();
    assert_eq!(value, MontyObject::int(42));
    assert_eq!(
        repl.feed_run("result + other()", vec![], PrintWriter::Stdout).unwrap(),
        MontyObject::int(44)
    );
}

#[test]
fn idle_and_malformed_dumps_have_no_patchable_continuation() {
    let repl = MontyRepl::new("worker.py", ResourceTracker::default(), CompileOptions::default());
    let idle = dump("worker.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    assert!(matches!(
        patch_snapshot(&idle, None, "", ""),
        Err(SnapshotPatchError::NotSuspended)
    ));
    assert!(matches!(
        patch_snapshot(b"", None, "", ""),
        Err(SnapshotPatchError::Load(_))
    ));
}

/// A generated patch decision precedes a local that the old program had
/// reserved but had never assigned. No rerun is needed to fill that slot.
#[test]
fn a_future_guard_can_precede_an_existing_assignment() {
    let old = r"
async def run(n):
    amount = await wait()
    refund = n + amount
    return refund
await run(30)
";
    let new = old.replace(
        "    refund = n + amount",
        "    changed = await decision()\n    if changed:\n        refund = n - amount\n    else:\n        refund = n + amount",
    );
    let pending = external(start(old)).resume_pending(PrintWriter::Stdout).unwrap();
    let original = dump("order.py", None, &[], SessionRef::Running(&pending)).unwrap();
    assert_eq!(finish_async(pending), MontyObject::int(35));
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    let pending = load(&patched).into_resolve_futures().unwrap();
    let id = pending.pending_call_ids()[0];
    let progress = pending
        .resume(vec![(id, MontyObject::int(5).into())], PrintWriter::Stdout)
        .unwrap();
    let guard = external(progress);
    assert_eq!(guard.function_name, "decision");
    assert_ne!(guard.call_id, id);
    assert_eq!(
        finish_async(guard.resume_pending(PrintWriter::Stdout).unwrap()),
        MontyObject::int(25)
    );
}

#[test]
fn an_exception_resumes_in_the_original_handler_then_uses_the_new_tail() {
    let old = r"
def run():
    try:
        amount = quote()
    except ValueError:
        amount = 6
    return amount
run()
";
    let new = old
        .replace("    try:", "    skipped()\n    try:")
        .replace("return amount", "return amount * 7");
    let original = save(RunProgress::FunctionCall(external(start(old))), 5);
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    let call = load(&patched).into_function_call().unwrap();
    let done = call
        .resume(MontyException::new(ExcType::ValueError, None), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(done.into_complete().unwrap(), MontyObject::int(42));
}

#[test]
fn an_exception_from_a_child_reaches_the_relocated_caller_handler() {
    let old = r"
def child():
    return quote()
def run():
    try:
        return child()
    except ValueError:
        return 42
run()
";
    let new = old.replace("    try:", "    skipped()\n    try:");
    let original = save(RunProgress::FunctionCall(external(start(old))), 5);
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    let call = load(&patched).into_function_call().unwrap();
    let done = call
        .resume(MontyException::new(ExcType::ValueError, None), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(done.into_complete().unwrap(), MontyObject::int(42));
}

#[test]
fn a_new_traceback_uses_the_replacement_source() {
    let old = "def run():\n    amount = wait()\n    return amount\nrun()";
    let new = old.replace("return amount", "return amount / 0");
    let original = save(RunProgress::FunctionCall(external(start(old))), 5);
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    let call = load(&patched).into_function_call().unwrap();
    let error = call.resume(MontyObject::int(5), PrintWriter::Stdout).unwrap_err();
    assert_eq!(error.exc_type(), ExcType::ZeroDivisionError);
    let frame = error.traceback().last().unwrap();
    assert_eq!(frame.preview_line.as_deref().map(str::trim), Some("return amount / 0"));
}

#[test]
fn a_closure_keeps_the_original_cell() {
    let old = r"
def factory():
    shared = [10]
    def run():
        shared.append(4)
        amount = wait()
        return sum(shared) + amount
    return run
factory()()
";
    let new = old.replace("sum(shared) + amount", "sum(shared) * amount");
    let original = save(RunProgress::FunctionCall(external(start(old))), 19);
    let patched = patch_snapshot(&original, None, old, &new).unwrap();
    save(load(&patched), 70);
}

#[test]
fn os_calls_and_unresolved_names_remain_pending() {
    for statement in ["import os\nvalue = os.getenv('ITEM')", "value = item"] {
        let old = format!("{statement}\nlen(value)");
        let progress = start(&old);
        let original = dump("order.py", None, &[], SessionRef::Running(&progress)).unwrap();
        let new = format!("skipped()\n{old} * 7");
        let patched = patch_snapshot(&original, None, &old, &new).unwrap();
        for (saved, source, expected) in [(progress, &old, 6), (load(&patched), &new, 42)] {
            let value = MontyObject::string("widget");
            let done = match saved {
                RunProgress::OsCall(call) => {
                    let position = &call.position;
                    assert_eq!(
                        &source[position.start as usize..position.end as usize],
                        "os.getenv('ITEM')"
                    );
                    call.resume(value, PrintWriter::Stdout).unwrap()
                }
                RunProgress::NameLookup(lookup) => {
                    let position = &lookup.position;
                    assert_eq!(&source[position.start as usize..position.end as usize], "item");
                    lookup.resume(value, PrintWriter::Stdout).unwrap()
                }
                _ => panic!("expected a host request"),
            };
            assert_eq!(done.into_complete().unwrap(), MontyObject::int(expected));
        }
    }
}

#[test]
fn debugger_positions_stay_with_the_original_program() {
    let old = "value = [6]\nvalue[0] + 1";
    let mut runner = MontyRun::new(old.to_owned(), "order.py", vec![], CompileOptions::default()).unwrap();
    assert!(runner.set_breakpoint(2));
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let original = dump("order.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let done = progress.into_breakpoint().unwrap().resume(PrintWriter::Stdout).unwrap();
    assert_eq!(done.into_complete().unwrap(), MontyObject::int(7));
    assert!(matches!(
        patch_snapshot(&original, None, old, &old.replace("+ 1", "* 7")),
        Err(SnapshotPatchError::DebugSession)
    ));
}

/// This real subprocess dump has no cached source ID. The host supplied
/// /orders.py and suspended on the first await in Order.run.
#[test]
fn a_file_import_is_identifiable_from_its_parked_frame() {
    let original = include_bytes!("fixtures/snapshot_patch_v17.bin");
    let old = r#"class Order:
    async def run(self, wait):
        self.paid = [30]
        amount = await wait("payment")
        refund = self.paid[0] + amount
        return refund
"#;
    let new = old.replace(
        "refund = self.paid[0] + amount",
        "receipt = self.paid[0]\n        refund = receipt - amount",
    );
    let new = new.replace("amount = await", "await wait('earlier')\n        amount = await");
    let patched = patch_snapshot(original, Some("orders"), old, &new).unwrap();
    for (bytes, source, expected) in [(original.as_slice(), old, 35), (patched.as_slice(), new.as_str(), 25)] {
        let Session::Suspended(progress) = Dump::load(bytes).unwrap().state else {
            panic!("expected a suspended session")
        };
        let pending = progress.into_resolve_futures().unwrap();
        assert_eq!(pending.pending_call_ids(), &[1]);
        let position = pending.position();
        assert_eq!(
            &source[position.start as usize..position.end as usize],
            "await wait(\"payment\")"
        );
        let done = pending
            .resume(vec![(1, MontyObject::int(5).into())], PrintWriter::Stdout)
            .unwrap();
        assert_eq!(done.into_complete().unwrap().1, MontyObject::int(expected));
    }
}

/// Drive one run and assert the exact host requests, including their order.
fn finish_calls(mut progress: RunProgress, names: &[&str]) {
    for &name in names {
        let call = external(progress);
        assert_eq!(call.function_name, name);
        progress = call.resume(MontyObject::int(42), PrintWriter::Stdout).unwrap();
    }
    assert_eq!(progress.into_complete().unwrap(), MontyObject::int(42));
}

#[test]
fn inserting_a_call_before_the_suspension_only_affects_fresh_runs() {
    let old = "a()\nb()\nc()";
    let new = "a()\nab()\nb()\nc()";
    let a = external(start(old));
    assert_eq!(a.function_name, "a");
    let b = external(a.resume(MontyObject::int(1), PrintWriter::Stdout).unwrap());
    let id = b.call_id;
    let waiting = RunProgress::FunctionCall(b);
    let bytes = dump("order.py", None, &[], SessionRef::Running(&waiting)).unwrap();
    finish_calls(waiting, &["b", "c"]);
    let patched = patch_snapshot(&bytes, None, old, new).unwrap();
    let b = load(&patched).into_function_call().unwrap();
    assert_eq!(b.call_id, id);
    assert_eq!(b.function_name, "b");
    assert_eq!(&new[b.position.start as usize..b.position.end as usize], "b()");
    finish_calls(b.resume(MontyObject::int(1), PrintWriter::Stdout).unwrap(), &["c"]);
    finish_calls(start(new), &["a", "ab", "b", "c"]);
    let shortened = "b()\nd()";
    let again = patch_snapshot(&patched, None, new, shortened).unwrap();
    finish_calls(load(&again), &["b", "d"]);
    for incompatible in [
        "a()\nc()",
        "a()\nb()\nb()\nc()",
        "a()\nb(1)\nc()",
        "a()\nif ready:\n    b()\nc()",
    ] {
        assert!(
            patch_snapshot(&bytes, None, old, incompatible).is_err(),
            "{incompatible}"
        );
    }
    finish_calls(load(&bytes), &["b", "c"]);
}

#[test]
fn a_later_call_in_the_same_run_executes_the_insertion() {
    let old = "def work():\n    a()\n    b()\n    return c()\nwork()\nwork()";
    let new = old.replace("    b()", "    ab()\n    b()");
    let a = external(start(old));
    assert_eq!(a.function_name, "a");
    let b = external(a.resume(MontyObject::int(1), PrintWriter::Stdout).unwrap());
    let pending = RunProgress::FunctionCall(b);
    let bytes = dump("order.py", None, &[], SessionRef::Running(&pending)).unwrap();
    finish_calls(pending, &["b", "c", "a", "b", "c"]);
    let patched = patch_snapshot(&bytes, None, old, &new).unwrap();
    finish_calls(load(&patched), &["b", "c", "a", "ab", "b", "c"]);
}

#[test]
fn each_recursive_frame_resumes_at_its_own_statement() {
    let old = "def f(n):\n    if n:\n        return f(n-1) + n\n    return wait()\nf(3)";
    let new = old
        .replace("    if n:", "    earlier()\n    if n:")
        .replace("    return wait()", "    even_later()\n    return wait()");
    let bytes = save(RunProgress::FunctionCall(external(start(old))), 11);
    let patched = patch_snapshot(&bytes, None, old, &new).unwrap();
    save(load(&patched), 11);
}

fn initial(name: &str, value: SnapshotValue) -> SnapshotLocal {
    SnapshotLocal {
        name: name.to_owned(),
        value,
        after: None,
    }
}

#[test]
fn moved_locals_keep_values_and_aliases_across_repeated_edits() {
    let old =
        "def run():\n    paid = [30]\n    receipt = paid\n    amount = wait()\n    return paid[0] + amount\nrun()";
    let saved = save(RunProgress::FunctionCall(external(start(old))), 35);
    let new = old.replace("paid = [30]", "fee = 1\n    paid = [90]").replace(
        "return paid[0] + amount",
        "receipt[0] -= fee\n    return paid[0] + amount",
    );
    let changed =
        patch_snapshot_with_locals(&saved, None, old, &new, &[initial("fee", SnapshotValue::Int(5))]).unwrap();
    save(load(&changed), 30);
    // Reordering declarations cannot change the identity of a saved object.
    let again = new.replace(
        "fee = 1\n    paid = [90]\n    receipt = paid",
        "receipt = [1]\n    paid = [2]\n    fee = 99",
    );
    let twice = patch_snapshot(&changed, None, &new, &again).unwrap();
    save(load(&twice), 30);
    save(load(&saved), 35);
}

#[test]
fn an_unchanged_lambda_between_edits_keeps_its_cell() {
    let old = "def run(value):\n    amount = 3\n    get = lambda: value\n    call = wait()\n    return get() + amount + call\nrun(30)";
    let saved = save(RunProgress::FunctionCall(external(start(old))), 38);
    let new = old
        .replace("amount = 3", "fee = 7\n    amount = 3")
        .replace(" + call", " - call");
    save(load(&patch_snapshot(&saved, None, old, &new).unwrap()), 28);
    let changed = new.replace("lambda: value", "lambda: value * 2");
    assert!(patch_snapshot(&saved, None, old, &changed).is_err());
}

#[test]
fn shrinking_a_caller_releases_removed_references_and_preserves_operands() {
    let old = "def child():\n    return wait()\ndef run():\n    discard = [1]\n    data = [37]\n    value = data[0] + child()\n    return value\nrun()";
    let saved = save(RunProgress::FunctionCall(external(start(old))), 42);
    let new = old.replace("    discard = [1]\n", "");
    save(load(&patch_snapshot(&saved, None, old, &new).unwrap()), 42);
}

#[test]
fn initializers_only_fill_new_names_and_never_evaluate_skipped_code() {
    let old = "def run():\n    paid = 30\n    amount = wait()\n    return paid + amount\nrun()";
    let saved = save(RunProgress::FunctionCall(external(start(old))), 35);
    let new = old
        .replace(
            "paid = 30",
            "apply = choose()\n    if apply:\n        fee = 5\n    paid = 30",
        )
        .replace("return paid + amount", "return paid - fee if apply else paid + amount");
    let default = initial("apply", SnapshotValue::Bool(false));
    let patch = |values: &[SnapshotLocal]| patch_snapshot_with_locals(&saved, None, old, &new, values);
    save(load(&patch(slice::from_ref(&default)).unwrap()), 35);
    for bad in ["paid", "amount", "missing"] {
        assert!(matches!(
            patch(&[initial(bad, SnapshotValue::None)]),
            Err(SnapshotPatchError::InvalidInitializer)
        ));
    }
    let mut outside = default.clone();
    outside.after = Some(u32::MAX);
    assert!(matches!(patch(&[outside]), Err(SnapshotPatchError::InvalidInitializer)));
    assert!(matches!(
        patch(&[default.clone(), default]),
        Err(SnapshotPatchError::InvalidInitializer)
    ));
    let unbound = patch(&[]).unwrap();
    let err = load(&unbound)
        .into_function_call()
        .unwrap()
        .resume(MontyObject::int(5), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(err.exc_type(), ExcType::UnboundLocalError);
    save(load(&saved), 35);
}

#[test]
fn conditional_initialization_is_per_activation_and_excludes_unstarted_coroutines() {
    let old = r"
import asyncio
async def work(i):
    if i == 1:
        await wait(i)
    amount = await wait(i)
    return amount
later = work(3)
results = await asyncio.gather(work(1), work(2))
sum(results) + await later
";
    let a = external(start(old)).resume_pending(PrintWriter::Stdout).unwrap();
    let b = external(a).resume_pending(PrintWriter::Stdout).unwrap();
    let saved = dump("order.py", None, &[], SessionRef::Running(&b)).unwrap();
    assert_eq!(finish_async(b), MontyObject::int(15));
    let new = old
        .replace(
            "    amount =",
            "    assert 'title' not in locals()\n    title = 'abc'\n    amount =",
        )
        .replace("return amount", "return len(title)");
    let mut title = initial("title", SnapshotValue::String("a long saved string".to_owned()));
    title.after = Some(u32::try_from(new.find("    amount =").unwrap()).unwrap());
    let patched = patch_snapshot_with_locals(&saved, None, old, &new, &[title]).unwrap();
    assert_eq!(finish_async(load(&patched)), MontyObject::int(25));
}
