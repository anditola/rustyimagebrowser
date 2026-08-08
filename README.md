# imagebrowser

A fast, minimal image browser. Point it at a folder and it shows the first
image; arrow keys move between images. Decoding and scaling happen on background
threads with prefetching, so navigation stays responsive even for huge images.

Co-created with [Claude Code](https://claude.com/claude-code), working toward a
single goal: an ultra-fast, minimal image viewer/browser.

## Requirements

- [Rust](https://rustup.rs) (stable, edition 2021)
- macOS for the `f` / `d` / `h` actions (they shell out to `open` / `osascript`).
  Everything else is cross-platform.

## Build

```sh
cargo build --release
```

The optimized binary lands at `target/release/imagebrowser`.

## Run

```sh
# Browse the current directory
cargo run --release

# Browse a specific folder
cargo run --release -- ~/Pictures

# Recurse into subfolders
cargo run --release -- -r ~/Pictures
```

Or run the built binary directly:

```sh
./target/release/imagebrowser -r ~/Pictures
```

### Usage

```
imagebrowser [-r|--recursive] [DIR]
```

- `DIR` — folder to browse (defaults to the current directory)
- `-r`, `--recursive` — descend into subdirectories
- `-h`, `--help` — print usage

Supported formats: jpg, jpeg, png, gif, bmp, webp, tif/tiff, ico, tga, qoi,
pnm, avif. The window opens immediately and files stream in as the folder is
scanned, so large trees don't block startup.

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `←` / `↑` | Previous image |
| `→` / `↓` | Next image |
| `PageUp` / `PageDown` | Jump 10 images |
| `Home` / `End` | First / last image |
| `r` | Jump to a random image |
| `2` | Toggle split view (two images side by side) |
| `f` | Open the image in the default app |
| `d` | Reveal the image in Finder |
| `h` | Show the help popup |
| `q` / `Esc` | Quit |

In split view the current image is on the left and its successor on the right;
navigation and the `f` / `d` actions act on the **left** image.
