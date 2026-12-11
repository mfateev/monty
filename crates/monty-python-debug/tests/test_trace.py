from __future__ import annotations

import os

import pytest
from pydantic_monty_debug import DebugSession, TraceOptions


@pytest.fixture
def trace_binary() -> str:
    path = os.environ.get('MONTY_TRACE_BINARY')
    if not path:
        pytest.skip('set MONTY_TRACE_BINARY to a monty binary built with debug-trace')
    return path


def test_same_line_bindings_and_alias_mutation(trace_binary: str) -> None:
    session = DebugSession(
        'x = 1; x = 2; del x\nitems = []; alias = items; items.append(1)\n42',
        trace=TraceOptions(),
        binary_path=trace_binary,
    )
    assert session.start() == {'kind': 'complete', 'value': 42}
    page = session.read_trace()
    changes = [event for event in page['events'] if event['kind'] == 'binding_change']
    x = [event for event in changes if event['name'] == 'x']
    assert [event['after'] for event in x] == [
        {'kind': 'scalar', 'type': 'int', 'value': 1},
        {'kind': 'scalar', 'type': 'int', 'value': 2},
        {'kind': 'missing'},
    ]
    assert x[0]['before'] == {'kind': 'missing'}
    assert x[1]['before'] == x[0]['after']
    items = next(event for event in changes if event['name'] == 'items')
    alias = next(event for event in changes if event['name'] == 'alias')
    mutation = next(event for event in page['events'] if event['kind'] == 'object_change' and event['operation'] == 'list.append')
    assert items['after']['object_id'] == alias['after']['object_id'] == mutation['object_id']
    assert mutation['after']['items'] == [{'kind': 'scalar', 'type': 'int', 'value': 1}]
    assert [event['seq'] for event in page['events']] == list(range(1, page['last_seq'] + 1))


def test_branch_and_recursive_frames(trace_binary: str) -> None:
    source = 'def f(n):\n    if n: return f(n - 1)\n    return 7\nf(3)'
    session = DebugSession(source, trace=TraceOptions(), binary_path=trace_binary)
    assert session.start() == {'kind': 'complete', 'value': 7}
    events = session.read_trace()['events']
    frames = [event for event in events if event['kind'] == 'frame_enter' and event['function_name'] == 'f']
    assert len(frames) == 4
    assert len({event['frame_id'] for event in frames}) == 4
    assert [event['arguments']['n']['value'] for event in frames] == [3, 2, 1, 0]
    branches = [event for event in events if event['kind'] == 'branch' and event['reason'] == 'condition']
    assert [event['outcome'] for event in branches] == [True, True, True, False]


def test_async_tasks_keep_distinct_trace_ids(trace_binary: str) -> None:
    source = (
        'import asyncio\n'
        'async def probe(label):\n    value = label\n    return value\n'
        'async def main():\n'
        '    first = asyncio.create_task(probe("A"))\n'
        '    second = asyncio.create_task(probe("B"))\n'
        '    return await asyncio.gather(first, second)\n'
        'await main()'
    )
    session = DebugSession(source, trace=TraceOptions(), binary_path=trace_binary)
    assert session.start()['value'] == ['A', 'B']
    frames = [event for event in session.read_trace()['events'] if event['kind'] == 'frame_enter' and event['function_name'] == 'probe']
    assert len(frames) == 2
    assert len({event['task_id'] for event in frames}) == 2
    assert len({event['frame_id'] for event in frames}) == 2


def test_host_pause_output_and_trace_cursor(trace_binary: str) -> None:
    source = 'import sys\nprint("out", end="")\nprint("err", file=sys.stderr)\nanswer = host(3)\nanswer'
    session = DebugSession(source, inputs={'host': lambda value: value}, trace=TraceOptions(), binary_path=trace_binary)
    call = session.start()
    assert call['kind'] == 'function_call'
    first = session.read_trace()
    output = [(event['stream'], event['text']) for event in first['events'] if event['kind'] == 'output_chunk']
    assert output == [('stdout', 'out'), ('stderr', 'err'), ('stderr', '\n')]
    start = next(event for event in first['events'] if event['kind'] == 'host_call_start')
    assert start['call_id'] == call['call_id']
    assert session.read_trace() == first
    session.ack_trace(first['last_seq'])
    assert session.read_trace(after_seq=first['last_seq'])['events'] == []
    assert session.current() == call
    assert session.resume(9) == {'kind': 'complete', 'value': 9}
    second = session.read_trace(after_seq=first['last_seq'])
    settle = next(event for event in second['events'] if event['kind'] == 'host_call_settle')
    assert settle['call_id'] == call['call_id']
    assert settle['outcome']['value'] == {'kind': 'scalar', 'type': 'int', 'value': 9}
    assert second['events'][0]['seq'] == first['last_seq'] + 1


def test_pending_futures_settle_by_call_id(trace_binary: str) -> None:
    source = 'import asyncio\nasync def f(x): return await host(x)\nawait asyncio.gather(f(1), f(2))'
    session = DebugSession(source, inputs={'host': lambda value: value}, trace=TraceOptions(), binary_path=trace_binary)
    first = session.start()
    second = session.resume_pending()
    assert first['kind'] == second['kind'] == 'function_call'
    waiting = session.resume_pending()
    assert waiting['kind'] == 'resolve_futures'
    assert set(waiting['pending_call_ids']) == {first['call_id'], second['call_id']}
    waiting = session.resume_futures({second['call_id']: 20})
    assert waiting['pending_call_ids'] == [first['call_id']]
    assert session.resume_futures({first['call_id']: 10}) == {'kind': 'complete', 'value': [10, 20]}
    settles = [event for event in session.read_trace()['events'] if event['kind'] == 'host_call_settle']
    assert [event['call_id'] for event in settles] == [second['call_id'], first['call_id']]
    assert [event['outcome']['value']['value'] for event in settles] == [20, 10]


def test_partial_dict_update_survives_exception(trace_binary: str) -> None:
    source = """d = {}
def pairs():
    yield ('a', 1)
    yield ('b', 2)
    raise ValueError('stop')
try:
    d.update(pairs())
except ValueError:
    pass
d
"""
    session = DebugSession(source, trace=TraceOptions(), binary_path=trace_binary)
    assert session.start() == {'kind': 'complete', 'value': {'a': 1, 'b': 2}}
    events = session.read_trace()['events']
    writes = [event for event in events if event['kind'] == 'object_change' and event['operation'] == 'dict.set']
    assert len(writes) == 2
    assert writes[0]['object_id'] == writes[1]['object_id']
    assert len(writes[0]['after']['entries']) == 1
    assert len(writes[1]['after']['entries']) == 2
    assert writes[0]['frame_id'] == writes[1]['frame_id']
    assert any(event['kind'] == 'branch' and event['reason'] == 'exception' for event in events)


def test_page_retry_ack_and_truncation(trace_binary: str) -> None:
    source = '\n'.join(f'x = {i}' for i in range(100)) + '\nx'
    session = DebugSession(source, trace=TraceOptions(), binary_path=trace_binary)
    assert session.start()['value'] == 99
    with pytest.raises(ValueError, match='PageTooSmall'):
        session.read_trace(max_bytes=20)
    first = session.read_trace(max_bytes=2048)
    assert first['has_more']
    assert first == session.read_trace(max_bytes=2048)
    with pytest.raises(ValueError, match='PageSizeMismatch'):
        session.read_trace(max_bytes=4096)
    session.ack_trace(first['events'][0]['seq'])
    suffix = session.read_trace(after_seq=first['events'][0]['seq'], max_bytes=2048)
    assert suffix['events'] == first['events'][1:]
    session.ack_trace(suffix['last_seq'])
    cursor = suffix['last_seq']
    all_events = first['events'][:1] + suffix['events']
    while True:
        page = session.read_trace(after_seq=cursor, max_bytes=2048)
        if not page['events']:
            break
        all_events.extend(page['events'])
        cursor = page['last_seq']
        session.ack_trace(cursor)
    assert [event['seq'] for event in all_events] == list(range(1, cursor + 1))

    bounded = DebugSession('x = 1\nx = 2\nx', trace=TraceOptions(max_events=3), binary_path=trace_binary)
    assert bounded.start()['value'] == 2
    kinds = [event['kind'] for event in bounded.read_trace()['events']]
    assert kinds[-1] == 'trace_truncated'
    assert kinds.count('trace_truncated') == 1


def test_statement_boundaries_and_native_gap(trace_binary: str) -> None:
    source = (
        'import io\n'
        'stream = io.StringIO()\n'
        'writer = stream.write\n'
        'for i in range(3):\n'
        '    if i == 0: continue\n'
        '    if i == 2: break\n'
        '    writer("a")\n'
        'stream.write("b")\n'
        'stream.getvalue()'
    )
    session = DebugSession(source, trace=TraceOptions(), binary_path=trace_binary)
    assert session.start() == {'kind': 'complete', 'value': 'ab'}
    events = session.read_trace()['events']
    loop_span = source.index('range(3)')
    loop_enters = [
        event for event in events
        if event['kind'] == 'statement_before'
        and event['position']['filename'] == 'main.py'
        and event['position']['start'] <= loop_span < event['position']['end']
    ]
    assert len(loop_enters) == 3
    exits = [event['exit_kind'] for event in events if event['kind'] == 'statement_after']
    assert 'continue' in exits
    assert 'break' in exits
    assert sum(event['kind'] == 'trace_gap' and event['reason'] == 'native_mutable_method_effect' for event in events) >= 2


def test_trace_toggle_preserves_host_suspensions(trace_binary: str) -> None:
    source = 'x = host(4)\nif x: print("yes")\nx'
    results = []
    for trace in (None, TraceOptions()):
        session = DebugSession(source, inputs={'host': lambda x: x}, trace=trace, binary_path=trace_binary)
        call = session.start()
        assert call['kind'] == 'function_call'
        result = session.resume(7)
        results.append((call['call_id'], call['args'], result))
        if trace is not None:
            assert any(event['kind'] == 'output_chunk' for event in session.read_trace()['events'])
    assert results[0] == results[1]


def test_cycles_and_value_limit(trace_binary: str) -> None:
    session = DebugSession('x = []\nx.append(x)\n1', trace=TraceOptions(), binary_path=trace_binary)
    assert session.start()['value'] == 1
    changes = [event for event in session.read_trace()['events'] if event['kind'] == 'object_change']
    changed = next(event for event in changes if event['operation'] == 'list.append')
    assert changed['after']['items'] == [{'kind': 'ref', 'object_id': changed['object_id']}]

    limited = DebugSession(
        'x = "a" * 2000\ny = 3\ny',
        trace=TraceOptions(max_value_bytes=512, max_event_bytes=1024),
        binary_path=trace_binary,
    )
    assert limited.start()['value'] == 3
    bindings = [event for event in limited.read_trace()['events'] if event['kind'] == 'binding_change']
    assert next(event for event in bindings if event['name'] == 'x')['after']['reason'] == 'value_limit'
    assert next(event for event in bindings if event['name'] == 'y')['after']['value'] == 3


def test_name_lookup_and_error_keep_trace(trace_binary: str) -> None:
    session = DebugSession('value = missing_name\nvalue', trace=TraceOptions(), binary_path=trace_binary)
    event = session.start()
    assert event['kind'] == 'name_lookup'
    assert session.resume(8) == {'kind': 'complete', 'value': 8}
    events = session.read_trace()['events']
    start = next(event for event in events if event['kind'] == 'name_lookup_start')
    settle = next(event for event in events if event['kind'] == 'name_lookup_settle')
    assert settle['suspension_id'] == start['suspension_id']
    assert settle['outcome']['value']['value'] == 8

    failed = DebugSession('host()', inputs={'host': lambda: None}, trace=TraceOptions(), binary_path=trace_binary)
    call = failed.start()
    assert call['kind'] == 'function_call'
    assert failed.resume_error(ValueError('boom'))['kind'] == 'error'
    events = failed.read_trace()['events']
    assert any(event['kind'] == 'host_call_settle' and event['outcome']['status'] == 'error' for event in events)
    assert any(event['kind'] == 'frame_exit' and 'error' in event for event in events)
