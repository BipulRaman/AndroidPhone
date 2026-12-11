//! Overlay-free presenter.
//!
//! App frames are shown through DirectComposition surfaces, which DWM composites with its own
//! GPU pipeline exactly like ordinary app content. Droidport deliberately does not present with a
//! flip-model swapchain: Windows can promote those to hardware overlay planes (MPO) so the display
//! engine scans the buffer out directly. On some GPU/driver/panel combinations (seen on an AMD
//! Radeon 860M laptop) that produces blocky corruption that is visible on the panel but absent
//! from screenshots, because screen capture reads the composed image, not the overlay plane.
//! Composition surfaces are composed by DWM rather than scanned out on their own, so what is on
//! the panel is what screenshots show, on every PC. Where DirectComposition is not available,
//! frames are drawn with GDI into the window's redirection surface (also composed by DWM).

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::{
    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR, DCompositionCreateDevice, IDCompositionDevice,
    IDCompositionSurface, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, COLORONCOLOR, DIB_RGB_COLORS, GetDC, ReleaseDC, SRCCOPY,
    SetStretchBltMode, StretchDIBits,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::Interface;
use windows_numerics::Matrix3x2;

/// Shared GPU objects (one per UI thread): a D3D11 device for uploads and the composition device.
pub struct Gpu {
    _device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dcomp: IDCompositionDevice,
    pub software: bool,
}

impl Gpu {
    pub fn new() -> Result<Self> {
        let attempt = |ty: D3D_DRIVER_TYPE| -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
            let mut dev = None;
            let mut ctx = None;
            unsafe {
                D3D11CreateDevice(
                    None::<&IDXGIAdapter>,
                    ty,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )?;
            }
            Ok((dev.expect("device"), ctx.expect("context")))
        };
        let (software, (device, ctx)) = match attempt(D3D_DRIVER_TYPE_HARDWARE) {
            Ok(d) => (false, d),
            Err(_) => (true, attempt(D3D_DRIVER_TYPE_WARP).context("no Direct3D 11 device (hardware or WARP)")?),
        };
        let dxgi: IDXGIDevice = device.cast()?;
        let dcomp: IDCompositionDevice =
            unsafe { DCompositionCreateDevice(&dxgi) }.context("DirectComposition unavailable")?;
        Ok(Self { _device: device, ctx, dcomp, software })
    }
}

/// RGBA -> BGRA (GDI and the BGRA composition fallback want blue first).
pub fn rgba_to_bgra(src: &[u8], dst: &mut Vec<u8>) {
    dst.resize(src.len(), 0);
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    ((rc.right - rc.left).max(1) as u32, (rc.bottom - rc.top).max(1) as u32)
}

/// A window's composition visual and its content surface.
pub struct CompSurface {
    _target: IDCompositionTarget,
    visual: IDCompositionVisual,
    surface: Option<IDCompositionSurface>,
    size: (u32, u32),
    bgra: bool,
    scratch: Vec<u8>,
    /// Where the content goes (client coordinates); `None` stretches it over the client area.
    dest: Option<RECT>,
    /// Counter-clockwise quarter turns applied to the content (a rotated phone screen).
    turns: u8,
}

impl CompSurface {
    pub fn new(gpu: &Gpu, hwnd: HWND) -> Result<Self> {
        unsafe {
            let target = gpu.dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = gpu.dcomp.CreateVisual()?;
            visual.SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)?;
            target.SetRoot(&visual)?;
            Ok(Self { _target: target, visual, surface: None, size: (0, 0), bgra: false, scratch: Vec::new(), dest: None, turns: 0 })
        }
    }

    fn ensure_surface(&mut self, gpu: &Gpu, w: u32, h: u32) -> Result<()> {
        if self.surface.is_some() && self.size == (w, h) {
            return Ok(());
        }
        let surface = unsafe {
            match gpu.dcomp.CreateSurface(w, h, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_ALPHA_MODE_IGNORE) {
                Ok(s) => {
                    self.bgra = false;
                    s
                }
                Err(_) => {
                    self.bgra = true;
                    gpu.dcomp.CreateSurface(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_IGNORE)?
                }
            }
        };
        unsafe { self.visual.SetContent(&surface)? };
        self.surface = Some(surface);
        self.size = (w, h);
        Ok(())
    }

    /// Uploads a tightly packed RGBA frame and shows it over the whole client area.
    pub fn present(&mut self, gpu: &Gpu, hwnd: HWND, rgba: &[u8], w: u32, h: u32) -> Result<()> {
        let bytes = (w * h * 4) as usize;
        anyhow::ensure!(rgba.len() >= bytes && w > 0 && h > 0, "short frame");
        self.ensure_surface(gpu, w, h)?;
        let src: &[u8] = if self.bgra {
            rgba_to_bgra(&rgba[..bytes], &mut self.scratch);
            &self.scratch
        } else {
            &rgba[..bytes]
        };
        let surface = self.surface.as_ref().expect("surface");
        unsafe {
            let mut off = POINT::default();
            let tex: ID3D11Texture2D = surface.BeginDraw(None, &mut off)?;
            let (x, y) = (off.x as u32, off.y as u32);
            let dst = D3D11_BOX { left: x, top: y, front: 0, right: x + w, bottom: y + h, back: 1 };
            gpu.ctx.UpdateSubresource(&tex, 0, Some(&dst), src.as_ptr() as *const _, w * 4, 0);
            surface.EndDraw()?;
        }
        self.fit(gpu, hwnd)
    }

    /// Stretches the current content over the destination (or the client area). During a resize
    /// this gives instant feedback while Android re-renders at the new size.
    pub fn fit(&mut self, gpu: &Gpu, hwnd: HWND) -> Result<()> {
        let (w, h) = self.size;
        if w == 0 || h == 0 {
            return Ok(());
        }
        let (x, y, dw, dh) = dest_or_client(self.dest, hwnd);
        let m = content_transform(w as f32, h as f32, (x, y, dw, dh), self.turns);
        unsafe {
            self.visual.SetTransform2(&m)?;
            gpu.dcomp.Commit()?;
        }
        Ok(())
    }

    /// Removes the content, so the window's own painting shows through.
    pub fn clear(&mut self, gpu: &Gpu) -> Result<()> {
        unsafe {
            self.visual.SetContent(None::<&windows::core::IUnknown>)?;
            gpu.dcomp.Commit()?;
        }
        self.surface = None;
        self.size = (0, 0);
        Ok(())
    }
}

/// `(x, y, width, height)` of `dest`, or of the whole client area.
fn dest_or_client(dest: Option<RECT>, hwnd: HWND) -> (f32, f32, f32, f32) {
    match dest {
        Some(r) => (r.left as f32, r.top as f32, (r.right - r.left).max(1) as f32, (r.bottom - r.top).max(1) as f32),
        None => {
            let (cw, ch) = client_size(hwnd);
            (0.0, 0.0, cw as f32, ch as f32)
        }
    }
}

/// Maps a `w`x`h` image, turned `turns` quarter turns counter-clockwise, onto `dest`.
fn content_transform(w: f32, h: f32, (x, y, dw, dh): (f32, f32, f32, f32), turns: u8) -> Matrix3x2 {
    match turns % 4 {
        1 => Matrix3x2 { m11: 0.0, m12: -dh / w, m21: dw / h, m22: 0.0, m31: x, m32: y + dh },
        2 => Matrix3x2 { m11: -dw / w, m12: 0.0, m21: 0.0, m22: -dh / h, m31: x + dw, m32: y + dh },
        3 => Matrix3x2 { m11: 0.0, m12: dh / w, m21: -dw / h, m22: 0.0, m31: x + dw, m32: y },
        _ => Matrix3x2 { m11: dw / w, m12: 0.0, m21: 0.0, m22: dh / h, m31: x, m32: y },
    }
}

/// Turns a tightly packed 4-bytes-per-pixel image `turns` quarter turns counter-clockwise.
/// Returns the new size.
pub fn rotate_ccw(src: &[u8], w: u32, h: u32, turns: u8, dst: &mut Vec<u8>) -> (u32, u32) {
    let (w, h, t) = (w as usize, h as usize, turns % 4);
    let (ow, oh) = if t % 2 == 1 { (h, w) } else { (w, h) };
    dst.clear();
    dst.resize(ow * oh * 4, 0);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = match t {
                1 => (y, w - 1 - x),
                2 => (w - 1 - x, h - 1 - y),
                3 => (h - 1 - y, x),
                _ => (x, y),
            };
            let (s, d) = ((y * w + x) * 4, (v * ow + u) * 4);
            dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    (ow as u32, oh as u32)
}

/// GDI fallback: the frame is stretched into the window's redirection surface.
#[derive(Default)]
pub struct GdiSurface {
    /// Unrotated BGRA frame so `set_turns` can re-orient without clearing to black.
    src_bgra: Vec<u8>,
    src_size: (u32, u32),
    bgra: Vec<u8>,
    size: (u32, u32),
    dest: Option<RECT>,
    turns: u8,
}

impl GdiSurface {
    pub fn present(&mut self, hwnd: HWND, rgba: &[u8], w: u32, h: u32) {
        let bytes = (w * h * 4) as usize;
        if rgba.len() < bytes || w == 0 || h == 0 {
            return;
        }
        rgba_to_bgra(&rgba[..bytes], &mut self.src_bgra);
        self.src_size = (w, h);
        self.rebuild_rotated();
        self.repaint(hwnd);
    }

    pub fn set_turns(&mut self, turns: u8) {
        let turns = turns % 4;
        if self.turns == turns {
            return;
        }
        self.turns = turns;
        if self.src_size.0 > 0 && self.src_size.1 > 0 {
            self.rebuild_rotated();
        }
    }

    fn rebuild_rotated(&mut self) {
        let (w, h) = self.src_size;
        if self.turns % 4 == 0 {
            self.bgra.clear();
            self.bgra.extend_from_slice(&self.src_bgra);
            self.size = (w, h);
        } else {
            self.size = rotate_ccw(&self.src_bgra, w, h, self.turns, &mut self.bgra);
        }
    }

    pub fn clear(&mut self) {
        self.src_size = (0, 0);
        self.src_bgra.clear();
        self.size = (0, 0);
        self.bgra.clear();
    }

    pub fn repaint(&self, hwnd: HWND) {
        let (w, h) = self.size;
        if w == 0 || h == 0 {
            return;
        }
        let (x, y, dw, dh) = dest_or_client(self.dest, hwnd);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = GetDC(Some(hwnd));
            SetStretchBltMode(dc, COLORONCOLOR);
            StretchDIBits(
                dc,
                x as i32,
                y as i32,
                dw as i32,
                dh as i32,
                0,
                0,
                w as i32,
                h as i32,
                Some(self.bgra.as_ptr() as *const _),
                &bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            ReleaseDC(Some(hwnd), dc);
        }
    }
}

pub enum Presenter {
    Composition(CompSurface),
    Gdi(GdiSurface),
}

impl Presenter {
    pub fn set_dest(&mut self, dest: Option<RECT>) {
        match self {
            Presenter::Composition(s) => s.dest = dest,
            Presenter::Gdi(g) => g.dest = dest,
        }
    }

    /// Counter-clockwise quarter turns for the content.
    pub fn set_turns(&mut self, turns: u8) {
        match self {
            Presenter::Composition(s) => s.turns = turns % 4,
            Presenter::Gdi(g) => g.set_turns(turns),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn swizzles_rgba_to_bgra() {
        let mut out = Vec::new();
        super::rgba_to_bgra(&[1, 2, 3, 4, 5, 6, 7, 8], &mut out);
        assert_eq!(out, vec![3, 2, 1, 4, 7, 6, 5, 8]);
    }

    #[test]
    fn composition_transform_matches_pixel_rotation() {
        // A 3x2 image; for every turn, the transform must put each pixel's centre where the
        // software rotation puts that pixel (the GPU and GDI paths agree).
        let (w, h) = (3u32, 2u32);
        let src: Vec<u8> = (0..(w * h) as u8).flat_map(|i| [i, 0, 0, 255]).collect();
        for turns in 0..4u8 {
            let mut dst = Vec::new();
            let (ow, oh) = super::rotate_ccw(&src, w, h, turns, &mut dst);
            let m = super::content_transform(w as f32, h as f32, (10.0, 20.0, ow as f32, oh as f32), turns);
            for y in 0..h {
                for x in 0..w {
                    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                    let u = px * m.m11 + py * m.m21 + m.m31 - 10.0;
                    let v = px * m.m12 + py * m.m22 + m.m32 - 20.0;
                    let (u, v) = (u.floor() as usize, v.floor() as usize);
                    assert_eq!(dst[(v * ow as usize + u) * 4], (y * w + x) as u8, "turns {turns}, pixel ({x},{y})");
                }
            }
        }
    }

    #[test]
    fn gdi_surface_retains_and_rotates_frame_across_turn_changes() {
        let mut g = super::GdiSurface::default();
        let (w, h) = (3u32, 2u32);
        let src: Vec<u8> = (0..(w * h) as u8).flat_map(|i| [i, 10, 20, 255]).collect();
        super::rgba_to_bgra(&src, &mut g.src_bgra);
        g.src_size = (w, h);
        g.rebuild_rotated();
        assert_eq!(g.size, (3, 2));

        g.set_turns(1);
        assert_eq!(g.size, (2, 3));
        assert_eq!(g.bgra.len(), (w * h * 4) as usize);

        g.set_turns(0);
        assert_eq!(g.size, (3, 2));
        assert_eq!(g.bgra, g.src_bgra);
    }
}
