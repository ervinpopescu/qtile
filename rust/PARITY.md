# Wayland parity

Baseline: `621e266cf0440fee2d7ceb4e52ae6f59fe26924d`. [All IDs, reasons and sources](contracts/results.json).

A recording is not a pass. The widget and protocol suites are not built.
Their counts are test candidates from `test/widgets/` and `test/backend/wayland/`,
not verified widget outputs or protocol globals. Other collected tests are behavior candidates.

| Suite | Total | Passed | Open | Deviation | Not covered |
| --- | ---: | ---: | ---: | ---: | ---: |
| Surface | 2104 | 7 | 2097 | 0 | 0 |
| Behavior | 927 | 0 | 6 | 0 | 921 |
| Widget | 516 | 0 | 0 | 0 | 516 |
| Protocol | 96 | 0 | 0 | 0 | 96 |
| Extra | 4 | 0 | 4 | 0 | 0 |

## Why items remain

Count, reason and one example source:

- 109: Python eval (`test/backend/test_idle_notify.py:75`)
- 1: Python function (`test/widgets/test_chord.py:153`)
- 14: Python lambda (`test/test_window.py:654`)
- 2: Recorded, not replayed (`test/layouts/test_columns.py:152`)
- 4: Recorded, not replayed; assert_z_stack checks X11 only (`test/layouts/test_max.py:118`)
- 2: additional commands depend on the active child layout (`libqtile/layout/screensplit.py:137`)
- 3: computed argument default; expression only (`libqtile/core/manager.py:1413`)
- 8: computed at configuration load; expression only (`libqtile/resources/default_config.py:122`)
- 905: no manager fixture (`test/backend/test_backend.py:12`)
- 2084: not registered (`libqtile/command/base.py:237`)
- 504: outside pilot (`test/backend/test_idle_inhibit.py:120`)

## Extras outside the baseline

- Rectangle decorations
- Power line decorations
- Conditional border width
- Close window confirmation popup
