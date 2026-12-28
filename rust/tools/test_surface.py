"""Check extraction without importing the reference or evaluating its defaults."""

import json

import pytest
from surface import compare, declarations, write_contract


def extract(tmp_path, body):
    package = tmp_path / "libqtile"
    package.mkdir(exist_ok=True)
    (package / "demo.py").write_text(body)
    return declarations(tmp_path)


def test_decorators_signatures_and_provenance(tmp_path):
    items = extract(
        tmp_path,
        """raise RuntimeError("do not import")
class Demo:
    @expose_command
    def bare(self): pass
    @expose_command()
    def plain(self): pass
    @commands.expose_command(["up", "down"])
    async def move(self, n: int, /, x=None, *args: str, force: bool, k=make(), **kw) -> str: pass
""",
    )
    assert len(items) == 3
    move = items["command:libqtile.demo.Demo.move"]
    assert move["source"] == "libqtile/demo.py" and move["line"] == 8
    assert move["aliases"] == ["up", "down"] and move["returns"] == "str"
    args = move["arguments"]
    assert [(a["name"], a["kind"]) for a in args] == [
        ("self", "positional_only"),
        ("n", "positional_only"),
        ("x", "positional_or_keyword"),
        ("args", "var_positional"),
        ("force", "keyword_only"),
        ("k", "keyword_only"),
        ("kw", "var_keyword"),
    ]
    assert args[1]["annotation"] == "int"
    assert args[2]["default"] == {"value": None}
    assert "default" not in args[4]
    assert args[5]["default"] == {"expression": "make()"}


def test_both_option_containers_and_non_executing_defaults(tmp_path):
    text = """class Demo:
    defaults: tuple = (("a", (1, 2), "pair"), ("b", explode(), "never run"))
class Other:
    defaults = [("a", [1, 2], "list")]
"""
    items = extract(tmp_path, text)
    assert items["option:libqtile.demo.Demo.a"]["default"] == {"tuple": [1, 2]}
    assert items["option:libqtile.demo.Demo.b"]["default"] == {"expression": "explode()"}
    assert items["option:libqtile.demo.Other.a"]["default"] == {"value": [1, 2]}
    assert items.keys() == extract(tmp_path, "\n" + text).keys()


@pytest.mark.parametrize(
    "body",
    [
        'defaults = [("a", 1, ""), ("a", 2, "")] ',
        'defaults = [("bad", 1)]',
        "defaults = factory()",
        "@expose_command(dynamic())\n    def x(self): pass",
        "@expose_command([1])\n    def x(self): pass",
    ],
)
def test_reject_ambiguous_shapes(tmp_path, body):
    with pytest.raises(ValueError):
        extract(tmp_path, f"class Bad:\n    {body}\n")


def test_drift_identifies_exact_declaration(tmp_path):
    items = extract(tmp_path, 'class Demo:\n    defaults = [("key", 5, "")]')
    path = tmp_path / "fresh.json"
    write_contract(path, "abc", items)
    changed = tmp_path / "changed.json"
    doc = json.loads(path.read_bytes())
    doc["items"]["option:libqtile.demo.Demo.key"]["default"] = {"value": 6}
    changed.write_text(json.dumps(doc))
    with pytest.raises(ValueError, match=r"option:libqtile\.demo\.Demo\.key"):
        compare(changed, path)
    changed.write_bytes(path.read_bytes() + b"\n")
    with pytest.raises(ValueError):
        compare(changed, path)
