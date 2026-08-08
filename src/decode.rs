//! Background image decoding.
//!
//! A small pool of worker threads pulls decode requests off a shared channel,
//! decodes to RGBA8, and hands the result back to the UI thread by waking the
//! winit event loop with a user event. The UI thread never blocks on I/O or
//! decode work, so navigation stays responsive even for huge images.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use crossbeam_channel::{Receiver, Sender};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{PixelType, Resizer};
use winit::event_loop::EventLoopProxy;

/// A decoded image kept in the cache, ready to be scaled and blitted.
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

/// A fully composited, letterboxed frame sized to the viewport, ready to be
/// copied straight into the window surface (0x00RRGGBB, `w * h` pixels).
pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u32>,
}

/// Result delivered to the UI thread via the event loop proxy.
pub enum Decoded {
    Ok(PathBuf, Arc<DecodedImage>),
    Err(PathBuf, String),
}

/// User events pushed into the winit event loop.
pub enum UserEvent {
    Decoded(Decoded),
    /// A scaled frame for `path` at its embedded viewport size.
    Scaled { path: PathBuf, frame: Arc<Frame> },
    /// A batch of newly discovered image paths from the background scan.
    Found(Vec<PathBuf>),
    /// The background scan finished walking the tree.
    ScanDone,
}

/// Handle the UI thread uses to submit decode requests.
#[derive(Clone)]
pub struct DecodePool {
    tx: Sender<PathBuf>,
}

impl DecodePool {
    /// Spawn `workers` decode threads. Results arrive as `UserEvent::Decoded`
    /// on the event loop identified by `proxy`.
    pub fn new(workers: usize, proxy: EventLoopProxy<UserEvent>) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded::<PathBuf>();
        for _ in 0..workers.max(1) {
            let rx: Receiver<PathBuf> = rx.clone();
            let proxy = proxy.clone();
            thread::spawn(move || {
                while let Ok(path) = rx.recv() {
                    let result = decode(&path);
                    // If the UI has exited, the proxy send fails; just stop.
                    if proxy.send_event(UserEvent::Decoded(result)).is_err() {
                        break;
                    }
                }
            });
        }
        DecodePool { tx }
    }

    /// Queue a file for decoding. Callers dedupe against in-flight requests.
    pub fn request(&self, path: PathBuf) {
        let _ = self.tx.send(path);
    }
}

/// A request to scale a decoded image to a specific viewport size.
pub struct ScaleRequest {
    pub path: PathBuf,
    pub image: Arc<DecodedImage>,
    pub w: u32,
    pub h: u32,
}

/// Handle the UI thread uses to submit scale requests. Mirrors [`DecodePool`],
/// but the workers resize to the current viewport and composite a letterboxed
/// frame, so the UI thread never runs a resize itself.
#[derive(Clone)]
pub struct ScalePool {
    tx: Sender<ScaleRequest>,
}

impl ScalePool {
    /// Spawn `workers` scale threads. Results arrive as `UserEvent::Scaled`.
    pub fn new(workers: usize, proxy: EventLoopProxy<UserEvent>) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded::<ScaleRequest>();
        for _ in 0..workers.max(1) {
            let rx: Receiver<ScaleRequest> = rx.clone();
            let proxy = proxy.clone();
            thread::spawn(move || {
                // One resizer per worker; it holds reusable scratch buffers.
                let mut resizer = Resizer::new();
                while let Ok(req) = rx.recv() {
                    let frame = Arc::new(scale_fit(&mut resizer, &req.image, req.w, req.h));
                    let event = UserEvent::Scaled {
                        path: req.path,
                        frame,
                    };
                    if proxy.send_event(event).is_err() {
                        break;
                    }
                }
            });
        }
        ScalePool { tx }
    }

    /// Queue an image to be scaled. Callers dedupe against in-flight requests.
    pub fn request(&self, req: ScaleRequest) {
        let _ = self.tx.send(req);
    }
}

/// Scale `img` to fit `(w, h)` preserving aspect ratio and composite it centred
/// into a fresh `w * h` frame (0x00RRGGBB) with a black letterbox.
///
/// Shared by the scale workers and the UI thread's synchronous fallback, so a
/// newly shown image is never blank even before its worker frame arrives.
pub fn scale_fit(resizer: &mut Resizer, img: &DecodedImage, w: u32, h: u32) -> Frame {
    let w = w.max(1);
    let h = h.max(1);
    let mut pixels = vec![0u32; (w as usize) * (h as usize)];

    if img.width > 0 && img.height > 0 {
        let scale = f32::min(w as f32 / img.width as f32, h as f32 / img.height as f32);
        let dw = ((img.width as f32 * scale).round() as u32).clamp(1, w);
        let dh = ((img.height as f32 * scale).round() as u32).clamp(1, h);

        let src = ImageRef::new(img.width, img.height, &img.rgba, PixelType::U8x4).unwrap();
        let mut dst = Image::new(dw, dh, PixelType::U8x4);
        resizer.resize(&src, &mut dst, None).unwrap();
        let scaled = dst.buffer();

        let ox = (w - dw) / 2;
        let oy = (h - dh) / 2;
        for y in 0..dh {
            let src_row = &scaled[(y * dw * 4) as usize..((y + 1) * dw * 4) as usize];
            let dst_start = ((oy + y) * w + ox) as usize;
            let dst_row = &mut pixels[dst_start..dst_start + dw as usize];
            for (px, chunk) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                *px = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
            }
        }
    }

    Frame { w, h, pixels }
}

fn decode(path: &PathBuf) -> Decoded {
    match image::open(path) {
        Ok(img) => {
            let rgba = img.into_rgba8();
            let (width, height) = rgba.dimensions();
            Decoded::Ok(
                path.clone(),
                Arc::new(DecodedImage {
                    width,
                    height,
                    rgba: rgba.into_raw(),
                }),
            )
        }
        Err(e) => Decoded::Err(path.clone(), e.to_string()),
    }
}
