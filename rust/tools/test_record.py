"""Recorder boundary tests and an independent check of a real Max recording."""

import asyncio
import json
import sys
import tomllib
from pathlib import Path

import pytest
from record import command_action
from snapshot import settled


def test_keep_only_supported_mutations():
    selectors = [("layout", None)]
    assert command_action(selectors, "up", (), {}, False) == [selectors, "up", [], {}, False]
    assert command_action(selectors, "info", (), {}, False) is None
    assert command_action([], "items", ("window",), {}, False) is None
    for name in ("commands", "sync", "get_groups", "windows"):
        assert command_action([], name, (), {}, False) is None
    for name in ("eval", "function", "unknown", "up", "info"):
        with pytest.raises(ValueError):
            command_action([], name, (), {}, False)
    with pytest.raises(ValueError):
        command_action(selectors, "up", (object(),), {}, True)


def test_wait_for_expected_clients_and_two_equal_states():
    states = iter([{}, {}, {"one": 1}, {"one": 2}, {"one": 2}])

    async def read():
        return {"windows": next(states)}

    assert asyncio.run(settled(read, {"one"})) == {"windows": {"one": 2}}


def verify_max(directory):
    config = tomllib.loads((directory / "config.toml").read_text())
    assert config["screen"] == [{"width": 800, "height": 600}]
    assert [g["name"] for g in config["group"]] == list("abcd")
    assert [g["layout_index"] for g in config["group"]] == [0] * 4
    assert config["layout"] == [
        {"type": "max"},
        {"type": "max", "margin": 5},
        {"type": "max", "margin": 5, "border_width": 5},
    ]
    lines = [json.loads(line) for line in (directory / "steps.jsonl").read_text().splitlines()]
    assert len(lines) == 12
    actions = [line["do"] for line in lines[::2]]
    states = [line["state"] for line in lines[1::2]]
    names = ["one", "two", "three"]
    assert actions[:3] == [["open_window", name] for name in names]
    assert actions[3:] == [[[["layout", None]], n, [], {}, False] for n in ("up", "down", "down")]
    assert [s["focus"] for s in states] == names + ["two", "three", "one"]
    for i, state in enumerate(states):
        clients = names[: i + 1]
        assert list(state["groups"]) == list("abcd")
        group = state["groups"]["a"]
        assert group["windows"] == clients
        assert group["layout_index"] == 0
        assert len(group["layouts"]) == 3
        assert all(layout["clients"] == clients for layout in group["layouts"])
        assert set(state["windows"]) == set(clients)
        for name, win in state["windows"].items():
            assert win["visible"] == (name == state["focus"])
            assert [win[k] for k in ("x", "y", "width", "height")] == [0, 0, 800, 600]
        assert state["screens"][0]["group"] == "a"


if __name__ == "__main__":
    verify_max(Path(sys.argv[1]))
    print("Max: three opens, three commands, six states; focus two -> three -> one")
