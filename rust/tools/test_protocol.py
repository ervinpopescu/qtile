"""Unit tests for protocol contract capture and baseline client builder guards."""

import importlib.machinery
import importlib.util
import json
from pathlib import Path

import pytest
from protocol import build_items, parse_wayland_info, write_from_capture

TOOLS = Path(__file__).resolve().parent


def _load_wl_clients():
    loader = importlib.machinery.SourceFileLoader("wl_clients", str(TOOLS / "wl-clients"))
    spec = importlib.util.spec_from_loader("wl_clients", loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


def test_parse_wayland_info_collapses_duplicate_outputs_and_rejects_bad_input():
    sample = (
        "interface: 'wl_shm', version:  2, name:  1\n"
        "interface: 'wl_output', version: 4, name: 2\n"
        "interface: 'wl_output', version: 4, name: 3\n"
    )
    assert parse_wayland_info(sample) == {"wl_output": 4, "wl_shm": 2}
    with pytest.raises(ValueError, match="empty"):
        parse_wayland_info("no globals here\n")
    with pytest.raises(ValueError, match="conflicting"):
        parse_wayland_info(
            "interface: 'wl_output', version: 3, name: 1\n"
            "interface: 'wl_output', version: 4, name: 2\n"
        )
    with pytest.raises(ValueError, match="invalid version"):
        parse_wayland_info("interface: 'wl_shm', version: 0, name: 1\n")


def test_build_items_records_conditional_and_xwayland_notes(tmp_path):
    items = build_items({"wl_shm": 2, "xwayland_shell_v1": 1})
    assert items["protocol:wl_shm"]["version"] == 2
    assert items["protocol:zwp_linux_dmabuf_v1"]["version"] is None
    assert "renderer-gated" in items["protocol:zwp_linux_dmabuf_v1"]["note"]
    assert items["protocol:wp_linux_drm_syncobj_manager_v1"]["version"] is None
    assert "WLR_HAS_XWAYLAND" in items["protocol:xwayland_shell_v1"]["note"]
    assert items["protocol:xwayland_shell_v1"]["version"] == 1

    raw = tmp_path / "info.txt"
    raw.write_text("interface: 'wl_shm', version: 2, name: 1\n")
    out1, out2 = tmp_path / "p1.json", tmp_path / "p2.json"
    write_from_capture(raw, out1, "abc")
    write_from_capture(raw, out2, "abc")
    assert out1.read_bytes() == out2.read_bytes()
    doc = json.loads(out1.read_bytes())
    assert doc["items"]["protocol:xwayland_shell_v1"]["version"] is None


def test_wl_clients_skips_template_and_protects_frozen_dirs():
    mod = _load_wl_clients()
    assert len(mod.CLIENTS) == 13
    assert "client-template" not in mod.CLIENTS
    mod.verify_sources()
    assert mod.locked_wayland_protocols_version() == "0.32.13"
    for bad in (
        mod.REPO / "test",
        mod.REPO / "test" / "wayland_clients" / "bin",
        mod.REPO / "libqtile",
        mod.REPO / "libqtile" / "out",
    ):
        with pytest.raises(ValueError, match="frozen"):
            mod.resolve_output(bad)
