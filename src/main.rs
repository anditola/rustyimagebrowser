//! A fast, minimal image browser.
//!
//! Point it at a folder; it shows the first image. Arrow keys move between
//! images. Decoding happens on background threads with prefetching, so
//! navigation stays instant.

mod decode;

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use winit::application::ApplicationHandler;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use fast_image_resize::Resizer;

use decode::{
    scale_fit, Decoded, DecodePool, DecodedImage, Frame, ScalePool, ScaleRequest, UserEvent,
};

/// How many neighbours on each side to decode ahead of the current image.
const PREFETCH_RADIUS: isize = 2;
/// Upper bound on decoded images kept in memory at once.
const CACHE_MAX: usize = 16;
/// Upper bound on composited frames kept at once. Frames are viewport-sized
/// (megabytes each), so this is kept tighter than the decoded-image cache.
/// Split view needs a few more: two panes plus neighbours, possibly at two
/// different pane sizes as the layout toggles.
const FRAME_CACHE_MAX: usize = 16;
/// Width in pixels of the separator drawn between the two split-view panes.
const SPLIT_DIVIDER: u32 = 2;
/// Colour of that separator (0x00RRGGBB) — a mid grey against the black letterbox.
const SPLIT_DIVIDER_COLOR: u32 = 0x0080_8080;

/// File extensions we attempt to open. Unknown files are skipped up front;
/// anything the decoder can't handle is reported per-image at open time.
const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "bmp", "webp", "tif", "tiff", "ico", "tga", "qoi", "pnm", "avif",
];

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

/// Cache key for a composited frame: the image plus the pane size it was scaled
/// to. Split view and single view request different sizes for the same image.
type FrameKey = (PathBuf, u32, u32);

struct App {
    files: Vec<PathBuf>,
    positions: HashMap<PathBuf, usize>,
    index: usize,
    /// True while the background scan is still discovering files.
    scanning: bool,
    /// When true, show the current image and its successor side by side.
    split: bool,
    /// xorshift64 state for the random-jump action.
    rng: u64,

    cache: HashMap<PathBuf, Arc<DecodedImage>>,
    errors: HashMap<PathBuf, String>,
    in_flight: HashSet<PathBuf>,

    /// Composited frames keyed by (path, pane width, pane height). Copied
    /// straight into the surface on redraw so the UI thread never scales.
    frames: HashMap<FrameKey, Arc<Frame>>,
    scale_in_flight: HashSet<FrameKey>,
    /// Last window inner size. When it changes, cached frames are the wrong
    /// size and get dropped/rebuilt.
    viewport: (u32, u32),

    pool: DecodePool,
    scale_pool: ScalePool,
    /// Used only for the synchronous fallback when the current image has no
    /// worker-produced frame yet (first view, or mid-resize).
    resizer: Resizer,

    window: Option<Arc<Window>>,
    _context: Option<softbuffer::Context<Arc<Window>>>,
    surface: Option<Surface>,
}

impl App {
    fn new(pool: DecodePool, scale_pool: ScalePool) -> Self {
        App {
            files: Vec::new(),
            positions: HashMap::new(),
            index: 0,
            scanning: true,
            split: false,
            // Seed from the wall clock; any non-zero value works for xorshift.
            rng: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
                | 1,
            cache: HashMap::new(),
            errors: HashMap::new(),
            in_flight: HashSet::new(),
            frames: HashMap::new(),
            scale_in_flight: HashSet::new(),
            viewport: (0, 0),
            pool,
            scale_pool,
            resizer: Resizer::new(),
            window: None,
            _context: None,
            surface: None,
        }
    }

    fn current_path(&self) -> Option<&PathBuf> {
        self.files.get(self.index)
    }

    /// Queue `index` for decoding unless it's already decoded, failed, or queued.
    fn ensure_requested(&mut self, index: usize) {
        let Some(path) = self.files.get(index) else {
            return;
        };
        if self.cache.contains_key(path)
            || self.errors.contains_key(path)
            || self.in_flight.contains(path)
        {
            return;
        }
        self.in_flight.insert(path.clone());
        self.pool.request(path.clone());
    }

    /// Request the current image and its neighbours.
    fn prefetch(&mut self) {
        self.ensure_requested(self.index);
        for d in 1..=PREFETCH_RADIUS {
            let i = self.index as isize;
            if let Ok(up) = usize::try_from(i + d) {
                self.ensure_requested(up);
            }
            if let Ok(down) = usize::try_from(i - d) {
                self.ensure_requested(down);
            }
        }
    }

    /// Drop cached images that are far from the current position.
    fn evict(&mut self) {
        if self.cache.len() <= CACHE_MAX {
            return;
        }
        let cur = self.index as isize;
        let mut by_distance: Vec<(isize, PathBuf)> = self
            .cache
            .keys()
            .map(|p| {
                let idx = self.positions.get(p).copied().unwrap_or(0) as isize;
                ((idx - cur).abs(), p.clone())
            })
            .collect();
        // Farthest first.
        by_distance.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, path) in by_distance {
            if self.cache.len() <= CACHE_MAX {
                break;
            }
            self.cache.remove(&path);
        }
    }

    /// Drop cached frames far from the current position.
    fn evict_frames(&mut self) {
        if self.frames.len() <= FRAME_CACHE_MAX {
            return;
        }
        let cur = self.index as isize;
        let mut by_distance: Vec<(isize, FrameKey)> = self
            .frames
            .keys()
            .map(|key| {
                let idx = self.positions.get(&key.0).copied().unwrap_or(0) as isize;
                ((idx - cur).abs(), key.clone())
            })
            .collect();
        by_distance.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, key) in by_distance {
            if self.frames.len() <= FRAME_CACHE_MAX {
                break;
            }
            self.frames.remove(&key);
        }
    }

    /// Pane size for the current layout: half width in split view, full width
    /// otherwise.
    fn pane_size(&self, w: u32, h: u32) -> (u32, u32) {
        if self.split {
            ((w.saturating_sub(SPLIT_DIVIDER) / 2).max(1), h)
        } else {
            (w, h)
        }
    }

    /// Is `(path, w, h)` one of the frames currently on screen?
    fn is_visible(&self, path: &PathBuf, w: u32, h: u32) -> bool {
        let (win_w, win_h) = self.viewport;
        if (w, h) != self.pane_size(win_w, win_h) {
            return false;
        }
        self.files.get(self.index) == Some(path)
            || (self.split && self.files.get(self.index + 1) == Some(path))
    }

    /// Queue `index` for scaling to `(w, h)` unless a matching frame already
    /// exists, one is queued, or the image isn't decoded yet.
    fn ensure_scaled(&mut self, index: usize, w: u32, h: u32) {
        let Some(path) = self.files.get(index).cloned() else {
            return;
        };
        let key = (path.clone(), w, h);
        if self.frames.contains_key(&key) || self.scale_in_flight.contains(&key) {
            return;
        }
        let Some(image) = self.cache.get(&path).cloned() else {
            return;
        };
        self.scale_in_flight.insert(key);
        self.scale_pool.request(ScaleRequest { path, image, w, h });
    }

    /// Pre-scale the images around the current position at the current pane size
    /// so navigating (and revealing the split's right pane) stays instant.
    fn schedule_scaling(&mut self, w: u32, h: u32) {
        let (pw, ph) = self.pane_size(w, h);
        // One extra ahead in split view: the next move promotes index+1 to the
        // left and brings a fresh image into the right pane.
        let ahead = PREFETCH_RADIUS as usize + if self.split { 1 } else { 0 };
        let lo = self.index.saturating_sub(PREFETCH_RADIUS as usize);
        let hi = self.index + ahead;
        for i in lo..=hi {
            self.ensure_scaled(i, pw, ph);
        }
    }

    /// Shared work after the current index changes: prefetch decodes, pre-scale
    /// to the current viewport, evict, and repaint.
    fn on_index_changed(&mut self) {
        self.prefetch();
        self.evict();
        let (w, h) = self.viewport;
        if w > 0 && h > 0 {
            self.schedule_scaling(w, h);
        }
        self.request_redraw();
    }

    fn navigate(&mut self, delta: isize) {
        if self.files.is_empty() {
            return;
        }
        let last = self.files.len() - 1;
        let new = (self.index as isize + delta).clamp(0, last as isize) as usize;
        if new != self.index {
            self.index = new;
            self.on_index_changed();
        }
    }

    /// Jump to a random image (a different one when more than one exists).
    fn random_jump(&mut self) {
        let len = self.files.len();
        if len <= 1 {
            return;
        }
        // xorshift64.
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        // Pick from the other len-1 positions so we always move.
        let offset = 1 + (x % (len as u64 - 1)) as usize;
        self.jump_to((self.index + offset) % len);
    }

    fn jump_to(&mut self, index: usize) {
        if self.files.is_empty() {
            return;
        }
        let index = index.min(self.files.len() - 1);
        if index != self.index {
            self.index = index;
            self.on_index_changed();
        }
    }

    /// Toggle side-by-side split view. The pane size changes, so schedule
    /// scaling for the new layout and repaint.
    fn toggle_split(&mut self) {
        self.split = !self.split;
        let (w, h) = self.viewport;
        if w > 0 && h > 0 {
            self.schedule_scaling(w, h);
        }
        self.request_redraw();
        self.update_title();
    }

    fn request_redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// Open the current image in the system's default application.
    fn open_current(&self) {
        self.launch_open(&[]);
    }

    /// Reveal the current image in Finder (opens its containing folder with the
    /// file selected).
    fn reveal_current(&self) {
        self.launch_open(&["-R"]);
    }

    /// Show a native popup listing every keyboard action.
    fn show_help(&self) {
        let message = concat!(
            "RustyImageBrowser — keyboard shortcuts\\n\\n",
            "Left / Up            previous image\\n",
            "Right / Down         next image\\n",
            "PageUp / PageDown    jump 10 images\\n",
            "Home / End           first / last image\\n",
            "r                    jump to a random image\\n",
            "2                    toggle split view (two side by side)\\n",
            "f                    open image in default app\\n",
            "d                    reveal image in Finder\\n",
            "h                    show this help\\n",
            "q / Esc              quit\\n\\n",
            "In split view, actions act on the left image.",
        );
        let script = format!(
            "display dialog \"{message}\" with title \"RustyImageBrowser\" \
             buttons {{\"OK\"}} default button \"OK\"",
        );
        let result = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .spawn();
        if let Err(e) = result {
            eprintln!("failed to show help: {e}");
        }
    }

    /// Spawn `open [flags] <current path>` without blocking the UI thread.
    fn launch_open(&self, flags: &[&str]) {
        let Some(path) = self.current_path() else {
            return;
        };
        let result = std::process::Command::new("open")
            .args(flags)
            .arg(path)
            .spawn();
        if let Err(e) = result {
            eprintln!("failed to open {}: {}", path.display(), e);
        }
    }

    fn update_title(&self) {
        let Some(w) = &self.window else { return };
        let title = match self.current_path() {
            Some(path) => {
                let name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let scanning = if self.scanning { "  scanning…" } else { "" };
                let split = if self.split { "  [split]" } else { "" };
                format!(
                    "{}  ({}/{}){}{} — RustyImageBrowser",
                    name,
                    self.index + 1,
                    self.files.len(),
                    split,
                    scanning
                )
            }
            None if self.scanning => "scanning… — RustyImageBrowser".to_string(),
            None => "no images — RustyImageBrowser".to_string(),
        };
        w.set_title(&title);
    }

    fn draw(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));

        // A resized window invalidates every cached frame; rebuild lazily.
        if self.viewport != (w, h) {
            self.viewport = (w, h);
            self.frames.clear();
            self.scale_in_flight.clear();
        }

        // Which images occupy which horizontal slice: one full-width pane
        // normally, or two half-width panes (index, index+1) in split view.
        let (pw, _) = self.pane_size(w, h);
        let mut slots: Vec<(usize, u32)> = Vec::new(); // (image index, x offset)
        if self.split {
            slots.push((self.index, 0));
            if self.index + 1 < self.files.len() {
                slots.push((self.index + 1, w - pw));
            }
        } else if self.index < self.files.len() {
            slots.push((self.index, 0));
        }

        // Resolve each slot to a composited pane frame: a ready worker frame
        // (just a copy), or scale it synchronously now so it's shown immediately
        // and cached for later. Undecoded images stay black.
        let mut panes: Vec<(u32, Arc<Frame>)> = Vec::new();
        for (idx, x) in &slots {
            let Some(path) = self.files.get(*idx).cloned() else {
                continue;
            };
            let key = (path.clone(), pw, h);
            let frame = match self.frames.get(&key).cloned() {
                Some(f) => Some(f),
                None => self.cache.get(&path).cloned().map(|img| {
                    let f = Arc::new(scale_fit(&mut self.resizer, &img, pw, h));
                    self.frames.insert(key, f.clone());
                    f
                }),
            };
            if let Some(f) = frame {
                panes.push((*x, f));
            }
        }
        self.evict_frames();

        if let Some(surface) = self.surface.as_mut() {
            surface
                .resize(NonZeroU32::new(w).unwrap(), NonZeroU32::new(h).unwrap())
                .unwrap();
            let mut buffer = surface.buffer_mut().unwrap();
            buffer.fill(0x0000_0000); // background / letterbox
            for (x, frame) in &panes {
                let fw = frame.w;
                for row in 0..frame.h.min(h) {
                    let src = &frame.pixels[(row * fw) as usize..((row + 1) * fw) as usize];
                    let start = (row * w + x) as usize;
                    buffer[start..start + fw as usize].copy_from_slice(src);
                }
            }
            // A separator line down the gap left between the two panes.
            if slots.len() == 2 {
                let (gap_start, gap_end) = (pw, w - pw);
                for row in 0..h {
                    let start = (row * w + gap_start) as usize;
                    let end = (row * w + gap_end) as usize;
                    buffer[start..end].fill(SPLIT_DIVIDER_COLOR);
                }
            }
            buffer.present().unwrap();
        }

        self.schedule_scaling(w, h);
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes().with_title("RustyImageBrowser");
        let window = Arc::new(event_loop.create_window(attrs).unwrap());
        let context = softbuffer::Context::new(window.clone()).unwrap();
        let surface = softbuffer::Surface::new(&context, window.clone()).unwrap();

        self.window = Some(window);
        self._context = Some(context);
        self.surface = Some(surface);

        self.prefetch();
        self.update_title();
        self.request_redraw();
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Decoded(Decoded::Ok(path, img)) => {
                self.in_flight.remove(&path);
                self.cache.insert(path.clone(), img);
                self.evict();
                // Pre-scale a freshly decoded neighbour at the current pane size
                // so navigating to it is instant.
                let (w, h) = self.viewport;
                if w > 0 && h > 0 {
                    if let Some(idx) = self.positions.get(&path).copied() {
                        if (idx as isize - self.index as isize).abs() <= PREFETCH_RADIUS + 1 {
                            let (pw, ph) = self.pane_size(w, h);
                            self.ensure_scaled(idx, pw, ph);
                        }
                    }
                }
                // Repaint if this image is one of the panes now on screen.
                let shows = self.files.get(self.index) == Some(&path)
                    || (self.split && self.files.get(self.index + 1) == Some(&path));
                if shows {
                    self.request_redraw();
                }
            }
            UserEvent::Decoded(Decoded::Err(path, msg)) => {
                self.in_flight.remove(&path);
                eprintln!("failed to decode {}: {}", path.display(), msg);
                self.errors.insert(path, msg);
            }
            UserEvent::Scaled { path, frame } => {
                let key = (path.clone(), frame.w, frame.h);
                self.scale_in_flight.remove(&key);
                let visible = self.is_visible(&path, frame.w, frame.h);
                self.frames.insert(key, frame);
                self.evict_frames();
                if visible {
                    self.request_redraw();
                }
            }
            UserEvent::Found(batch) => {
                let was_empty = self.files.is_empty();
                let base = self.files.len();
                for (i, path) in batch.into_iter().enumerate() {
                    self.positions.insert(path.clone(), base + i);
                    self.files.push(path);
                }
                // First images arrived — show one and start prefetching.
                if was_empty && !self.files.is_empty() {
                    self.index = 0;
                    self.prefetch();
                    self.request_redraw();
                }
                self.update_title();
            }
            UserEvent::ScanDone => {
                self.scanning = false;
                if self.files.is_empty() {
                    eprintln!("no images found");
                    _event_loop.exit();
                    return;
                }
                eprintln!("loaded {} images", self.files.len());
                self.update_title();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                self.draw();
                self.update_title();
            }
            WindowEvent::Resized(_) => self.request_redraw(),
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state != ElementState::Pressed {
                    return;
                }
                match event.physical_key {
                    PhysicalKey::Code(KeyCode::ArrowRight | KeyCode::ArrowDown) => {
                        self.navigate(1)
                    }
                    PhysicalKey::Code(KeyCode::ArrowLeft | KeyCode::ArrowUp) => self.navigate(-1),
                    PhysicalKey::Code(KeyCode::PageDown) => self.navigate(10),
                    PhysicalKey::Code(KeyCode::PageUp) => self.navigate(-10),
                    PhysicalKey::Code(KeyCode::Home) => self.jump_to(0),
                    PhysicalKey::Code(KeyCode::End) => self.jump_to(usize::MAX),
                    PhysicalKey::Code(KeyCode::KeyR) => self.random_jump(),
                    PhysicalKey::Code(KeyCode::Digit2) => self.toggle_split(),
                    PhysicalKey::Code(KeyCode::KeyF) => self.open_current(),
                    PhysicalKey::Code(KeyCode::KeyD) => self.reveal_current(),
                    PhysicalKey::Code(KeyCode::KeyH) => self.show_help(),
                    PhysicalKey::Code(KeyCode::Escape | KeyCode::KeyQ) => event_loop.exit(),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Walk `dir`, streaming batches of image paths to the UI as each directory is
/// read, so the window can show the first image without waiting for the whole
/// tree. Descends into subdirectories when `recursive`, skipping symlinks so we
/// never chase a link loop. Stops early if the UI has closed.
fn scan(dir: &Path, recursive: bool, proxy: &EventLoopProxy<UserEvent>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("skipping {}: {}", dir.display(), e);
            return;
        }
    };

    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            if recursive {
                dirs.push(path);
            }
        } else if file_type.is_file() && is_image(&path) {
            files.push(path);
        }
    }

    // Deterministic order: this directory's images (sorted), then its
    // subdirectories (sorted), depth-first.
    files.sort();
    if !files.is_empty() && proxy.send_event(UserEvent::Found(files)).is_err() {
        return; // UI closed.
    }
    dirs.sort();
    for d in dirs {
        scan(&d, recursive, proxy);
    }
}

fn main() {
    let mut recursive = false;
    let mut dir: Option<PathBuf> = None;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-r" | "--recursive" => recursive = true,
            "-h" | "--help" => {
                eprintln!("usage: rustyimagebrowser [-r|--recursive] [DIR]");
                return;
            }
            _ if dir.is_none() => dir = Some(PathBuf::from(arg)),
            _ => {
                eprintln!("unexpected argument: {arg}");
                std::process::exit(1);
            }
        }
    }
    let dir = dir.unwrap_or_else(|| PathBuf::from("."));

    if !dir.is_dir() {
        eprintln!("not a directory: {}", dir.display());
        std::process::exit(1);
    }

    eprintln!("scanning {}…", dir.display());

    let event_loop = EventLoop::<UserEvent>::with_user_event().build().unwrap();
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();

    let workers = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).max(1))
        .unwrap_or(2);
    let pool = DecodePool::new(workers, proxy.clone());
    // Scaling is bursty and cheaper than decoding; a couple of threads keep the
    // viewport fed without contending with the decode pool for every core.
    let scale_pool = ScalePool::new(workers.min(2), proxy.clone());

    // Discover files on a background thread so the window opens immediately and
    // the first image appears without waiting for the whole tree to be walked.
    std::thread::spawn(move || {
        scan(&dir, recursive, &proxy);
        let _ = proxy.send_event(UserEvent::ScanDone);
    });

    let mut app = App::new(pool, scale_pool);
    event_loop.run_app(&mut app).unwrap();
}
