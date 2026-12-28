#!/usr/bin/env bash
# Exercise the pilot gate without a container or a display.
set -euo pipefail
cd "$(dirname "$0")"
python3 -B - <<'PY'
import runpy
from xml.etree import ElementTree as ET

runner = runpy.run_path("reference")
check = runner["check_results"]
verify = runner["verify_revision"]


def rejected(fn, *args):
    try:
        fn(*args)
    except ValueError:
        return
    raise AssertionError("invalid input was accepted")


rejected(verify, "0" * 40)
verify("621e266cf0440fee2d7ceb4e52ae6f59fe26924d")
suite = ET.Element("testsuite")
rejected(check, suite)
for file, name, config in [
    ("max", "max_simple", "MaxConfig"),
    ("max", "max_updown", "MaxConfig"),
    ("max", "max_remove", "MaxConfig"),
    ("max", "max_remove", "MaxLayeredConfig"),
    ("columns", "columns_margins_single", "ColumnsConfig"),
    ("columns", "columns_swap_column_left", "ColumnsConfig"),
]:
    case = ET.SubElement(suite, "testcase", file=f"test/layouts/test_{file}.py",
                         name=f"test_{name}[1-wayland-{config}]")
assert len(check(suite)) == 6
name = case.get("name")
case.set("name", name.replace("wayland", "x11"))
rejected(check, suite)
case.set("name", name)
ET.SubElement(case, "skipped")
rejected(check, suite)
case.remove(case.find("skipped"))
suite.remove(case)
suite.append(suite[0])
rejected(check, suite)
print("Reference gate: accepted the six cases and rejected wrong SHA, empty, X11, skip and duplicate")
PY
