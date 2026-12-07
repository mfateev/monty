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
    with pytest.raises(NameError):
        missing.resume_undefined()

    host = DebugSession('host()', inputs={'host': lambda: None})
    assert host.start()['kind'] == 'function_call'
    with pytest.raises(ValueError, match='boom'):
        host.resume_error(ValueError('boom'))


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
    with pytest.raises(PermissionError, match='Permission denied'):
        session.resume_undefined()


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
