# Author a Rust port change

Use this guide for the Rust port in `ervinpopescu/qtile`. The Python tree
is a reference, not an implementation target. See [SHIPPING.md](SHIPPING.md)
for verification, review and the publication gate.

## Start one card

1. Read the card, the approved design, and any `AGENTS.md` and `SESSION.md`.
   Until the documents land, read them from `rust-port-design` with `git show`.
   Record the intended result, allowed files, tests and contract IDs.
2. Check `git status --short --branch`, `git worktree list`, `git remote get-url
   origin` and `git rev-parse HEAD`. Leave the primary checkout on `master`.
   Use one local branch and worktree per card. Never reset or replace work.
3. Before publication, start F00 at
   `621e266cf0440fee2d7ceb4e52ae6f59fe26924d`. For each later card, use the
   last completed card's SHA as `base`. A clean worktree and a matching
   `git notes --ref=rust-port show HEAD` mark a card complete. Do not redo it.
   Resume unfinished work in place. After a parent changes, rebase dependents
   in order and verify each new SHA. Keep the notes local. Never publish them.
4. After the owner publishes `rust`, fetch `origin/rust` and use it as `base`.
   Never target `master` or upstream. If the base moves, rebase, do not merge.
   Stop on conflicts or unexpected changes. Leave other worktrees alone.

For a new card only, set `card` to its lowercase ID and `base` as above.
Run from the repository root. Do not set `TMPDIR` inside the checkout.

```sh
unset GIT_DIR GIT_WORK_TREE
git worktree add --no-track -b "rust-port/$card" ".worktrees/rust-port-$card" "$base"
```

## Boundaries

- Freeze `libqtile/`, `test/` and the reference build inputs. Put new code,
  tooling and contracts in `rust/`. Touch workflows only on a CI card.
- Keep the core deterministic. No Python at runtime. Only the Linux Wayland
  crate may depend on Smithay. Forbid unsafe code in portable crates. Explain
  each platform unsafe block with a `SAFETY` comment.
- Inspect callers before changing behavior. Share the smallest fix. Add a
  dependency only when the card needs it. Do not weaken input validation.
- Serialize edits to the workspace manifest, lockfile, workflows and parity
  report. Regenerate after rebasing. Do not edit generated files by hand.
- Keep the diff near 400 changed lines or less, including tests. Count
  generated artifacts and the lockfile separately. Split by behavior.

## Prove the result

Use `git` and `gh` from `PATH`. Run Cargo from `rust/` with its pinned
compiler, Clippy and rustfmt. Check `rustc -V` and `cargo -V` there. On Linux
check `pkg-config --modversion pixman-1 xkbcommon wayland-client egl`.
Use a disposable container or user shell for missing tools, never sudo.

Reproduce a bug through the real interface on the base. Write a failing test
before implementing new behavior. Port the relevant tests. Keep one test per
risk and remove temporary checks. Mark deliberate limits with a `shortcut:`
comment that states the limit and when to replace it.

Run every matching row in the [verification matrix](SHIPPING.md#verification).
For Phase 1 session changes, run `./tools/session headless acceptance`,
`./tools/session nested acceptance`, and `./tools/session headless pixels`
separately from `rust/`. See [rust/README.md](rust/README.md) for unsupported
features and Phase 2 boundaries. Use temporary inputs under ignored
`rust/tmp/`; acceptance failure traces go to `rust/tmp/acceptance/` and must
stay untracked. Stop only processes and containers you started, by verified PID
or name. Never change a live session. On host `D` (physical Linux TTY
with DRM, KMS, GBM, `libseat`, `libinput`, and `udev`), test only on a
spare TTY, never replace the active login session, and keep a second
TTY open for recovery. If a host is unavailable, run the nearest check.
Record `GAP:` and what was simulated. A local completion note does not
clear the publication gate.
