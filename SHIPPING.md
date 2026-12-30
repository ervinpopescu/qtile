# Verify a Rust port change

Start with [AUTHORING.md](AUTHORING.md). Use its `base` for the whole card.
Local work ends at a signed commit and a local note. No automatic publishing,
release or deployment. Only the owner can authorize remote actions.

## Review the exact tree

- Verify `git var GIT_AUTHOR_IDENT` and `git var GIT_COMMITTER_IDENT` use
  `ervinpopescu` and the personal address. Sign Conventional Commits. Explain
  trade-offs in the body. Wrap at 72 columns. Use plain hyphens. No agent
  co-authors, private identifiers, screenshots or screenshot capture code.
- Check atomic history before review, after fixes and before merge. Keep an
  already correct SHA. Before any rewrite save a local backup ref. Fold tests,
  documentation and in-scope fixes into the owning commit. Each commit must
  build and pass its tests. Verify `git diff --exit-code "$backup" HEAD`.
- Run `git diff --shortstat "$base"`, `git diff --check "$base"..HEAD` and
  `git diff --name-only "$base"..HEAD`. Check scope and generated output.
  Review the final diff, callers and tests without editing. Check all debt
  markers for an upgrade trigger. Require empty `git status --porcelain`.
- Fix blockers and real user faults. Defer minor points with evidence.
  Review only changes and unresolved issues on later passes. Stop after three
  rounds, or five for permissions, secrets, money, data loss, migrations or
  concurrency. Stop if fixes grow the diff by both over 30% and over 150
  lines. A limit is not approval. After two identical failures get a fresh
  review. After three stop. Never bypass a check.

## Verification

Run all matching rows on the final SHA. Repeat after a tree change. Use the
root for docs and workflows. Run other commands in `rust/`. Rows start when
their named target lands. Add each card's exact check here with its tool.

| Change | Required check | End-to-end evidence |
| --- | --- | --- |
| Playbooks | `test -s AUTHORING.md && test -s SHIPPING.md && gh pr create --help` | Walk a layout change and a workflow change through this table. Text alone has no runtime gate. |
| Portable crates, including layouts | On Linux and macOS: `cargo build --locked && cargo test --locked && cargo clippy --locked --all-targets -- -D warnings` | `cargo tree --locked -p qtile-core` must exclude Smithay. From S03 use `cargo run --locked -p qtile-parity -- replay --layout max` or the corresponding Columns case. |
| Workspace, Linux backend or dependencies | On Linux: `cargo fmt --all -- --check && cargo build --locked --workspace && cargo test --locked --workspace && cargo clippy --locked --workspace --all-targets -- -D warnings` | Run the renderer and acceptance checks below. Inspect `cargo tree --locked -e features -p qtile-wayland`. From F05 run `cargo deny --locked check`. |
| Reference tooling | Run the card's tests and `./tools/reference pilot` in the baseline container. | Compare real Wayland cases twice with `./tools/reference twice` from F04. Reject missing cases and nondeterminism. |
| Contract changes | Generate with `./tools/reference declarations --write`, `./tools/reference surface --write`, `./tools/reference behavior --write` for accepted traces and `cargo run --locked -p qtile-parity -- report --write` as applicable. | Run the corresponding `--check` commands and `./tools/ci parity`. Reject regressions and stale deviations. |
| `.github/workflows/**` | `actionlint .github/workflows/*.yml` | From F05, `cd rust && ./tools/ci workflow` in a disposable environment. Verify real events on the authorized SHA. Always require human review. |

S19 retired the F01 `probe` example; S11 and S12 cover both renderer paths.
On Linux, run the headless frame and acceptance checks without a display (keep
`headless pixels` separate from `headless acceptance`). On a Linux machine
with a Wayland session, run the nested resize and acceptance checks, inspect
text legibility and ghost pixels, and close the window. Failure traces write
to ignored `rust/tmp/acceptance/` with local identifiers redacted. The
100-cycle acceptance check is not the 24-hour soak.

```sh
./tools/session headless pixels
./tools/session headless acceptance
./tools/session nested resize
./tools/session nested acceptance
```

### Card checks

Run the card's row as well as the path checks. F00 uses the playbook row;
F01's probe checks are replaced by S11 and S12 above. `p` means `cargo run --locked -q -p
qtile-parity --`. `q` means `cargo run --locked -q -p qtile --bin qtile-rs --`.
Commands below are acceptance targets, not tools available on the baseline.

| Card | Real check and expected observation |
| --- | --- |
| F02 | `./tools/reference pilot`: six passing Wayland cases. |
| F03 | `./tools/reference record max-updown`: six mutations with states. |
| F04 | `./tools/reference twice && diff -ru tmp/run1 tmp/run2`: equal traces. Stop on unreliable capture or when manual ports cost less. |
| F05 | `./tools/ci portable` on both platforms. Run `./tools/ci linux` and the workflow row on Linux. |
| F06 | `./tools/reference declarations --check`: reproduce raw declarations. |
| F07 | `./tools/reference surface --check`: reproduce exported behavior and defaults. |
| F08 | `mkdir -p tmp && p dump > tmp/actual.json && p compare --actual tmp/actual.json`: expose open items. |
| F09 | `p report --check && ./tools/ci parity`: no drift or regression. |
| S01 | `q check --config fixtures/slice.toml` exits 0. `q check --config fixtures/bad.toml` exits 2. |
| S02 | `p drive fixtures/lifecycle.jsonl`: focus returns after removal. |
| S03 | `p drive fixtures/max.jsonl && p replay --layout max`: match each state. |
| S04 | `p drive fixtures/columns.jsonl`: verify order and margins. |
| S05 | `p drive fixtures/switch.jsonl && p replay --layout columns`: preserve clients. |
| S06 | `p drive fixtures/groups.jsonl`: moving and closing leave no stale focus. |
| S07 | `cargo build --locked -p qtile && ./tools/reference ipc`: real JSON round trip. |
| S08 | `./tools/session headless registry`: two clean client connections. |
| S09 | `./tools/session headless globals`: verify terminal globals and versions. |
| S10 | `./tools/session headless map`: one map and one removal. |
| S11 | `./tools/session headless pixels`: client colors change. |
| S12 | `./tools/session nested resize`: redraw, resize and close. |
| S13 | `./tools/session headless ipc` and `./tools/session nested qticc`: independent clients. |
| S14 | `./tools/session headless route`: commands change membership and focus. |
| S15 | Repeat S01 with includes and check source lines. |
| S16 | `./tools/session nested keys`: physical keys spawn and move terminals. `./tools/session headless keys` simulates input only. |
| S17 | `./tools/session headless reload` and `./tools/session nested reload`: retain clients and good bindings. |
| S18 | `./tools/session headless events`: a stalled subscriber cannot block another. |
| S19 | `./tools/session headless acceptance` (faults + 100 cycles, 540 s limit, not a 24-hour soak), separate `./tools/session headless pixels`, and `./tools/session nested acceptance` (S16, back to Max, reload with both terminals alive); repeat CI and workflow dry run. |
| R02 | `./tools/ci portable && cargo tree --locked --no-default-features -p qtile-core` (excludes Smithay); `git diff --check origin/rust..HEAD`. |

Use portable checks on Linux and macOS (host `P`). Run reference checks in
the pinned Linux container (host `R`), headless checks on Linux (host `L`),
and nested checks inside an existing Wayland session (host `N`). On host
`D` (spare physical Linux TTY with DRM, KMS, GBM, `libseat`, `libinput`,
and `udev`), never replace the active login session, and keep a second TTY
open for recovery.
If F04 stops, run the pilot and `cargo test --locked -p qtile-core --test max`
or `--test columns` for manual ports. Keep missing coverage visible. Never hand-write a trace.

Run `./tools/session headless registry` and `./tools/session headless pixels`
for headless compositor changes, plus the Phase 1 acceptance commands above.
Test the changed path too. Use real terminals, sockets and input.
See [rust/README.md](rust/README.md) for explicit unsupported items and
Phase 2 boundaries (no DRM, XWayland, widgets, `eval`, or 24-hour soak).
Do not substitute unit tests for end-to-end evidence. Limit checks to ten
minutes. Keep local notes specific to the card, SHA, host, commands, results
and gaps. Confirm the note only after verifying the signed, clean tree.

### Phase 2 review gates

| Cards | Rounds | Required host / hold |
| --- | --- | --- |
| R01 | 3 | `R`, `L`, `P`. Owner hold: version rule (`>=`) and deviations. |
| R02 | 3 | `P`, `L`. Hold on breaking `Backend` trait policy. |
| R03-R04, R06 | 3 | `P`. Hold on `allow_when_locked` allowlist and config schema. |
| R05 | 5 | `L`, `N`, `P`. Event-loop ownership and `Output` lifetime. |
| R07 | 3 | `P`, `L`. Human review: workflow, lockfile, `deny.toml`, CI image. |
| R08, R10-R12, R15-R18, R20, R23-R24 | 5 | `L` (`N` where UI applies; `D` for R15). Input, shell, lock, protocol safety. |
| R09, R19, R25, R27-R28 | 5 | `L` (`N`/`D` as listed). Human review: trust boundaries, lock isolation. |
| R13-R14, R21-R22, R26 | 5 | `L`, `D`. Hold until spare-TTY host `D` passes. |
| R29-R31 | 3-5 | `L` (`D` for R29-R30; `P` for R31). Owner extension holds. |
| R32 | 5 | `P`, `L`, `R`, `N`, `D`. Human review: workflow, desktop entry, exit gate. |

## Publication and holds

Only after explicit permission, use the fork and the `rust` base. Prepare a
result title and a body under 2,500 characters. Start with the user problem
and solution. Add issues, closed IDs, tests kept, commands and results, SHA,
host, actual observations and simulations. End with `Not checked:`, limits
and review triggers with file and line. Use `Tests kept: none` with evidence
when appropriate. Keep the PR in draft until verification passes.

```sh
gh pr create --draft --repo ervinpopescu/qtile --base rust --head "$branch" --title "$title" --body-file "$body"
gh pr checks "$pr" --repo ervinpopescu/qtile --required
```

Require green checks on the final SHA. Hold for human review on workflow,
infrastructure, release, trust boundary, major dependency, breaking contract
or policy changes. Hold on skipped, simulated or overridden checks, more
than two disputed fix cycles or a trade-off. Get independent review for
sensitive work. Record each reason and retain the branch and worktree.
Approval must cover the exact green SHA. Recheck after every rewrite.

The active planning scope is phase 0, phase 1, then phase 2. Verify the active release
milestone before landing. Hold backlog work. The owner must
confirm the merge method and milestone. Serialize merges. Check no other
merge is in progress and recheck base and head under that lock. Require
`--match-head-commit` for the approved SHA. Fast-forward only the dedicated
`rust` checkout after merge. Repeat the matching smoke checks there before
cleanup. There is no deployment in these phases.
