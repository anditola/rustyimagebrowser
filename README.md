```
    ____             __        ____                           ____
   / __ \__  _______/ /___  __/  _/___ ___  ____ _____ ____  / __ )_________ _      __________  _____
  / /_/ / / / / ___/ __/ / / // // __ `__ \/ __ `/ __ `/ _ \/ __  / ___/ __ \ | /| / / ___/ _ \/ ___/
 / _, _/ /_/ (__  ) /_/ /_/ // // / / / / / /_/ / /_/ /  __/ /_/ / /  / /_/ / |/ |/ (__  )  __/ /
/_/ |_|\__,_/____/\__/\__, /___/_/ /_/ /_/\__,_/\__, /\___/_____/_/   \____/|__/|__/____/\___/_/
                     /____/                    /____/
```

# RustyImageBrowser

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

The optimized binary lands at `target/release/rustyimagebrowser`.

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
./target/release/rustyimagebrowser -r ~/Pictures
```

### Usage

```
rustyimagebrowser [-r|--recursive] [DIR]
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

## Architecture

Everything is built around one rule: **the UI thread never decodes, never
scales, and never blocks on I/O.** It only copies finished pixels into the
window. That's what keeps navigation responsive even for huge images.

### Three actors

- **UI thread** (`src/main.rs`, the `App` struct) — owns the window, handles
  keyboard input, and blits pre-computed frames. It runs on winit's
  `ControlFlow::Wait`, so it sleeps when idle and uses no CPU between
  interactions.
- **Decode pool** (`src/decode.rs`, `DecodePool`) — one worker thread per core
  (minus one for the UI). Each pulls a path off a shared channel, runs
  `image::open` → RGBA8, and sends the result back. Sharing one receiver gives
  work-stealing for free.
- **Scale pool** (`ScalePool`) — a separate, smaller pool (max 2 threads).
  Decoding is expensive and bursty; scaling is cheaper. Keeping them apart means
  a flood of resizes during a window drag can't starve decoding.

Workers never touch shared UI state. They hand results back by waking the winit
event loop with a `UserEvent` (`Decoded`, `Scaled`, `Found`, `ScanDone`), so all
mutation of `App` happens on one thread — **no locks anywhere.** The channels and
the event-loop proxy are the only synchronization.

### The pipeline

```
scan thread ── Found(paths) ──┐
                              ▼
   path ──DecodePool──▶ DecodedImage (full-res RGBA, cached)
                              │
                              ▼
   (path,w,h) ──ScalePool──▶ Frame (viewport-sized, letterboxed, 0x00RRGGBB)
                              │
                              ▼
                    UI thread: copy rows into the surface, present
```

Two caches back the two stages: decoded full-res images keyed by path
(`CACHE_MAX`), and composited viewport-sized frames keyed by
`(path, paneWidth, paneHeight)` (`FRAME_CACHE_MAX`). A decode is expensive and
size-independent; a frame is cheap but size-dependent — so resizing the window
invalidates every frame while the costly decoded images survive. Frames are
already in the surface's native `0x00RRGGBB` layout, so painting is a tight
row-by-row `copy_from_slice` with no per-pixel work.

### Staying ahead of the user

- **Prefetch** — the current image and its neighbours (`PREFETCH_RADIUS`) are
  decoded and pre-scaled to the current pane size before you navigate to them.
- **Eviction** — caches are trimmed by dropping entries farthest (by index)
  from the current position: a cheap LRU approximation that matches how you
  actually move between adjacent images.
- **Synchronous fallback** — if you jump somewhere no worker has reached yet
  (first launch, mid-resize, random jump), the UI scales that one image inline
  so the screen is never blank, then caches the result.
- **Streaming scan** — the directory walk runs on its own thread and sends
  sorted batches per directory, depth-first, so the first image appears before
  the whole tree is walked. Symlinks are skipped to avoid loops.

### Other choices

- **softbuffer, not a GPU stack** — the viewer just blits pre-scaled frames, so
  a CPU framebuffer avoids the dependencies and startup cost of wgpu for no real
  benefit. The heavy resize work is off-thread via `fast_image_resize` (SIMD).
- **`Arc<DecodedImage>` / `Arc<Frame>`** — a decoded image can be handed to a
  scale worker while staying in the cache, with no copying of megabytes.
- **Dedup sets** (`in_flight`, `scale_in_flight`) — stop the same work being
  queued twice as overlapping prefetch ranges slide past during fast navigation.
- **Release profile** — thin LTO, one codegen unit, and `panic = "abort"`; even
  dev builds compile dependencies at `opt-level = 3` so decoding isn't painful
  while debugging.
