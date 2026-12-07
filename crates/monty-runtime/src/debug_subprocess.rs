//! One debugger VM per subprocess. Only bounded value snapshots cross the pipe.

use std::{
    io::{self, Read, Write},
    process::ExitCode,
    time::Duration,
};

use monty::{MontyRun, RunProgress};
use monty_types::{
    CompileOptions, ExtFunctionResult, MontyException, NameLookupResult, PrintWriter, ResourceLimits, ResourceTracker,
    debug_protocol::{Answer, Command, Event, Frame, MAX_FRAME, Response, VERSION},
    memory_limit_with_headroom,
};

struct Session {
    runner: Option<MontyRun>,
    progress: Option<RunProgress>,
    max_duration: Duration,
    max_memory: Option<usize>,
    remaining_resumes: usize,
}

pub fn run() -> ExitCode {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut session: Option<Session> = None;
    loop {
        let command = match read_message(&mut input) {
            Ok(Some(command)) => command,
            Ok(None) => return ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("debug worker input: {error}");
                return ExitCode::FAILURE;
            }
        };
        let response = handle(&mut session, command);
        if let Err(error) = write_message(&mut output, &response) {
            eprintln!("debug worker output: {error}");
            return ExitCode::FAILURE;
        }
    }
}

fn handle(session: &mut Option<Session>, command: Command) -> Response {
    if let Command::Init {
        version,
        source,
        script_name,
        input_names,
        max_duration_secs,
        max_resumes,
        max_memory,
    } = command
    {
        if session.is_some() || version != VERSION {
            return Response::ApiError("debug worker protocol or lifecycle mismatch".into());
        }
        if !max_duration_secs.is_finite() || max_duration_secs <= 0.0 || max_resumes == 0 {
            return Response::ApiError("invalid debugger limits".into());
        }
        if let Err(error) = monty_alloc::set_hard_limit(memory_limit_with_headroom(max_memory, false)) {
            return Response::ApiError(error.into());
        }
        let runner = match MontyRun::new(source, &script_name, input_names, CompileOptions::default()) {
            Ok(runner) => runner,
            Err(error) => return Response::CompileError(error),
        };
        *session = Some(Session {
            runner: Some(runner),
            progress: None,
            max_duration: Duration::from_secs_f64(max_duration_secs),
            max_memory,
            remaining_resumes: max_resumes,
        });
        return Response::Ready;
    }
    let Some(session) = session.as_mut() else {
        return Response::ApiError("debug session has not been initialized".into());
    };
    match command {
        Command::SetBreakpoint(line) => session.runner.as_mut().map_or_else(
            || Response::ApiError("session has already started".into()),
            |runner| Response::Bool(runner.set_breakpoint(line)),
        ),
        Command::Start(inputs) => {
            let Some(runner) = session.runner.take() else {
                return Response::ApiError("session has already started".into());
            };
            let limits = ResourceLimits {
                max_feed_duration: Some(session.max_duration),
                max_memory: session.max_memory,
                ..ResourceLimits::default()
            };
            session.store(runner.start(inputs, ResourceTracker::new(limits), PrintWriter::Disabled))
        }
        Command::Resume(value) => session.resume_with(
            |progress| match progress {
                RunProgress::Breakpoint(stop) => stop.resume(PrintWriter::Disabled),
                RunProgress::FunctionCall(call) => call.resume(value, PrintWriter::Disabled),
                RunProgress::NameLookup(lookup) => lookup.resume(value, PrintWriter::Disabled),
                RunProgress::OsCall(call) => call.resume(value, PrintWriter::Disabled),
                _ => unreachable!("validated before taking progress"),
            },
            |progress| !matches!(progress, RunProgress::Complete(_) | RunProgress::ResolveFutures(_)),
        ),
        Command::ResumeUndefined => session.resume_with(
            |progress| match progress {
                RunProgress::NameLookup(lookup) => lookup.resume(NameLookupResult::Undefined, PrintWriter::Disabled),
                RunProgress::OsCall(call) => {
                    let answer = call.function_call.no_handler_result();
                    call.resume(answer, PrintWriter::Disabled)
                }
                _ => unreachable!("validated before taking progress"),
            },
            |progress| matches!(progress, RunProgress::NameLookup(_) | RunProgress::OsCall(_)),
        ),
        Command::ResumeError(error) => session.resume_with(
            |progress| match progress {
                RunProgress::FunctionCall(call) => call.resume(ExtFunctionResult::Error(error), PrintWriter::Disabled),
                RunProgress::NameLookup(lookup) => lookup.resume(NameLookupResult::Error(error), PrintWriter::Disabled),
                RunProgress::OsCall(call) => call.resume(ExtFunctionResult::Error(error), PrintWriter::Disabled),
                _ => unreachable!("validated before taking progress"),
            },
            |progress| {
                matches!(
                    progress,
                    RunProgress::FunctionCall(_) | RunProgress::NameLookup(_) | RunProgress::OsCall(_)
                )
            },
        ),
        Command::ResumePending => session.resume_with(
            |progress| match progress {
                RunProgress::FunctionCall(call) => call.resume_pending(PrintWriter::Disabled),
                _ => unreachable!("validated before taking progress"),
            },
            |progress| matches!(progress, RunProgress::FunctionCall(_)),
        ),
        Command::ResumeFutures(results) => session.resume_with(
            |progress| match progress {
                RunProgress::ResolveFutures(state) => state.resume(
                    results
                        .into_iter()
                        .map(|(id, answer)| {
                            (
                                id,
                                match answer {
                                    Answer::Value(value) => ExtFunctionResult::Return(value),
                                    Answer::Error(error) => ExtFunctionResult::Error(error),
                                },
                            )
                        })
                        .collect(),
                    PrintWriter::Disabled,
                ),
                _ => unreachable!("validated before taking progress"),
            },
            |progress| matches!(progress, RunProgress::ResolveFutures(_)),
        ),
        Command::Init { .. } => unreachable!(),
    }
}

impl Session {
    fn resume_with(
        &mut self,
        f: impl FnOnce(RunProgress) -> Result<RunProgress, MontyException>,
        valid: impl FnOnce(&RunProgress) -> bool,
    ) -> Response {
        if self.remaining_resumes == 0 {
            return Response::ApiError("debug session resume limit exceeded".into());
        }
        let Some(progress) = self.progress.as_ref() else {
            return Response::ApiError("session has not started or is complete".into());
        };
        if !valid(progress) {
            return Response::ApiError("invalid resume for current debugger event".into());
        }
        self.remaining_resumes -= 1;
        let progress = self.progress.take().expect("validated above");
        self.store(f(progress))
    }

    fn store(&mut self, result: Result<RunProgress, MontyException>) -> Response {
        match result {
            Ok(progress) => {
                let event = event_from_progress(&progress);
                self.progress = Some(progress);
                Response::Event(event)
            }
            Err(error) => Response::Event(Event::Error(error)),
        }
    }
}

fn event_from_progress(progress: &RunProgress) -> Event {
    match progress {
        RunProgress::Breakpoint(stop) => Event::Breakpoint {
            task_id: stop.task_id,
            position: stop.position.clone(),
            frames: stop
                .frames
                .iter()
                .map(|frame| Frame {
                    function_name: frame.function_name.clone(),
                    position: frame.position.clone(),
                })
                .collect(),
            locals: stop.locals.clone(),
            globals: stop.globals.clone(),
        },
        RunProgress::Complete(value) => Event::Complete(value.clone()),
        RunProgress::FunctionCall(call) => Event::FunctionCall {
            function_name: call.function_name.clone(),
            call_id: call.call_id,
            position: call.position.clone(),
            args: call.args.clone(),
        },
        RunProgress::NameLookup(lookup) => Event::NameLookup {
            name: lookup.name.clone(),
            object_id: lookup.object_id().map(|id| id.to_string()),
            position: lookup.position.clone(),
        },
        RunProgress::OsCall(call) => Event::OsCall {
            function_name: call.function_call.name().to_owned(),
            call_id: call.call_id,
            position: call.position.clone(),
            args: call.function_call.clone().to_args(),
        },
        RunProgress::ResolveFutures(state) => Event::ResolveFutures {
            pending_call_ids: state.pending_call_ids().to_vec(),
            position: state.position().clone(),
        },
    }
}

fn read_message(input: &mut impl Read) -> io::Result<Option<Command>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "debug request too large"));
    }
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    serde_json::from_slice(&data)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_message(output: &mut impl Write, response: &Response) -> io::Result<()> {
    let data = serde_json::to_vec(response)?;
    if data.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "debug response too large"));
    }
    output.write_all(
        &u32::try_from(data.len())
            .expect("response was frame-capped")
            .to_le_bytes(),
    )?;
    output.write_all(&data)?;
    output.flush()
}
