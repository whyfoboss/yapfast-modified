//! Windows desktop surfaces stay on the output's adapter through the encoder.

use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use livekit::webrtc::video_frame::{I420Buffer, VideoBuffer};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{
            Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
            GraphicsCaptureItem, GraphicsCaptureSession,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::{HMODULE, HWND, POINT, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
                DIB_RGB_COLORS, DISPLAY_DEVICEW, DeleteDC, DeleteObject, EnumDisplayDevicesW,
                GdiFlush, GetDC, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR,
                MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
                MonitorFromWindow, ReleaseDC, SRCCOPY, SelectObject,
            },
        },
        Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
        UI::WindowsAndMessaging::{
            CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo,
            GetWindowRect, HICON, ICONINFO, IsIconic, IsWindow, PW_RENDERFULLCONTENT,
        },
    },
    core::{Interface, PCWSTR, factory},
};

use super::{CAPTURE_PROFILE, DesktopApartment, Source, effects::Cadence};

const BGRA: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const WGC_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const RGB: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
const YUV: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601;
const CAPTURE_SURFACES: usize = 3;
const MAX_CURSOR_BYTES: usize = 4 * 1024 * 1024;
const MAX_WINDOW_DIM: u32 = 16_384;
/// Seed a static desktop frame if DXGI AcquireNextFrame reports no initial present
/// within this window so completely static monitors never fall back to CPU capture.
const STATIC_INITIAL_SEED_AFTER: Duration = Duration::from_millis(400);
const DXGI_RETRY_INITIAL: Duration = Duration::from_secs(2);
const DXGI_RETRY_MAX: Duration = Duration::from_secs(5);

fn is_supported_encoder_vendor(vendor: u32) -> bool {
    matches!(vendor, 0x10de | 0x1002)
}

fn encoder_vendor_priority(vendor: u32) -> Option<u8> {
    match vendor {
        0x10de => Some(0),
        0x1002 => Some(1),
        _ => None,
    }
}

#[derive(Debug)]
struct SourceClosed;

impl std::fmt::Display for SourceClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Screen sharing stopped.")
    }
}

impl std::error::Error for SourceClosed {}

pub(super) fn is_source_closed(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SourceClosed>().is_some()
}

pub(super) fn supports(source: &Source) -> bool {
    matches!(
        source,
        Source::Screen | Source::Display(_) | Source::Window(_)
    )
}

pub(super) struct Gpu {
    pub(super) device: ID3D11Device,
    pub(super) context: ID3D11DeviceContext,
    pub(super) vendor: u32,
}

impl Gpu {
    fn open_any(adapter: &IDXGIAdapter1) -> Result<Self> {
        let mut device = None;
        let mut context = None;
        // SAFETY: the adapter is live and both outputs are writable COM slots.
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.context("D3D11 did not return a device")?;
            let context = context.context("D3D11 did not return an immediate context")?;
            let lock = context.cast::<ID3D10Multithread>()?;
            let _ = lock.SetMultithreadProtected(true);
            let vendor = adapter.GetDesc1()?.VendorId;
            Ok(Self {
                device,
                context,
                vendor,
            })
        }
    }

    fn find_encoder() -> Result<Self> {
        let mut best: Option<(u8, IDXGIAdapter1)> = None;
        // SAFETY: DXGI factory and enumerated adapters own their COM references.
        unsafe {
            let factory = CreateDXGIFactory1::<IDXGIFactory1>()?;
            for index in 0.. {
                let adapter = match factory.EnumAdapters1(index) {
                    Ok(adapter) => adapter,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => return Err(error.into()),
                };
                let desc = adapter.GetDesc1()?;
                if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
                if let Some(priority) = encoder_vendor_priority(desc.VendorId)
                    && best.as_ref().is_none_or(|(cur, _)| priority < *cur)
                {
                    best = Some((priority, adapter));
                }
            }
        }
        let (_, adapter) = best.context("no supported NVIDIA/AMD D3D11 encoder adapter found")?;
        Self::open_any(&adapter)
    }

    fn texture(
        &self,
        size: (u32, u32),
        format: DXGI_FORMAT,
        staging: bool,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: if staging {
                D3D11_USAGE_STAGING
            } else {
                D3D11_USAGE_DEFAULT
            },
            BindFlags: if staging {
                0
            } else {
                D3D11_BIND_RENDER_TARGET.0 as u32
            },
            CPUAccessFlags: if staging {
                D3D11_CPU_ACCESS_READ.0 as u32
            } else {
                0
            },
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: the descriptor and COM output slot are valid through the call.
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))?
        };
        texture.context("D3D11 did not return a texture")
    }
}

fn output_for(source: &Source) -> Result<(IDXGIAdapter1, IDXGIOutput, HMONITOR)> {
    let mut device = DISPLAY_DEVICEW::default();
    // SAFETY: Win32 reads only live handles and writable initialized descriptors.
    let monitor = unsafe {
        match source {
            Source::Display(id) => {
                device.cb = size_of::<DISPLAY_DEVICEW>() as u32;
                ensure!(
                    EnumDisplayDevicesW(PCWSTR::null(), u32::try_from(*id)?, &mut device, 0)
                        .as_bool(),
                    "the selected display is gone"
                );
                HMONITOR::default()
            }
            Source::Window(id) => {
                MonitorFromWindow(HWND(*id as usize as _), MONITOR_DEFAULTTONEAREST)
            }
            Source::Screen => MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
            _ => bail!("this source has no Windows desktop surface"),
        }
    };
    // SAFETY: DXGI interfaces own their COM references for the enumeration.
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>()?;
        for index in 0.. {
            let adapter = match factory.EnumAdapters1(index) {
                Ok(adapter) => adapter,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error.into()),
            };
            for index in 0.. {
                let output = match adapter.EnumOutputs(index) {
                    Ok(output) => output,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => return Err(error.into()),
                };
                let desc = output.GetDesc()?;
                if desc.AttachedToDesktop.as_bool()
                    && if monitor.is_invalid() {
                        matches!(source, Source::Display(_)) && desc.DeviceName == device.DeviceName
                    } else {
                        desc.Monitor == monitor
                    }
                {
                    return Ok((adapter, output, desc.Monitor));
                }
            }
        }
    }
    bail!("the capture source has no matching DXGI output")
}

struct Wgc {
    item: GraphicsCaptureItem,
    device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    closed: Arc<AtomicBool>,
    closed_token: i64,
    size: SizeInt32,
}

impl Wgc {
    fn open(
        gpu: &Gpu,
        window: Option<HWND>,
        monitor: HMONITOR,
        require_borderless: bool,
    ) -> Result<Self> {
        ensure!(GraphicsCaptureSession::IsSupported()?, "WGC is unavailable");
        // SAFETY: the interop factory receives an HWND or HMONITOR selected above,
        // and the WinRT device wraps the same COM device used by the encoder.
        let (item, device) = unsafe {
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = match window {
                Some(window) => interop.CreateForWindow(window)?,
                None => interop.CreateForMonitor(monitor)?,
            };
            let dxgi = gpu.device.cast::<IDXGIDevice>()?;
            let device = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast::<IDirect3DDevice>()?;
            (item, device)
        };
        let size = item.Size()?;
        ensure!(size.Width > 0 && size.Height > 0, "the WGC source is empty");
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, WGC_FORMAT, 2, size)?;
        let mut session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(true);
        // On Windows 11 22H2+ `SetIsBorderRequired(false)` works directly when allowed.
        // On Windows 11 21H2+, requesting Borderless access and recreating the session
        // unlocks it when access wasn't cached on the initial session.
        let first_set = session.SetIsBorderRequired(false);
        let first_required = session.IsBorderRequired();
        let mut borderless =
            first_set.is_ok() && first_required.as_ref().is_ok_and(|&required| !required);
        if !borderless {
            let access_status =
                GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
                    .and_then(|op| op.join());
            let _ = session.Close();
            session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(true);
            let second_set = session.SetIsBorderRequired(false);
            let second_required = session.IsBorderRequired();
            borderless =
                second_set.is_ok() && second_required.as_ref().is_ok_and(|&required| !required);
            if borderless {
                tracing::info!(
                    is_window = window.is_some(),
                    ?access_status,
                    "WGC borderless capture enabled after RequestAccessAsync"
                );
            } else {
                tracing::warn!(
                    is_window = window.is_some(),
                    first_set = ?first_set.as_ref().err().map(|e| format!("{:#x} ({e})", e.code().0)),
                    first_required = ?first_required,
                    ?access_status,
                    second_set = ?second_set.as_ref().err().map(|e| format!("{:#x} ({e})", e.code().0)),
                    second_required = ?second_required,
                    "WGC borderless capture unavailable; OS may show a capture border"
                );
            }
        } else {
            tracing::debug!(
                is_window = window.is_some(),
                "WGC borderless capture enabled"
            );
        }
        if require_borderless && !borderless {
            let _ = session.Close();
            let _ = pool.Close();
            bail!("WGC borderless capture is unavailable on this OS or privacy setting");
        }
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        let closed_token = item.Closed(&TypedEventHandler::new(move |_, _| {
            flag.store(true, Ordering::Relaxed);
            Ok(())
        }))?;
        let capture = Self {
            item,
            size,
            device,
            pool,
            session,
            closed,
            closed_token,
        };
        capture.session.StartCapture()?;
        Ok(capture)
    }

    fn capture(&mut self, ring: &mut CaptureRing, gpu: &Gpu) -> Result<Option<Arc<Surface>>> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(SourceClosed.into());
        }
        // Drain the 2-buffer pool to the latest frame so high-refresh displays
        // (120-180 Hz) do not lag one frame behind.
        let mut latest = None;
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(next) => {
                    if let Some(stale) = latest.replace(next) {
                        let _ = stale.Close();
                    }
                }
                // windows-rs reports a successful null result as an error.
                Err(error) if error.code().is_ok() || error.code().0 == 0x8000_4003u32 as i32 => {
                    break;
                }
                Err(error) => {
                    if let Some(stale) = latest {
                        let _ = stale.Close();
                    }
                    return Err(error.into());
                }
            }
        }
        let Some(frame) = latest else {
            return Ok(None);
        };
        let content = match frame.ContentSize() {
            Ok(content) => content,
            Err(error) => {
                let _ = frame.Close();
                return Err(error.into());
            }
        };
        if content.Width <= 0 || content.Height <= 0 {
            let _ = frame.Close();
            return Ok(None);
        }
        if content != self.size {
            let _ = frame.Close();
            self.pool.Recreate(&self.device, WGC_FORMAT, 2, content)?;
            self.size = content;
            return Ok(None);
        }
        let captured = (|| -> Result<Option<Arc<Surface>>> {
            let access = frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?;
            // SAFETY: frame keeps the WGC texture leased until the copy is queued.
            let texture = unsafe { access.GetInterface::<ID3D11Texture2D>()? };
            ring.copy(gpu, &texture, (content.Width as u32, content.Height as u32))
        })();
        let _ = frame.Close();
        captured
    }
}

impl Drop for Wgc {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[derive(Default)]
struct DxgiCursor {
    shape: Vec<u8>,
    shape_info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    has_shape: bool,
    visible: bool,
    x: i32,
    y: i32,
    patch: Option<(ID3D11Texture2D, (u32, u32))>,
    scratch: Vec<u8>,
}

impl DxgiCursor {
    fn update_shape(&mut self, duplication: &IDXGIOutputDuplication, reported_size: u32) {
        let cap = (reported_size as usize).min(MAX_CURSOR_BYTES);
        if cap == 0 {
            return;
        }
        if self.shape.len() < cap {
            self.shape.resize(cap, 0);
        }
        let mut required = 0u32;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: `self.shape` is valid writable memory of at least `cap` bytes.
        let mut res = unsafe {
            duplication.GetFramePointerShape(
                cap as u32,
                self.shape.as_mut_ptr().cast(),
                &mut required,
                &mut info,
            )
        };
        if let Err(err) = &res
            && err.code() == DXGI_ERROR_MORE_DATA
            && required > cap as u32
            && (required as usize) <= MAX_CURSOR_BYTES
        {
            self.shape.resize(required as usize, 0);
            // SAFETY: resized buffer holds `required` writable bytes.
            res = unsafe {
                duplication.GetFramePointerShape(
                    required,
                    self.shape.as_mut_ptr().cast(),
                    &mut required,
                    &mut info,
                )
            };
        }
        if res.is_ok() {
            let used = (required as usize).min(self.shape.len());
            self.shape.truncate(used);
            self.shape_info = info;
            self.has_shape = info.Width > 0 && info.Height > 0 && info.Pitch > 0;
        }
    }

    fn composite(
        &mut self,
        gpu: &Gpu,
        clean_desktop: &ID3D11Texture2D,
        desktop_size: (u32, u32),
        target: &ID3D11Texture2D,
    ) -> Result<()> {
        if !self.visible || !self.has_shape {
            return Ok(());
        }
        let Some((src_box, src_off)) =
            clip_cursor_rect(self.x, self.y, &self.shape_info, desktop_size)
        else {
            return Ok(());
        };
        let patch_w = src_box.right - src_box.left;
        let patch_h = src_box.bottom - src_box.top;
        let need_new_patch = self
            .patch
            .as_ref()
            .is_none_or(|(_, (pw, ph))| *pw < patch_w || *ph < patch_h);
        if need_new_patch {
            let alloc_w = patch_w.max(64).min(desktop_size.0);
            let alloc_h = patch_h.max(64).min(desktop_size.1);
            let tex = gpu.texture((alloc_w, alloc_h), BGRA, true)?;
            self.patch = Some((tex, (alloc_w, alloc_h)));
        }
        let (patch_tex, _) = self.patch.as_ref().expect("allocated above");
        let total_bytes = (patch_w as usize)
            .checked_mul(patch_h as usize)
            .and_then(|px| px.checked_mul(4))
            .context("cursor patch size overflow")?;
        self.scratch.resize(total_bytes, 0);
        let row_bytes = (patch_w as usize) * 4;
        // SAFETY: `clean_desktop` has size `desktop_size`, `src_box` is clamped within it,
        // `patch_tex` is staging BGRA >= `(patch_w, patch_h)`, and Map is paired with Unmap.
        unsafe {
            gpu.context.CopySubresourceRegion(
                patch_tex,
                0,
                0,
                0,
                0,
                clean_desktop,
                0,
                Some(&src_box),
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context
                .Map(patch_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            if mapped.pData.is_null() || pitch < row_bytes {
                gpu.context.Unmap(patch_tex, 0);
                bail!("invalid cursor staging layout");
            }
            let mapped_len = pitch
                .checked_mul(patch_h as usize)
                .context("cursor staging map size overflow")?;
            let mapped_bytes = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), mapped_len);
            for row in 0..patch_h as usize {
                let src_row = &mapped_bytes[row * pitch..row * pitch + row_bytes];
                let dst_row = &mut self.scratch[row * row_bytes..(row + 1) * row_bytes];
                dst_row.copy_from_slice(src_row);
            }
            gpu.context.Unmap(patch_tex, 0);
        }

        blend_dxgi_cursor(
            &mut self.scratch,
            patch_w,
            patch_h,
            src_off,
            &self.shape,
            &self.shape_info,
        );

        // SAFETY: `target` is a DEFAULT non-MSAA BGRA texture of `desktop_size`, `src_box` is
        // strictly in bounds, and `self.scratch` holds `patch_w * patch_h * 4` bytes.
        unsafe {
            gpu.context.UpdateSubresource(
                target,
                0,
                Some(&src_box),
                self.scratch.as_ptr().cast(),
                patch_w * 4,
                0,
            );
        }
        Ok(())
    }
}

fn clip_cursor_rect(
    x: i32,
    y: i32,
    info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    desktop: (u32, u32),
) -> Option<(D3D11_BOX, (u32, u32))> {
    let cursor_w = info.Width;
    let cursor_h = if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        info.Height / 2
    } else {
        info.Height
    };
    if cursor_w == 0 || cursor_h == 0 || desktop.0 == 0 || desktop.1 == 0 {
        return None;
    }
    let left = x.max(0) as u32;
    let top = y.max(0) as u32;
    let right = (i64::from(x) + i64::from(cursor_w)).clamp(0, i64::from(desktop.0)) as u32;
    let bottom = (i64::from(y) + i64::from(cursor_h)).clamp(0, i64::from(desktop.1)) as u32;
    if left >= right || top >= bottom {
        return None;
    }
    let src_off_x = (i64::from(left) - i64::from(x)) as u32;
    let src_off_y = (i64::from(top) - i64::from(y)) as u32;
    Some((
        D3D11_BOX {
            left,
            top,
            front: 0,
            right,
            bottom,
            back: 1,
        },
        (src_off_x, src_off_y),
    ))
}

fn blend_dxgi_cursor(
    patch_bgra: &mut [u8],
    patch_w: u32,
    patch_h: u32,
    src_off: (u32, u32),
    shape: &[u8],
    info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
) {
    let pitch = info.Pitch as usize;
    let row_stride = (patch_w as usize) * 4;
    if pitch == 0 || patch_bgra.len() < row_stride * (patch_h as usize) {
        return;
    }
    if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        let cursor_h = info.Height / 2;
        for dy in 0..patch_h {
            let cy = src_off.1 + dy;
            let and_row = (cy as usize).saturating_mul(pitch);
            let xor_row = ((cy + cursor_h) as usize).saturating_mul(pitch);
            for dx in 0..patch_w {
                let cx = src_off.0 + dx;
                let byte_off = (cx / 8) as usize;
                let mask = 0x80u8 >> (cx & 7);
                let Some(&and_byte) = shape.get(and_row + byte_off) else {
                    continue;
                };
                let Some(&xor_byte) = shape.get(xor_row + byte_off) else {
                    continue;
                };
                let and_val = if and_byte & mask != 0 { 0xFF } else { 0x00 };
                let xor_val = if xor_byte & mask != 0 { 0xFF } else { 0x00 };
                let dst = &mut patch_bgra[(dy as usize) * row_stride + (dx as usize) * 4..];
                dst[0] = (dst[0] & and_val) ^ xor_val;
                dst[1] = (dst[1] & and_val) ^ xor_val;
                dst[2] = (dst[2] & and_val) ^ xor_val;
                dst[3] = 0xFF;
            }
        }
    } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
        for dy in 0..patch_h {
            let cy = (src_off.1 + dy) as usize;
            let src_row = cy.saturating_mul(pitch);
            for dx in 0..patch_w {
                let cx = (src_off.0 + dx) as usize;
                let idx = src_row + cx * 4;
                let Some(src) = shape.get(idx..idx + 4) else {
                    continue;
                };
                let a = u16::from(src[3]);
                if a == 0 {
                    continue;
                }
                let dst = &mut patch_bgra[(dy as usize) * row_stride + (dx as usize) * 4..];
                if a == 255 {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                    dst[3] = 0xFF;
                } else {
                    let inv = 255 - a;
                    dst[0] = ((u16::from(src[0]) * a + u16::from(dst[0]) * inv + 127) / 255) as u8;
                    dst[1] = ((u16::from(src[1]) * a + u16::from(dst[1]) * inv + 127) / 255) as u8;
                    dst[2] = ((u16::from(src[2]) * a + u16::from(dst[2]) * inv + 127) / 255) as u8;
                    dst[3] = 0xFF;
                }
            }
        }
    } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
        for dy in 0..patch_h {
            let cy = (src_off.1 + dy) as usize;
            let src_row = cy.saturating_mul(pitch);
            for dx in 0..patch_w {
                let cx = (src_off.0 + dx) as usize;
                let idx = src_row + cx * 4;
                let Some(src) = shape.get(idx..idx + 4) else {
                    continue;
                };
                let dst = &mut patch_bgra[(dy as usize) * row_stride + (dx as usize) * 4..];
                if src[3] != 0 {
                    dst[0] ^= src[0];
                    dst[1] ^= src[1];
                    dst[2] ^= src[2];
                } else {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                }
                dst[3] = 0xFF;
            }
        }
    }
}

struct DxgiCapture {
    duplication: IDXGIOutputDuplication,
    monitor: HMONITOR,
    opened_at: Instant,
    clean: Option<(ID3D11Texture2D, (u32, u32))>,
    cursor: DxgiCursor,
}

impl DxgiCapture {
    fn new(duplication: IDXGIOutputDuplication, monitor: HMONITOR) -> Self {
        Self {
            duplication,
            monitor,
            opened_at: Instant::now(),
            clean: None,
            cursor: DxgiCursor::default(),
        }
    }

    /// Captures one initial monitor frame via GDI when DXGI Desktop Duplication
    /// reports zero presents on a completely static monitor at startup.
    fn seed_static_monitor(&mut self, gpu: &Gpu) -> Result<bool> {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info.cbSize` is initialized and `self.monitor` is a valid HMONITOR.
        if !unsafe { GetMonitorInfoW(self.monitor, &mut info).as_bool() } {
            return Ok(false);
        }
        let rect = info.rcMonitor;
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width == 0 || height == 0 || width > MAX_WINDOW_DIM || height > MAX_WINDOW_DIM {
            return Ok(false);
        }
        // SAFETY: all GDI handles are checked and released before returning.
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Ok(false);
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                let _ = ReleaseDC(None, screen_dc);
                return Ok(false);
            }
            let header = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let dib = CreateDIBSection(Some(mem_dc), &header, DIB_RGB_COLORS, &mut bits, None, 0);
            let Ok(bitmap) = dib else {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(None, screen_dc);
                return Ok(false);
            };
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(None, screen_dc);
                return Ok(false);
            }
            let previous = SelectObject(mem_dc, bitmap.into());
            let copied = BitBlt(
                mem_dc,
                0,
                0,
                width as i32,
                height as i32,
                Some(screen_dc),
                rect.left,
                rect.top,
                SRCCOPY,
            )
            .is_ok();
            let _ = GdiFlush();
            let result = if copied {
                gpu.texture((width, height), BGRA, false).map(|clean_tex| {
                    gpu.context
                        .UpdateSubresource(&clean_tex, 0, None, bits.cast(), width * 4, 0);
                    self.clean = Some((clean_tex, (width, height)));
                    true
                })
            } else {
                Ok(false)
            };
            SelectObject(mem_dc, previous);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            result
        }
    }

    fn capture(&mut self, ring: &mut CaptureRing, gpu: &Gpu) -> Result<Option<Arc<Surface>>> {
        let mut resource = None;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let timeout_ms = if self.clean.is_none() { 100 } else { 0 };
        // SAFETY: the output slots are valid and each successful acquire is released below.
        match unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        } {
            Ok(()) => {}
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if self.clean.is_none()
                    && self.opened_at.elapsed() >= STATIC_INITIAL_SEED_AFTER
                    && self.seed_static_monitor(gpu)?
                    && let Some((clean_tex, size)) = self.clean.as_ref()
                {
                    return ring.copy(gpu, clean_tex, *size);
                }
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
        let mut grabbed_surface = false;
        let acquired = (|| -> Result<()> {
            if info.LastMouseUpdateTime != 0 {
                self.cursor.visible = info.PointerPosition.Visible.as_bool();
                self.cursor.x = info.PointerPosition.Position.x;
                self.cursor.y = info.PointerPosition.Position.y;
                if info.PointerShapeBufferSize > 0 {
                    self.cursor
                        .update_shape(&self.duplication, info.PointerShapeBufferSize);
                }
            }
            if info.LastPresentTime != 0 {
                let texture = resource
                    .context("DXGI returned no desktop resource")?
                    .cast::<ID3D11Texture2D>()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: the acquired frame still owns this resource.
                unsafe { texture.GetDesc(&mut desc) };
                ensure!(
                    desc.Width > 0 && desc.Height > 0 && desc.Format == BGRA,
                    "unexpected DXGI desktop surface"
                );
                let size = (desc.Width, desc.Height);
                if self.clean.as_ref().is_none_or(|(_, s)| *s != size) {
                    let clean_tex = gpu.texture(size, BGRA, false)?;
                    self.clean = Some((clean_tex, size));
                }
                let (clean_tex, _) = self.clean.as_ref().expect("allocated above");
                // SAFETY: `clean_tex` and `texture` share identical size and BGRA format on `gpu`.
                unsafe { gpu.context.CopyResource(clean_tex, &texture) };
                grabbed_surface = true;
            }
            Ok(())
        })();
        // SAFETY: balances the successful `AcquireNextFrame` even when reading the frame failed.
        let release = unsafe { self.duplication.ReleaseFrame() };
        acquired?;
        release?;

        if !grabbed_surface
            && self.clean.is_none()
            && self.opened_at.elapsed() >= STATIC_INITIAL_SEED_AFTER
            && self.seed_static_monitor(gpu)?
        {
            grabbed_surface = true;
        }
        if !grabbed_surface && info.LastMouseUpdateTime == 0 {
            return Ok(None);
        }
        let Some((clean_tex, size)) = self.clean.as_ref() else {
            return Ok(None);
        };
        let Some(surface) = ring.copy(gpu, clean_tex, *size)? else {
            return Ok(None);
        };
        if self.cursor.visible && self.cursor.has_shape {
            let _ = self
                .cursor
                .composite(gpu, clean_tex, *size, &surface.texture);
        }
        Ok(Some(surface))
    }
}

/// Borderless single-window capturer using `PrintWindow(PW_RENDERFULLCONTENT)` for Windows 10
/// (and Windows 11 systems where WGC borderless permission is denied). Keeps hardware GPU
/// encoding intact by uploading the captured BGRA DIB into the D3D11 `CaptureRing`.
struct BorderlessWindow {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    size: (u32, u32),
}

impl BorderlessWindow {
    fn open(hwnd: HWND) -> Result<Self> {
        // SAFETY: `IsWindow` safely validates any HWND value without dereferencing it.
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return Err(SourceClosed.into());
        }
        // SAFETY: creating a memory DC compatible with the screen requires no live HWND.
        let dc = unsafe { CreateCompatibleDC(None) };
        ensure!(!dc.is_invalid(), "CreateCompatibleDC failed");
        Ok(Self {
            hwnd,
            dc,
            bitmap: HBITMAP::default(),
            previous: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            size: (0, 0),
        })
    }

    fn release_dib(&mut self) {
        if !self.bitmap.is_invalid() {
            // SAFETY: `self.dc` owns `self.bitmap`; restore `self.previous` before deleting it.
            unsafe {
                SelectObject(self.dc, self.previous);
                let _ = DeleteObject(self.bitmap.into());
            }
            self.bitmap = HBITMAP::default();
            self.previous = HGDIOBJ::default();
            self.bits = std::ptr::null_mut();
            self.size = (0, 0);
        }
    }

    fn ensure_dib(&mut self, width: u32, height: u32) -> Result<()> {
        if self.size == (width, height) && !self.bitmap.is_invalid() && !self.bits.is_null() {
            return Ok(());
        }
        ensure!(
            width > 0 && height > 0 && width <= MAX_WINDOW_DIM && height <= MAX_WINDOW_DIM,
            "window capture dimensions out of bounds: {width}x{height}"
        );
        self.release_dib();
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: i32::try_from(width)?,
                biHeight: -i32::try_from(height)?,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: `self.dc` is live, `bmi` describes a top-down 32bpp BGRA DIB, and `bits` is
        // valid for as long as `bitmap` stays alive and unselected before deletion.
        let bitmap =
            unsafe { CreateDIBSection(Some(self.dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)? };
        if bits.is_null() {
            // SAFETY: `bitmap` was just created and is not selected into any DC.
            unsafe {
                let _ = DeleteObject(bitmap.into());
            }
            bail!("CreateDIBSection returned a null pixel buffer");
        }
        // SAFETY: `self.dc` and `bitmap` are live; `previous` is restored in `release_dib`/`Drop`.
        let previous = unsafe { SelectObject(self.dc, bitmap.into()) };
        self.bitmap = bitmap;
        self.previous = previous;
        self.bits = bits.cast();
        self.size = (width, height);
        Ok(())
    }

    fn draw_cursor(&self, window_rect: RECT) {
        let mut cursor = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `cursor.cbSize` is initialized; any bitmaps created by `GetIconInfo` are deleted.
        unsafe {
            if GetCursorInfo(&mut cursor).is_err()
                || (cursor.flags.0 & CURSOR_SHOWING.0) == 0
                || cursor.hCursor.is_invalid()
            {
                return;
            }
            let pt = cursor.ptScreenPos;
            if pt.x < window_rect.left
                || pt.x >= window_rect.right
                || pt.y < window_rect.top
                || pt.y >= window_rect.bottom
            {
                return;
            }
            let icon = HICON(cursor.hCursor.0);
            let mut info = ICONINFO::default();
            let (hot_x, hot_y) = if GetIconInfo(icon, &mut info).is_ok() {
                if !info.hbmMask.is_invalid() {
                    let _ = DeleteObject(info.hbmMask.into());
                }
                if !info.hbmColor.is_invalid() {
                    let _ = DeleteObject(info.hbmColor.into());
                }
                (info.xHotspot as i32, info.yHotspot as i32)
            } else {
                (0, 0)
            };
            let _ = DrawIconEx(
                self.dc,
                pt.x - window_rect.left - hot_x,
                pt.y - window_rect.top - hot_y,
                icon,
                0,
                0,
                0,
                None,
                DI_NORMAL,
            );
        }
    }

    fn capture(&mut self, ring: &mut CaptureRing, gpu: &Gpu) -> Result<Option<Arc<Surface>>> {
        // SAFETY: `IsWindow`, `IsIconic`, and `GetWindowRect` validate the HWND safely.
        let rect = unsafe {
            if !IsWindow(Some(self.hwnd)).as_bool() {
                return Err(SourceClosed.into());
            }
            if IsIconic(self.hwnd).as_bool() {
                return Ok(None);
            }
            let mut rect = RECT::default();
            if GetWindowRect(self.hwnd, &mut rect).is_err() {
                return Ok(None);
            }
            rect
        };
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width == 0 || height == 0 {
            return Ok(None);
        }
        self.ensure_dib(width, height)?;
        // SAFETY: `self.dc` has the matching top-down 32bpp DIB selected.
        let ok = unsafe {
            PrintWindow(self.hwnd, self.dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool()
                || PrintWindow(self.hwnd, self.dc, PRINT_WINDOW_FLAGS(0)).as_bool()
        };
        if !ok {
            return Ok(None);
        }
        self.draw_cursor(rect);
        // SAFETY: flushes GDI writes into `self.bits` before D3D11 reads the slice.
        unsafe {
            let _ = GdiFlush();
        }
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .context("window pixel buffer size overflow")?;
        // SAFETY: `self.bits` points to `width * height * 4` initialized BGRA bytes owned by
        // `self.bitmap`, valid for the entire duration of `ring.upload`.
        let pixels = unsafe { std::slice::from_raw_parts(self.bits, len) };
        ring.upload(gpu, pixels, (width, height))
    }
}

impl Drop for BorderlessWindow {
    fn drop(&mut self) {
        self.release_dib();
        if !self.dc.is_invalid() {
            // SAFETY: `self.dc` was created by `CreateCompatibleDC` and has no selected bitmap.
            unsafe {
                let _ = DeleteDC(self.dc);
            }
        }
    }
}

#[derive(Default)]
struct CrossGpuBridge {
    staging: Option<(ID3D11Texture2D, (u32, u32))>,
}

impl CrossGpuBridge {
    fn transfer(
        &mut self,
        src_gpu: &Gpu,
        dst_gpu: &Gpu,
        src: &Surface,
        dst_ring: &mut CaptureRing,
    ) -> Result<Option<Arc<Surface>>> {
        let size = src.size;
        if self.staging.as_ref().is_none_or(|(_, s)| *s != size) {
            self.staging = Some((src_gpu.texture(size, BGRA, true)?, size));
        }
        let (staging, _) = self.staging.as_ref().expect("allocated above");
        let Some(dst) = dst_ring.acquire(dst_gpu, size)? else {
            return Ok(None);
        };
        // SAFETY: `staging` is a STAGING BGRA texture matching `src.texture` on `src_gpu`;
        // `dst.texture` is a DEFAULT BGRA texture of identical `size` on `dst_gpu`.
        unsafe {
            src_gpu.context.CopyResource(staging, &src.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            src_gpu
                .context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let min_pitch = size.0.saturating_mul(4);
            let uploaded = if !mapped.pData.is_null() && mapped.RowPitch >= min_pitch {
                dst_gpu.context.UpdateSubresource(
                    &dst.texture,
                    0,
                    None,
                    mapped.pData,
                    mapped.RowPitch,
                    0,
                );
                true
            } else {
                false
            };
            src_gpu.context.Unmap(staging, 0);
            ensure!(uploaded, "invalid D3D11 cross-GPU staging pitch");
        }
        Ok(Some(dst))
    }
}

enum Acquisition {
    Dxgi(DxgiCapture),
    Wgc(Wgc),
    Window(BorderlessWindow),
    Pending,
}

struct Desktop {
    capture_gpu: Arc<Gpu>,
    encode_gpu: Arc<Gpu>,
    cross_gpu: Option<CrossGpuBridge>,
    capture_ring: CaptureRing,
    backend: Acquisition,
    output: IDXGIOutput,
    monitor: HMONITOR,
    is_monitor: bool,
    dxgi_retry: Option<Instant>,
    dxgi_retry_attempts: u32,
    ring: CaptureRing,
}

impl Desktop {
    fn open(source: &Source) -> Result<Self> {
        let (adapter, output, monitor) = output_for(source)?;
        let capture_gpu = Arc::new(Gpu::open_any(&adapter)?);
        let encode_gpu = if is_supported_encoder_vendor(capture_gpu.vendor) {
            capture_gpu.clone()
        } else {
            let encoder = Arc::new(Gpu::find_encoder().with_context(|| {
                format!(
                    "adapter {:#x} has no supported D3D11 encoder and no discrete encoder GPU is available",
                    capture_gpu.vendor
                )
            })?);
            tracing::info!(
                capture_vendor = format_args!("{:#x}", capture_gpu.vendor),
                encode_vendor = format_args!("{:#x}", encoder.vendor),
                "bridging hybrid display GPU capture to discrete D3D11 encoder"
            );
            encoder
        };
        let cross_gpu = (!Arc::ptr_eq(&capture_gpu, &encode_gpu)).then(CrossGpuBridge::default);
        let is_monitor = !matches!(source, Source::Window(_));
        let mut dxgi_retry = None;
        let backend = match source {
            Source::Window(id) => {
                let hwnd = HWND(*id as usize as _);
                match Wgc::open(&capture_gpu, Some(hwnd), monitor, true) {
                    Ok(wgc) => Acquisition::Wgc(wgc),
                    Err(error) => {
                        tracing::info!(
                            error = format!("{error:#}"),
                            "using borderless PrintWindow capture to avoid OS yellow border"
                        );
                        Acquisition::Window(BorderlessWindow::open(hwnd)?)
                    }
                }
            }
            _ => {
                let (backend, retry) = Self::monitor_backend(&capture_gpu, &output, monitor)?;
                dxgi_retry = retry;
                backend
            }
        };
        Ok(Self {
            capture_gpu,
            encode_gpu,
            cross_gpu,
            capture_ring: CaptureRing::default(),
            backend,
            output,
            monitor,
            is_monitor,
            dxgi_retry,
            dxgi_retry_attempts: 0,
            ring: CaptureRing::default(),
        })
    }

    fn monitor_backend(
        gpu: &Gpu,
        output: &IDXGIOutput,
        monitor: HMONITOR,
    ) -> Result<(Acquisition, Option<Instant>)> {
        // Desktop Duplication has no OS capture border on Windows 10 or 11.
        // Fall back to WGC only for rotated outputs or when duplication is unavailable.
        match Self::duplicate(gpu, output) {
            Ok(duplication) => Ok((
                Acquisition::Dxgi(DxgiCapture::new(duplication, monitor)),
                None,
            )),
            Err(error) => {
                let rotated = Self::is_rotated_error(&error);
                tracing::info!(
                    error = format!("{error:#}"),
                    rotated,
                    "DXGI desktop duplication unavailable; opening WGC fallback"
                );
                let retry = (!rotated).then(|| Instant::now() + DXGI_RETRY_INITIAL);
                Ok((
                    Acquisition::Wgc(Wgc::open(gpu, None, monitor, false)?),
                    retry,
                ))
            }
        }
    }

    fn is_rotated_error(error: &anyhow::Error) -> bool {
        error.to_string().contains("desktop output is rotated")
    }

    fn refresh_output(&mut self) {
        // SAFETY: `self.capture_gpu.device` owns its live DXGI adapter and outputs.
        let refreshed = unsafe {
            let Ok(dxgi_device) = self.capture_gpu.device.cast::<IDXGIDevice>() else {
                return;
            };
            let Ok(adapter) = dxgi_device.GetAdapter() else {
                return;
            };
            let mut found = None;
            for index in 0.. {
                let Ok(output) = adapter.EnumOutputs(index) else {
                    break;
                };
                if let Ok(desc) = output.GetDesc()
                    && desc.AttachedToDesktop.as_bool()
                    && desc.Monitor == self.monitor
                {
                    found = Some(output);
                    break;
                }
            }
            found
        };
        if let Some(output) = refreshed {
            self.output = output;
        }
    }

    fn duplicate(gpu: &Gpu, output: &IDXGIOutput) -> Result<IDXGIOutputDuplication> {
        // SAFETY: the output and its owning device are live.
        unsafe {
            ensure!(
                output.GetDesc()?.Rotation == DXGI_MODE_ROTATION_IDENTITY,
                "the desktop output is rotated"
            );
            Ok(output
                .cast::<IDXGIOutput1>()?
                .DuplicateOutput(&gpu.device)?)
        }
    }

    fn duplicate_with_retry(&mut self) -> Result<IDXGIOutputDuplication> {
        const DELAYS_MS: [u64; 3] = [0, 50, 120];
        let mut last_error = None;
        for (attempt, &delay_ms) in DELAYS_MS.iter().enumerate() {
            if delay_ms > 0 {
                thread::sleep(Duration::from_millis(delay_ms));
            }
            if attempt > 0 {
                self.refresh_output();
            }
            match Self::duplicate(&self.capture_gpu, &self.output) {
                Ok(duplication) => return Ok(duplication),
                Err(error) => {
                    if Self::is_rotated_error(&error) {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.expect("at least one attempt"))
    }

    fn name(&self) -> &'static str {
        match self.backend {
            Acquisition::Dxgi(_) => "dxgi",
            Acquisition::Wgc(_) => "wgc",
            Acquisition::Window(_) => "printwindow",
            Acquisition::Pending => "pending",
        }
    }

    fn capture(&mut self) -> Result<Option<Arc<Surface>>> {
        if self.is_monitor
            && matches!(self.backend, Acquisition::Wgc(_) | Acquisition::Pending)
            && self.dxgi_retry.is_some_and(|due| Instant::now() >= due)
        {
            let was_pending = matches!(self.backend, Acquisition::Pending);
            self.refresh_output();
            match Self::duplicate(&self.capture_gpu, &self.output) {
                Ok(duplication) => {
                    self.backend = Acquisition::Dxgi(DxgiCapture::new(duplication, self.monitor));
                    self.dxgi_retry = None;
                    self.dxgi_retry_attempts = 0;
                    tracing::info!(
                        from = if was_pending { "pending" } else { "wgc" },
                        "recovered DXGI desktop duplication"
                    );
                    return Ok(None);
                }
                Err(error) if Self::is_rotated_error(&error) => {
                    if was_pending {
                        match Wgc::open(&self.capture_gpu, None, self.monitor, false) {
                            Ok(wgc) => {
                                self.backend = Acquisition::Wgc(wgc);
                                self.dxgi_retry = None;
                                self.dxgi_retry_attempts = 0;
                            }
                            Err(wgc_error) => {
                                self.dxgi_retry_attempts =
                                    self.dxgi_retry_attempts.saturating_add(1);
                                let delay = DXGI_RETRY_INITIAL
                                    .saturating_mul(self.dxgi_retry_attempts.min(3))
                                    .min(DXGI_RETRY_MAX);
                                self.dxgi_retry = Some(Instant::now() + delay);
                                tracing::debug!(
                                    error = format!("{wgc_error:#}"),
                                    retry_ms = delay.as_millis() as u64,
                                    "WGC fallback not ready yet on rotated monitor; retrying"
                                );
                            }
                        }
                    } else {
                        self.dxgi_retry = None;
                    }
                }
                Err(error) => {
                    if was_pending
                        && let Ok(wgc) = Wgc::open(&self.capture_gpu, None, self.monitor, false)
                    {
                        self.backend = Acquisition::Wgc(wgc);
                        self.dxgi_retry_attempts = 0;
                        self.dxgi_retry = Some(Instant::now() + DXGI_RETRY_INITIAL);
                        tracing::info!(
                            "recovered monitor capture via WGC while awaiting DXGI desktop duplication"
                        );
                        return Ok(None);
                    }
                    self.dxgi_retry_attempts = self.dxgi_retry_attempts.saturating_add(1);
                    let delay = DXGI_RETRY_INITIAL
                        .saturating_mul(self.dxgi_retry_attempts.min(3))
                        .min(DXGI_RETRY_MAX);
                    self.dxgi_retry = Some(Instant::now() + delay);
                    tracing::debug!(
                        error = format!("{error:#}"),
                        retry_ms = delay.as_millis() as u64,
                        backend = self.name(),
                        "DXGI desktop duplication not ready yet; will retry"
                    );
                }
            }
        }
        let ring = if self.cross_gpu.is_some() {
            &mut self.capture_ring
        } else {
            &mut self.ring
        };
        let frame = match &mut self.backend {
            Acquisition::Wgc(capture) => capture.capture(ring, &self.capture_gpu)?,
            Acquisition::Window(capture) => {
                // PrintWindow uploads directly from CPU memory into the encode GPU ring.
                return capture.capture(&mut self.ring, &self.encode_gpu);
            }
            Acquisition::Pending => return Ok(None),
            Acquisition::Dxgi(capture) => match capture.capture(ring, &self.capture_gpu) {
                Ok(frame) => frame,
                Err(error)
                    if error
                        .downcast_ref::<windows::core::Error>()
                        .is_some_and(|err| err.code() == DXGI_ERROR_ACCESS_LOST) =>
                {
                    tracing::info!(
                        "DXGI output duplication access lost; releasing and retrying DXGI"
                    );
                    // Drop the old IDXGIOutputDuplication before calling DuplicateOutput again.
                    self.backend = Acquisition::Pending;
                    match self.duplicate_with_retry() {
                        Ok(duplication) => {
                            self.backend =
                                Acquisition::Dxgi(DxgiCapture::new(duplication, self.monitor));
                            self.dxgi_retry = None;
                            self.dxgi_retry_attempts = 0;
                            tracing::info!("recovered DXGI desktop duplication after access lost");
                        }
                        Err(dxgi_error) => {
                            let rotated = Self::is_rotated_error(&dxgi_error);
                            tracing::warn!(
                                error = format!("{dxgi_error:#}"),
                                rotated,
                                "DXGI retry failed after access lost; trying WGC fallback"
                            );
                            match Wgc::open(&self.capture_gpu, None, self.monitor, false) {
                                Ok(wgc) => {
                                    self.backend = Acquisition::Wgc(wgc);
                                    self.dxgi_retry_attempts = 0;
                                    self.dxgi_retry =
                                        (!rotated).then(|| Instant::now() + DXGI_RETRY_INITIAL);
                                }
                                Err(wgc_error) => {
                                    // UAC Secure Desktop, lock screen, or display mode blanking blocks
                                    // both DXGI and WGC transiently; stay pending and retry GPU capture
                                    // instead of permanently downgrading to CPU capture + x264.
                                    tracing::warn!(
                                        error = format!("{wgc_error:#}"),
                                        "WGC fallback unavailable during desktop transition; holding GPU capture pending"
                                    );
                                    self.backend = Acquisition::Pending;
                                    self.dxgi_retry_attempts = 0;
                                    self.dxgi_retry = Some(Instant::now() + DXGI_RETRY_INITIAL);
                                }
                            }
                        }
                    }
                    return Ok(None);
                }
                Err(error) => return Err(error),
            },
        };
        match (frame, self.cross_gpu.as_mut()) {
            (Some(surface), Some(bridge)) => bridge.transfer(
                &self.capture_gpu,
                &self.encode_gpu,
                &surface,
                &mut self.ring,
            ),
            (other, _) => Ok(other),
        }
    }
}

pub(super) struct Surface {
    texture: ID3D11Texture2D,
    pub(super) size: (u32, u32),
}

#[derive(Default)]
struct CaptureRing {
    surfaces: Vec<Arc<Surface>>,
}

impl CaptureRing {
    fn acquire(&mut self, gpu: &Gpu, size: (u32, u32)) -> Result<Option<Arc<Surface>>> {
        self.surfaces.retain(|surface| surface.size == size);
        match self
            .surfaces
            .iter()
            .find(|surface| Arc::strong_count(surface) == 1)
        {
            Some(surface) => Ok(Some(surface.clone())),
            None if self.surfaces.len() < CAPTURE_SURFACES => {
                let surface = Arc::new(Surface {
                    texture: gpu.texture(size, BGRA, false)?,
                    size,
                });
                self.surfaces.push(surface.clone());
                Ok(Some(surface))
            }
            None => Ok(None),
        }
    }

    fn copy(
        &mut self,
        gpu: &Gpu,
        texture: &ID3D11Texture2D,
        size: (u32, u32),
    ) -> Result<Option<Arc<Surface>>> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the caller holds the frame lease until the copy is queued.
        unsafe { texture.GetDesc(&mut desc) };
        ensure!(
            size.0 > 0
                && size.1 > 0
                && size.0 <= desc.Width
                && size.1 <= desc.Height
                && desc.Format == BGRA,
            "unexpected D3D11 capture surface"
        );
        let Some(surface) = self.acquire(gpu, size)? else {
            return Ok(None);
        };
        let rect = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: size.0,
            bottom: size.1,
            back: 1,
        };
        // SAFETY: both textures are on the same protected immediate context. A
        // free ring entry has no reader. GPU commands on this context are ordered.
        unsafe {
            gpu.context
                .CopySubresourceRegion(&surface.texture, 0, 0, 0, 0, texture, 0, Some(&rect))
        };
        Ok(Some(surface))
    }

    fn upload(&mut self, gpu: &Gpu, bgra: &[u8], size: (u32, u32)) -> Result<Option<Arc<Surface>>> {
        let expected = (size.0 as usize)
            .checked_mul(size.1 as usize)
            .and_then(|px| px.checked_mul(4))
            .context("upload surface size overflow")?;
        ensure!(
            size.0 > 0 && size.1 > 0 && bgra.len() >= expected,
            "unexpected BGRA upload size"
        );
        let Some(surface) = self.acquire(gpu, size)? else {
            return Ok(None);
        };
        // SAFETY: `surface.texture` is a DEFAULT BGRA texture of `size` with no reader,
        // and `bgra` has at least `size.0 * size.1 * 4` bytes.
        unsafe {
            gpu.context.UpdateSubresource(
                &surface.texture,
                0,
                None,
                bgra.as_ptr().cast(),
                size.0 * 4,
                0,
            );
        }
        Ok(Some(surface))
    }
}

pub(super) struct Captured {
    pub(super) gpu: Arc<Gpu>,
    pub(super) surface: Arc<Surface>,
}

#[derive(Default)]
struct Latest {
    frame: Option<Captured>,
    error: Option<anyhow::Error>,
    pending: bool,
}

pub(super) struct Producer {
    rate: Arc<std::sync::atomic::AtomicU32>,
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Latest>>,
    thread: Option<JoinHandle<()>>,
}

impl Producer {
    pub(super) fn start(source: Source, fps: u32) -> Result<Self> {
        let rate = Arc::new(std::sync::atomic::AtomicU32::new(fps));
        let current_rate = rate.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(Latest::default()));
        let stopping = stop.clone();
        let into = latest.clone();
        let thread = thread::Builder::new()
            .name("desktop-capture".into())
            .spawn(move || {
                let run = || -> Result<()> {
                    let _com = DesktopApartment::open()?;
                    let mut desktop = Desktop::open(&source)?;
                    let mut clock = Cadence::default();
                    while !stopping.load(Ordering::Relaxed) {
                        if !clock.ready(current_rate.load(Ordering::Relaxed)) {
                            continue;
                        }
                        let started = (*CAPTURE_PROFILE).then(Instant::now);
                        let captured = desktop.capture()?;
                        if let Some(started) = started {
                            eprintln!(
                                "go-live profile stage=capture backend={} us={}",
                                desktop.name(),
                                started.elapsed().as_micros()
                            );
                        }
                        let is_pending = matches!(desktop.backend, Acquisition::Pending);
                        {
                            let mut guard = into.lock().unwrap_or_else(|error| error.into_inner());
                            guard.pending = is_pending;
                            if let Some(surface) = captured {
                                guard.frame = Some(Captured {
                                    gpu: desktop.encode_gpu.clone(),
                                    surface,
                                });
                            }
                        }
                    }
                    Ok(())
                };
                if let Err(error) = run() {
                    into.lock().unwrap_or_else(|error| error.into_inner()).error = Some(error);
                }
            })?;
        Ok(Self {
            rate,
            stop,
            latest,
            thread: Some(thread),
        })
    }

    pub(super) fn take(&self) -> Result<Option<Captured>> {
        let mut latest = self
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(error) = latest.error.take() {
            return Err(error);
        }
        Ok(latest.frame.take())
    }

    pub(super) fn is_pending(&self) -> bool {
        self.latest
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) struct Processor {
    video: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Processor {
    pub(super) fn new(gpu: &Gpu, from: (u32, u32), to: (u32, u32), fps: u32) -> Result<Self> {
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: from.0,
            InputHeight: from.1,
            OutputFrameRate: rate,
            OutputWidth: to.0,
            OutputHeight: to.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let input = RECT {
            left: 0,
            top: 0,
            right: from.0 as i32,
            bottom: from.1 as i32,
        };
        let output = RECT {
            left: 0,
            top: 0,
            right: to.0 as i32,
            bottom: to.1 as i32,
        };
        // SAFETY: the processor, video interfaces and rectangles describe the
        // two textures on the same protected D3D11 context.
        unsafe {
            let video = gpu.device.cast::<ID3D11VideoDevice>()?;
            let context = gpu.context.cast::<ID3D11VideoContext1>()?;
            let enumerator = video.CreateVideoProcessorEnumerator(&desc)?;
            ensure!(
                enumerator
                    .cast::<ID3D11VideoProcessorEnumerator1>()?
                    .CheckVideoProcessorFormatConversion(BGRA, RGB, DXGI_FORMAT_NV12, YUV)?
                    .as_bool(),
                "the GPU cannot convert BGRA to limited BT.601 NV12"
            );
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamColorSpace1(&processor, 0, RGB);
            context.VideoProcessorSetOutputColorSpace1(&processor, YUV);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&input));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&output));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&output));
            Ok(Self {
                video,
                context,
                enumerator,
                processor,
            })
        }
    }

    pub(super) fn render(
        &self,
        source: &Surface,
        texture: &ID3D11Texture2D,
        slice: u32,
    ) -> Result<()> {
        let mut src = None;
        let (mut dst, mut desc) = (None, D3D11_TEXTURE2D_DESC::default());
        let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        // SAFETY: COM interfaces and both textures remain live through the blit.
        unsafe {
            self.video
                .CreateVideoProcessorInputView(
                    &source.texture,
                    &self.enumerator,
                    &input,
                    Some(&mut src),
                )
                .context("CreateVideoProcessorInputView failed")?;
            texture.GetDesc(&mut desc);
            ensure!(
                slice < desc.ArraySize,
                "invalid video processor output slice"
            );
            let mut output = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            if desc.ArraySize > 1 {
                output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2DARRAY;
                output.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_VPOV {
                    MipSlice: 0,
                    FirstArraySlice: slice,
                    ArraySize: 1,
                };
            }
            self.video
                .CreateVideoProcessorOutputView(texture, &self.enumerator, &output, Some(&mut dst))
                .context("CreateVideoProcessorOutputView failed")?;
            let dst = dst.context("D3D11 did not return a video output view")?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(src),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                &dst,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.context("VideoProcessorBlt failed")?;
        }
        Ok(())
    }
}

pub(super) struct Readback {
    size: (u32, u32),
    processor: Processor,
    nv12: ID3D11Texture2D,
    available: Vec<ID3D11Texture2D>,
    pending: VecDeque<ID3D11Texture2D>,
    picture: I420Buffer,
}

impl Readback {
    pub(super) fn new(gpu: &Gpu, from: (u32, u32), size: (u32, u32), fps: u32) -> Result<Self> {
        let processor = Processor::new(gpu, from, size, fps)?;
        let nv12 = gpu.texture(size, DXGI_FORMAT_NV12, false)?;
        let available = (0..2)
            .map(|_| gpu.texture(size, DXGI_FORMAT_NV12, true))
            .collect::<Result<_>>()?;
        Ok(Self {
            size,
            processor,
            nv12,
            available,
            pending: VecDeque::with_capacity(2),
            picture: I420Buffer::new(size.0, size.1),
        })
    }

    pub(super) fn tick(
        &mut self,
        gpu: &Gpu,
        source: &Surface,
        submit: bool,
    ) -> Result<Option<&I420Buffer>> {
        let started = (*CAPTURE_PROFILE).then(Instant::now);
        let ready = if let Some(staging) = self.pending.front() {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: this staging texture is owned by the ring and each
            // successful map is paired with an unmap before the slot returns.
            match unsafe {
                gpu.context.Map(
                    staging,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut mapped),
                )
            } {
                Ok(()) => {
                    let (width, height) = self.size;
                    let pitch = mapped.RowPitch as usize;
                    if pitch < width as usize || mapped.pData.is_null() {
                        // SAFETY: the preceding Map succeeded.
                        unsafe { gpu.context.Unmap(staging, 0) };
                        bail!("invalid NV12 readback layout");
                    }
                    // SAFETY: staging NV12 contains height Y rows followed by
                    // height/2 interleaved UV rows, both at RowPitch bytes.
                    let bytes = unsafe {
                        std::slice::from_raw_parts(
                            mapped.pData.cast(),
                            pitch * (height as usize * 3 / 2),
                        )
                    };
                    unpack_nv12(bytes, pitch, &mut self.picture);
                    // SAFETY: no mapped bytes are used after Unmap.
                    unsafe { gpu.context.Unmap(staging, 0) };
                    self.available
                        .push(self.pending.pop_front().expect("just mapped"));
                    true
                }
                Err(error) if error.code() == DXGI_ERROR_WAS_STILL_DRAWING => false,
                Err(error) => return Err(error).context("D3D11 Map staging NV12 failed"),
            }
        } else {
            false
        };
        if submit && let Some(staging) = self.available.pop() {
            self.processor.render(source, &self.nv12, 0)?;
            // SAFETY: staging and NV12 output have identical size and format.
            unsafe { gpu.context.CopyResource(&staging, &self.nv12) };
            self.pending.push_back(staging);
        }
        if let Some(started) = started {
            eprintln!(
                "go-live profile stage=optional_preview_readback us={}",
                started.elapsed().as_micros()
            );
        }
        Ok(ready.then_some(&self.picture))
    }
}

fn unpack_nv12(bytes: &[u8], pitch: usize, picture: &mut I420Buffer) {
    let (width, height) = (picture.width() as usize, picture.height() as usize);
    let (ys, us, vs) = picture.strides();
    let (y, u, v) = picture.data_mut();
    let (luma, chroma) = bytes.split_at(pitch * height);
    for (from, to) in luma
        .chunks_exact(pitch)
        .zip(y.chunks_exact_mut(ys as usize))
    {
        to[..width].copy_from_slice(&from[..width]);
    }
    for ((from, u), v) in chroma
        .chunks_exact(pitch)
        .zip(u.chunks_exact_mut(us as usize))
        .zip(v.chunks_exact_mut(vs as usize))
    {
        for (column, pair) in from[..width].chunks_exact(2).enumerate() {
            u[column] = pair[0];
            v[column] = pair[1];
        }
    }
}

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const CAPTURE_PENDING_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CAPTURE_RECOVERIES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureProbe {
    /// Source is valid and healthy (a lack of new frames means a legitimately static desktop).
    HealthyStatic,
    /// Target window is currently minimized; keep session alive without fake reconnects.
    WindowMinimized,
    /// Target window was closed or destroyed.
    WindowDestroyed,
    /// Capture GPU device was removed / reset (TDR); needs bounded session recreation.
    DeviceLost,
    /// Acquisition backend remained `Pending` without recovering past timeout.
    PendingStalled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureHealthAction {
    Continue,
    HoldSuspended,
    RecoverSession,
    FailClosed,
}

struct CaptureHealth {
    last_acquired: Instant,
    pending_since: Option<Instant>,
    recoveries: u32,
}

impl CaptureHealth {
    fn new(now: Instant) -> Self {
        Self {
            last_acquired: now,
            pending_since: None,
            recoveries: 0,
        }
    }

    fn note_frame(&mut self, now: Instant) {
        self.last_acquired = now;
        self.pending_since = None;
        self.recoveries = 0;
    }

    fn evaluate(&mut self, probe: CaptureProbe, now: Instant) -> CaptureHealthAction {
        match probe {
            CaptureProbe::HealthyStatic => {
                self.pending_since = None;
                CaptureHealthAction::Continue
            }
            CaptureProbe::WindowMinimized => {
                self.pending_since = None;
                CaptureHealthAction::HoldSuspended
            }
            CaptureProbe::WindowDestroyed => CaptureHealthAction::FailClosed,
            CaptureProbe::DeviceLost => {
                if self.recoveries < MAX_CAPTURE_RECOVERIES {
                    self.recoveries += 1;
                    self.pending_since = None;
                    CaptureHealthAction::RecoverSession
                } else {
                    CaptureHealthAction::FailClosed
                }
            }
            CaptureProbe::PendingStalled => {
                let since = *self.pending_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= CAPTURE_PENDING_TIMEOUT {
                    if self.recoveries < MAX_CAPTURE_RECOVERIES {
                        self.recoveries += 1;
                        self.pending_since = Some(now);
                        CaptureHealthAction::RecoverSession
                    } else {
                        CaptureHealthAction::FailClosed
                    }
                } else {
                    CaptureHealthAction::Continue
                }
            }
        }
    }
}

fn probe_capture_source(
    source: &Source,
    current: Option<&Captured>,
    pending: bool,
) -> CaptureProbe {
    if let Source::Window(id) = *source {
        let hwnd = HWND(id as usize as *mut _);
        // SAFETY: `IsWindow` and `IsIconic` validate any HWND without dereferencing it.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return CaptureProbe::WindowDestroyed;
            }
            if windows::Win32::UI::WindowsAndMessaging::IsIconic(hwnd).as_bool() {
                return CaptureProbe::WindowMinimized;
            }
        }
    }
    if let Some(frame) = current {
        // SAFETY: `frame.gpu.device` is a live `ID3D11Device` kept alive by `Arc<Gpu>`.
        let removed = unsafe { frame.gpu.device.GetDeviceRemovedReason() };
        if removed.is_err() {
            return CaptureProbe::DeviceLost;
        }
    }
    if pending {
        return CaptureProbe::PendingStalled;
    }
    CaptureProbe::HealthyStatic
}

pub(super) fn share(
    source: &mut Source,
    sink: &mut super::Sink,
    max: (u32, u32),
    stop: &AtomicBool,
    report: &mut dyn FnMut(super::Report),
) -> Result<bool> {
    use super::{Input, Report, THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH, fit};
    let mut capture = Producer::start(source.clone(), sink.fps)?;
    let mut switching = None;
    let mut current = None;
    let mut processor = None;
    let mut local_preview = None;
    let mut thumbnail = None;
    let mut preview_error = false;
    let mut thumbnail_error = false;
    let started = Instant::now();
    let mut health = CaptureHealth::new(started);
    let mut session_started = started;
    let mut clock = Cadence::default();
    let mut filtered: Option<Readback> = None;
    let mut reported_size = None;

    while !stop.load(Ordering::Relaxed) {
        if let Some(next) = sink.check(report)? {
            if supports(&next) {
                if next != *source {
                    match Producer::start(next.clone(), sink.fps) {
                        Ok(producer) => switching = Some((producer, next, Instant::now())),
                        Err(error) => {
                            tracing::warn!(%error, "could not start GPU capture for the new source")
                        }
                    }
                } else {
                    switching = None;
                }
            } else {
                *source = next;
                return Ok(false);
            }
        }
        capture.rate.store(sink.fps, Ordering::Relaxed);
        if let Some((producer, _, _)) = &switching {
            producer.rate.store(sink.fps, Ordering::Relaxed);
        }
        let force_filter = current.is_some() && sink.filter.dirty;
        if !force_filter && !clock.ready(sink.fps) {
            continue;
        }
        let mut fresh = capture.take()?;
        if let Some((pending, next, since)) = &switching {
            match pending.take() {
                Ok(Some(frame)) => {
                    let (pending, next, _) = switching.take().expect("just polled");
                    capture = pending;
                    *source = next;
                    fresh = Some(frame);
                    filtered = None;
                    if sink.streaming && !sink.hide_preview {
                        sink.preview_due = Some(Instant::now());
                    }
                }
                Ok(None) if since.elapsed() < FIRST_FRAME_TIMEOUT => {}
                result => {
                    tracing::warn!(error = ?result.err().map(|error| format!("{error:#}")), ?next, "could not switch GPU capture source");
                    switching = None;
                }
            }
        }
        let new_picture = fresh.is_some();
        if let Some(fresh) = fresh {
            health.note_frame(Instant::now());
            let changed = current.as_ref().is_none_or(|previous: &Captured| {
                !Arc::ptr_eq(&fresh.gpu, &previous.gpu)
                    || fresh.surface.size != previous.surface.size
            });
            if changed {
                processor = None;
                filtered = None;
                local_preview = None;
                thumbnail = None;
                preview_error = false;
                thumbnail_error = false;
            }
            current = Some(fresh);
        } else {
            let probe = probe_capture_source(source, current.as_ref(), capture.is_pending());
            match health.evaluate(probe, Instant::now()) {
                CaptureHealthAction::Continue => {}
                CaptureHealthAction::HoldSuspended => {
                    session_started = Instant::now();
                    continue;
                }
                CaptureHealthAction::RecoverSession => {
                    tracing::warn!(
                        ?probe,
                        acquisition_age_ms = health.last_acquired.elapsed().as_millis() as u64,
                        recoveries = health.recoveries,
                        "capture acquisition unhealthy; recreating capture session"
                    );
                    processor = None;
                    local_preview = None;
                    thumbnail = None;
                    current = None;
                    capture = Producer::start(source.clone(), sink.fps)?;
                    session_started = Instant::now();
                    continue;
                }
                CaptureHealthAction::FailClosed => {
                    if probe == CaptureProbe::WindowDestroyed {
                        return Err(SourceClosed.into());
                    }
                    bail!("Windows GPU capture session could not recover ({probe:?})");
                }
            }
        }
        let Some(frame) = &current else {
            ensure!(
                session_started.elapsed() < FIRST_FRAME_TIMEOUT,
                "the GPU captured no desktop frame"
            );
            continue;
        };
        let from = frame.surface.size;
        let size = fit(from.0, from.1, max.0, max.1);
        // The video processor can change output size without a CPU round trip.
        let size = sink.filter.size(size.0, size.1);
        // Read back only when a pixel effect is selected. Keep the capture texture,
        // RTP clock, audio and connection alive across both input transitions.
        if sink.filter.prefs.pixel_effects() {
            processor = None;
            local_preview = None;
            thumbnail = None;
            let opening = filtered.as_ref().is_none_or(|rb| rb.size != size);
            if opening {
                filtered = Some(Readback::new(&frame.gpu, from, size, sink.fps)?);
            }
            let rb = filtered.as_mut().expect("readback");
            let mut picture = rb.tick(&frame.gpu, &frame.surface, true)?;
            if picture.is_none() && (opening || sink.filter.dirty) {
                // SAFETY: flushing ensures the queued CopyResource starts immediately
                // so a static source updates on the first tick even at 1 FPS.
                unsafe { frame.gpu.context.Flush() };
                let wait_until = Instant::now() + Duration::from_millis(25);
                while picture.is_none() && Instant::now() < wait_until {
                    std::thread::yield_now();
                    picture = rb.tick(&frame.gpu, &frame.surface, false)?;
                }
            }
            if let Some(picture) = picture {
                sink.frame(picture)?;
                if reported_size != Some(size) {
                    reported_size = Some(size);
                    report(Report::Sharing {
                        width: size.0,
                        height: size.1,
                    });
                }
            }
            continue;
        }
        filtered = None;
        let new_picture = std::mem::take(&mut sink.filter.dirty) || new_picture;
        if processor.is_none() || reported_size != Some(size) {
            processor = Some(Processor::new(&frame.gpu, from, size, sink.fps)?);
        }
        let video_processor = processor.as_ref().expect("created above");
        if let Err(error) = sink.submit(Input::D3d11(frame, video_processor, size)) {
            // Keep the sender and withdraw GPU-only codecs on the CPU path.
            sink.hardware = false;
            return Err(error);
        }
        if reported_size != Some(size) {
            reported_size = Some(size);
            report(Report::Sharing {
                width: size.0,
                height: size.1,
            });
        }
        if sink.writer.preview_visible() && !preview_error {
            let requested = sink.writer.preview_refresh_requested();
            let submit =
                (new_picture || requested) && sink.writer.preview_ready(sink.last_local_preview);
            let size = fit(size.0, size.1, sink.preview_bounds.0, sink.preview_bounds.1);
            if let Err(error) = gpu_preview(
                &mut local_preview,
                frame,
                size,
                sink.fps,
                submit,
                |picture| sink.write_preview(picture),
            ) {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "could not read back local GPU preview"
                );
                local_preview = None;
                preview_error = true;
            }
        } else {
            local_preview = None;
        }
        if sink.preview_due.is_some_and(|due| due <= Instant::now()) && !thumbnail_error {
            let size = fit(size.0, size.1, THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT);
            if let Err(error) =
                gpu_preview(&mut thumbnail, frame, size, sink.fps, true, |picture| {
                    sink.write_thumbnail(picture)
                })
            {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "could not read back GPU thumbnail"
                );
                thumbnail = None;
                thumbnail_error = true;
            }
        } else {
            thumbnail = None;
        }
    }
    Ok(true)
}

fn gpu_preview(
    readback: &mut Option<Readback>,
    frame: &Captured,
    size: (u32, u32),
    fps: u32,
    submit: bool,
    publish: impl FnOnce(&I420Buffer),
) -> Result<()> {
    if readback
        .as_ref()
        .is_some_and(|existing| existing.size != size)
    {
        *readback = None;
    }
    if readback.is_none() {
        if !submit {
            return Ok(());
        }
        *readback = Some(Readback::new(&frame.gpu, frame.surface.size, size, fps)?);
    }
    if let Some(picture) =
        readback
            .as_mut()
            .expect("created above")
            .tick(&frame.gpu, &frame.surface, submit)?
    {
        publish(picture);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        decode::Decoder,
        encode::{Effort, Encoder},
    };
    use yapfast_discord::rtp::Codec;

    #[test]
    fn preview_unpack_respects_gpu_row_pitch_and_chroma_order() {
        let mut picture = I420Buffer::new(4, 2);
        unpack_nv12(
            &[
                1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99, 9, 10, 11, 12, 99, 99,
            ],
            6,
            &mut picture,
        );
        let (y, u, v) = picture.data();
        assert_eq!(y, &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(u, &[9, 11]);
        assert_eq!(v, &[10, 12]);
    }

    #[test]
    fn d3d11_processor_encodes_bt601_surfaces_and_readback_when_gpu_is_present() {
        let Ok((adapter, _, _)) = output_for(&Source::Screen) else {
            return;
        };
        let Ok(gpu) = Gpu::open_any(&adapter) else {
            return;
        };
        let (src_w, src_h) = (640u32, 360u32);
        let (dst_w, dst_h) = (320u32, 180u32);
        let processor = Processor::new(&gpu, (src_w, src_h), (dst_w, dst_h), 60).unwrap();

        // Build a bright green BGRA source texture (B=0, G=255, R=0, A=255).
        let mut bgra = vec![0u8; (src_w * src_h * 4) as usize];
        for px in bgra.chunks_exact_mut(4) {
            px.copy_from_slice(&[0, 255, 0, 255]);
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: src_w,
            Height: src_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: BGRA,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast(),
            SysMemPitch: src_w * 4,
            SysMemSlicePitch: 0,
        };
        let mut src_tex = None;
        // SAFETY: initial BGRA slice covers the full 640x360 texture.
        unsafe {
            gpu.device
                .CreateTexture2D(&desc, Some(&init), Some(&mut src_tex))
                .unwrap()
        };
        let surface = Surface {
            texture: src_tex.unwrap(),
            size: (src_w, src_h),
        };

        // Readback must produce studio-range BT.601 green (Y~145, U~54, V~34).
        let mut readback = Readback::new(&gpu, (src_w, src_h), (dst_w, dst_h), 60).unwrap();
        let preview = loop {
            if let Some(pic) = readback.tick(&gpu, &surface, true).unwrap() {
                let mut fx = crate::stream_worker::effects::Filter::new(
                    60,
                    crate::media_fx::VideoFx {
                        enabled: true,
                        light: 50,
                        blur: true,
                        pixels: true,
                        ..Default::default()
                    },
                );
                let dim = fx.run(pic);
                assert!(dim.data().0[0].abs_diff(81) < 6);
                fx.prefs.height = 144;
                fx.prefs.damage = 1;
                let resized = fx.run(pic);
                assert_eq!((resized.width(), resized.height()), (256, 144));
                let mut encoder =
                    Encoder::new(Codec::H264, 256, 144, 60, 1500, Effort::Light, false).unwrap();
                let packet = encoder.encode_i420(&resized, 0, true).unwrap().unwrap();
                let mut decoder = Decoder::new(Codec::H264).unwrap();
                let frame = decoder.decode(packet.data).unwrap().unwrap();
                assert!(frame.i420().y[0].abs_diff(81) < 8);
                eprintln!("synthetic GPU readback and effects passed");
                break (pic.data().0[0], pic.data().1[0], pic.data().2[0]);
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        assert!(
            preview.0.abs_diff(145) <= 6,
            "unexpected BT.601 Y: {preview:?}"
        );
        assert!(
            preview.1.abs_diff(54) <= 6,
            "unexpected BT.601 U: {preview:?}"
        );
        assert!(
            preview.2.abs_diff(34) <= 6,
            "unexpected BT.601 V: {preview:?}"
        );

        let mut tested = 0;
        for codec in [Codec::H264, Codec::H265, Codec::Av1] {
            let encoder = Encoder::new_d3d11(
                codec,
                (dst_w, dst_h),
                60,
                1500,
                Effort::Light,
                &gpu.device,
                &gpu.context,
                gpu.vendor,
            );
            let mut encoder = match encoder {
                Ok(encoder) => {
                    eprintln!("D3D11 {codec:?} -> {}", encoder.engine());
                    tested += 1;
                    encoder
                }
                Err(error) => {
                    eprintln!("D3D11 {codec:?} unavailable: {error:#}");
                    continue;
                }
            };
            let mut packets = Vec::new();
            for frame_idx in 0..4 {
                if frame_idx == 1 {
                    encoder.set_bitrate(800).unwrap();
                }
                let encoded = encoder
                    .encode_d3d11(frame_idx == 2, |tex, slice| {
                        processor.render(&surface, tex, slice)
                    })
                    .unwrap()
                    .unwrap();
                packets.push((encoded.keyframe, encoded.data.to_vec()));
            }
            assert!(
                packets[0].0 && !packets[1].0 && packets[2].0,
                "{codec:?}: {packets:?}"
            );
            let mut decoder = Decoder::new(codec).unwrap();
            let mut decoded_luma = None;
            for (_, bytes) in &packets {
                if let Some(pic) = decoder.decode(bytes).unwrap() {
                    assert_eq!((pic.width, pic.height), (dst_w, dst_h));
                    let i420 = pic.i420();
                    decoded_luma = Some((i420.y[0], i420.u[0], i420.v[0]));
                }
            }
            let (y, u, v) = decoded_luma.expect("decoded GPU frame");
            assert!(y.abs_diff(145) <= 10, "{codec:?} decoded Y={y} U={u} V={v}");
            assert!(u.abs_diff(54) <= 10, "{codec:?} decoded Y={y} U={u} V={v}");
            assert!(v.abs_diff(34) <= 10, "{codec:?} decoded Y={y} U={u} V={v}");
        }
        assert!(
            tested > 0,
            "expected at least one D3D11 surface encoder on GPU {:#x}",
            gpu.vendor
        );
    }

    #[test]
    fn dxgi_cursor_blending_handles_color_masked_monochrome_and_clipping() {
        // 1. Monochrome cursor (2x2 visible -> 2x4 buffer: top 2 rows AND, bottom 2 rows XOR):
        // (0,0): AND=1,XOR=0 (transparent) | (1,0): AND=0,XOR=0 (black)
        // (0,1): AND=0,XOR=1 (white)       | (1,1): AND=1,XOR=1 (invert)
        let mono_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            Width: 2,
            Height: 4,
            Pitch: 1,
            ..Default::default()
        };
        let mono_shape = [0b1000_0000, 0b0100_0000, 0b0000_0000, 0b1100_0000];
        let mut patch = vec![
            10, 20, 30, 255, // (0,0)
            40, 50, 60, 255, // (1,0)
            70, 80, 90, 255, // (0,1)
            100, 150, 200, 255, // (1,1)
        ];
        blend_dxgi_cursor(&mut patch, 2, 2, (0, 0), &mono_shape, &mono_info);
        assert_eq!(&patch[0..4], &[10, 20, 30, 255]); // transparent
        assert_eq!(&patch[4..8], &[0, 0, 0, 255]); // black
        assert_eq!(&patch[8..12], &[255, 255, 255, 255]); // white
        assert_eq!(&patch[12..16], &[!100u8, !150u8, !200u8, 255]); // inverted

        // 2. Straight-alpha COLOR cursor: opaque, transparent, and 50% translucent pixels.
        let color_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32,
            Width: 3,
            Height: 1,
            Pitch: 12,
            ..Default::default()
        };
        let color_shape = [
            255, 0, 0, 255, // opaque blue
            0, 255, 0, 0, // fully transparent
            200, 100, 0, 128, // ~50% alpha
        ];
        let mut color_patch = vec![10, 20, 30, 255, 40, 50, 60, 255, 0, 0, 200, 255];
        blend_dxgi_cursor(&mut color_patch, 3, 1, (0, 0), &color_shape, &color_info);
        assert_eq!(&color_patch[0..4], &[255, 0, 0, 255]);
        assert_eq!(&color_patch[4..8], &[40, 50, 60, 255]);
        assert!((color_patch[8] as i32 - 100).abs() <= 1);
        assert!((color_patch[9] as i32 - 50).abs() <= 1);
        assert!((color_patch[10] as i32 - 100).abs() <= 1);

        // 3. MASKED_COLOR cursor: mask==0 replaces, mask!=0 XORs.
        let masked_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32,
            Width: 2,
            Height: 1,
            Pitch: 8,
            ..Default::default()
        };
        let masked_shape = [12, 34, 56, 0x00, 0xFF, 0x00, 0xFF, 0xFF];
        let mut masked_patch = vec![100, 100, 100, 255, 0x0F, 0xAA, 0xF0, 255];
        blend_dxgi_cursor(&mut masked_patch, 2, 1, (0, 0), &masked_shape, &masked_info);
        assert_eq!(&masked_patch[0..4], &[12, 34, 56, 255]);
        assert_eq!(&masked_patch[4..8], &[0xF0, 0xAA, 0x0F, 255]);

        // 4. Negative and edge clipping stays within desktop bounds.
        let (rect, off) = clip_cursor_rect(
            -4,
            1070,
            &DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32,
                Width: 32,
                Height: 32,
                Pitch: 128,
                ..Default::default()
            },
            (1920, 1080),
        )
        .unwrap();
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (0, 1070, 28, 1080)
        );
        assert_eq!(off, (4, 0));
        assert!(clip_cursor_rect(1920, 0, &color_info, (1920, 1080)).is_none());
    }

    #[test]
    fn borderless_window_rejects_invalid_hwnd_as_source_closed() {
        let err = BorderlessWindow::open(HWND(std::ptr::null_mut()))
            .err()
            .expect("null hwnd must fail");
        assert!(is_source_closed(&err));
    }

    #[test]
    fn encoder_vendor_selection_prefers_nvidia_then_amd_and_bridges_intel_igpu() {
        assert!(is_supported_encoder_vendor(0x10de));
        assert!(is_supported_encoder_vendor(0x1002));
        assert!(!is_supported_encoder_vendor(0x8086));
        assert_eq!(encoder_vendor_priority(0x10de), Some(0));
        assert_eq!(encoder_vendor_priority(0x1002), Some(1));
        assert_eq!(encoder_vendor_priority(0x8086), None);
    }

    #[test]
    fn capture_health_distinguishes_static_desktop_minimized_destroyed_and_device_loss() {
        let t0 = Instant::now();
        let mut health = CaptureHealth::new(t0);

        // Legitimately static desktop for a full minute must NEVER trigger reconnects.
        assert_eq!(
            health.evaluate(CaptureProbe::HealthyStatic, t0 + Duration::from_secs(60)),
            CaptureHealthAction::Continue
        );
        // Minimized window holds suspended without fake reconnect churn.
        assert_eq!(
            health.evaluate(CaptureProbe::WindowMinimized, t0 + Duration::from_secs(65)),
            CaptureHealthAction::HoldSuspended
        );
        // Destroyed window terminates immediately.
        assert_eq!(
            health.evaluate(CaptureProbe::WindowDestroyed, t0 + Duration::from_secs(66)),
            CaptureHealthAction::FailClosed
        );
        // Device loss triggers bounded recovery up to MAX_CAPTURE_RECOVERIES, then fails cleanly.
        for _ in 0..MAX_CAPTURE_RECOVERIES {
            assert_eq!(
                health.evaluate(CaptureProbe::DeviceLost, t0 + Duration::from_secs(70)),
                CaptureHealthAction::RecoverSession
            );
        }
        assert_eq!(
            health.evaluate(CaptureProbe::DeviceLost, t0 + Duration::from_secs(71)),
            CaptureHealthAction::FailClosed
        );
        // A fresh captured frame resets recovery budget cleanly.
        health.note_frame(t0 + Duration::from_secs(72));
        assert_eq!(
            health.evaluate(CaptureProbe::PendingStalled, t0 + Duration::from_secs(73)),
            CaptureHealthAction::Continue
        );
        assert_eq!(
            health.evaluate(
                CaptureProbe::PendingStalled,
                t0 + Duration::from_secs(73) + CAPTURE_PENDING_TIMEOUT
            ),
            CaptureHealthAction::RecoverSession
        );
    }
}
