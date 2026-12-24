//! Offline transformation of a trusted dump. This command never starts a
//! session or evaluates the replacement source. Use pipes for both source
//! and state so neither appears in the process arguments.

use std::{
    io::{self, BufRead, Write},
    process::ExitCode,
};

use monty::{SnapshotLocal, patch_snapshot_with_locals};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    module: Option<String>,
    old_source: String,
    new_source: String,
    #[serde(default)]
    locals: Vec<SnapshotLocal>,
}

/// Separate a rejected transformation from a worker or pipe failure.
pub(crate) fn run() -> ExitCode {
    match transform(io::stdin().lock(), io::stdout().lock()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("snapshot I/O failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn transform(mut input: impl BufRead, mut output: impl Write) -> io::Result<ExitCode> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    let request: Request = serde_json::from_str(&line)?;
    let mut dump = Vec::new();
    input.read_to_end(&mut dump)?;
    match patch_snapshot_with_locals(
        &dump,
        request.module.as_deref(),
        &request.old_source,
        &request.new_source,
        &request.locals,
    ) {
        Ok(updated) => {
            output.write_all(&updated)?;
            output.flush()?;
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => {
            eprintln!("snapshot rejected: {err}");
            Ok(ExitCode::from(3))
        }
    }
}
