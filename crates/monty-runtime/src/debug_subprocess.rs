//! One debugger VM per subprocess. Only bounded value snapshots cross the pipe.

#[cfg(feature = "debug-trace")]
use std::borrow::Cow;
use std::{
    io::{self, Read, Write},
    process::ExitCode,
    time::Duration,
};

#[cfg(feature = "debug-trace")]
use monty::debug_trace::{ReadError, TraceHandle};
use monty::{MontyRun, RunProgress};
#[cfg(feature = "debug-trace")]
use monty_types::MontyObject;
#[cfg(feature = "debug-trace")]
use monty_types::PrintWriterCallback;
#[cfg(feature = "debug-trace")]
use monty_types::unstable::{MontyNode, root_node};
use monty_types::{
    CompileOptions, ExtFunctionResult, MontyException, NameLookupResult, PrintWriter, ResourceLimits, ResourceTracker,
    debug_protocol::{Answer, Command, Event, Frame, MAX_FRAME, Response, VERSION},
    memory_limit_with_headroom,
};
#[cfg(feature = "debug-trace")]
use serde_json::{Map, Value, json};

#[cfg(feature = "debug-trace")]
fn trace_wire_value(value: &MontyObject) -> Value {
    match root_node(value) {
        MontyNode::None => json!({"kind": "scalar", "type": "NoneType", "value": null}),
        MontyNode::Bool(value) => json!({"kind": "scalar", "type": "bool", "value": value}),
        MontyNode::Int(value) => json!({"kind": "scalar", "type": "int", "value": value}),
        MontyNode::BigInt(value) => {
            json!({"kind": "scalar", "type": "int", "encoding": "decimal", "value": value.to_string()})
        }
        MontyNode::Float(value) if value.is_finite() => json!({"kind": "scalar", "type": "float", "value": value}),
        MontyNode::Float(value) => {
            json!({"kind": "scalar", "type": "float", "value": if value.is_nan() { "nan" } else if value.is_sign_positive() { "inf" } else { "-inf" }})
        }
        MontyNode::String(value) => json!({"kind": "scalar", "type": "str", "value": value}),
        MontyNode::Bytes(value) => {
            let mut hex = String::with_capacity(value.len().saturating_mul(2));
            for byte in value {
                use std::fmt::Write as _;
                let _ = write!(hex, "{byte:02x}");
            }
            json!({"kind": "scalar", "type": "bytes", "encoding": "hex", "value": hex})
        }
        _ => json!({"kind": "unavailable", "reason": "wire_container_or_host_object"}),
    }
}

#[cfg(feature = "debug-trace")]
#[derive(Clone, Copy)]
enum PendingTrace {
    Host(u32),
    Name(u64),
}

#[cfg(feature = "debug-trace")]
enum TraceSettlements {
    None,
    Current(Value),
    Futures(Vec<(u32, Value)>),
}

struct Session {
    runner: Option<MontyRun>,
    progress: Option<RunProgress>,
    max_duration: Duration,
    max_memory: Option<usize>,
    remaining_resumes: usize,
    #[cfg(feature = "debug-trace")]
    trace: Option<TraceHandle>,
    #[cfg(feature = "debug-trace")]
    pending_trace: Option<PendingTrace>,
    #[cfg(feature = "debug-trace")]
    next_suspension_id: u64,
}

#[cfg(feature = "debug-trace")]
struct TraceOutput(TraceHandle);

#[cfg(feature = "debug-trace")]
impl PrintWriterCallback for TraceOutput {
    fn stdout_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.0.record_output("stdout", &output);
        Ok(())
    }

    fn stdout_push(&mut self, end: char) -> Result<(), MontyException> {
        self.0.record_output("stdout", &end.to_string());
        Ok(())
    }

    fn stderr_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.0.record_output("stderr", &output);
        Ok(())
    }

    fn stderr_push(&mut self, end: char) -> Result<(), MontyException> {
        self.0.record_output("stderr", &end.to_string());
        Ok(())
    }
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
        trace,
    } = command
    {
        if session.is_some() || version != VERSION {
            return Response::ApiError("debug worker protocol or lifecycle mismatch".into());
        }
        if !max_duration_secs.is_finite() || max_duration_secs <= 0.0 || max_resumes == 0 {
            return Response::ApiError("invalid debugger limits".into());
        }
        if let Some(options) = &trace
            && let Err(message) = options.validate()
        {
            return Response::ApiError(message.into());
        }
        #[cfg(not(feature = "debug-trace"))]
        if trace.is_some() {
            return Response::ApiError("debug tracing requires a trace-enabled runtime build".into());
        }
        #[cfg(feature = "debug-trace")]
        let trace = trace.map(TraceHandle::new);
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
            #[cfg(feature = "debug-trace")]
            trace,
            #[cfg(feature = "debug-trace")]
            pending_trace: None,
            #[cfg(feature = "debug-trace")]
            next_suspension_id: 1,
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
            session.run_turn(|print| runner.start(inputs, ResourceTracker::new(limits), print))
        }
        Command::Resume(value) => {
            #[cfg(feature = "debug-trace")]
            let settlement = TraceSettlements::Current(
                json!({"status": "value", "value": trace_wire_value(&value), "wire_value": &value}),
            );
            session.resume_with(
                |progress, print| match progress {
                    RunProgress::Breakpoint(stop) => stop.resume(print),
                    RunProgress::FunctionCall(call) => call.resume(value, print),
                    RunProgress::NameLookup(lookup) => lookup.resume(value, print),
                    RunProgress::OsCall(call) => call.resume(value, print),
                    _ => unreachable!("validated before taking progress"),
                },
                |progress| !matches!(progress, RunProgress::Complete(_) | RunProgress::ResolveFutures(_)),
                #[cfg(feature = "debug-trace")]
                settlement,
            )
        }
        Command::ResumeUndefined => session.resume_with(
            |progress, print| match progress {
                RunProgress::NameLookup(lookup) => lookup.resume(NameLookupResult::Undefined, print),
                RunProgress::OsCall(call) => {
                    let answer = call.function_call.no_handler_result();
                    call.resume(answer, print)
                }
                _ => unreachable!("validated before taking progress"),
            },
            |progress| matches!(progress, RunProgress::NameLookup(_) | RunProgress::OsCall(_)),
            #[cfg(feature = "debug-trace")]
            TraceSettlements::Current(json!({"status": "undefined"})),
        ),
        Command::ResumeError(error) => {
            #[cfg(feature = "debug-trace")]
            let settlement = TraceSettlements::Current(json!({"status": "error", "wire_error": &error}));
            session.resume_with(
                |progress, print| match progress {
                    RunProgress::FunctionCall(call) => call.resume(ExtFunctionResult::Error(error), print),
                    RunProgress::NameLookup(lookup) => lookup.resume(NameLookupResult::Error(error), print),
                    RunProgress::OsCall(call) => call.resume(ExtFunctionResult::Error(error), print),
                    _ => unreachable!("validated before taking progress"),
                },
                |progress| {
                    matches!(
                        progress,
                        RunProgress::FunctionCall(_) | RunProgress::NameLookup(_) | RunProgress::OsCall(_)
                    )
                },
                #[cfg(feature = "debug-trace")]
                settlement,
            )
        }
        Command::ResumePending => session.resume_with(
            |progress, print| match progress {
                RunProgress::FunctionCall(call) => call.resume_pending(print),
                _ => unreachable!("validated before taking progress"),
            },
            |progress| matches!(progress, RunProgress::FunctionCall(_)),
            #[cfg(feature = "debug-trace")]
            TraceSettlements::None,
        ),
        Command::ResumeFutures(results) => {
            #[cfg(feature = "debug-trace")]
            let future_settlements = results
                .iter()
                .map(|(id, answer)| {
                    let outcome = match answer {
                        Answer::Value(value) => {
                            json!({"status": "value", "value": trace_wire_value(value), "wire_value": value})
                        }
                        Answer::Error(error) => json!({"status": "error", "wire_error": error}),
                    };
                    (*id, outcome)
                })
                .collect::<Vec<_>>();
            session.resume_with(
                |progress, print| match progress {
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
                        print,
                    ),
                    _ => unreachable!("validated before taking progress"),
                },
                |progress| matches!(progress, RunProgress::ResolveFutures(_)),
                #[cfg(feature = "debug-trace")]
                TraceSettlements::Futures(future_settlements),
            )
        }
        Command::ReadTrace { after_seq, max_bytes } => {
            #[cfg(feature = "debug-trace")]
            {
                let Some(trace) = &session.trace else {
                    return Response::ApiError("trace mode is not enabled".into());
                };
                match trace.read_page(after_seq, max_bytes) {
                    Ok(page) => Response::TracePage(page),
                    Err(ReadError::PageTooSmall(required_bytes)) => Response::PageTooSmall { required_bytes },
                    Err(ReadError::PageSizeMismatch) => Response::PageSizeMismatch,
                    Err(error) => Response::ApiError(format!("trace read failed: {error:?}")),
                }
            }
            #[cfg(not(feature = "debug-trace"))]
            {
                let _ = (after_seq, max_bytes);
                Response::ApiError("debug tracing requires a trace-enabled runtime build".into())
            }
        }
        Command::AckTrace { through_seq } => {
            #[cfg(feature = "debug-trace")]
            {
                let Some(trace) = &session.trace else {
                    return Response::ApiError("trace mode is not enabled".into());
                };
                trace
                    .ack(through_seq)
                    .map_or_else(|error| Response::ApiError(error.into()), |()| Response::TraceAck)
            }
            #[cfg(not(feature = "debug-trace"))]
            {
                let _ = through_seq;
                Response::ApiError("debug tracing requires a trace-enabled runtime build".into())
            }
        }
        Command::Init { .. } => unreachable!(),
    }
}

impl Session {
    #[cfg(feature = "debug-trace")]
    fn trace_start_event(&mut self, event: &Event) {
        let Some(trace) = &self.trace else { return };
        self.pending_trace = None;
        let mut fields = Map::new();
        match event {
            Event::FunctionCall {
                function_name,
                call_id,
                position,
                args,
            }
            | Event::OsCall {
                function_name,
                call_id,
                position,
                args,
            } => {
                self.pending_trace = Some(PendingTrace::Host(*call_id));
                fields.insert("function_name".into(), json!(function_name));
                fields.insert("call_id".into(), json!(call_id));
                fields.insert("position".into(), json!(position));
                fields.insert("wire_args".into(), json!(args));
                fields.insert(
                    "call_type".into(),
                    json!(if matches!(event, Event::OsCall { .. }) {
                        "os"
                    } else {
                        "function"
                    }),
                );
                trace.record("host_call_start", fields);
            }
            Event::NameLookup {
                name,
                object_id,
                position,
            } => {
                let suspension_id = self.next_suspension_id;
                self.next_suspension_id = self.next_suspension_id.saturating_add(1);
                self.pending_trace = Some(PendingTrace::Name(suspension_id));
                fields.insert("name".into(), json!(name));
                fields.insert("object_id".into(), json!(object_id));
                fields.insert("suspension_id".into(), json!(suspension_id));
                fields.insert("position".into(), json!(position));
                trace.record("name_lookup_start", fields);
            }
            _ => {}
        }
    }

    #[cfg(feature = "debug-trace")]
    fn trace_settle(&mut self, settlements: TraceSettlements) {
        let Some(trace) = &self.trace else { return };
        match settlements {
            TraceSettlements::None => {}
            TraceSettlements::Current(outcome) => {
                let Some(pending) = self.pending_trace.take() else {
                    return;
                };
                let mut fields = Map::new();
                fields.insert("outcome".into(), outcome);
                match pending {
                    PendingTrace::Host(id) => {
                        fields.insert("call_id".into(), json!(id));
                        trace.record("host_call_settle", fields);
                    }
                    PendingTrace::Name(id) => {
                        fields.insert("suspension_id".into(), json!(id));
                        trace.record("name_lookup_settle", fields);
                    }
                }
            }
            TraceSettlements::Futures(results) => {
                for (id, outcome) in results {
                    let mut fields = Map::new();
                    fields.insert("call_id".into(), json!(id));
                    fields.insert("outcome".into(), outcome);
                    trace.record("host_call_settle", fields);
                }
            }
        }
    }

    fn resume_with(
        &mut self,
        f: impl FnOnce(RunProgress, PrintWriter<'_>) -> Result<RunProgress, MontyException>,
        valid: impl FnOnce(&RunProgress) -> bool,
        #[cfg(feature = "debug-trace")] settlements: TraceSettlements,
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
        #[cfg(feature = "debug-trace")]
        self.trace_settle(settlements);
        let progress = self.progress.take().expect("validated above");
        self.run_turn(|print| f(progress, print))
    }

    fn run_turn(&mut self, f: impl FnOnce(PrintWriter<'_>) -> Result<RunProgress, MontyException>) -> Response {
        #[cfg(feature = "debug-trace")]
        if let Some(trace) = self.trace.clone() {
            let mut output = TraceOutput(trace.clone());
            let result = trace.activate(|| f(PrintWriter::Callback(&mut output)));
            return self.store(result);
        }
        self.store(f(PrintWriter::Disabled))
    }

    fn store(&mut self, result: Result<RunProgress, MontyException>) -> Response {
        match result {
            Ok(progress) => {
                let event = event_from_progress(&progress);
                #[cfg(feature = "debug-trace")]
                self.trace_start_event(&event);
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
