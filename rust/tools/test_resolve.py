"""Exercise static surface resolution and its live comparison gate."""

import ast
import tomllib
from pathlib import Path

import pytest
from resolve import check_live, effective, options, resolve
from surface import declarations


def classes(text):
    return [(c.name, "fixture.py", c) for c in ast.parse(text).body]


def test_override_without_decorator_keeps_exposure():
    methods = effective(
        classes("""
class Base:
    @expose_command("previous")
    def up(self): pass
class Child(Base):
    def up(self, steps: int = 2): pass
""")
    )
    assert methods["up"]["method"] == "Child.up"
    assert methods["up"]["arguments"][0]["default"] == {"value": 2}
    assert methods["previous"]["method"] == "Base.up"


def test_reject_alias_collision():
    with pytest.raises(ValueError, match="collision"):
        effective(
            classes("""
class Demo:
    @expose_command("move")
    def up(self): pass
    @expose_command("move")
    def down(self): pass
""")
        )


def test_manual_input_must_match_both_id_and_expression():
    key = "option:libqtile.demo.Widget.color"
    raw = {key: {"default": {"expression": "factory()"}}}
    reviewed = {key: {"expression": "factory()", "symbol": "theme"}}
    assert options(raw, reviewed)[key]["default"] == {"symbol": "theme"}
    for bad in ({}, {key: {"expression": "new()", "symbol": "theme"}}, {**reviewed, "old": {}}):
        with pytest.raises(ValueError):
            options(raw, bad)


def test_live_difference_reports_both_directions():
    with pytest.raises(ValueError, match="missing.*down.*extra.*unknown"):
        check_live("root", {"command:root.down": {}}, ["unknown"])


def test_reference_exports_and_both_option_containers():
    rust = Path(__file__).resolve().parents[1]
    rules = tomllib.loads((rust / "contracts/defaults.toml").read_text())
    items = resolve(rust.parent, declarations(rust.parent), rules)
    assert sum(k.startswith("layout:") for k in items) == 18
    assert items["command:layout.Max.previous"]["method"].endswith("Max.up")
    assert "command:layout.Max.commands" in items
    assert items["command:window.Internal.info"]["method"].endswith("Internal.info")
    assert "unresolved" in items["command:root.spawn"]
    assert "unresolved" in items["command:layout.Slice.commands"]
    assert items["option:libqtile.config.DropDown.match"]["default"] == {"value": None}
    assert items["option:libqtile.layout.columns.Columns.align"]["default"] == {"value": 1}
    assert "hook:client_managed" in items and "config:follow_mouse_focus" in items
    assert "widget:Clock" in items and "extension:Dmenu" in items
