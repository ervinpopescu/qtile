"""Capture and normalize baseline Wayland globals into contracts/protocols.json."""

import os
import re
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from surface import write_contract

INTERFACE_RE = re.compile(r"^interface:\s*'([^']+)',\s*version:\s*(\d+),", re.MULTILINE)
# Source lines in baseline 621e266cf0440fee2d7ceb4e52ae6f59fe26924d.
SOURCES = {
    "wl_shm": "libqtile/backend/wayland/qw/server.c:896",
    "zwp_linux_dmabuf_v1": "libqtile/backend/wayland/qw/server.c:896",
    "wp_linux_drm_syncobj_manager_v1": "libqtile/backend/wayland/qw/server.c:896",
    "wl_compositor": "libqtile/backend/wayland/qw/server.c:907",
    "wl_subcompositor": "libqtile/backend/wayland/qw/server.c:913",
    "wl_data_device_manager": "libqtile/backend/wayland/qw/server.c:918",
    "zwlr_export_dmabuf_manager_v1": "libqtile/backend/wayland/qw/server.c:923",
    "zwlr_screencopy_manager_v1": "libqtile/backend/wayland/qw/server.c:928",
    "zwlr_data_control_manager_v1": "libqtile/backend/wayland/qw/server.c:933",
    "ext_data_control_manager_v1": "libqtile/backend/wayland/qw/server.c:938",
    "zwp_primary_selection_device_manager_v1": "libqtile/backend/wayland/qw/server.c:943",
    "wp_viewporter": "libqtile/backend/wayland/qw/server.c:948",
    "wp_single_pixel_buffer_manager_v1": "libqtile/backend/wayland/qw/server.c:953",
    "wp_fractional_scale_manager_v1": "libqtile/backend/wayland/qw/server.c:958",
    "wp_presentation": "libqtile/backend/wayland/qw/server.c:963",
    "wp_alpha_modifier_v1": "libqtile/backend/wayland/qw/server.c:968",
    "zxdg_output_manager_v1": "libqtile/backend/wayland/qw/server.c:1008",
    "wl_output": "libqtile/backend/wayland/qw/server.c:1020",
    "wl_seat": "libqtile/backend/wayland/qw/server.c:1026",
    "wp_cursor_shape_manager_v1": "libqtile/backend/wayland/qw/cursor.c:538",
    "zwlr_output_manager_v1": "libqtile/backend/wayland/qw/server.c:1044",
    "xdg_wm_base": "libqtile/backend/wayland/qw/server.c:1057",
    "org_kde_kwin_server_decoration_manager": "libqtile/backend/wayland/qw/server.c:1066",
    "zxdg_decoration_manager_v1": "libqtile/backend/wayland/qw/server.c:1074",
    "zwlr_layer_shell_v1": "libqtile/backend/wayland/qw/server.c:1083",
    "zwp_virtual_keyboard_manager_v1": "libqtile/backend/wayland/qw/server.c:1099",
    "zwlr_virtual_pointer_manager_v1": "libqtile/backend/wayland/qw/server.c:1108",
    "ext_session_lock_manager_v1": "libqtile/backend/wayland/qw/session-lock.c:279",
    "zwlr_foreign_toplevel_manager_v1": "libqtile/backend/wayland/qw/server.c:1120",
    "zwp_idle_inhibit_manager_v1": "libqtile/backend/wayland/qw/server.c:1126",
    "ext_idle_notifier_v1": "libqtile/backend/wayland/qw/server.c:1135",
    "zwp_keyboard_shortcuts_inhibit_manager_v1": "libqtile/backend/wayland/qw/server.c:1146",
    "xdg_system_bell_v1": "libqtile/backend/wayland/qw/server.c:1156",
    "xwayland_shell_v1": "libqtile/backend/wayland/qw/server.c:1164",
    "xdg_activation_v1": "libqtile/backend/wayland/qw/server.c:1177",
    "zwlr_gamma_control_manager_v1": "libqtile/backend/wayland/qw/server.c:1188",
    "zwp_relative_pointer_manager_v1": "libqtile/backend/wayland/qw/server.c:1195",
    "zwp_pointer_constraints_v1": "libqtile/backend/wayland/qw/server.c:1201",
    "zwlr_output_power_manager_v1": "libqtile/backend/wayland/qw/server.c:1210",
    "ext_workspace_manager_v1": "libqtile/backend/wayland/qw/workspace-manager.c:69",
}
CONDITIONAL_NOTES = {
    "wl_shm": "created by wlr_renderer_init_wl_display on Pixman and GPU renderers",
    "zwp_linux_dmabuf_v1": (
        "renderer-gated by wlr_renderer_init_wl_display "
        "(absent on headless Pixman; GPU renderer required)"
    ),
    "wp_linux_drm_syncobj_manager_v1": (
        "renderer-gated by wlr_renderer_init_wl_display "
        "(absent on headless Pixman; DRM syncobj timeline support required)"
    ),
    "xwayland_shell_v1": "gated by WLR_HAS_XWAYLAND and runtime Xwayland spawn",
}
RENDERER_GATED = ("zwp_linux_dmabuf_v1", "wp_linux_drm_syncobj_manager_v1")


def parse_wayland_info(text):
    globals_map = {}
    for name, raw_ver in INTERFACE_RE.findall(text):
        ver = int(raw_ver)
        if ver < 1:
            raise ValueError(f"invalid version {ver} for {name}")
        prev = globals_map.get(name)
        if prev is not None and prev != ver:
            raise ValueError(f"conflicting versions for {name}: {prev} vs {ver}")
        globals_map[name] = ver
    if not globals_map:
        raise ValueError("empty wayland-info capture")
    return dict(sorted(globals_map.items()))


def build_items(globals_map):
    items = {}
    for name, version in sorted(globals_map.items()):
        entry = {
            "source": SOURCES.get(name, "wayland-info (headless Pixman)"),
            "version": version,
        }
        if note := CONDITIONAL_NOTES.get(name):
            entry["note"] = note
        items[f"protocol:{name}"] = entry
    for name in (*RENDERER_GATED, "xwayland_shell_v1"):
        key = f"protocol:{name}"
        if key not in items:
            items[key] = {
                "source": SOURCES[name],
                "version": None,
                "note": CONDITIONAL_NOTES[name],
            }
    return dict(sorted(items.items()))


def capture_live(out_path):
    child_code = """
import os
from pathlib import Path
from libqtile.backend.wayland.core import Core
from libqtile.confreader import Config
from libqtile.core.manager import Qtile
from libqtile.log_utils import init_log

init_log(0)
rt = Path(os.environ["XDG_RUNTIME_DIR"])
core = Core()
cfg = Config()
cfg.screens = []
Path(os.environ["READY_FILE"]).write_text(core.display_name, encoding="utf-8")
Qtile(core, cfg, socket_path=str(rt / "ipc")).loop()
"""
    with tempfile.TemporaryDirectory(prefix="qtile-proto-") as work:
        runtime = Path(work)
        runtime.chmod(0o700)
        ready = runtime / "ready"
        env = dict(
            os.environ,
            XDG_RUNTIME_DIR=str(runtime),
            READY_FILE=str(ready),
            WLR_BACKENDS="headless",
            WLR_LIBINPUT_NO_DEVICES="1",
            WLR_RENDERER_ALLOW_SOFTWARE="1",
            WLR_RENDERER="pixman",
            WLR_HEADLESS_OUTPUTS="1",
        )
        proc = subprocess.Popen([sys.executable, "-c", child_code], env=env)
        try:
            deadline = time.monotonic() + 30
            display = ""
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"baseline compositor exited {proc.returncode}")
                if ready.is_file():
                    display = ready.read_text(encoding="utf-8").strip()
                    if display and (runtime / display).is_socket():
                        break
                time.sleep(0.05)
            else:
                raise RuntimeError("baseline compositor socket did not appear")
            info = subprocess.check_output(
                ["wayland-info"],
                env=dict(env, WAYLAND_DISPLAY=display),
                text=True,
                timeout=15,
            )
        finally:
            if proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
    Path(out_path).write_text(info, encoding="utf-8")


def write_from_capture(capture_path, out_path, baseline):
    globals_map = parse_wayland_info(Path(capture_path).read_text(encoding="utf-8"))
    write_contract(Path(out_path), baseline, build_items(globals_map))


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["capture", dest]:
            capture_live(dest)
        case ["write", src, dest, baseline]:
            write_from_capture(src, dest, baseline)
        case _:
            sys.exit("usage: protocol.py capture OUT | write WAYLAND_INFO OUT BASELINE")
