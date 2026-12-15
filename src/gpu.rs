use std::{
    cell::RefCell,
    ffi::{CStr, c_void},
    mem::ManuallyDrop,
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::DirectXPixelFormat,
    },
    Win32::{
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
            Direct3D11::*,
            Dxgi::{
                Common::*, CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIDevice,
                IDXGIFactory1,
            },
        },
        Media::MediaFoundation::*,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
            Variant::VARIANT,
            WinRT::{
                Direct3D11::IDirect3DDxgiInterfaceAccess, RO_INIT_MULTITHREADED, RoInitialize,
                RoUninitialize,
            },
        },
    },
    core::{GUID, IInspectable, Interface, PCWSTR},
};
use windows_capture::{
    frame::Frame,
    graphics_capture_api::GraphicsCaptureApi,
    monitor::Monitor,
    settings::{ColorFormat, GraphicsCaptureItemType},
};

struct CaptureRuntime;

impl CaptureRuntime {
    fn new() -> Result<Self, String> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(|e| e.to_string())?;
        Ok(Self)
    }
}

impl Drop for CaptureRuntime {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}

fn capture_device(
    monitor: Monitor,
    selection: usize,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let vendor = match selection {
            1 => Some(0x10de),
            2 => Some(0x8086),
            3 => Some(0x1002),
            _ => None,
        };
        let mut candidates = Vec::new();
        let mut index = 0;
        loop {
            let adapter = match factory.EnumAdapters1(index) {
                Ok(adapter) => adapter,
                Err(error)
                    if error.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_NOT_FOUND =>
                {
                    break;
                }
                Err(error) => return Err(error),
            };
            index += 1;
            let desc = adapter.GetDesc1()?;
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
                || vendor.is_some_and(|v| v != desc.VendorId)
            {
                continue;
            }
            let mut owns_monitor = false;
            let mut output = 0;
            loop {
                match adapter.EnumOutputs(output) {
                    Ok(item) => {
                        owns_monitor |= item.GetDesc()?.Monitor.0 == monitor.as_raw_hmonitor();
                        output += 1;
                    }
                    Err(error)
                        if error.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_NOT_FOUND =>
                    {
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
            let priority = if selection == 0 {
                match desc.VendorId {
                    0x10de => 0,
                    0x8086 => 1,
                    0x1002 => 2,
                    _ => 3,
                }
            } else {
                0
            };
            candidates.push(((priority, !owns_monitor), adapter));
        }
        candidates.sort_by_key(|(other, _)| *other);
        let mut failure = windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "The selected GPU adapter is unavailable",
        );
        for (_, adapter) in candidates {
            let mut device = None;
            let mut context = None;
            match D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            ) {
                Ok(()) => {
                    let device = device.ok_or_else(|| {
                        windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED)
                    })?;
                    let context = context.ok_or_else(|| {
                        windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED)
                    })?;
                    let _ = context
                        .cast::<ID3D11Multithread>()?
                        .SetMultithreadProtected(true);
                    return Ok((device, context));
                }
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }
}

pub struct CaptureSession {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    frame_token: Option<i64>,
    closed_token: Option<i64>,
    closed: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    pub adapter_name: String,
    _runtime: CaptureRuntime,
}

impl CaptureSession {
    pub fn new<F, C>(
        monitor: Monitor,
        selection: usize,
        cursor: bool,
        cancel: &AtomicBool,
        on_frame: F,
        on_closed: C,
    ) -> Result<Self, String>
    where
        F: FnMut(&mut Frame<'_>) -> Result<(), String> + Send + 'static,
        C: Fn() + Send + Sync + 'static,
    {
        let runtime = CaptureRuntime::new()?;
        (|| {
            let (device, context) =
                capture_device(monitor, selection).map_err(|e| e.to_string())?;
            let dxgi: IDXGIDevice = device
                .cast()
                .map_err(|e: windows::core::Error| e.to_string())?;
            let adapter = unsafe { dxgi.GetAdapter().and_then(|a| a.GetDesc()) }
                .map_err(|e| e.to_string())?;
            let adapter_name = String::from_utf16_lossy(
                &adapter.Description[..adapter
                    .Description
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(adapter.Description.len())],
            );
            let direct = windows_capture::d3d11::create_direct3d_device(&device)
                .map_err(|e| e.to_string())?;
            let source: GraphicsCaptureItemType = monitor
                .try_into()
                .map_err(|e: windows::core::Error| e.to_string())?;
            let GraphicsCaptureItemType::Monitor((item, _)) = source else {
                return Err("The display is unavailable".into());
            };
            let size = item.Size().map_err(|e| e.to_string())?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &direct,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                3,
                size,
            )
            .map_err(|e| e.to_string())?;
            let session = match pool.CreateCaptureSession(&item) {
                Ok(session) => session,
                Err(error) => {
                    let _ = pool.Close();
                    return Err(error.to_string());
                }
            };
            let closed = Arc::new(AtomicBool::new(false));
            let first_frame = Arc::new(AtomicBool::new(false));
            let first_frame_callback = first_frame.clone();
            let error = Arc::new(Mutex::new(None));
            let mut capture = Self {
                pool,
                session,
                item,
                frame_token: None,
                closed_token: None,
                closed: closed.clone(),
                error: error.clone(),
                adapter_name,
                _runtime: runtime,
            };
            capture
                .session
                .SetIsCursorCaptureEnabled(cursor)
                .map_err(|e| e.to_string())?;
            if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
                capture
                    .session
                    .SetIsBorderRequired(false)
                    .map_err(|e| e.to_string())?;
            }
            if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
                capture
                    .session
                    .SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 0 })
                    .map_err(|e| e.to_string())?;
            }
            let on_closed = Arc::new(on_closed);
            let close_callback = on_closed.clone();
            let close_flag = closed.clone();
            capture.closed_token = Some(
                capture
                    .item
                    .Closed(
                        &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
                            move |_, _| {
                                close_callback();
                                close_flag.store(true, Ordering::Release);
                                Ok(())
                            },
                        ),
                    )
                    .map_err(|e| e.to_string())?,
            );
            let callback = Mutex::new(on_frame);
            capture.frame_token = Some(
                capture
                    .pool
                    .FrameArrived(
                        &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                            move |pool, _| {
                                if closed.load(Ordering::Acquire) {
                                    return Ok(());
                                }
                                let Some(pool) = pool.as_ref() else {
                                    return Ok(());
                                };
                                let mut delivered = false;
                                let result = (|| {
                                    let source = match pool.TryGetNextFrame() {
                                        Ok(frame) => frame,
                                        Err(error)
                                            if error.code()
                                                == windows::Win32::Foundation::E_POINTER =>
                                        {
                                            return Ok(());
                                        }
                                        Err(error) => return Err(error),
                                    };
                                    let result = (|| {
                                        if source.ContentSize()? != size {
                                            return Err(windows::core::Error::new(
                                                windows::Win32::Foundation::E_FAIL,
                                                "Capture size changed",
                                            ));
                                        }
                                        let surface = source.Surface()?;
                                        let texture = unsafe {
                                            surface
                                                .cast::<IDirect3DDxgiInterfaceAccess>()?
                                                .GetInterface::<ID3D11Texture2D>()?
                                        };
                                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                                        unsafe {
                                            texture.GetDesc(&mut desc);
                                        }
                                        let mut frame = Frame::new(
                                            source.clone(),
                                            &device,
                                            surface,
                                            texture,
                                            &context,
                                            desc,
                                            ColorFormat::Bgra8,
                                            None,
                                        );
                                        callback.lock().unwrap()(&mut frame).map_err(|e| {
                                            windows::core::Error::new(
                                                windows::Win32::Foundation::E_FAIL,
                                                &e,
                                            )
                                        })
                                    })();
                                    let closed_frame = source.Close();
                                    result.and(closed_frame)?;
                                    delivered = true;
                                    Ok(())
                                })();
                                if let Err(failure) = result {
                                    *error.lock().unwrap() = Some(failure.to_string());
                                    on_closed();
                                    closed.store(true, Ordering::Release);
                                } else if delivered {
                                    first_frame_callback.store(true, Ordering::Release);
                                }
                                Ok(())
                            },
                        ),
                    )
                    .map_err(|e| e.to_string())?,
            );
            capture.session.StartCapture().map_err(|e| e.to_string())?;
            let wait = Instant::now();
            while !first_frame.load(Ordering::Acquire) {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Recording cancelled".into());
                }
                if capture.is_finished() || wait.elapsed() > Duration::from_secs(8) {
                    return Err(capture
                        .error()
                        .unwrap_or_else(|| "No frames received from the selected GPU".into()));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Ok(capture)
        })()
    }

    pub fn is_finished(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        if let Some(token) = self.frame_token.take() {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        if let Some(token) = self.closed_token.take() {
            let _ = self.item.RemoveClosed(token);
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub struct GpuFrame {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
}

impl GpuFrame {
    pub fn new(frame: &Frame) -> Result<Self, String> {
        (|| unsafe {
            let device = frame.device().clone();
            let context = frame.device_context().clone();
            let _ = context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let mut desc = *frame.desc();
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
            desc.CPUAccessFlags = 0;
            desc.MiscFlags = 0;
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.ok_or_else(|| {
                windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED)
            })?;
            context.CopyResource(&texture, frame.as_raw_texture());
            Ok::<_, windows::core::Error>(Self {
                device,
                context,
                texture,
            })
        })()
        .map_err(|e| e.to_string())
    }

    pub fn update(&self, frame: &Frame) {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.texture.GetDesc(&mut desc);
            if desc.Width != frame.width() || desc.Height != frame.height() {
                return;
            }
            self.context
                .CopyResource(&self.texture, frame.as_raw_texture())
        }
    }
}

struct Runtime;

impl Runtime {
    fn new() -> Result<Self, String> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|e| e.to_string())?;
            if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(error.to_string());
            }
        }
        Ok(Self)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

struct Sink {
    writer: Option<IMFSinkWriter>,
    output: IMFByteStream,
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.writer.take();
        unsafe {
            let _ = self.output.Close();
        }
    }
}

pub struct Encoder {
    sink: Sink,
    hardware: RefCell<Hardware>,
    codec: ICodecAPI,
    allocator: IMFVideoSampleAllocatorEx,
    device: ID3D11Device,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_views: RefCell<Vec<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>>,
    output_views: RefCell<Vec<(ID3D11Texture2D, u32, ID3D11VideoProcessorOutputView)>>,
    stream: u32,
    pub input_size: (u32, u32),
    pub output_size: (u32, u32),
    fps: u32,
    pub name: String,
    pub label: &'static str,
    _runtime: Runtime,
}

fn attributes() -> windows::core::Result<IMFAttributes> {
    let mut value = None;
    unsafe {
        MFCreateAttributes(&mut value, 8)?;
    }
    value
        .ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED))
}

fn video_type(
    subtype: &GUID,
    size: (u32, u32),
    fps: u32,
    bitrate: Option<u32>,
) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let value = MFCreateMediaType()?;
        value.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        value.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        value.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(size.0) << 32) | u64::from(size.1),
        )?;
        value.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)?;
        value.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        value.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        value.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        value.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        value.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        value.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        if let Some(bitrate) = bitrate {
            value.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            value.SetUINT32(&MF_MT_MPEG2_PROFILE, 100)?;
            let blocks = u64::from(size.0.div_ceil(16)) * u64::from(size.1.div_ceil(16));
            let rate = blocks * u64::from(fps);
            let level = [
                (41, 8192, 245760, 62_500_000),
                (42, 8704, 522240, 62_500_000),
                (50, 22080, 589824, 168_750_000),
                (51, 36864, 983040, 300_000_000),
                (52, 36864, 2073600, 300_000_000),
                (60, 139264, 4177920, 300_000_000),
                (61, 139264, 8355840, 600_000_000),
                (62, 139264, 16711680, 1_000_000_000),
            ]
            .into_iter()
            .find(|(_, max_blocks, max_rate, max_bitrate)| {
                blocks <= *max_blocks && rate <= *max_rate && bitrate <= *max_bitrate
            })
            .map(|(level, _, _, _)| level)
            .unwrap_or(62);
            value.SetUINT32(&MF_MT_MPEG2_LEVEL, level)?;
        }
        Ok(value)
    }
}

fn attribute_text(attrs: &IMFAttributes, key: &GUID) -> windows::core::Result<String> {
    unsafe {
        let len = attrs.GetStringLength(key)?;
        let mut text = vec![0; len as usize + 1];
        attrs.GetString(key, &mut text, None)?;
        Ok(String::from_utf16_lossy(&text[..len as usize]))
    }
}

fn activate_hardware(luid: windows::Win32::Foundation::LUID) -> windows::core::Result<Hardware> {
    unsafe {
        let filter = attributes()?;
        let bytes = [luid.LowPart.to_le_bytes(), luid.HighPart.to_le_bytes()].concat();
        filter.SetBlob(&MFT_ENUM_ADAPTER_LUID, &bytes)?;
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut activations = std::ptr::null_mut();
        let mut count = 0;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &filter,
            &mut activations,
            &mut count,
        )?;
        if activations.is_null() {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "No H.264 hardware encoder on the selected adapter",
            ));
        }
        let mut candidates = Vec::new();
        for index in 0..count {
            if let Some(activation) = (*activations.add(index as usize)).take() {
                candidates.push(activation);
            }
        }
        CoTaskMemFree(Some(activations.cast()));
        let mut failure = windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "No H.264 hardware encoder on the selected adapter",
        );
        for activation in candidates {
            match Hardware::new(activation) {
                Ok(hardware) => return Ok(hardware),
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }
}

#[windows::core::implement(IMFAsyncCallback)]
struct RecycleSample {
    pool: std::sync::Weak<Mutex<Vec<(u32, u32, IMFSample)>>>,
    size: u32,
    alignment: u32,
}

impl IMFAsyncCallback_Impl for RecycleSample_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
        Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_NOTIMPL,
        ))
    }

    fn Invoke(&self, result: windows::core::Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        if let Some(pool) = self.pool.upgrade() {
            let result = result.as_ref().ok_or_else(|| {
                windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER)
            })?;
            let sample: IMFSample = unsafe { result.GetObject()?.cast()? };
            let mut pool = pool.lock().unwrap();
            if pool.len() < 8 {
                pool.push((self.size, self.alignment, sample));
            }
        }
        Ok(())
    }
}

struct Hardware {
    activation: IMFActivate,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    ready: u32,
    encoded: u64,
    drained: bool,
    output_info: Option<MFT_OUTPUT_STREAM_INFO>,
    output_callback: Option<IMFAsyncCallback>,
    output_pool: Arc<Mutex<Vec<(u32, u32, IMFSample)>>>,
}

impl Hardware {
    fn new(activation: IMFActivate) -> windows::core::Result<Self> {
        let result = (|| unsafe {
            let transform: IMFTransform = activation
                .ActivateObject()
                .map_err(|e| windows::core::Error::new(e.code(), format!("MFT activation: {e}")))?;
            let attrs = transform.GetAttributes()?;
            if attribute_text(&activation, &MFT_ENUM_HARDWARE_URL_Attribute)?.is_empty()
                || attrs.GetUINT32(&MF_TRANSFORM_ASYNC)? == 0
                || attrs.GetUINT32(&MF_SA_D3D11_AWARE)? == 0
            {
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    "The encoder does not accept GPU surfaces",
                ));
            }
            attrs
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .map_err(|e| windows::core::Error::new(e.code(), format!("Async unlock: {e}")))?;
            let events = transform.cast().map_err(|e: windows::core::Error| {
                windows::core::Error::new(e.code(), format!("MFT events: {e}"))
            })?;
            Ok::<_, windows::core::Error>((transform, events))
        })();
        match result {
            Ok((transform, events)) => Ok(Self {
                activation,
                transform,
                events,
                ready: 0,
                encoded: 0,
                drained: false,
                output_info: None,
                output_callback: None,
                output_pool: Arc::new(Mutex::new(Vec::new())),
            }),
            Err(error) => {
                unsafe {
                    let _ = activation.ShutdownObject();
                }
                Err(error)
            }
        }
    }

    fn output(&mut self, writer: &IMFSinkWriter, stream: u32) -> windows::core::Result<()> {
        unsafe {
            for _ in 0..4 {
                let info = match self.output_info {
                    Some(info) => info,
                    None => {
                        let info = self.transform.GetOutputStreamInfo(0)?;
                        self.output_info = Some(info);
                        info
                    }
                };
                let sample = if info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
                    == 0
                {
                    let recycled = {
                        let mut pool = self.output_pool.lock().unwrap();
                        pool.iter()
                            .position(|(size, alignment, _)| {
                                *size == info.cbSize && *alignment == info.cbAlignment
                            })
                            .map(|index| pool.swap_remove(index).2)
                    };
                    let sample = if let Some(sample) = recycled {
                        sample.DeleteAllItems()?;
                        sample.GetBufferByIndex(0)?.SetCurrentLength(0)?;
                        sample
                    } else {
                        let sample: IMFSample = MFCreateTrackedSample()?.cast()?;
                        let buffer = if info.cbAlignment > 1 {
                            MFCreateAlignedMemoryBuffer(info.cbSize, info.cbAlignment - 1)?
                        } else {
                            MFCreateMemoryBuffer(info.cbSize)?
                        };
                        sample.AddBuffer(&buffer)?;
                        sample
                    };
                    let callback = self.output_callback.get_or_insert_with(|| {
                        RecycleSample {
                            pool: Arc::downgrade(&self.output_pool),
                            size: info.cbSize,
                            alignment: info.cbAlignment,
                        }
                        .into()
                    });
                    sample
                        .cast::<IMFTrackedSample>()?
                        .SetAllocator(&*callback, None)?;
                    Some(sample)
                } else {
                    None
                };
                let mut output = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(sample),
                    ..Default::default()
                };
                let mut status = 0;
                let result =
                    self.transform
                        .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
                let sample = ManuallyDrop::take(&mut output.pSample);
                ManuallyDrop::drop(&mut output.pEvents);
                match result {
                    Ok(()) => {
                        if let Some(sample) = sample {
                            writer.WriteSample(stream, &sample).map_err(|e| {
                                windows::core::Error::new(e.code(), format!("MP4 sample: {e}"))
                            })?;
                            self.encoded += 1;
                        }
                        return Ok(());
                    }
                    Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.output_info = None;
                        self.output_callback = None;
                        self.output_pool.lock().unwrap().clear();
                        let media_type = self.transform.GetOutputAvailableType(0, 0)?;
                        self.transform.SetOutputType(0, &media_type, 0)?;
                        writer.SetInputMediaType(stream, &media_type, None)?;
                    }
                    Err(error) => {
                        return Err(windows::core::Error::new(
                            error.code(),
                            format!(
                                "MFT output sample (flags={}, bytes={}): {error}",
                                info.dwFlags, info.cbSize
                            ),
                        ));
                    }
                }
            }
            Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "Hardware output type keeps changing",
            ))
        }
    }

    fn pump(&mut self, writer: &IMFSinkWriter, stream: u32) -> windows::core::Result<()> {
        unsafe {
            loop {
                let event = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => event,
                    Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(error) => return Err(error),
                };
                event.GetStatus()?.ok().map_err(|e| {
                    windows::core::Error::new(
                        e.code(),
                        format!("MFT event {}: {e}", event.GetType().unwrap_or_default()),
                    )
                })?;
                match event.GetType()? {
                    value if value == METransformNeedInput.0 as u32 => self.ready += 1,
                    value if value == METransformHaveOutput.0 as u32 => {
                        self.output(writer, stream)?
                    }
                    value if value == METransformDrainComplete.0 as u32 => self.drained = true,
                    _ => {}
                }
            }
        }
    }
}

impl Drop for Hardware {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activation.ShutdownObject();
        }
    }
}

impl Encoder {
    pub fn new(
        frame: &GpuFrame,
        path: &Path,
        bitrate: u32,
        selection: usize,
        output_size: (u32, u32),
        fps: u32,
    ) -> Result<Self, String> {
        let runtime = Runtime::new().map_err(|e| format!("Media Foundation startup: {e}"))?;
        let mut stage = "D3D11 adapter";
        let result = (|| unsafe {
            let adapter = frame
                .device
                .cast::<IDXGIDevice>()?
                .GetAdapter()?
                .GetDesc()?;
            let expected = match selection {
                1 => 0x10de,
                2 => 0x8086,
                3 => 0x1002,
                _ => adapter.VendorId,
            };
            if selection == 4 || expected != adapter.VendorId {
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    "The selected encoder is on another adapter",
                ));
            }
            stage = "D3D11 video interfaces";
            let video_device: ID3D11VideoDevice = frame.device.cast()?;
            let video_context: ID3D11VideoContext = frame.context.cast()?;
            let mut texture_desc = D3D11_TEXTURE2D_DESC::default();
            frame.texture.GetDesc(&mut texture_desc);
            let input_size = (texture_desc.Width, texture_desc.Height);
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps,
                    Denominator: 1,
                },
                InputWidth: input_size.0,
                InputHeight: input_size.1,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps,
                    Denominator: 1,
                },
                OutputWidth: output_size.0,
                OutputHeight: output_size.1,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            stage = "D3D11 video processor enumerator";
            let enumerator = video_device.CreateVideoProcessorEnumerator(&desc)?;
            stage = "D3D11 video processor";
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let scale = (output_size.0 as f64 / input_size.0 as f64)
                .min(output_size.1 as f64 / input_size.1 as f64);
            let width = crate::settings::even((input_size.0 as f64 * scale).floor() as u32)
                .min(output_size.0);
            let height = crate::settings::even((input_size.1 as f64 * scale).floor() as u32)
                .min(output_size.1);
            let left = ((output_size.0 - width) / 2) as i32;
            let top = ((output_size.1 - height) / 2) as i32;
            let destination = windows::Win32::Foundation::RECT {
                left,
                top,
                right: left + width as i32,
                bottom: top + height as i32,
            };
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&destination));
            let background = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    YCbCr: D3D11_VIDEO_COLOR_YCbCrA {
                        Y: 0.0,
                        Cb: 0.5,
                        Cr: 0.5,
                        A: 1.0,
                    },
                },
            };
            video_context.VideoProcessorSetOutputBackgroundColor(&processor, true, &background);
            stage = "D3D11 color space";
            let colors: ID3D11VideoContext1 = video_context.cast()?;
            colors.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            colors.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            let mut input_view = None;
            stage = "D3D11 input view";
            video_device.CreateVideoProcessorInputView(
                &frame.texture,
                &enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut input_view),
            )?;
            let input_view = input_view.ok_or_else(|| {
                windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED)
            })?;
            let mut token = 0;
            let mut manager = None;
            stage = "DXGI device manager";
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| {
                windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED)
            })?;
            stage = "DXGI device registration";
            manager.ResetDevice(&frame.device, token)?;
            stage = "NV12 input type";
            let input_type = video_type(&MFVideoFormat_NV12, output_size, fps, None)?;
            stage = "H.264 output type";
            let output_type = video_type(&MFVideoFormat_H264, output_size, fps, Some(bitrate))?;
            stage = "Hardware encoder discovery";
            let hardware = activate_hardware(adapter.AdapterLuid)?;
            let name = attribute_text(&hardware.activation, &MFT_FRIENDLY_NAME_Attribute)?;
            stage = "Hardware encoder device manager";
            hardware
                .transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            stage = "Hardware encoder H.264 output";
            hardware.transform.SetOutputType(0, &output_type, 0)?;
            stage = "Hardware encoder NV12 input";
            hardware.transform.SetInputType(0, &input_type, 0)?;
            stage = "Hardware codec interface";
            let codec: ICodecAPI = hardware.transform.cast()?;
            stage = "H.264 GOP size";
            codec.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps))?;
            stage = "H.264 B-frame count";
            codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32))?;
            stage = "H.264 keyframe request";
            codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            let encoded_type = hardware.transform.GetOutputCurrentType(0)?;
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            stage = "MP4 output stream";
            let output = MFCreateFile(
                MF_ACCESSMODE_READWRITE,
                MF_OPENMODE_FAIL_IF_EXIST,
                MF_FILEFLAGS_NONE,
                PCWSTR(wide.as_ptr()),
            )?;
            let mut sink = Sink {
                writer: None,
                output,
            };
            stage = "Sink writer attributes";
            let attrs = attributes()?;
            attrs.SetGUID(
                &MF_TRANSCODE_CONTAINERTYPE,
                &MFTranscodeContainerType_FMPEG4,
            )?;
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            stage = "Sink writer creation";
            let writer = MFCreateSinkWriterFromURL(PCWSTR::null(), &sink.output, &attrs)?;
            sink.writer = Some(writer.clone());
            stage = "Sink writer H.264 stream";
            let stream = writer.AddStream(&encoded_type)?;
            stage = "Sink writer H.264 input";
            writer.SetInputMediaType(stream, &encoded_type, None)?;
            let mut raw = std::ptr::null_mut();
            stage = "GPU sample allocator";
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
            let allocator = IMFVideoSampleAllocatorEx::from_raw(raw);
            stage = "GPU allocator device manager";
            allocator.SetDirectXManager(&manager)?;
            let pool = attributes()?;
            pool.SetUINT32(
                &MF_SA_D3D11_BINDFLAGS,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            )?;
            stage = "GPU NV12 sample pool";
            allocator.InitializeSampleAllocatorEx(4, 8, &pool, &input_type)?;
            stage = "Hardware encoder start";
            writer.BeginWriting()?;
            hardware
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            hardware
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok::<_, windows::core::Error>(Self {
                sink,
                hardware: RefCell::new(hardware),
                codec,
                allocator,
                device: frame.device.clone(),
                video_device,
                video_context,
                enumerator,
                processor,
                input_views: RefCell::new(vec![(frame.texture.clone(), input_view)]),
                output_views: RefCell::new(Vec::new()),
                stream,
                input_size,
                output_size,
                fps,
                name,
                label: match adapter.VendorId {
                    0x10de => "GPU NVIDIA",
                    0x8086 => "GPU Intel",
                    0x1002 => "GPU AMD",
                    _ => "GPU H.264",
                },
                _runtime: runtime,
            })
        })();
        result.map_err(|e| format!("{stage}: {e}"))
    }

    pub fn allocate(&self) -> Result<IMFSample, String> {
        let start = Instant::now();
        loop {
            self.pump()?;
            match unsafe { self.allocator.AllocateSample() } {
                Ok(sample) => return Ok(sample),
                Err(error)
                    if error.code() == MF_E_SAMPLEALLOCATOR_EMPTY
                        && start.elapsed() < Duration::from_secs(8) =>
                {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(error) => return Err(format!("GPU sample allocation failed: {error}")),
            }
        }
    }

    pub fn convert(&self, sample: &IMFSample, frame: &GpuFrame) -> Result<(), String> {
        (|| unsafe {
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let texture = ID3D11Texture2D::from_raw(raw);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            if desc.Format != DXGI_FORMAT_NV12 || (desc.Width, desc.Height) != self.output_size {
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    "GPU sample has an unexpected format",
                ));
            }
            let view_desc = if desc.ArraySize > 1 {
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                            MipSlice: 0,
                            FirstArraySlice: buffer.GetSubresourceIndex()? / desc.MipLevels,
                            ArraySize: 1,
                        },
                    },
                }
            } else {
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                }
            };
            let subresource = buffer.GetSubresourceIndex()?;
            let mut views = self.output_views.borrow_mut();
            let output_view = if let Some((_, _, view)) = views
                .iter()
                .find(|(resource, index, _)| resource == &texture && *index == subresource)
            {
                view.clone()
            } else {
                let mut output_view = None;
                self.video_device.CreateVideoProcessorOutputView(
                    &texture,
                    &self.enumerator,
                    &view_desc,
                    Some(&mut output_view),
                )?;
                let output_view = output_view.ok_or_else(|| {
                    windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED)
                })?;
                if views.len() >= 8 {
                    views.clear();
                }
                views.push((texture.clone(), subresource, output_view.clone()));
                output_view
            };
            drop(views);
            let mut inputs = self.input_views.borrow_mut();
            let input_view = if let Some((_, view)) =
                inputs.iter().find(|(texture, _)| texture == &frame.texture)
            {
                view.clone()
            } else {
                let mut view = None;
                self.video_device.CreateVideoProcessorInputView(
                    &frame.texture,
                    &self.enumerator,
                    &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        ..Default::default()
                    },
                    Some(&mut view),
                )?;
                let view = view.ok_or_else(|| {
                    windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED)
                })?;
                inputs.push((frame.texture.clone(), view.clone()));
                view
            };
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input_view)),
                ..Default::default()
            };
            let result = self.video_context.VideoProcessorBlt(
                &self.processor,
                &output_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
            self.device.GetDeviceRemovedReason()?;
            Ok::<_, windows::core::Error>(())
        })()
        .map_err(|e| format!("D3D11 NV12 conversion: {e}"))
    }

    pub fn write(&self, sample: &IMFSample, index: u64) -> Result<(), String> {
        let start = Instant::now();
        loop {
            self.pump()?;
            if self.hardware.borrow().ready > 0 {
                break;
            }
            if start.elapsed() >= Duration::from_secs(8) {
                return Err("Hardware encoder input timed out".into());
            }
            thread::sleep(Duration::from_millis(1));
        }
        (|| unsafe {
            let at = (index as u128 * 10_000_000 / u128::from(self.fps)) as i64;
            let next = ((index as u128 + 1) * 10_000_000 / u128::from(self.fps)) as i64;
            sample.SetSampleTime(at)?;
            sample.SetSampleDuration(next - at)?;
            let mut hardware = self.hardware.borrow_mut();
            hardware.transform.ProcessInput(0, sample, 0)?;
            hardware.ready -= 1;
            Ok::<_, windows::core::Error>(())
        })()
        .map_err(|e| format!("Hardware sample submission: {e}"))?;
        self.pump()
    }

    pub fn force_keyframe(&self) -> Result<(), String> {
        unsafe {
            self.codec
                .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))
        }
        .map_err(|e| format!("H.264 keyframe request: {e}"))
    }

    pub fn encoded(&self) -> Result<u64, String> {
        self.pump()?;
        Ok(self.hardware.borrow().encoded)
    }

    fn pump(&self) -> Result<(), String> {
        self.hardware
            .borrow_mut()
            .pump(self.sink.writer.as_ref().unwrap(), self.stream)
            .map_err(|e| format!("Hardware encoder output: {e}"))
    }

    pub fn finish(&self) -> Result<u64, String> {
        unsafe {
            let hardware = self.hardware.borrow();
            hardware
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                .and_then(|_| {
                    hardware
                        .transform
                        .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                })
        }
        .map_err(|e| format!("Hardware encoder drain: {e}"))?;
        let start = Instant::now();
        loop {
            self.pump()?;
            if self.hardware.borrow().drained {
                break;
            }
            if start.elapsed() >= Duration::from_secs(8) {
                return Err("Hardware encoder drain timed out".into());
            }
            thread::sleep(Duration::from_millis(1));
        }
        unsafe { self.sink.writer.as_ref().unwrap().Finalize() }
            .map_err(|e| format!("Hardware encoder finalization: {e}"))?;
        Ok(self.hardware.borrow().encoded)
    }
}

struct Library(windows_sys::Win32::Foundation::HMODULE);

impl Library {
    fn open(path: &Path, flags: u32) -> Result<Self, String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle = unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                flags,
            )
        };
        if handle.is_null() {
            return Err(format!(
                "Could not load {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self(handle))
    }

    unsafe fn function<T: Copy>(&self, name: &CStr) -> Result<T, String> {
        let address = unsafe {
            windows_sys::Win32::System::LibraryLoader::GetProcAddress(self.0, name.as_ptr().cast())
        }
        .ok_or_else(|| format!("Missing GPU function: {}", name.to_string_lossy()))?;
        if std::mem::size_of::<T>() != std::mem::size_of_val(&address) {
            return Err("Invalid GPU function signature".into());
        }
        Ok(unsafe { std::mem::transmute_copy(&address) })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::FreeLibrary(self.0);
        }
    }
}

fn gpu_status(status: i32, operation: &str) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("{operation} failed ({status})"))
    }
}

struct Cuda {
    context: *mut c_void,
    allocate: unsafe extern "system" fn(*mut u64, usize) -> i32,
    free: unsafe extern "system" fn(u64) -> i32,
    upload: unsafe extern "system" fn(u64, *const c_void, usize) -> i32,
    download: unsafe extern "system" fn(*mut c_void, u64, usize) -> i32,
    destroy: unsafe extern "system" fn(*mut c_void) -> i32,
    _library: Library,
}

impl Cuda {
    fn new() -> Result<Self, String> {
        unsafe {
            let library = Library::open(Path::new("nvcuda.dll"), 0x800)?;
            let init: unsafe extern "system" fn(u32) -> i32 = library.function(c"cuInit")?;
            let device_get: unsafe extern "system" fn(*mut i32, i32) -> i32 =
                library.function(c"cuDeviceGet")?;
            let create: unsafe extern "system" fn(*mut *mut c_void, u32, i32) -> i32 =
                library.function(c"cuCtxCreate_v2")?;
            let mut value = Self {
                context: std::ptr::null_mut(),
                allocate: library.function(c"cuMemAlloc_v2")?,
                free: library.function(c"cuMemFree_v2")?,
                upload: library.function(c"cuMemcpyHtoD_v2")?,
                download: library.function(c"cuMemcpyDtoH_v2")?,
                destroy: library.function(c"cuCtxDestroy_v2")?,
                _library: library,
            };
            gpu_status(init(0), "CUDA initialization")?;
            let mut device = 0;
            gpu_status(device_get(&mut device, 0), "NVIDIA device selection")?;
            gpu_status(
                create(&mut value.context, 0, device),
                "CUDA context creation",
            )?;
            Ok(value)
        }
    }
}

impl Drop for Cuda {
    fn drop(&mut self) {
        if !self.context.is_null() {
            unsafe {
                (self.destroy)(self.context);
            }
        }
    }
}

#[repr(C)]
struct FrucParams {
    input: *mut c_void,
    input_time: i64,
    output: *mut c_void,
    output_time: i64,
}

pub struct Fruc {
    handle: *mut c_void,
    process: unsafe extern "system" fn(*mut c_void, *mut FrucParams) -> i32,
    delete: unsafe extern "system" fn(*mut c_void),
    buffers: Box<[u64; 3]>,
    length: usize,
    index: u64,
    _adapter: Library,
    _runtime: Library,
    cuda: Cuda,
}

impl Fruc {
    pub fn frame_bytes(&self) -> usize {
        self.length
    }

    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        if width == 0
            || height == 0
            || width % 2 != 0
            || height % 2 != 0
            || width > i32::MAX as u32
            || height > i32::MAX as u32
        {
            return Err("Nvidia Frame Generation requires even video dimensions".into());
        }
        let length = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(3))
            .map(|n| n / 2)
            .ok_or("Video dimensions are too large")?;
        let mut folders = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                folders.extend([
                    parent.join("tools/fruc"),
                    parent.join("fruc"),
                    parent.to_owned(),
                ]);
            }
        }
        folders.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/fruc"));
        let folder = folders
            .into_iter()
            .find(|p| {
                ["NvOFFRUC.dll", "NVEncNVOFFRUC.dll", "cudart64_110.dll"]
                    .iter()
                    .all(|name| p.join(name).is_file())
            })
            .ok_or("Nvidia Frame Generation libraries are missing from tools/fruc")?
            .canonicalize()
            .map_err(|e| e.to_string())?;
        unsafe {
            let cuda = Cuda::new()?;
            let runtime = Library::open(&folder.join("NvOFFRUC.dll"), 0x1100)?;
            let adapter = Library::open(&folder.join("NVEncNVOFFRUC.dll"), 0x1100)?;
            let create: unsafe extern "system" fn(*mut *mut c_void) -> i32 =
                adapter.function(c"NVEncNVOFFRUCCreate")?;
            let load: unsafe extern "system" fn(*mut c_void) -> i32 =
                adapter.function(c"NVEncNVOFFRUCLoad")?;
            let create_handle: unsafe extern "system" fn(*mut c_void, i32, i32, bool) -> i32 =
                adapter.function(c"NVEncNVOFFRUCCreateFURCHandle")?;
            let register: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
                *mut c_void,
            ) -> i32 = adapter.function(c"NVEncNVOFFRUCRegisterResource")?;
            let mut value = Self {
                handle: std::ptr::null_mut(),
                process: adapter.function(c"NVEncNVOFFRUCProc")?,
                delete: adapter.function(c"NVEncNVOFFRUCDelete")?,
                buffers: Box::new([0; 3]),
                length,
                index: 0,
                _adapter: adapter,
                _runtime: runtime,
                cuda,
            };
            gpu_status(create(&mut value.handle), "FRUC adapter creation")?;
            gpu_status(load(value.handle), "FRUC library loading")?;
            gpu_status(
                create_handle(value.handle, width as i32, height as i32, true),
                "FRUC initialization",
            )?;
            for buffer in value.buffers.iter_mut() {
                gpu_status(
                    (value.cuda.allocate)(buffer, length),
                    "GPU frame allocation",
                )?;
            }
            let [a, b, c] = &mut *value.buffers;
            gpu_status(
                register(
                    value.handle,
                    (a as *mut u64).cast(),
                    (b as *mut u64).cast(),
                    (c as *mut u64).cast(),
                ),
                "FRUC resource registration",
            )?;
            Ok(value)
        }
    }

    pub fn process(&mut self, input: &[u8], output: &mut [u8]) -> Result<bool, String> {
        if input.len() != self.length || output.len() != self.length {
            return Err("Unexpected Nvidia Frame Generation frame size".into());
        }
        let slot = (self.index % 2) as usize;
        let timestamp = self
            .index
            .checked_mul(2)
            .and_then(|n| i64::try_from(n).ok())
            .ok_or("Video is too long")?;
        unsafe {
            gpu_status(
                (self.cuda.upload)(self.buffers[slot], input.as_ptr().cast(), self.length),
                "GPU frame upload",
            )?;
            let mut params = FrucParams {
                input: (&mut self.buffers[slot] as *mut u64).cast(),
                input_time: timestamp,
                output: (&mut self.buffers[2] as *mut u64).cast(),
                output_time: timestamp.saturating_sub(1).max(0),
            };
            gpu_status(
                (self.process)(self.handle, &mut params),
                "Nvidia Frame Generation",
            )?;
            if self.index > 0 {
                gpu_status(
                    (self.cuda.download)(output.as_mut_ptr().cast(), self.buffers[2], self.length),
                    "Generated frame download",
                )?;
            }
        }
        self.index += 1;
        Ok(self.index > 1)
    }
}

impl Drop for Fruc {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                (self.delete)(self.handle);
            }
            for buffer in self.buffers.iter().copied().filter(|p| *p != 0) {
                (self.cuda.free)(buffer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_sample_returns_to_pool_only_after_last_consumer_releases_it() {
        let _runtime = Runtime::new().unwrap();
        let pool = Arc::new(Mutex::new(Vec::new()));
        let callback: IMFAsyncCallback = RecycleSample {
            pool: Arc::downgrade(&pool),
            size: 1024,
            alignment: 0,
        }
        .into();
        for _ in 0..3 {
            let sample: IMFSample = pool
                .lock()
                .unwrap()
                .pop()
                .map(|(_, _, sample)| sample)
                .unwrap_or_else(|| unsafe { MFCreateTrackedSample().unwrap().cast().unwrap() });
            let consumer = sample.clone();
            unsafe {
                sample
                    .cast::<IMFTrackedSample>()
                    .unwrap()
                    .SetAllocator(&callback, None)
                    .unwrap()
            };
            drop(sample);
            assert!(pool.lock().unwrap().is_empty());
            drop(consumer);
            let started = Instant::now();
            while pool.lock().unwrap().is_empty() {
                assert!(started.elapsed() < Duration::from_secs(3));
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(pool.lock().unwrap().len(), 1);
        }
    }
}
