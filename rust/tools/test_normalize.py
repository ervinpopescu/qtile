"""Test the recorder's identity and comparison rules on small raw snapshots."""

import json

import pytest
from normalize import normalize


def step(action, *clients, width=800):
    windows = {
        title: {"id": wid, "name": title, "width": width, "visible": True}
        for title, wid in clients
    }
    return [{"do": action}, {"state": {"windows": windows, "order": list(windows)}}]


def opening(wid=10):
    return step(["open_window", "one"], ("one", wid))


def test_only_volatile_ids_and_key_order_disappear():
    changed = opening(202)
    win = changed[1]["state"]["windows"]["one"]
    changed[1]["state"]["windows"]["one"] = dict(reversed(win.items()))
    assert normalize(opening(), 1) == normalize(changed, 1)
    assert '"id"' not in normalize(changed, 1)


def test_geometry_order_and_lifted_remain_observable():
    lines = opening() + step(["open_window", "two"], ("one", 10), ("two", 12))
    lines += step([[["layout", None]], "down", [], {}, True], ("one", 10), ("two", 12))
    before = normalize(lines, 3)
    assert [json.loads(line)["do"] for line in before.splitlines()[::2]] == [
        row["do"] for row in lines[::2]
    ]
    lines[-1]["state"]["windows"]["one"]["width"] -= 1
    assert normalize(lines, 3) != before
    lines[-1]["state"]["windows"]["one"]["width"] += 1
    lines[-1]["state"]["order"].reverse()
    assert normalize(lines, 3) != before
    lines[-1]["state"]["order"].reverse()
    lines[-2]["do"][-1] = False
    assert normalize(lines, 3) != before


@pytest.mark.parametrize(
    "extra",
    [
        opening(20),
        step(["open_window", "two"], ("one", 10), ("two", 10)),
        step([[["layout", None]], "up", [], {}, False], ("one", 20)),
        step([[["layout", None]], "up", [], {}, False], ("renamed", 10)),
        step([[], "windows", [], {}, False], ("one", 10)),
        step(["kill_window", "one"], ("one", 10)),
        [{"do": ["kill_window", "one"]}],
        [],
    ],
)
def test_refuse_ambiguous_or_incomplete_capture(extra):
    with pytest.raises(ValueError):
        normalize(opening() + extra, 2)


def test_release_identity_on_removal():
    lines = opening() + step(["kill_window", "one"]) + step(["open_window", "two"], ("two", 10))
    assert len(normalize(lines, 3).splitlines()) == 6
