"""Headless end-to-end check for zwlr_output_manager_v1 (v4) via wlr-randr."""

import json
import shutil
import subprocess
import sys


def _wlr_randr(env, name, *args):
    probe_env = dict(env, WAYLAND_DISPLAY=name)
    probe_env.pop("WAYLAND_DEBUG", None)
    return subprocess.run(
        ["wlr-randr", *args],
        env=probe_env,
        capture_output=True,
        text=True,
        timeout=5,
        check=True,
    ).stdout


def _heads(env, name):
    items = json.loads(_wlr_randr(env, name, "--json"))
    return {item["name"]: item for item in items}


def _screens(s, binary, env, name):
    raw = json.loads(s.cmd_obj(binary, env, name, "-o", "root", "-f", "get_screens"))
    return [(sc["x"], sc["y"], sc["width"], sc["height"]) for sc in raw]


def _check_global(env, name, s):
    probe_env = dict(env, WAYLAND_DISPLAY=name)
    probe_env.pop("WAYLAND_DEBUG", None)
    out = subprocess.run(
        ["wayland-info"],
        env=probe_env,
        capture_output=True,
        text=True,
        timeout=5,
        check=True,
    ).stdout
    seen = {}
    for iface, ver in s.INTERFACE_RE.findall(out):
        seen.setdefault(iface, []).append(int(ver))
    s.require(
        seen.get("zwlr_output_manager_v1") == [4],
        f"output manager global: {seen.get('zwlr_output_manager_v1')}",
    )


def output_mgmt_check(directory, binary):
    s = sys.modules["__main__"]
    s.require(shutil.which("wlr-randr") is not None, "wlr-randr is not installed")
    cache, env = s.private_env(directory)
    cfg = directory / "dual.toml"
    cfg.write_text(
        "[[screen]]\nwidth = 800\nheight = 600\n"
        "[[screen]]\nwidth = 1024\nheight = 768\n"
        '[[group]]\nname = "a"\n[[group]]\nname = "b"\n[[layout]]\ntype = "max"\n'
    )
    with s.server(env, binary, config=cfg) as (name, _, _):
        _check_global(env, name, s)
        name2 = f"{name}-2"
        heads = _heads(env, name)
        s.require(sorted(heads) == sorted([name, name2]), f"heads: {sorted(heads)}")
        s.require(
            _screens(s, binary, env, name) == [(0, 0, 800, 600), (800, 0, 1024, 768)],
            f"initial screens: {_screens(s, binary, env, name)}",
        )

        # Dry-run (`test` request) must succeed without changing output or Core state.
        _wlr_randr(env, name, "--dryrun", "--output", name2, "--pos", "900,50", "--scale", "2")
        s.require(
            _screens(s, binary, env, name) == [(0, 0, 800, 600), (800, 0, 1024, 768)],
            "dryrun mutated Core screens",
        )

        # Position, scale, and transform on the second headless output.
        _wlr_randr(
            env,
            name,
            "--output",
            name2,
            "--pos",
            "800,100",
            "--scale",
            "2",
            "--transform",
            "90",
        )
        heads = _heads(env, name)
        h2 = heads[name2]
        s.require(h2["enabled"] is True, f"expected enabled: {h2}")
        s.require(
            (h2["position"]["x"], h2["position"]["y"]) == (800, 100),
            f"position: {h2['position']}",
        )
        s.require(abs(h2["scale"] - 2.0) < 1e-3, f"scale: {h2['scale']}")
        s.require(h2["transform"] == "90", f"transform: {h2['transform']}")
        s.require(
            _screens(s, binary, env, name) == [(0, 0, 800, 600), (800, 100, 384, 512)],
            f"updated screens: {_screens(s, binary, env, name)}",
        )

        # Disable second output, then re-enable it.
        _wlr_randr(env, name, "--output", name2, "--off")
        heads = _heads(env, name)
        s.require(
            heads[name]["enabled"] is True and heads[name2]["enabled"] is False, f"off: {heads}"
        )
        s.require(
            _screens(s, binary, env, name) == [(0, 0, 800, 600)],
            f"screens after off: {_screens(s, binary, env, name)}",
        )

        _wlr_randr(env, name, "--output", name2, "--on")
        heads = _heads(env, name)
        s.require(heads[name2]["enabled"] is True, f"on: {heads[name2]}")
        s.require(
            _screens(s, binary, env, name) == [(0, 0, 800, 600), (800, 100, 384, 512)],
            f"screens after on: {_screens(s, binary, env, name)}",
        )

    s.require(set(directory.iterdir()) == {cache, cfg}, "unexpected runtime files")
    print("Headless output-mgmt passed (v4, dryrun, pos, scale, transform, off/on)")


CASES = {("headless", "output-mgmt"): output_mgmt_check}
