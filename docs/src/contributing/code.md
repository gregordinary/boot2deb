# Code

This page is about the rules that the tests and CI enforce on the Rust code, the scripts and
the shipped config. Most of them exist because a second copy of something is easy to add and
hard to notice.

## Before you push

Run what CI runs, from the `boot2deb/` directory:

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --workspace
cargo test --locked --workspace
python3 style/prose-lint.py --config prose-lint.toml
python3 style/prose-lint.py --config prose-lint.toml --voice
```

## One implementation of each job

Some jobs are done in many places: running git, hashing a file, writing a file safely, or
checking that a path stays inside a directory. Each has one implementation, and all other code
calls it.

`crates/engine/tests/single_home.rs` has a table of these jobs. Each entry gives the code that
does the job, the files that can contain it, and the function to call instead. The test fails if
the code is in any other file, and prints the function to use:

```text
crates/engine/src/example.rs:41: to publish a file or directory by renaming it, use
`publish::{write, write_with, copy, publish_dir}`, which also sync
```

If your code does a different job that happens to look the same, add your file to the entry.
Write the reason in a comment beside it. If you move the last use out of a file, take the file off
the list. The test also fails on an entry that nothing needs.

When you write a helper that replaces copies, add an entry for it. Otherwise the next copy
goes unnoticed.

The same file has these checks:

- The shell scripts share `rootdev.sh` and `kernel-hook.sh` in `base/overlay/usr/lib/boot2deb/`.
  Use them to find the root disk and to read the board's boot settings.
- Every `test-*.sh` script uses `base/test-lib.sh`, and `first_boot_hooks.rs` runs it.
- A udev rule is in one overlay only.
- Some crates are not allowed, because a crate that is already linked does their work. The
  list says what to use.

## Function length

Clippy warns about a function of more than 200 lines, and CI treats a warning as an error. The
limit is in `clippy.toml`. If a function is longer, split it into steps that each have a name.

## Config layers

A fact belongs on the layer that everything it applies to shares. `crates/core/tests/shipped_layers.rs`
checks the shipped layers:

| The test finds | What to do |
| --- | --- |
| A package on two boards | Move it to a feature that both boards select |
| A key on a device with the value it would inherit | Remove the key |
| The same check on every SoC of an architecture | Move it to the architecture's layer |
| Two SoCs that build the same source from different places | Make them agree |

A recipe states only what differs from the board's defaults, and a test finds the keys that
don't. See [Adding a board](adding-a-board.md) for how a board's files fit together.

## What a package depends on

Everything that can change a compiled package goes in the `inputs` function beside its build
stage. The lock's digest and the cache key both come from that list. If an input is missing, an
edit to it can produce a different package with the same version.
