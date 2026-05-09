# cargo-relocate

Idempotently relocate Cargo `target/` directories to external storage via symlinks.

## Build

```sh
cargo install --path .
```

Unix-only (uses `std::os::unix::fs::symlink`).

## Usage

```sh
# See what would happen, biggest first
cargo-relocate --root ~/code --dest /Volumes/tb4ssd/rust_targets --sort-by-size --dry-run

# Only relocate targets ≥ 100M (skip tiny ones not worth the symlink)
cargo-relocate --root ~/code --dest /Volumes/tb4ssd/rust_targets --min-size 100M

# Retarget symlinks pointing at an old/missing volume
cargo-relocate --root ~/code --dest /Volumes/tb4ssd/rust_targets --fix-wrong-links

# Skip a project you're actively working on (repeat for multiple)
cargo-relocate --root ~/code --dest /Volumes/tb4ssd/rust_targets \
    --exclude ~/code/myproject --exclude ~/code/scratch

# Show every entry's status, including already-linked ones
cargo-relocate --root ~/code --dest /Volumes/tb4ssd/rust_targets --verbose
```

Flags: `--root` (scan from), `--dest` (mirror to), `--dry-run`, `--fix-wrong-links`,
`--min-size {N|NK|NM|NG|NT}`, `--sort-by-size`, `--verbose`,
`--exclude PATH` (repeatable), `--build-fresh-secs SECS`.

## Avoiding active builds

Moving a `target/` while a build is running corrupts state. Two guards:

- `--exclude PATH` — skip the given project and anything under it. Use it
  for whatever you're actively hacking on. Repeatable.
- Lockfile freshness — if any `target/**/.cargo-lock` was touched within
  `--build-fresh-secs` (default 600s / 10min), the project is reported as
  `build-busy` and skipped. Stale locks (older than the window) are
  ignored, so a crashed build from yesterday doesn't block forever.
  `--build-fresh-secs 0` disables the check.

## State machine

For every `target/` entry that has a sibling `Cargo.toml`, classify and act:

| `target/` state                              | `dest/` state | Action                              |
| -------------------------------------------- | ------------- | ----------------------------------- |
| Missing                                      | any           | Create empty `dest/`, symlink       |
| Symlink → `dest` (canonical)                 | any           | Skip (already correct)              |
| Symlink → broken                             | any           | Recreate `dest/`, replace symlink   |
| Symlink → other valid path                   | any           | Warn; with `--fix-wrong-links`, replace symlink (does not migrate old data) |
| Real dir                                     | Missing       | `mv` to `dest/`, symlink            |
| Real dir                                     | Exists        | **Conflict** — refuse, report       |
| Other (file, socket, ...)                    | any           | Skip                                |

The mapping is `dest_root / <relative path from root> / target`, e.g.
`~/code/bevy/target` → `/Volumes/tb4ssd/rust_targets/bevy/target`. This avoids
the collision in the original `sed`-based identifier scheme.

## Why a sibling-`Cargo.toml` check, not workspace parsing

In a Cargo workspace, only the root has a `target/` (members share it).
Filtering "directory named `target` next to a `Cargo.toml`" naturally hits
exactly the right level, without spawning `cargo metadata` or parsing TOML.

This also handles the false positives in your tree — Xcode's
`XCBuildData/PIFCache/target` and `node_modules/.../target` directories don't
have a sibling `Cargo.toml` and are skipped. The walker also explicitly prunes
`DerivedData`, `XCBuildData`, `Intermediates.noindex`, `PIFCache`,
`node_modules`, `.git`, `.idea`, `.vscode`, `.venv`, and `venv` so it doesn't
waste time descending into them.

## Cross-device moves

`fs::rename` returns `EXDEV` between filesystems (the typical case here:
internal SSD → external Thunderbolt). Falls back to `mv`, which on macOS uses
APFS clone-on-write where applicable and is well-tested for this case.

## Idempotency

Re-runs after the first pass classify every entry as `AlreadyLinked` and do
nothing. Safe to add to a cron or a shell hook.

## Why symlinks, not `.cargo/config.toml`

Per-project `.cargo/config.toml` with `[build] target-dir` would also relocate
output, but for OSS work it's awkward — you can't commit it (hardcoded local
path), gitignoring it makes the project's build silently behave differently per
contributor, and Bevy in particular wouldn't want it in-tree. Symlinks at
`target/` are invisible to git (already gitignored) and contributor-neutral.
