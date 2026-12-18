# Switchyard

`docs/design.md` is the spec; the README is the tour. Read the spec section
for whatever you change.

## Crates

- `yard-core`: config, manifests, the protocol and the model clients see. No
  platform code.
- `yard`: the daemon, CLI, bar module, setup and in-unit runner.
  `supervise.rs` holds the three backends (systemd units, process groups, Job
  Objects).
- `yard-board`: the Linux GTK4 layer-shell board.
- `yard-tray`: the macOS and Windows tray app with its egui board.

## Build and test

`cargo build --workspace --locked` and `cargo test --workspace --locked`.
`crates/yard/tests/e2e.rs` drives a real daemon in a throwaway directory. The
board needs gtk4-layer-shell; CI builds it with bar-anchor's
`gtk4-layer-shell` action, and releases go through bar-anchor's shared release
workflow (`.github/workflows/release.yml` calls it, then updates the package
manifests).

CI builds and tests on Linux, macOS and Windows. A change to the daemon, CLI
or runner works on all three, or degrades behind `cfg` with the reason in a
comment.

A workflow that commits (the release job's manifest update) authors the
commit as `$GITHUB_ACTOR`, never `github-actions[bot]`: GitHub lists every
author on `main` as a contributor.

## Isolation

The machine you work on may run an installed Switchyard. Run development
builds isolated: `examples/demo/run-demo.sh` starts a daemon and board on fake
projects, and `source <(examples/demo/run-demo.sh env)` points a shell's
`yard` at it. Isolation is the `SWITCHYARD_CONFIG_DIR`, `SWITCHYARD_STATE_DIR`
and `SWITCHYARD_RUNTIME_DIR` variables; code that starts services or units
checks `SWITCHYARD_RUNTIME_DIR` and leaves the installed ones alone.

## When behavior changes

Update in the same commit:

- `docs/design.md` for a new manifest or config key, protocol message or
  path.
- The README for anything a new user meets (CLI, keys, install).
- `skills/switchyard/SKILL.md` when the CLI or a manifest key it names
  changes.

Commits are conventional, scoped by area: `board`, `tray`, `cli`, `yard`,
`core`, `history`, `setup`, `demo`, `release`.

## Platforms

The suite targets Linux, Windows and macOS. `platforms` in
`docs/assets/suite.toml` lists where this app builds today, and `planned`
what a port still owes; CI and the pre-push hook hold it to `platforms`.

- Turn the hook on once per clone: `git config core.hooksPath .githooks`.
  Before a push it runs rustfmt and clippy for every platform listed (needs
  `rustup target add x86_64-pc-windows-gnu aarch64-apple-darwin` and, for
  crates with C code, `mingw-w64-gcc`). With `wine` installed it also runs
  the whole suite for Windows under wine (`.githooks/env` opts in), since
  clippy compiles tests there but never runs them. A failure there is a
  broken build on that platform: fix it, don't push past it with
  `--no-verify`.
- A path read from a command or the user is absolute when
  `Path::is_absolute()` says so, not when it starts with `/`: on Windows it
  starts with a drive (`C:\`), and `std::env::temp_dir()` in a test is one.
- Code for one platform goes behind `#[cfg(...)]`, helpers included: a
  function only Linux calls is dead code on Windows, and `-D warnings` fails
  the build there.
- A test that needs something one platform has (a Linux-only binary, Unix
  socket behavior, a POSIX shell, a path layout) is gated with `#[cfg(...)]`
  or skips elsewhere.

## The installed copy

This desk runs the released package, `lamproom-switchyard-bin` from
[Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds), in `/usr/bin`. After a
release is published:

```sh
gh workflow run update.yml -R Lamproom/pkgbuilds   # or wait up to two hours
paru -Sy --pkgbuilds && paru -S lamproom-switchyard-bin
```

Never copy a build into `~/.local/bin`: a shell would find that one and the
bar the other. Test a build from `target/`.
