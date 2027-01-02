# Wayland parity

Baseline: `621e266cf0440fee2d7ceb4e52ae6f59fe26924d`. [All IDs, reasons and sources](contracts/results.json).

A recording is not a pass. The widget suite is not built; its count is test candidates
from `test/widgets/`. Protocol tracks `test/backend/wayland/` candidates alongside
baseline globals from `contracts/protocols.json`. Other collected tests are behavior candidates.

| Suite | Total | Passed | Open | Deviation | Not covered |
| --- | ---: | ---: | ---: | ---: | ---: |
| Surface | 2104 | 78 | 2026 | 0 | 0 |
| Behavior | 927 | 6 | 0 | 0 | 921 |
| Widget | 516 | 0 | 0 | 0 | 516 |
| Protocol | 136 | 0 | 36 | 2 | 98 |
| Extra | 4 | 0 | 4 | 0 | 0 |

## Why items remain

Count, reason and one example source:

- 109: Python eval (`test/backend/test_idle_notify.py:75`)
- 1: Python function (`test/widgets/test_chord.py:153`)
- 14: Python lambda (`test/test_window.py:654`)
- 2: additional commands depend on the active child layout (`libqtile/layout/screensplit.py:137`)
- 1: baseline global v1; gated by WLR_HAS_XWAYLAND and runtime Xwayland spawn (`libqtile/backend/wayland/qw/server.c:1164`)
- 21: baseline global v1; not yet verified (`libqtile/backend/wayland/qw/server.c:938`)
- 1: baseline global v2; created by wlr_renderer_init_wl_display on Pixman and GPU renderers (`libqtile/backend/wayland/qw/server.c:896`)
- 4: baseline global v2; not yet verified (`libqtile/backend/wayland/qw/server.c:1135`)
- 5: baseline global v3; not yet verified (`libqtile/backend/wayland/qw/server.c:918`)
- 2: baseline global v4; not yet verified (`libqtile/backend/wayland/qw/server.c:1020`)
- 1: baseline global v6; not yet verified (`libqtile/backend/wayland/qw/server.c:907`)
- 1: baseline global v9; not yet verified (`libqtile/backend/wayland/qw/server.c:1026`)
- 3: computed argument default; expression only (`libqtile/core/manager.py:1413`)
- 8: computed at configuration load; expression only (`libqtile/resources/default_config.py:122`)
- 1: later_phase: Deprecated protocol deferred to Phase 5 (`libqtile/backend/wayland/qw/server.c:923`)
- 1: later_phase: Smithay 0.7.1 advertises v6 while baseline B advertises v7 (`libqtile/backend/wayland/qw/server.c:1057`)
- 905: no manager fixture (`test/backend/test_backend.py:12`)
- 2013: not registered (`libqtile/command/base.py:237`)
- 504: outside pilot (`test/backend/test_idle_inhibit.py:120`)
- 1: renderer-gated by wlr_renderer_init_wl_display (absent on headless Pixman; DRM syncobj timeline support required) (`libqtile/backend/wayland/qw/server.c:896`)
- 1: renderer-gated by wlr_renderer_init_wl_display (absent on headless Pixman; GPU renderer required) (`libqtile/backend/wayland/qw/server.c:896`)

## Extras outside the baseline

- Rectangle decorations
- Power line decorations
- Conditional border width
- Close window confirmation popup
