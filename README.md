# HDD Analyser

A disk usage explorer for macOS, built in Rust with Ratatui. Scans are read-only. The folder tree is sorted by allocated size, and the rings show how each folder's space is divided among its subfolders.

## Run

With Rust 1.90 or newer and a color terminal:

```sh
cargo run --release                        # home folder
cargo run --release -- "$HOME/Downloads"   # any folder or mounted drive
cargo run --release -- --disk               # macOS startup disk
```

| Key | Action |
| --- | --- |
| ↑ / ↓ or click a ring slice | Select a folder |
| → / ← | Expand or collapse; move to a child or parent if already expanded/collapsed |
| Enter / Backspace | Zoom the rings into the selected folder / back out |
| H / D / R | Scan home / scan the startup disk / refresh selected folder (root: refresh all) |
| ? | Show or close the shortcut guide |
| Tab | Switch between the folder tree and files directly inside the selected folder |
| V | Open or close the selected file's preview in the right pane |
| ↑ / ↓ with preview open | Select the previous or next file and update the preview |
| Page Up / Page Down | Scroll text or turn PDF pages in the preview |
| ← / → in the preview | Scroll text horizontally or turn PDF pages |
| T | Open the selected folder (or the selected file's parent) in a new Herdr tab |
| O | Open the selected folder in Finder, or reveal the selected file |
| Delete / X | Ask to move the selected file or folder to Trash; confirm with Y or cancel with N/Esc |
| Esc / Q | Return to the tree or cancel the scan / quit |

While a scan runs, the status line shows a spinner and a live count of entries checked. Press Esc to cancel. Refresh keeps the previous results visible until the scan completes. It updates only the selected branch (the containing folder in the file view); other branches retain their last scanned sizes. If the branch contains or previously contained hard links, refresh scans the entire scope to avoid double counting.

Previews support UTF-8 text, PNG, JPEG, GIF, WebP, and PDF. Images and PDF pages use native Kitty, iTerm2, or Sixel graphics when detected, and fall back to colored terminal blocks otherwise. The preview footer shows the active mode. With Herdr, native rendering requires Kitty graphics support in the outer terminal. Animated images show a still frame. PDF previews require Poppler (`brew install poppler`); use ←/→ or Page Up/Page Down to change pages. The preview pane shows a message instead of opening files over 32 MiB, text over 256 KiB or 4,000 lines, or images that exceed decode limits. Press V or Esc to close the preview and return to file selection.

Herdr needs a running session. Move to Trash requires macOS 15 or newer and never permanently deletes items. The scan root and startup volumes are protected. After a successful move, the app rescans the original scope.

The white slice marks the selected folder. Slices in the same branch share a color family, with different shades for subfolders. Gaps can represent files stored directly in a folder or subfolders too small to draw; a larger terminal shows more detail. The Usage column is relative to the entire scan, even when the rings are zoomed.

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

## Checks and releases

GitHub Actions runs `just check` on macOS and Ubuntu for opened, updated, and reopened pull requests and for pushes to `main`.

From a clean checkout of the `main` commit you want to release, run `just release v0.1.0` (replace the tag with your version). This runs `just check`, creates an annotated tag on `HEAD`, and pushes only that tag to GitHub. It does not publish binaries or a GitHub Release entry. If the push fails after the tag is created, retry with `git push --no-follow-tags origin refs/tags/v0.1.0` using the same tag.
