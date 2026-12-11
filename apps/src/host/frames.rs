//! Frame pump: the emulator renders a display straight into our pagefile-backed section and
//! sends only a ~100-byte notification per frame over gRPC (no pixels on the wire, no encode/
//! decode). Frames are damage-driven, so an idle app costs nothing.
//!
//! The emulator reuses that one section for every frame, so the pump copies each frame out the
//! moment its notification arrives (well before the guest can compose the next one) into a
//! small buffer pool; the UI thread only ever uploads complete frames. This prevents tearing and
//! flashes even when the UI thread is busy (e.g. in a modal move/resize loop).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::task::JoinHandle;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use super::ui::{SendHwnd, WM_APP_FRAME};
use crate::emu::grpc::Ctl;
use crate::pb::ctl::{ImageFormat, ImageTransport, image_format::ImgFormat, image_transport::TransportChannel};
use crate::win::SharedMem;

/// Largest frame we accept: the emulator rejects displays above 4K on either axis.
pub const MAX_DIM: u32 = 3840;
const MAX_BYTES: usize = (MAX_DIM as usize) * (MAX_DIM as usize) * 4;

pub struct Frame {
    pub data: Vec<u8>,
    pub w: u32,
    pub h: u32,
}

impl Frame {
    /// True when the frame is (almost) entirely black, e.g. a just-created display that the
    /// app hasn't drawn into yet. Samples ~1000 pixels.
    pub fn is_blank(&self) -> bool {
        let px = (self.w * self.h) as usize;
        let step = (px / 997).max(1) * 4;
        self.data.chunks_exact(4).step_by(step / 4).all(|p| p[0] < 8 && p[1] < 8 && p[2] < 8)
    }
}

pub struct FrameShared {
    shm: SharedMem,
    name: String,
    latest: Mutex<Option<Frame>>,
    pool: Mutex<Vec<Vec<u8>>>,
    pub pending: AtomicBool,
    pub count: AtomicU64,
    pub hwnd: AtomicU64,
    pub w: AtomicU32,
    pub h: AtomicU32,
}

static NEXT: AtomicU32 = AtomicU32::new(1);

impl FrameShared {
    pub fn new() -> anyhow::Result<Arc<Self>> {
        let name = format!("droidport_{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        // The emulator opens Windows sections as "SHM_<handle>".
        let shm = SharedMem::create(&format!("SHM_{name}"), MAX_BYTES)?;
        Ok(Arc::new(Self {
            shm,
            name,
            latest: Mutex::new(None),
            pool: Mutex::new(Vec::new()),
            pending: AtomicBool::new(false),
            count: AtomicU64::new(0),
            hwnd: AtomicU64::new(0),
            w: AtomicU32::new(0),
            h: AtomicU32::new(0),
        }))
    }

    pub fn set_hwnd(&self, h: SendHwnd) {
        self.hwnd.store(h.0 as u64, Ordering::Release);
    }

    /// Copies the frame the emulator just announced out of the shared section.
    fn capture(&self, w: u32, h: u32) {
        let bytes = (w * h * 4) as usize;
        let mut buf = self.pool.lock().unwrap().pop().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(&self.shm.as_slice()[..bytes]);
        let old = self.latest.lock().unwrap().replace(Frame { data: buf, w, h });
        if let Some(f) = old {
            self.recycle(f);
        }
        self.w.store(w, Ordering::Release);
        self.h.store(h, Ordering::Release);
    }

    /// Latest complete frame, if a new one arrived since the last call.
    pub fn take(&self) -> Option<Frame> {
        self.latest.lock().unwrap().take()
    }

    pub fn recycle(&self, f: Frame) {
        let mut pool = self.pool.lock().unwrap();
        if pool.len() < 3 {
            pool.push(f.data);
        }
    }
}

/// Captures one full frame of `display` over gRPC without touching the shared-memory stream.
pub async fn fetch_frame(mut ctl: Ctl, display: u32) -> Option<Frame> {
    let req = ImageFormat {
        format: ImgFormat::Rgba8888 as i32,
        display,
        width: 0,
        height: 0,
        transport: None,
        ..Default::default()
    };
    let resp = tokio::time::timeout(Duration::from_secs(3), ctl.get_screenshot(req)).await.ok()?.ok()?;
    let img = resp.into_inner();
    let f = img.format?;
    if f.width == 0 || f.height == 0 || f.width > MAX_DIM || f.height > MAX_DIM {
        return None;
    }
    let bytes = (f.width as usize) * (f.height as usize) * 4;
    if img.image.len() < bytes {
        return None;
    }
    let mut data = img.image;
    data.truncate(bytes);
    Some(Frame { data, w: f.width, h: f.height })
}

/// Captures a frame, retrying briefly if Android is mid-transition and yields an all-black buffer.
pub async fn fetch_settled_frame(ctl: Ctl, display: u32) -> Option<Frame> {
    let mut last = None;
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        if let Some(frame) = fetch_frame(ctl.clone(), display).await {
            if !frame.is_blank() {
                return Some(frame);
            }
            last = Some(frame);
        }
    }
    last
}

pub fn spawn_pump(ctl: Ctl, display: u32, w: u32, h: u32, shared: Arc<FrameShared>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let mut first = true;
        loop {
            let req = ImageFormat {
                format: ImgFormat::Rgba8888 as i32,
                display,
                width: w,
                height: h,
                transport: Some(ImageTransport { channel: TransportChannel::Mmap as i32, handle: shared.name.clone() }),
                ..Default::default()
            };
            match ctl.clone().stream_screenshot(req).await {
                Ok(resp) => {
                    let mut stream = resp.into_inner();
                    while let Some(Ok(img)) = stream.next().await {
                        let f = img.format.unwrap_or_default();
                        if f.width == 0 || f.height == 0 || f.width > MAX_DIM || f.height > MAX_DIM {
                            continue;
                        }
                        shared.capture(f.width, f.height);
                        shared.count.fetch_add(1, Ordering::Relaxed);
                        if first {
                            first = false;
                            crate::info!("display slot {display}: first frame {}x{} after {:?}", f.width, f.height, t0.elapsed());
                        }
                        // Coalesce: at most one frame message in flight per window.
                        if !shared.pending.swap(true, Ordering::AcqRel) {
                            let hwnd = SendHwnd(shared.hwnd.load(Ordering::Acquire) as isize);
                            unsafe {
                                let _ = PostMessageW(Some(hwnd.get()), WM_APP_FRAME, WPARAM(0), LPARAM(0));
                            }
                        }
                    }
                }
                Err(e) => crate::debug!("frame stream for display {display}: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::Frame;

    #[test]
    fn blank_detection() {
        let mut f = Frame { data: vec![0; 64 * 64 * 4], w: 64, h: 64 };
        assert!(f.is_blank());
        f.data[4 * 2000] = 200;
        f.data[4 * 2001] = 200;
        let mut any = false;
        for i in 0..(64 * 64) {
            f.data[i * 4 + 1] = 120;
            any = true;
        }
        assert!(any && !f.is_blank());
    }
}
