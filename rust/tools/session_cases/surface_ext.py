"""Surface extension globals session check for headless backend."""

import subprocess

import __main__ as session

GLOBALS = (
    ("wp_presentation", 2),
    ("wp_viewporter", 1),
    ("wp_fractional_scale_manager_v1", 1),
    ("wp_single_pixel_buffer_manager_v1", 1),
    ("wp_alpha_modifier_v1", 1),
)


def headless_surface_ext(directory, binary):
    cache, env = session.private_env(directory)
    with session.server(env, binary) as (name, _, _):
        text = session.inspect(env, name)
        versions = {i: int(v) for i, v in session.INTERFACE_RE.findall(text)}
        for iface, ver in GLOBALS:
            session.require(versions.get(iface) == ver, f"{iface}: got {versions.get(iface)!r}")
        session.require("zwp_linux_dmabuf_v1" not in versions, "unexpected dmabuf on Pixman")
        session.require("CLOCK_MONOTONIC" in text, f"missing monotonic clock:\n{text}")
    subprocess.run(
        ["cargo", "test", "--locked", "-p", "qtile-wayland", "proto::surface_ext::tests"],
        cwd=session.ROOT,
        check=True,
    )
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    print("Headless surface-ext passed (5 globals, CLOCK_MONOTONIC, no dmabuf; unit tests ok)")


CASES = {("headless", "surface-ext"): headless_surface_ext}
