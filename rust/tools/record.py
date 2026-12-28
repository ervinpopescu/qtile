"""Record only test-body actions from the headless reference fixture."""

import asyncio
import json
from pathlib import Path

import pytest
from snapshot import configuration, observe


def command_action(selectors, name, args, kwargs, lifted):
    if name == "items" and len(args) == 1 and isinstance(args[0], str) and not kwargs:
        return None
    if args or kwargs:
        raise ValueError(f"unsupported pilot arguments: {name}")
    # Root info changes the log level. Only object info is a read.
    if name == "commands" or (selectors and name == "info"):
        return None
    if not selectors and name in {"get_groups", "get_screens", "windows", "sync"}:
        return None
    layout = selectors == [("layout", None)] and name in {"up", "down", "swap_column_left"}
    root = not selectors and name == "next_layout"
    if not (layout or root):
        raise ValueError(f"unsupported pilot command: {name}")
    return [selectors, name, list(args), kwargs, lifted]


def pytest_addoption(parser):
    parser.addoption("--record-dir", type=Path)


@pytest.hookimpl(wrapper=True)
def pytest_runtest_call(item):
    # TestManager has already started the compositor and discovered its display.
    from libqtile.ipc import Client

    manager = item.funcargs["manager"]
    config = item.callspec.params["manager"]
    observer = Client(manager.sockfile, is_json=True)
    processes = {}
    steps = []

    def state():
        return asyncio.run(observe(observer, set(processes.values())))

    initial = configuration(config, state())
    open_window = manager.test_window
    kill_window = manager.kill_window
    interface = manager.c._command
    execute = interface.execute

    def opened(name):
        if not isinstance(name, str) or not name or name in processes.values():
            raise ValueError("expected a unique fixture window name")
        proc = open_window(name)
        processes[proc] = name
        steps.append((["open_window", name], state()))
        return proc

    def closed(proc):
        name = processes[proc]
        kill_window(proc)
        del processes[proc]
        steps.append((["kill_window", name], state()))

    def dispatched(call, args, kwargs):
        action = command_action(call.selectors, call.name, args, kwargs, call.lifted)
        result = execute(call, args, kwargs)
        if action is not None:
            steps.append((action, state()))
        return result

    # Patch only the fixture's command interface. The observer and the manager's
    # client-count checks must never generate actions of their own.
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(manager, "test_window", opened)
        patch.setattr(manager, "kill_window", closed)
        patch.setattr(interface, "execute", dispatched)
        result = yield

    if not steps:
        raise ValueError("test produced no recordable actions")
    output = item.config.getoption("--record-dir")
    (output / "config.toml").write_text(initial)
    with (output / "steps.jsonl").open("x") as stream:
        for action, snapshot in steps:
            print(json.dumps({"do": action}, allow_nan=False), file=stream)
            print(json.dumps({"state": snapshot}, allow_nan=False), file=stream)
    return result
