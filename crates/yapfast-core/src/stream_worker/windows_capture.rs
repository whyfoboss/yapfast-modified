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
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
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
                DISPLAY_DEVICEW, EnumDisplayDevicesW, HMONITOR, MONITOR_DEFAULTTONEAREST,
                MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, MonitorFromWindow,
            },
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
    },
    core::{Interface, PCWSTR, factory},
};

use super::{CAPTURE_PROFILE, DesktopApartment, Source, next_capture_index, next_frame};

const BGRA: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const WGC_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const RGB: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
const YUV: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601;
const CAPTURE_SURFACES: usize = 3;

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
    fn open(adapter: &IDXGIAdapter1) -> Result<Self> {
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
            ensure!(
                matches!(vendor, 0x10de | 0x1002),
                "adapter {vendor:#x} has no supported D3D11 encoder"
            );
            Ok(Self {
                device,
                context,
                vendor,
            })
        }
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
    fn open(gpu: &Gpu, window: Option<HWND>, monitor: HMONITOR) -> Result<Self> {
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
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(true);
        // Capture must also work where borderless permission was not granted.
        let _ = session.SetIsBorderRequired(false);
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
        let frame = match self.pool.TryGetNextFrame() {
            Ok(frame) => frame,
            // windows-rs reports a successful null result as an error.
            Err(error) if error.code().is_ok() || error.code().0 == 0x8000_4003u32 as i32 => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let content = frame.ContentSize()?;
        if content.Width <= 0 || content.Height <= 0 {
            return Ok(None);
        }
        if content != self.size {
            frame.Close()?;
            self.pool.Recreate(&self.device, WGC_FORMAT, 2, content)?;
            self.size = content;
            return Ok(None);
        }
        let access = frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?;
        // SAFETY: frame keeps the WGC texture leased until the copy is queued.
        let texture = unsafe { access.GetInterface::<ID3D11Texture2D>()? };
        let captured = ring.copy(gpu, &texture, (content.Width as u32, content.Height as u32));
        frame.Close()?;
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

enum Acquisition {
    Dxgi(IDXGIOutputDuplication),
    Wgc(Wgc),
}

struct Desktop {
    gpu: Arc<Gpu>,
    backend: Acquisition,
    output: IDXGIOutput,
    monitor: HMONITOR,
    ring: CaptureRing,
}

impl Desktop {
    fn open(source: &Source) -> Result<Self> {
        let (adapter, output, monitor) = output_for(source)?;
        let gpu = Arc::new(Gpu::open(&adapter)?);
        let backend = match source {
            Source::Window(id) => {
                Acquisition::Wgc(Wgc::open(&gpu, Some(HWND(*id as usize as _)), monitor)?)
            }
            _ => Self::monitor_backend(&gpu, &output, monitor)?,
        };
        Ok(Self {
            gpu,
            backend,
            output,
            monitor,
            ring: CaptureRing::default(),
        })
    }

    fn monitor_backend(gpu: &Gpu, output: &IDXGIOutput, monitor: HMONITOR) -> Result<Acquisition> {
        // Desktop Duplication surfaces are returned unrotated. WGC handles rotated outputs.
        if let Ok(duplication) = Self::duplicate(gpu, output) {
            return Ok(Acquisition::Dxgi(duplication));
        }
        Ok(Acquisition::Wgc(Wgc::open(gpu, None, monitor)?))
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

    fn name(&self) -> &'static str {
        match self.backend {
            Acquisition::Dxgi(_) => "dxgi",
            Acquisition::Wgc(_) => "wgc",
        }
    }

    fn capture(&mut self) -> Result<Option<Arc<Surface>>> {
        let duplication = match &mut self.backend {
            Acquisition::Wgc(capture) => return capture.capture(&mut self.ring, &self.gpu),
            Acquisition::Dxgi(duplication) => duplication,
        };
        let mut resource = None;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        // SAFETY: the output slots are valid and each successful acquire is released below.
        match unsafe { duplication.AcquireNextFrame(0, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(error) if error.code() == DXGI_ERROR_ACCESS_LOST => {
                self.backend = Self::monitor_backend(&self.gpu, &self.output, self.monitor)?;
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
        // DXGI reports a visible pointer separately when the pointer is on a
        // hardware plane. WGC includes that plane, including masked cursors.
        let separate_cursor =
            info.LastMouseUpdateTime != 0 && info.PointerPosition.Visible.as_bool();
        let copied = if separate_cursor || info.LastPresentTime == 0 {
            Ok(None)
        } else {
            (|| {
                let texture = resource
                    .context("DXGI returned no desktop resource")?
                    .cast::<ID3D11Texture2D>()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: the acquired frame still owns this resource.
                unsafe { texture.GetDesc(&mut desc) };
                self.ring
                    .copy(&self.gpu, &texture, (desc.Width, desc.Height))
            })()
        };
        // SAFETY: this balances the successful acquisition even when the copy failed.
        unsafe { duplication.ReleaseFrame()? };
        if separate_cursor {
            self.backend = Acquisition::Wgc(Wgc::open(&self.gpu, None, self.monitor)?);
        }
        copied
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
        self.surfaces.retain(|surface| surface.size == size);
        let surface = match self
            .surfaces
            .iter()
            .find(|surface| Arc::strong_count(surface) == 1)
        {
            Some(surface) => surface.clone(),
            None if self.surfaces.len() < CAPTURE_SURFACES => {
                let surface = Arc::new(Surface {
                    texture: gpu.texture(size, BGRA, false)?,
                    size,
                });
                self.surfaces.push(surface.clone());
                surface
            }
            None => return Ok(None),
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
}

pub(super) struct Captured {
    pub(super) gpu: Arc<Gpu>,
    pub(super) surface: Arc<Surface>,
}

#[derive(Default)]
struct Latest {
    frame: Option<Captured>,
    error: Option<anyhow::Error>,
}

pub(super) struct Producer {
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Latest>>,
    thread: Option<JoinHandle<()>>,
}

impl Producer {
    pub(super) fn start(source: Source, fps: u32) -> Result<Self> {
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
                    let started = Instant::now();
                    let mut frame = 0;
                    while next_frame(started, frame, fps, &stopping) {
                        frame = next_capture_index(frame, started.elapsed(), fps);
                        let started = (*CAPTURE_PROFILE).then(Instant::now);
                        let captured = desktop.capture()?;
                        if let Some(started) = started {
                            eprintln!(
                                "go-live profile stage=capture backend={} us={}",
                                desktop.name(),
                                started.elapsed().as_micros()
                            );
                        }
                        if let Some(surface) = captured {
                            into.lock().unwrap_or_else(|error| error.into_inner()).frame =
                                Some(Captured {
                                    gpu: desktop.gpu.clone(),
                                    surface,
                                });
                        }
                    }
                    Ok(())
                };
                if let Err(error) = run() {
                    into.lock().unwrap_or_else(|error| error.into_inner()).error = Some(error);
                }
            })?;
        Ok(Self {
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

pub(super) fn share(
    source: &mut Source,
    sink: &mut super::Sink,
    max: (u32, u32),
    stop: &AtomicBool,
    report: &mut dyn FnMut(super::Report),
) -> Result<bool> {
    use super::{Input, Report, THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH, fit};
    const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
    let mut capture = Producer::start(source.clone(), sink.fps)?;
    let mut switching = None;
    let mut current = None;
    let mut processor = None;
    let mut local_preview = None;
    let mut thumbnail = None;
    let mut preview_error = false;
    let mut thumbnail_error = false;
    let started = Instant::now();
    let mut index = 0;
    let mut reported_size = None;

    while next_frame(started, index, sink.fps, stop) {
        index = next_capture_index(index, started.elapsed(), sink.fps);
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
        let mut fresh = capture.take()?;
        if let Some((pending, next, since)) = &switching {
            match pending.take() {
                Ok(Some(frame)) => {
                    let (pending, next, _) = switching.take().expect("just polled");
                    capture = pending;
                    *source = next;
                    fresh = Some(frame);
                    if sink.streaming {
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
            let changed = current.as_ref().is_none_or(|previous: &Captured| {
                !Arc::ptr_eq(&fresh.gpu, &previous.gpu)
                    || fresh.surface.size != previous.surface.size
            });
            if changed {
                processor = None;
                local_preview = None;
                thumbnail = None;
                preview_error = false;
                thumbnail_error = false;
            }
            current = Some(fresh);
        }
        let Some(frame) = &current else {
            ensure!(
                started.elapsed() < FIRST_FRAME_TIMEOUT,
                "the GPU captured no desktop frame"
            );
            continue;
        };
        let from = frame.surface.size;
        let size = fit(from.0, from.1, max.0, max.1);
        if processor.is_none() {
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
        let Ok(gpu) = Gpu::open(&adapter) else {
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
}
