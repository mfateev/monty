//! The offline command accepts trusted dumps on stdin and returns a normal
//! loadable snapshot, with compatibility rejection distinct from I/O failure.

use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

use monty::{Dump, MontyRun, Session, SessionRef, dump};
use monty_types::{CompileOptions, MontyObject, PrintWriter, ResourceTracker};
use serde_json::json;

fn transform(header: &serde_json::Value, saved: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_monty"))
        .arg("patch-snapshot")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{header}").unwrap();
    input.write_all(saved).unwrap();
    drop(input);
    child.wait_with_output().unwrap()
}

#[test]
fn replace_a_suspended_function_over_pipes() {
    let old = "def cost():\n    paid = 30\n    n = quote()\n    return paid + n\ncost()";
    let new = old
        .replace("paid = 30", "fee = 99\n    paid = 0")
        .replace("paid + n", "paid - fee + n");
    let program = MontyRun::new(
        old.to_owned(),
        "order.py",
        vec!["quote".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let waiting = program
        .start(
            vec![MontyObject::function("quote", None)],
            ResourceTracker::default(),
            PrintWriter::Stdout,
        )
        .unwrap();
    let saved = dump("order.py", None, &[], SessionRef::Running(&waiting)).unwrap();
    let original = waiting
        .into_function_call()
        .unwrap()
        .resume(MontyObject::int(1), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(original.into_complete().unwrap(), MontyObject::int(31));
    let mut header = json!({
        "old_source": old,
        "new_source": new,
        "locals": [{"name": "fee", "after": new.find("fee = 99").unwrap() + 8, "value": 5}]
    });
    let patched = transform(&header, &saved);
    assert!(patched.status.success(), "{patched:?}");
    let Session::Running(progress) = Dump::load(&patched.stdout).unwrap().state else {
        panic!("expected a pending quote")
    };
    let call = progress.into_function_call().unwrap();
    let result = call.resume(MontyObject::int(1), PrintWriter::Stdout).unwrap();
    assert_eq!(result.into_complete().unwrap(), MontyObject::int(26));

    header["locals"][0]["name"] = json!("paid");
    let rejected = transform(&header, &saved);
    assert_eq!(rejected.status.code(), Some(3));
    assert_eq!(rejected.stdout, Vec::<u8>::new());
}
