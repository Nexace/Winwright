//! Windows.Graphics.Capture frame grabs with reusable D3D11 device, staging texture, and
//! bounded per-target capture sessions. Every object here lives and dies on the capture worker
//! thread.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{HRESULT, Interface};
use winwright_contracts::geometry::PhysicalRect;
use winwright_contracts::{WinwrightError, WinwrightResult};

use crate::com::{platform, refused};
use crate::raster::{Bgra, LocalRect, MAX_EDGE, clamp_to_frame, copy_rows, raw_len};
use crate::worker::Deadline;

/// Upper bound on waiting for the first frame of a new session.
const FIRST_FRAME_CAP: Duration = Duration::from_secs(3);
/// Wait for a fresh frame on an already-started session before reusing the last GPU frame.
const REUSED_FRAME_WAIT: Duration = Duration::from_millis(80);
/// Longest single wait between frame-pool polls, so cancellation is noticed promptly.
const POLL_SLICE: Duration = Duration::from_millis(20);
/// Capture sessions kept warm for reuse, and how long an unused session stays open.
const KEEP_ITEMS: usize = 4;
const SESSION_IDLE: Duration = Duration::from_secs(30);

const DXGI_ERROR_DEVICE_REMOVED: i32 = 0x887A_0005_u32 as i32;
const DXGI_ERROR_DEVICE_HUNG: i32 = 0x887A_0006_u32 as i32;
const DXGI_ERROR_DEVICE_RESET: i32 = 0x887A_0007_u32 as i32;
const DXGI_ERROR_DRIVER_INTERNAL_ERROR: i32 = 0x887A_0020_u32 as i32;

/// True for DXGI HRESULTs indicating the D3D11 device must be discarded and recreated.
pub(crate) fn is_device_lost_hr(hr: i32) -> bool {
    matches!(
        hr,
        DXGI_ERROR_DEVICE_REMOVED
            | DXGI_ERROR_DEVICE_HUNG
            | DXGI_ERROR_DEVICE_RESET
            | DXGI_ERROR_DRIVER_INTERNAL_ERROR
    )
}

pub(crate) fn is_device_lost_err(err: &WinwrightError) -> bool {
    matches!(err, WinwrightError::Platform { hresult, .. } if is_device_lost_hr(*hresult))
}

fn unavailable(reason: impl Into<String>) -> WinwrightError {
    WinwrightError::BackendUnavailable {
        backend: "Windows.Graphics.Capture".into(),
        reason: reason.into(),
    }
}

pub struct Wgc {
    d3d: ID3D11Device,
    context: ID3D11DeviceContext,
    device: IDirect3DDevice,
    interop: IGraphicsCaptureItemInterop,
    /// Single reusable staging texture matching the most recent readback size.
    staging: RefCell<Option<(u32, u32, ID3D11Texture2D)>>,
}

fn create_d3d(
    driver: D3D_DRIVER_TYPE,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    // SAFETY: all out pointers are valid Options owned by this frame; no adapter or software
    // module is passed.
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    match (device, context) {
        (Some(d), Some(c)) => Ok((d, c)),
        _ => Err(windows::Win32::Foundation::E_POINTER.into()),
    }
}

impl Wgc {
    /// Requires COM/WinRT (MTA) on the calling thread.
    pub fn new() -> WinwrightResult<Self> {
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err(unavailable(
                "screen capture is not supported on this system",
            ));
        }
        let (d3d, context) = create_d3d(D3D_DRIVER_TYPE_HARDWARE)
            .or_else(|e| {
                tracing::debug!(%e, "hardware D3D11 device unavailable; using WARP");
                create_d3d(D3D_DRIVER_TYPE_WARP)
            })
            .map_err(|e| unavailable(format!("cannot create a D3D11 device: {e}")))?;
        let dxgi: IDXGIDevice = d3d.cast().map_err(|e| platform("IDXGIDevice", &e))?;
        // SAFETY: `dxgi` is a live DXGI device owned by this thread.
        let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|inspectable| inspectable.cast())
            .map_err(|e| platform("CreateDirect3D11DeviceFromDXGIDevice", &e))?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| unavailable(format!("capture item factory unavailable: {e}")))?;
        Ok(Self {
            d3d,
            context,
            device,
            interop,
            staging: RefCell::new(None),
        })
    }

    /// True if the underlying D3D11 device has been removed/reset and must be recreated.
    pub fn device_lost(&self) -> bool {
        // SAFETY: read-only status query on a live D3D11 device owned by this thread.
        unsafe { self.d3d.GetDeviceRemovedReason() }.is_err()
    }

    pub fn window_item(&self, hwnd: HWND) -> WinwrightResult<GraphicsCaptureItem> {
        // SAFETY: `hwnd` was validated by the caller; the interop only reads it.
        unsafe { self.interop.CreateForWindow(hwnd) }
            .map_err(|e| refused("GraphicsCaptureItem::CreateForWindow", &e))
    }

    pub fn monitor_item(&self, monitor: HMONITOR) -> WinwrightResult<GraphicsCaptureItem> {
        // SAFETY: `monitor` comes from a fresh EnumDisplayMonitors on this thread.
        unsafe { self.interop.CreateForMonitor(monitor) }
            .map_err(|e| refused("GraphicsCaptureItem::CreateForMonitor", &e))
    }

    /// Opens a free-threaded WGC session for `item` that can be kept warm across grabs.
    pub fn open_session(&self, item: &GraphicsCaptureItem) -> WinwrightResult<Capture> {
        let size = item
            .Size()
            .map_err(|e| refused("GraphicsCaptureItem::Size", &e))?;
        let edge_ok = |v: i32| v > 0 && v as u32 <= MAX_EDGE;
        if !edge_ok(size.Width) || !edge_ok(size.Height) {
            return Err(WinwrightError::CaptureFailed {
                reason: format!(
                    "capture target size {}x{} is empty or exceeds {MAX_EDGE}px",
                    size.Width, size.Height
                ),
            });
        }
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &self.device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| platform("Direct3D11CaptureFramePool::CreateFreeThreaded", &e))?;
        let (signal, arrivals) = mpsc::sync_channel::<()>(1);
        let mut capture = Capture {
            pool,
            arrived: None,
            session: None,
            arrivals,
            last_frame: None,
            last_size: (0, 0),
        };
        capture.arrived = Some(
            capture
                .pool
                .FrameArrived(&TypedEventHandler::new(move |_, _| {
                    let _ = signal.try_send(());
                    Ok(())
                }))
                .map_err(|e| platform("Direct3D11CaptureFramePool::FrameArrived", &e))?,
        );
        let session = capture
            .pool
            .CreateCaptureSession(item)
            .map_err(|e| refused("CreateCaptureSession", &e))?;
        capture.session = Some(session.clone());
        if let Err(e) = session.SetIsCursorCaptureEnabled(false) {
            tracing::debug!(%e, "cannot disable cursor capture");
        }
        if let Err(e) = session.SetIsBorderRequired(false) {
            tracing::debug!(%e, "capture border cannot be disabled; a yellow border may show");
        }
        session
            .StartCapture()
            .map_err(|e| refused("GraphicsCaptureSession::StartCapture", &e))?;
        Ok(capture)
    }

    /// Reads the latest frame from `capture` (cropping `crop` on the GPU when requested).
    /// When `reused` is true, waits briefly for a newer frame and falls back to the last GPU
    /// frame if the screen has not repainted since the previous grab.
    pub fn grab_from(
        &self,
        capture: &mut Capture,
        crop: Option<LocalRect>,
        reused: bool,
        deadline: &Deadline,
    ) -> WinwrightResult<Bgra> {
        let fresh = if reused {
            capture.latest_frame(REUSED_FRAME_WAIT, deadline)?
        } else {
            Some(capture.first_frame(deadline)?)
        };
        if let Some(frame) = fresh {
            let (texture, width, height) = self.frame_texture(&frame.0)?;
            self.save_last_frame(capture, &texture, width, height);
            return self.read_texture(&texture, width, height, crop);
        }
        if let Some(last) = &capture.last_frame {
            let (width, height) = capture.last_size;
            return self.read_texture(last, width, height, crop);
        }
        let frame = capture.first_frame(deadline)?;
        let (texture, width, height) = self.frame_texture(&frame.0)?;
        self.save_last_frame(capture, &texture, width, height);
        self.read_texture(&texture, width, height, crop)
    }

    fn frame_texture(
        &self,
        frame: &Direct3D11CaptureFrame,
    ) -> WinwrightResult<(ID3D11Texture2D, u32, u32)> {
        let surface = frame
            .Surface()
            .map_err(|e| platform("Direct3D11CaptureFrame::Surface", &e))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| platform("IDirect3DDxgiInterfaceAccess", &e))?;
        // SAFETY: the surface is a live D3D11 texture owned by the open frame.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|e| platform("IDirect3DDxgiInterfaceAccess::GetInterface", &e))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desc` is a valid out pointer.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(WinwrightError::CaptureFailed {
                reason: format!("unexpected frame pixel format {}", desc.Format.0),
            });
        }
        // The pool texture can be larger than the content (e.g. the window shrank).
        let content = frame
            .ContentSize()
            .map_err(|e| platform("Direct3D11CaptureFrame::ContentSize", &e))?;
        let width = desc.Width.min(content.Width.max(0) as u32);
        let height = desc.Height.min(content.Height.max(0) as u32);
        Ok((texture, width, height))
    }

    fn save_last_frame(
        &self,
        capture: &mut Capture,
        texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) {
        if width == 0 || height == 0 || raw_len(width, height).is_err() {
            return;
        }
        let need_new = capture.last_frame.is_none() || capture.last_size != (width, height);
        if need_new {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut copy: Option<ID3D11Texture2D> = None;
            // SAFETY: valid texture description on this thread's live device.
            if unsafe { self.d3d.CreateTexture2D(&desc, None, Some(&mut copy)) }.is_err() {
                capture.last_frame = None;
                capture.last_size = (0, 0);
                return;
            }
            capture.last_frame = copy;
            capture.last_size = (width, height);
        }
        if let Some(dst) = &capture.last_frame {
            let src_box = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: width,
                bottom: height,
                back: 1,
            };
            // SAFETY: both textures belong to this device with matching BGRA format.
            unsafe {
                self.context
                    .CopySubresourceRegion(dst, 0, 0, 0, 0, texture, 0, Some(&src_box));
            }
        }
    }

    fn read_texture(
        &self,
        texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
        crop: Option<LocalRect>,
    ) -> WinwrightResult<Bgra> {
        let full = LocalRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let region = clamp_to_frame(crop.unwrap_or(full), width, height).ok_or_else(|| {
            WinwrightError::CaptureFailed {
                reason: format!("requested pixels lie outside the {width}x{height} frame"),
            }
        })?;
        raw_len(region.width, region.height)?;
        self.read_back(texture, region)
    }

    fn staging_for(&self, width: u32, height: u32) -> WinwrightResult<ID3D11Texture2D> {
        if let Some((w, h, tex)) = self.staging.borrow().as_ref()
            && *w == width
            && *h == height
        {
            return Ok(tex.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: `desc` describes a valid staging texture; the out pointer is a local Option.
        unsafe { self.d3d.CreateTexture2D(&desc, None, Some(&mut staging)) }
            .map_err(|e| platform("ID3D11Device::CreateTexture2D", &e))?;
        let tex = staging.ok_or_else(|| WinwrightError::Platform {
            operation: "ID3D11Device::CreateTexture2D".into(),
            hresult: windows::Win32::Foundation::E_POINTER.0,
        })?;
        *self.staging.borrow_mut() = Some((width, height, tex.clone()));
        Ok(tex)
    }

    /// Copies `region` of `texture` into the reusable CPU-readable staging texture and reads it out.
    fn read_back(&self, texture: &ID3D11Texture2D, region: LocalRect) -> WinwrightResult<Bgra> {
        let staging = self.staging_for(region.width, region.height)?;
        let src_box = D3D11_BOX {
            left: region.x,
            top: region.y,
            front: 0,
            right: region.x + region.width,
            bottom: region.y + region.height,
            back: 1,
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures belong to this device and share the BGRA format; the box lies
        // inside the source (clamped by the caller) and matches the staging size.
        unsafe {
            self.context
                .CopySubresourceRegion(&staging, 0, 0, 0, 0, texture, 0, Some(&src_box));
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| platform("ID3D11DeviceContext::Map", &e))?;
        }
        let pitch = mapped.RowPitch as usize;
        let row = region.width as usize * 4;
        let len = pitch * (region.height as usize - 1) + row;
        let pixels = if mapped.pData.is_null() || pitch < row {
            None
        } else {
            // SAFETY: a mapped staging texture exposes `RowPitch * (Height - 1) + Width * 4`
            // readable bytes at `pData` until Unmap, which happens right after this copy.
            let src = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, len) };
            Some(copy_rows(src, pitch, region.width, region.height))
        };
        // SAFETY: balances the successful Map above.
        unsafe { self.context.Unmap(&staging, 0) };
        let pixels = pixels.ok_or_else(|| WinwrightError::CaptureFailed {
            reason: format!("mapped frame has an invalid layout (row pitch {pitch})"),
        })?;
        Ok(Bgra {
            width: region.width,
            height: region.height,
            pixels,
        })
    }
}

/// An active frame pool + session, closed (and the handler removed) on drop.
pub struct Capture {
    pool: Direct3D11CaptureFramePool,
    arrived: Option<i64>,
    session: Option<GraphicsCaptureSession>,
    arrivals: mpsc::Receiver<()>,
    last_frame: Option<ID3D11Texture2D>,
    last_size: (u32, u32),
}

/// Returns the frame's buffer to the pool on drop.
struct Frame(Direct3D11CaptureFrame);

impl Drop for Frame {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.last_frame = None;
        if let Some(session) = self.session.take() {
            let _ = session.Close();
        }
        if let Some(token) = self.arrived.take() {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        let _ = self.pool.Close();
    }
}

/// What a capture item shows: a window (`HWND`) or a monitor (`HMONITOR`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Window(usize),
    Monitor(usize),
}

impl Source {
    pub fn item(self, wgc: &Wgc) -> WinwrightResult<GraphicsCaptureItem> {
        match self {
            Self::Window(h) => wgc.window_item(HWND(h as *mut std::ffi::c_void)),
            Self::Monitor(m) => wgc.monitor_item(HMONITOR(m as *mut std::ffi::c_void)),
        }
    }
}

/// Reusable WGC sessions keyed by `(Source, bounds)`. Reusing both the item and session avoids
/// recreating the frame pool and capture stream on every frame grab.
#[derive(Default)]
pub struct Items {
    entries: Vec<Cached>,
}

pub struct WarmSession {
    pub item: GraphicsCaptureItem,
    pub capture: Capture,
}

struct ClosedToken {
    item: GraphicsCaptureItem,
    token: i64,
}

impl Drop for ClosedToken {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.token);
    }
}

struct Cached {
    source: Source,
    bounds: PhysicalRect,
    item: GraphicsCaptureItem,
    capture: Capture,
    closed: Arc<AtomicBool>,
    _token: Option<ClosedToken>,
    used: Instant,
}

/// Pure eviction helper for bounded session caches.
fn should_evict(closed: bool, used: Instant, now: Instant, max_idle: Duration) -> bool {
    closed || now.saturating_duration_since(used) >= max_idle
}

impl Items {
    /// A warm session for `source` at `bounds`, taken out of the cache (`put` it back after use).
    pub fn take(&mut self, source: Source, bounds: PhysicalRect) -> Option<WarmSession> {
        let now = Instant::now();
        self.entries
            .retain(|c| !should_evict(c.closed.load(Ordering::Relaxed), c.used, now, SESSION_IDLE));
        let i = self
            .entries
            .iter()
            .position(|c| c.source == source && c.bounds == bounds)?;
        let entry = self.entries.swap_remove(i);
        Some(WarmSession {
            item: entry.item,
            capture: entry.capture,
        })
    }

    pub fn put(&mut self, source: Source, bounds: PhysicalRect, warm: WarmSession) {
        self.entries.retain(|c| c.source != source);
        let closed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed);
        let token = warm
            .item
            .Closed(&TypedEventHandler::new(move |_, _| {
                flag.store(true, Ordering::Relaxed);
                Ok(())
            }))
            .ok()
            .map(|token| ClosedToken {
                item: warm.item.clone(),
                token,
            });
        self.entries.push(Cached {
            source,
            bounds,
            item: warm.item,
            capture: warm.capture,
            closed,
            _token: token,
            used: Instant::now(),
        });
        if self.entries.len() > KEEP_ITEMS
            && let Some(oldest) = (0..self.entries.len()).min_by_key(|&i| self.entries[i].used)
        {
            self.entries.swap_remove(oldest);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

impl Capture {
    /// Drains any queued frames, keeping only the newest; returns `None` if none arrived within
    /// `wait`.
    fn latest_frame(&self, wait: Duration, deadline: &Deadline) -> WinwrightResult<Option<Frame>> {
        let mut latest = None;
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => latest = Some(Frame(frame)),
                Err(e) if e.code() == HRESULT(0) => break,
                Err(e) => return Err(platform("Direct3D11CaptureFramePool::TryGetNextFrame", &e)),
            }
        }
        if latest.is_some() {
            return Ok(latest);
        }
        let limit = deadline.at.min(Instant::now() + wait);
        loop {
            if deadline.cancel.is_cancelled() {
                return Err(WinwrightError::Cancelled);
            }
            let now = Instant::now();
            if now >= limit {
                return Ok(None);
            }
            let _ = self.arrivals.recv_timeout((limit - now).min(POLL_SLICE));
            match self.pool.TryGetNextFrame() {
                Ok(frame) => return Ok(Some(Frame(frame))),
                Err(e) if e.code() == HRESULT(0) => {}
                Err(e) => return Err(platform("Direct3D11CaptureFramePool::TryGetNextFrame", &e)),
            }
        }
    }

    /// Waits for the first frame, woken by `FrameArrived` and bounded by the caller's deadline,
    /// cancellation, and [`FIRST_FRAME_CAP`].
    fn first_frame(&self, deadline: &Deadline) -> WinwrightResult<Frame> {
        let started = Instant::now();
        let limit = deadline.at.min(started + FIRST_FRAME_CAP);
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => return Ok(Frame(frame)),
                // A null frame surfaces as an "empty" error with HRESULT 0: none yet.
                Err(e) if e.code() == HRESULT(0) => {}
                Err(e) => return Err(platform("Direct3D11CaptureFramePool::TryGetNextFrame", &e)),
            }
            if deadline.cancel.is_cancelled() {
                return Err(WinwrightError::Cancelled);
            }
            let now = Instant::now();
            if now >= limit {
                return Err(WinwrightError::Timeout {
                    operation: "waiting for the first capture frame".into(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
            }
            let _ = self.arrivals.recv_timeout((limit - now).min(POLL_SLICE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_lost_detection_matches_dxgi_reset_codes() {
        assert!(is_device_lost_hr(DXGI_ERROR_DEVICE_REMOVED));
        assert!(is_device_lost_hr(DXGI_ERROR_DEVICE_HUNG));
        assert!(is_device_lost_hr(DXGI_ERROR_DEVICE_RESET));
        assert!(is_device_lost_hr(DXGI_ERROR_DRIVER_INTERNAL_ERROR));
        assert!(!is_device_lost_hr(0));
        assert!(!is_device_lost_hr(-2_147_024_809)); // E_INVALIDARG
    }

    #[test]
    fn session_eviction_checks_closed_flag_and_idle_ttl() {
        let now = Instant::now();
        assert!(!should_evict(false, now, now, SESSION_IDLE));
        assert!(should_evict(true, now, now, SESSION_IDLE));
        assert!(should_evict(false, now - SESSION_IDLE, now, SESSION_IDLE));
    }
}
