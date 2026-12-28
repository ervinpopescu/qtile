"""Extract declarations without importing libqtile."""

import ast
import json
import sys
from pathlib import Path


def modules(root):
    for path in sorted((root / "libqtile").rglob("*.py")):
        source = path.relative_to(root)
        name = ".".join(source.with_suffix("").parts).removesuffix(".__init__")
        yield name, source.as_posix(), ast.parse(path.read_bytes(), filename=str(source))


def default(node):
    try:
        value = ast.literal_eval(node)
    except ValueError:
        return {"expression": ast.unparse(node)}
    if isinstance(value, tuple):
        return {"tuple": list(value)}
    # Do not silently coerce nested tuples or non-string keys on a JSON round trip.
    if json.loads(json.dumps(value, allow_nan=False)) != value:
        raise ValueError(f"unsupported literal: {ast.unparse(node)}")
    return {"value": value}


def aliases(method):
    names = None
    for dec in reversed(method.decorator_list):
        target = dec.func if isinstance(dec, ast.Call) else dec
        if ast.unparse(target).split(".")[-1] != "expose_command":
            continue
        if names is None:
            names = []
        if not isinstance(dec, ast.Call):
            continue
        if len(dec.args) + len(dec.keywords) > 1 or any(k.arg != "name" for k in dec.keywords):
            raise ValueError(f"invalid command decorator: {ast.unparse(dec)}")
        for arg in dec.args + [k.value for k in dec.keywords]:
            value = ast.literal_eval(arg)
            values = value if isinstance(value, list) else [value]
            for alias in values:
                if not isinstance(alias, str) or not alias or alias in names:
                    raise ValueError(f"invalid alias in {ast.unparse(dec)}")
                names.append(alias)
    return names


def signature(method):
    args = method.args
    params = []

    def add(arg, kind, value=None):
        entry = {"name": arg.arg, "kind": kind}
        if arg.annotation:
            entry["annotation"] = ast.unparse(arg.annotation)
        if value is not None:
            entry["default"] = default(value)
        params.append(entry)

    positional = args.posonlyargs + args.args
    values = [None] * (len(positional) - len(args.defaults)) + args.defaults
    for arg, value in zip(positional, values, strict=True):
        kind = "positional_only" if arg in args.posonlyargs else "positional_or_keyword"
        add(arg, kind, value)
    if args.vararg:
        add(args.vararg, "var_positional")
    for arg, value in zip(args.kwonlyargs, args.kw_defaults, strict=True):
        add(arg, "keyword_only", value)
    if args.kwarg:
        add(args.kwarg, "var_keyword")
    return {
        "arguments": params,
        "returns": ast.unparse(method.returns) if method.returns else None,
        "async": isinstance(method, ast.AsyncFunctionDef),
    }


def insert(items, key, source, node, **fields):
    if key in items:
        raise ValueError(f"duplicate declaration {key} at {source}:{node.lineno}")
    items[key] = {"source": source, "line": node.lineno, **fields}


def declarations(root):
    items = {}
    for module, source, tree in modules(root):
        for cls in tree.body:
            if not isinstance(cls, ast.ClassDef):
                continue
            owner = f"{module}.{cls.name}"
            for node in cls.body:
                if isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef):
                    names = aliases(node)
                    if names is not None:
                        insert(
                            items,
                            f"command:{owner}.{node.name}",
                            source,
                            node,
                            aliases=names,
                            **signature(node),
                        )
                    continue
                if not isinstance(node, ast.Assign | ast.AnnAssign):
                    continue
                targets = node.targets if isinstance(node, ast.Assign) else [node.target]
                if not any(isinstance(t, ast.Name) and t.id == "defaults" for t in targets):
                    continue
                if len(targets) != 1 or not isinstance(node.value, ast.List | ast.Tuple):
                    raise ValueError(f"unsupported defaults at {source}:{node.lineno}")
                for row in node.value.elts:
                    if not isinstance(row, ast.Tuple | ast.List) or len(row.elts) != 3:
                        raise ValueError(f"expected option triple at {source}:{row.lineno}")
                    key, value, _ = row.elts
                    name = ast.literal_eval(key)
                    if not isinstance(name, str) or not name:
                        raise ValueError(f"invalid option at {source}:{row.lineno}")
                    insert(items, f"option:{owner}.{name}", source, row, default=default(value))
    return items


def write_contract(path, baseline, items):
    # One line per ID keeps changes reviewable even for large contracts.
    rows = [
        f"{json.dumps(k)}: {json.dumps(v, sort_keys=True, allow_nan=False)}"
        for k, v in sorted(items.items())
    ]
    header = json.dumps({"schema": 1, "baseline": baseline})
    path.write_text(
        header[:-1] + ', "items": {\n' + ",\n".join(rows) + "\n}}\n", encoding="utf-8"
    )


def compare(expected, actual):
    if expected.read_bytes() == actual.read_bytes():
        return
    old, new = [json.loads(p.read_bytes()) for p in (expected, actual)]
    left, right = old.pop("items"), new.pop("items")
    if old != new:
        raise ValueError(f"{expected.name}: schema or baseline changed")
    for key in sorted(left.keys() | right.keys()):
        if left.get(key) != right.get(key):
            raise ValueError(f"{expected.name}: drift at {key}")
    raise ValueError(f"{expected.name}: byte mismatch")


if __name__ == "__main__":
    items = declarations(Path.cwd())
    options = [item for key, item in items.items() if key.startswith("option:")]
    counts = (
        len(items) - len(options),
        len(options),
        sum("expression" in o["default"] for o in options),
    )
    if counts != (469, 736, 28):
        sys.exit(f"unexpected command, option and nonliteral counts: {counts}")
    commands, triples, unresolved = counts
    print(
        f"Declarations: {commands} commands, {triples} options, {unresolved} nonliteral options"
    )
    write_contract(Path("/out/declarations.json"), sys.argv[1], items)
