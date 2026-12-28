"""Read a complete layout snapshot across a private reference connection."""

import asyncio
import json
import tomllib


def configuration(config, state):
    (screen,) = state["screens"]
    if (screen["width"], screen["height"]) != (800, 600):
        raise ValueError("expected one 800x600 Wayland output")
    lines = ["[[screen]]", "width = 800", "height = 600"]
    for group in config.groups:
        idx = state["groups"][group.name]["layout_index"]
        lines.extend(["[[group]]", f"name = {json.dumps(group.name)}", f"layout_index = {idx}"])
    for layout in config.layouts:
        settings = layout._user_config.copy()
        kind = settings.pop("name")
        if kind not in {"max", "columns"} or kind != type(layout).__name__.lower():
            raise ValueError("unsupported pilot layout")
        lines.extend(["[[layout]]", f"type = {json.dumps(kind)}"])
        for key, value in settings.items():
            if key not in {
                "margin",
                "border_width",
                "only_focused",
                "num_columns",
                "margin_on_single",
            }:
                raise ValueError(f"unsupported pilot setting: {key}")
            lines.append(f"{key} = {json.dumps(value, allow_nan=False)}")
    text = "\n".join(lines) + "\n"
    tomllib.loads(text)
    return text


async def settled(read, expected):
    async with asyncio.timeout(5):
        previous = None
        while True:
            state = await read()
            if state["windows"].keys() == expected and state == previous:
                return state
            previous = state
            await asyncio.sleep(0.01)


async def observe(client, expected):
    async def ask(name, selectors=(), args=()):
        # The baseline lifts JSON lists to tuples before binding the receiver.
        # This flag is for observer reads only, never for the recorded action.
        status, value = await client.async_send([selectors, name, args, {}, True])
        if status != 0:
            raise ValueError(f"snapshot failed: {name}: {value}")
        return value

    async def read():
        await ask("sync")
        screens = await ask("get_screens")
        groups = await ask("get_groups")
        for name, group in groups.items():
            selector = [("group", name)]
            # Group.info gives a name, not an index. Only this fixed read on
            # the isolated Python reference can distinguish repeated layouts.
            group["layout_index"] = int(await ask("eval", selector, ["self.current_layout"]))
            group["tiled_windows"].sort()
            group["layouts"] = [
                await ask("info", [*selector, ("layout", index)])
                for index in range(len(group["layouts"]))
            ]
        windows = {}
        for window in await ask("windows"):
            name = window["name"]
            if name in windows:
                raise ValueError("ambiguous window titles")
            window["visible"] = await ask("is_visible", [("window", window["id"])])
            windows[name] = window
        (screen,) = screens
        return {
            "screens": screens,
            "groups": groups,
            "windows": windows,
            "focus": groups[screen["group"]]["focus"],
        }

    return await settled(read, expected)
