"""Check the in-process Python debugger after installing pydantic-monty-debug from this checkout."""

from __future__ import annotations

from pydantic_monty_debug import DebugSession


def main() -> None:
    session = DebugSession('x = 1\ny = x + 1\ny', script_name='spike.py')
    assert session.set_breakpoint(2)

    stop = session.start()
    assert stop['kind'] == 'breakpoint'
    assert stop['position']['filename'] == 'spike.py'
    assert 6 <= stop['position']['start'] < 15  # an instruction on line 2, not the whole statement
    assert stop['frames'][0]['function_name'] == '<module>'
    assert stop['locals']['x'] == 1
    assert 'y' not in stop['locals']
    assert session.current()['kind'] == 'breakpoint'

    assert session.resume() == {'kind': 'complete', 'value': 2}

    failed = DebugSession('def fail():\n    return 1 / 0\nfail()', script_name='spike.py')
    error = failed.start()
    assert error['kind'] == 'error'
    assert error['exception_type'] == 'ZeroDivisionError'
    assert error['location']['filename'] == 'spike.py'
    assert error['location']['line'] == 2
    print('Python debugger spike passed')


if __name__ == '__main__':
    main()
