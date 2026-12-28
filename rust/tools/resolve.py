"""Resolve source exports and check them against the reference test manager."""

import ast
import inspect
import json
import sys
import textwrap
import tomllib
from functools import cache
from pathlib import Path

from surface import aliases, default, insert, modules, signature, write_contract

OUT = Path("/out")


def options(raw, reviewed):
    result = {}
    unused = reviewed.copy()
    for key, row in raw.items():
        if not key.startswith("option:"):
            continue
        expr = row["default"].get("expression")
        if expr is not None:
            rule = unused.pop(key, {}).copy()
            if rule.pop("expression", None) != expr or set(rule) not in ({"symbol"}, {"value"}):
                raise ValueError(f"unreviewed default {key}: {expr}")
            row = {**row, "expression": expr, "default": rule}
        result[key] = row
    if unused:
        raise ValueError(f"unused defaults: {sorted(unused)}")
    return result


def effective(lineage):
    # CommandObject walks the MRO backwards. A later definition replaces even
    # an inherited command whose override has no decorator of its own.
    commands = {}
    for owner, path, cls in lineage:
        local = set()
        for node in cls.body:
            if not isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef):
                continue
            mapped = aliases(node)
            if mapped is None and node.name not in commands:
                continue
            spec = signature(node)
            spec["arguments"] = spec["arguments"][1:]  # bound receiver
            for name in [node.name, *(mapped or [])]:
                if name in local:
                    raise ValueError(f"command collision: {owner}.{name}")
                local.add(name)
                commands[name] = dict(
                    spec, method=f"{owner}.{node.name}", source=path, line=node.lineno
                )
    return commands


def assignments(tree):
    values = {}
    for node in tree.body:
        if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
            values[node.target.id] = node
        if isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name):
            values[node.targets[0].id] = node
    return values


def resolve(root, raw, reviewed):
    results = options(raw, reviewed)
    classes, imports, values = {}, {}, {}
    for mod, path, tree in modules(root):
        values[mod] = assignments(tree)
        for node in tree.body:
            if isinstance(node, ast.ClassDef):
                owner = f"{mod}.{node.name}"
                classes[owner] = (owner, path, node)
            elif isinstance(node, ast.ImportFrom | ast.Import):
                for entry in node.names:
                    if isinstance(node, ast.ImportFrom):
                        imports[f"{mod}.{entry.asname or entry.name}"] = (
                            f"{node.module}.{entry.name}"
                        )
                    elif entry.asname:
                        imports[f"{mod}.{entry.asname}"] = entry.name

    public = {
        "root": "libqtile.core.manager.Qtile",
        "group": "libqtile.group._Group",
        "group.ScratchPad": "libqtile.scratchpad.ScratchPad",
        "screen": "libqtile.config.Screen",
        "bar": "libqtile.bar.Bar",
        "core": "libqtile.backend.wayland.core.Core",
        "window": "libqtile.backend.wayland.window.Window",
        "window.Static": "libqtile.backend.wayland.window.Static",
        "window.Internal": "libqtile.backend.wayland.window.Internal",
    }
    for kind in ("layout", "widget", "extension"):
        package = f"libqtile.{kind}"
        field = "__all__" if kind == "layout" else kind + "s"
        exports = ast.literal_eval(values[package][field].value)
        for name in exports:
            key = f"{package}.{name}"
            if kind != "layout":
                imports[key] = f"{package}.{exports[name]}.{name}"
            owner = imports[key]
            public[f"{kind}.{name}"] = owner
            _, path, cls = classes[owner]
            insert(results, f"{kind}:{name}", path, cls, owner=owner)

    @cache
    def shell(owner):
        # Empty types give Python's C3 ordering without executing class bodies.
        _, _, cls = classes[owner]
        mod = owner.rsplit(".", 1)[0]
        bases = []
        for base in cls.bases:
            prefix, dot, rest = ast.unparse(base).partition(".")
            key = f"{mod}.{prefix}"
            target = imports.get(key, key) + dot + rest
            bases.append(shell(imports.get(target, target)))
        return type(owner, tuple(bases), {})

    for path, owner in public.items():
        lineage = [classes[c.__name__] for c in reversed(shell(owner).__mro__[:-1])]
        for name, spec in effective(lineage).items():
            results[f"command:{path}.{name}"] = spec
            if any("expression" in arg.get("default", {}) for arg in spec["arguments"]):
                spec["unresolved"] = "computed argument default; expression only"
            if (
                name == "commands"
                and spec["method"] != "libqtile.command.base.CommandObject.commands"
            ):
                spec["unresolved"] = "additional commands depend on the active child layout"

    hooks = values["libqtile.hook"]["hooks"].value
    for call in hooks.elts:
        name = ast.literal_eval(call.args[0])
        insert(results, f"hook:{name}", "libqtile/hook.py", call)
    config = classes["libqtile.confreader.Config"][2]
    for name, field in assignments(config).items():
        if not isinstance(field, ast.AnnAssign):
            continue
        node = values["libqtile.resources.default_config"][name]
        data = default(node.value)
        key = f"config:{name}"
        insert(
            results,
            key,
            "libqtile/resources/default_config.py",
            node,
            annotation=ast.unparse(field.annotation),
            default=data,
        )
        if "expression" in data:
            results[key]["unresolved"] = "computed at configuration load; expression only"
    return results


def check_live(path, items, names):
    expected = {k.rsplit(".", 1)[1] for k in items if k.rpartition(".")[0] == f"command:{path}"}
    missing, extra = sorted(expected - set(names)), sorted(set(names) - expected)
    print(f"{path}: {len(expected)} commands, missing={missing}, extra={extra}")
    if missing or extra:
        raise ValueError(f"{path}: missing={missing}, extra={extra}")


def pytest_runtest_call(item):
    client = item.funcargs["manager"].c
    items = json.loads((OUT / "surface.json").read_bytes())["items"]
    layout = type(item.callspec.params["manager"].layouts[0]).__name__
    check_live("root", items, client.commands())
    check_live("group", items, client.group.commands())
    check_live(f"layout.{layout}", items, client.layout.commands())


def pytest_collection_finish(session):
    if not session.config.option.collectonly:
        return
    pilot = {
        line
        for line in Path("/tools/pilot.txt").read_text().splitlines()
        if line.startswith("test/")
    }
    tests = {}
    for item in session.items:
        node = item.nodeid
        source, line, _ = item.location
        if node in tests:
            raise ValueError(f"duplicate collected test {node}")
        data = {"source": source, "line": line + 1, "recorded": node in pilot}
        if node not in pilot:
            data["reason"] = (
                "outside pilot" if "manager" in item.fixturenames else "no manager fixture"
            )
            body = ast.parse(textwrap.dedent(inspect.getsource(item.obj)))
            for n in ast.walk(body):
                if isinstance(n, ast.Lambda):
                    data["reason"] = "Python lambda"
                if (
                    isinstance(n, ast.Call)
                    and isinstance(n.func, ast.Attribute)
                    and n.func.attr in {"eval", "function"}
                ):
                    data["reason"] = f"Python {n.func.attr}"
        elif source.endswith("/test_max.py"):
            data["limitation"] = "assert_z_stack checks X11 only"
        tests[node] = data
    if not pilot.issubset(tests):
        raise ValueError(f"missing pilot nodes: {pilot - tests.keys()}")
    baseline = json.loads((OUT / "surface.json").read_bytes())["baseline"]
    write_contract(OUT / "inventory.json", baseline, tests)
    print(f"Wayland inventory: {len(tests)} collected, {len(pilot)} pilot cases")


if __name__ == "__main__":
    declarations = json.loads((OUT / "declarations.json").read_bytes())
    rules = tomllib.loads((OUT / "defaults.toml").read_text())
    if declarations["baseline"] != sys.argv[1] or len(rules) != 28:
        sys.exit("wrong baseline or incomplete default mapping")
    items = resolve(Path.cwd(), declarations["items"], rules)
    write_contract(OUT / "surface.json", sys.argv[1], items)
