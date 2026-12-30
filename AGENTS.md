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
board needs gtk4-layer-shell. `.githooks/pre-push` is the gate; there is no GitHub Actions
CI, and nothing runs the tests on macOS.

A change to the daemon, CLI or runner works on Linux, macOS and Windows, or
degrades behind `cfg` with the reason in a comment.

## Release

A release is a `chore(release): bump to X.Y.Z` commit that moves the version
in `Cargo.toml`, `Cargo.lock` and `android/app/build.gradle.kts` (its
`versionCode` too) and adds its notes in `docs/releases/X.Y.Z.md`, in plain
words for the user: what they will notice, not the commits. Then run
`lamproom-release` (`~/Sites/bar-anchor/tools/release.sh`). It reads
`release.toml`, tests locally, builds Linux (glibc and static musl) and
Windows, publishes the GitHub release, renders and commits `Formula/` and
`bucket/`, updates `lamproom-pkgbuilds` and installs here. macOS and `aarch64`
Linux build from source. The phone app is no part of it: build it in
`android/` (`lowprio ./gradlew --no-daemon --max-workers=4 testDebugUnitTest
assembleRelease`) and `adb install -r` the APK from this desk, since an upgrade
must be signed with the same key as the install.

The places and peers run `yard` too, and `serve_*` changes need both ends:
update them after a release (the homelab skill says how).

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
what a port still owes; the pre-push hook holds it to `platforms`.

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
[Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds), in `/usr/bin`.
`lamproom-release` updates it.

Never copy a build into `~/.local/bin`: a shell would find that one and the
bar the other. Test a build from `target/`.
