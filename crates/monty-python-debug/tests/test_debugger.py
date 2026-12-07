from __future__ import annotations

from dataclasses import dataclass

import pytest
from pydantic_monty_debug import DebugSession

from pydantic_monty import ClassInstance


def test_breakpoint_exposes_copies_and_resumes() -> None:
    session = DebugSession('x = 1\ny = x + 1\ny', script_name='debug.py')
    assert session.set_breakpoint(2)
    assert not session.set_breakpoint(0)

    event = session.start()
    assert event['kind'] == 'breakpoint'
    assert event['task_id'] == 0
    assert event['position']['filename'] == 'debug.py'
    assert event['frames'][0]['function_name'] == '<module>'
    assert event['locals']['x'] == 1
    assert 'y' not in event['locals']
    assert session.current()['kind'] == 'breakpoint'

    event['locals']['x'] = 99
    assert session.current()['locals']['x'] == 1
    assert session.resume() == {'kind': 'complete', 'value': 2}


def test_function_frame_and_independent_sessions() -> None:
    first = DebugSession('def add(a):\n    b = a + 1\n    return b\nadd(3)')
    second = DebugSession('value = 7\nvalue')
    first.set_breakpoint(3)
    second.set_breakpoint(2)

    event = first.start()
    assert event['kind'] == 'breakpoint'
    assert [frame['function_name'] for frame in event['frames']] == ['<module>', 'add']
    assert event['locals'] == {'a': 3, 'b': 4}
    assert second.start()['kind'] == 'breakpoint'
    assert second.resume()['value'] == 7
    assert first.resume()['value'] == 4


def test_breakpoint_does_not_return_original_host_object() -> None:
    @dataclass
    class HostValue:
        secret: str

    value = HostValue('private')
    session = DebugSession('alias = item\nalias', inputs={'item': ClassInstance(value)})
    session.set_breakpoint(2)
    event = session.start()
    assert event['kind'] == 'breakpoint'
    assert event['locals']['alias'] is not value
    assert session.resume()['value'] is value


def test_single_line_loop_breaks_on_each_visit() -> None:
    session = DebugSession('x = 0\nwhile x < 2: x += 1\nx')
    session.set_breakpoint(2)
    event = session.start()
    for _ in range(3):
        assert event['kind'] == 'breakpoint'
        event = session.resume()
    assert event == {'kind': 'complete', 'value': 2}


def test_concurrent_breakpoints_have_distinct_task_ids() -> None:
    source = (
        'import asyncio\n'
        'async def probe(label):\n'
        '    value = label\n'
        '    return value\n'
        'async def main():\n'
        "    first = asyncio.create_task(probe('A'))\n"
        "    second = asyncio.create_task(probe('B'))\n"
        '    return await asyncio.gather(first, second)\n'
        'await main()\n'
    )
    session = DebugSession(source)
    session.set_breakpoint(3)
    session.set_breakpoint(4)
    event = session.start()
    stops = []
    while event['kind'] == 'breakpoint':
        stops.append((event['task_id'], event['locals']['label']))
        event = session.resume()
    assert event == {'kind': 'complete', 'value': ['A', 'B']}
    by_label: dict[str, set[int]] = {}
    for task_id, label in stops:
        by_label.setdefault(label, set()).add(task_id)
    assert len(stops) == 4
    assert len(by_label['A']) == len(by_label['B']) == 1
    assert by_label['A'] != by_label['B']
    assert 0 not in by_label['A'] | by_label['B']


def test_host_function_call_is_explicit() -> None:
    session = DebugSession('answer = host(3)\nanswer', inputs={'host': lambda x: x * 2})
    session.set_breakpoint(1)
    assert session.start()['kind'] == 'breakpoint'
    event = session.resume()
    assert event['kind'] == 'function_call'
    assert event['args'] == [3]
    assert event['kwargs'] == {}
    assert session.resume(6) == {'kind': 'complete', 'value': 6}


def test_missing_name_and_host_error() -> None:
    missing = DebugSession('missing')
    assert missing.start()['kind'] == 'name_lookup'
    missing_error = missing.resume_undefined()
    assert missing_error['kind'] == 'error'
    assert missing_error['exception_type'] == 'NameError'
    assert missing_error['location']['line'] == 1
    assert missing.current() == missing_error

    host = DebugSession('host()', inputs={'host': lambda: None})
    assert host.start()['kind'] == 'function_call'
    host_error = host.resume_error(ValueError('boom'))
    assert host_error['kind'] == 'error'
    assert host_error['exception_type'] == 'ValueError'
    assert host_error['message'] == 'boom'
    assert host_error['location']['line'] == 1


def test_terminal_error_has_innermost_source_line() -> None:
    session = DebugSession('def fail():\n    return 1 / 0\nfail()', script_name='errors.py')
    assert session.set_breakpoint(2)
    assert session.start()['kind'] == 'breakpoint'
    event = session.resume()
    assert event['kind'] == 'error'
    assert event['exception_type'] == 'ZeroDivisionError'
    assert event['location'] == event['frames'][-1]
    assert event['location']['filename'] == 'errors.py'
    assert event['location']['function_name'] == 'fail'
    assert event['location']['line'] == 2
    assert event['location']['column'] >= 1
    assert [frame['function_name'] for frame in event['frames']] == ['<module>', 'fail']
    with pytest.raises(RuntimeError, match='complete'):
        session.resume()


def test_pending_host_result() -> None:
    session = DebugSession('async def main():\n    return await host(3)\nawait main()', inputs={'host': lambda x: x})
    call = session.start()
    assert call['kind'] == 'function_call'
    waiting = session.resume_pending()
    assert waiting['kind'] == 'resolve_futures'
    assert waiting['pending_call_ids'] == [call['call_id']]
    assert session.resume_futures({call['call_id']: 6}) == {'kind': 'complete', 'value': 6}


def test_unhandled_os_call_denies_access() -> None:
    session = DebugSession("open('/tmp/x')")
    assert session.start()['kind'] == 'os_call'
    error = session.resume_undefined()
    assert error['kind'] == 'error'
    assert error['exception_type'] == 'PermissionError'
    assert error['location']['line'] == 1


def test_lifecycle_and_bounds() -> None:
    with pytest.raises(ValueError, match='max_duration_secs'):
        DebugSession('1', max_duration_secs=0)
    with pytest.raises(ValueError, match='max_duration_secs'):
        DebugSession('1', max_duration_secs=1e20)
    with pytest.raises(ValueError, match='max_resumes'):
        DebugSession('1', max_resumes=0)

    session = DebugSession('1')
    with pytest.raises(RuntimeError, match='not started'):
        session.current()
    assert session.start() == {'kind': 'complete', 'value': 1}
    with pytest.raises(RuntimeError, match='already started'):
        session.start()

    bounded = DebugSession('x = 0\nwhile x < 2: x += 1\nx', max_resumes=1)
    bounded.set_breakpoint(2)
    assert bounded.start()['kind'] == 'breakpoint'
    assert bounded.resume()['kind'] == 'breakpoint'
    with pytest.raises(RuntimeError, match='resume limit'):
        bounded.resume()


def test_worker_limits_do_not_end_the_host_process() -> None:
    limited = DebugSession("'x' * 10000000", max_memory=1024)
    event = limited.start()
    assert event['kind'] == 'error'
    assert event['exception_type'] == 'MemoryError'

    stuck = DebugSession('while True: pass', max_duration_secs=1_000_000, request_timeout_secs=2)
    with pytest.raises(RuntimeError, match='worker request timed out'):
        stuck.start()
    with pytest.raises(RuntimeError, match='no longer available'):
        stuck.current()

    assert DebugSession('40 + 2').start() == {'kind': 'complete', 'value': 42}
