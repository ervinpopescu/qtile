"""Validate the identity of fixture windows before discarding their native IDs."""

import json


def encode(row):
    return json.dumps(row, sort_keys=True, allow_nan=False, separators=(",", ":")) + "\n"


def normalize(lines, count):
    if not count or len(lines) != count * 2:
        raise ValueError(f"expected {count} action-state pairs, got {len(lines)} lines")
    live = {}
    output = []
    for index in range(0, len(lines), 2):
        command, result = lines[index : index + 2]
        if command.keys() != {"do"} or result.keys() != {"state"}:
            raise ValueError(f"missing action or state at line {index + 1}")
        action = command["do"]
        state = result["state"]
        windows = state["windows"]
        match action:
            case ["open_window", str(name)] if name and name not in live and name in windows:
                wid = windows[name]["id"]
                if wid in live.values():
                    raise ValueError(f"ambiguous window ID for {name}")
                live[name] = wid
            case ["kill_window", str(name)] if name in live:
                del live[name]
            case [[["layout", None]], "up" | "down" | "swap_column_left", [], {}, bool()]:
                pass
            case [[], "next_layout", [], {}, bool()]:
                pass
            case _:
                raise ValueError(f"unexpected or duplicate action: {action}")
        if windows.keys() != live.keys():
            raise ValueError(f"unexpected window set after {action}")
        stable = {}
        for name, window in windows.items():
            if window["id"] != live[name] or window["name"] != name:
                raise ValueError(f"window identity changed for {name}")
            stable[name] = {k: v for k, v in window.items() if k != "id"}
        output.append(encode(command))
        output.append(encode({"state": {**state, "windows": stable}}))
    return "".join(output)
