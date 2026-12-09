# HDD Analyser

A read-only disk usage explorer for macOS, built in Rust with Ratatui. The folder tree is sorted by allocated size, and the rings show how each folder's space is divided among its subfolders.

## Run

With Rust 1.88 or newer and a color terminal:

```sh
cargo run --release                        # home folder
cargo run --release -- "$HOME/Downloads"   # any folder or mounted drive
cargo run --release -- --disk               # macOS startup disk
```

| Key | Action |
| --- | --- |
| ↑ / ↓ | Select a folder |
| → / ← | Expand or collapse; move to a child or parent if already expanded/collapsed |
| Enter / Backspace | Zoom the rings into the selected folder / back out |
| H / D / R | Scan home / scan the startup disk / rescan |
| Esc / Q | Cancel the scan / quit |

The white sector marks the selected folder if it is visible in the chart. Gaps can represent files stored directly in a folder or subfolders too small to draw. The Usage column is relative to the entire scan, even when the rings are zoomed.

The startup scan covers the System and Data volumes, not other mounted drives. Scans skip symlinks and count hard-linked files once. Unreadable entries are reported; if you need protected folders included, review **System Settings → Privacy & Security → Full Disk Access** for your terminal app. Results are estimates of allocated file space, not necessarily what macOS reports as used or reclaimable: APFS clones and snapshots can make those numbers differ.

## Build and install locally

With [`just`](https://just.systems/) installed (`brew install just`):

```sh
just                           # list recipes
just build                     # build target/release/hdd-analyser
just run "$HOME/Downloads"     # run without installing
just check                     # format check, Clippy, and tests
just install                   # install hdd-analyser locally
hdd-analyser --disk            # run from anywhere
just uninstall                 # remove the local install
```

Cargo installs into `~/.cargo/bin` by default. If your shell can't find `hdd-analyser`, add that directory to your `PATH`.
