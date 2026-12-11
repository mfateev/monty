"""Native subprocess debugger API."""

from typing import Any, Literal, TypedDict

class SourcePosition(TypedDict):
    filename: str
    start: int
    end: int

class DebugFrame(TypedDict):
    function_name: str
    position: SourcePosition

class BreakpointEvent(TypedDict):
    kind: Literal['breakpoint']
    task_id: int
    position: SourcePosition
    frames: list[DebugFrame]
    locals: dict[str, Any]
    globals: dict[str, Any]

class CompleteEvent(TypedDict):
    kind: Literal['complete']
    value: Any

class ErrorFrame(TypedDict):
    filename: str
    function_name: str
    line: int
    column: int
    end_line: int
    end_column: int

class ErrorEvent(TypedDict):
    kind: Literal['error']
    exception_type: str
    message: str | None
    location: ErrorFrame | None
    frames: list[ErrorFrame]

class FunctionCallEvent(TypedDict):
    kind: Literal['function_call']
    function_name: str
    call_id: int
    position: SourcePosition
    args: list[Any]
    kwargs: dict[str, Any]

class NameLookupEvent(TypedDict):
    kind: Literal['name_lookup']
    name: str
    position: SourcePosition
    object_id: str | None

class OsCallEvent(TypedDict):
    kind: Literal['os_call']
    function_name: str
    call_id: int
    position: SourcePosition
    args: list[Any]
    kwargs: dict[str, Any]

class ResolveFuturesEvent(TypedDict):
    kind: Literal['resolve_futures']
    pending_call_ids: list[int]
    position: SourcePosition

DebugEvent = (
    BreakpointEvent
    | CompleteEvent
    | ErrorEvent
    | FunctionCallEvent
    | NameLookupEvent
    | OsCallEvent
    | ResolveFuturesEvent
)

class TraceOptions:
    statements: bool
    changes: bool
    branches: bool
    max_events: int
    max_bytes: int
    max_value_bytes: int
    max_event_bytes: int
    def __init__(self, *, statements: bool = True, changes: bool = True, branches: bool = True,
                 max_events: int = 100_000, max_bytes: int = 32_000_000,
                 max_value_bytes: int = 65_536, max_event_bytes: int = 524_288) -> None: ...

class TracePage(TypedDict):
    events: list[dict[str, Any]]
    last_seq: int
    has_more: bool

class DebugSession:
    """One worker-backed Monty run with optional breakpoints and trace collection."""

    def __init__(
        self,
        source: str,
        *,
        script_name: str = 'main.py',
        inputs: dict[str, Any] | None = None,
        max_duration_secs: float = 30.0,
        max_resumes: int = 1000,
        max_memory: int | None = None,
        binary_path: str | None = None,
        request_timeout_secs: float = 60.0,
        trace: TraceOptions | None = None,
    ) -> None: ...
    def set_breakpoint(self, line: int) -> bool: ...
    def start(self) -> DebugEvent: ...
    def current(self) -> DebugEvent: ...
    def resume(self, value: Any = None) -> DebugEvent: ...
    def resume_undefined(self) -> DebugEvent: ...
    def resume_error(self, error: BaseException) -> DebugEvent: ...
    def resume_pending(self) -> DebugEvent: ...
    def resume_futures(self, results: dict[int, Any]) -> DebugEvent: ...
    def read_trace(self, *, after_seq: int = 0, max_bytes: int = 1_048_576) -> TracePage: ...
    def ack_trace(self, through_seq: int) -> None: ...
