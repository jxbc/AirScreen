use crate::{platform::Region, settings::Config};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
    window::Window,
};

pub(super) type Error = Box<dyn std::error::Error + Send + Sync>;

pub enum Target {
    Display(Monitor),
    Window(usize),
}

#[derive(Default)]
pub(super) struct Pixels {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) bytes: Vec<u8>,
    pub(super) closed: bool,
    pub(super) sequence: u64,
    pub(super) gpu_requested: bool,
    pub(super) gpu: Option<crate::gpu::GpuFrame>,
    pub(super) gpu_spare: Option<crate::gpu::GpuFrame>,
    pub(super) gpu_error: Option<String>,
    pub(super) ready: Arc<FrameReady>,
    pub(super) updated_at: Option<Instant>,
    pub(super) max_gap: Duration,
}

impl Pixels {
    pub(super) fn consume(&mut self, reader: &mut Pixels) {
        if reader.sequence != self.sequence {
            std::mem::swap(&mut reader.bytes, &mut self.bytes);
            if reader.gpu.is_none() {
                reader.gpu = self.gpu_spare.take();
            }
            std::mem::swap(&mut reader.gpu, &mut self.gpu);
            reader.width = self.width;
            reader.height = self.height;
            reader.sequence = self.sequence;
        }
        reader.closed = self.closed;
        reader.gpu_requested = self.gpu_requested;
    }

    fn published(&mut self, width: u32, height: u32) {
        let now = Instant::now();
        if let Some(previous) = self.updated_at.replace(now) {
            self.max_gap = self.max_gap.max(now.saturating_duration_since(previous));
        }
        self.width = width;
        self.height = height;
        self.sequence += 1;
        self.ready.notify();
    }

    pub(super) fn begin_measurement(&mut self) -> u64 {
        self.updated_at = Some(Instant::now());
        self.max_gap = Duration::ZERO;
        self.sequence
    }
}

pub(super) struct Capture {
    pixels: Arc<Mutex<Pixels>>,
    buffer: Vec<u8>,
    gpu_buffer: Option<crate::gpu::GpuFrame>,
}

pub(super) enum RunningCapture {
    Standard(CaptureControl<Capture, Error>),
    Gpu(crate::gpu::CaptureSession),
}

pub(super) struct FrameReady {
    handle: usize,
}

impl Default for FrameReady {
    fn default() -> Self {
        Self {
            handle: unsafe {
                windows_sys::Win32::System::Threading::CreateEventW(
                    std::ptr::null(),
                    0,
                    0,
                    std::ptr::null(),
                )
            } as usize,
        }
    }
}

impl FrameReady {
    fn notify(&self) {
        if self.handle != 0 {
            unsafe {
                windows_sys::Win32::System::Threading::SetEvent(self.handle as _);
            }
        }
    }

    pub(super) fn reset(&self) {
        if self.handle != 0 {
            unsafe {
                windows_sys::Win32::System::Threading::ResetEvent(self.handle as _);
            }
        }
    }
}

impl Drop for FrameReady {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle as _);
            }
        }
    }
}

impl RunningCapture {
    pub(super) fn is_finished(&self) -> bool {
        match self {
            Self::Standard(capture) => capture.is_finished(),
            Self::Gpu(capture) => capture.is_finished(),
        }
    }

    pub(super) fn error(&self) -> Option<String> {
        match self {
            Self::Standard(_) => None,
            Self::Gpu(capture) => capture.error(),
        }
    }

    pub(super) fn adapter_name(&self) -> Option<&str> {
        match self {
            Self::Standard(_) => None,
            Self::Gpu(capture) => Some(&capture.adapter_name),
        }
    }

    pub(super) fn stop(self) -> Result<(), String> {
        match self {
            Self::Standard(capture) => capture.stop().map_err(|e| e.to_string()),
            Self::Gpu(_) => Ok(()),
        }
    }
}

pub(super) struct FramePacer {
    pub(super) timer: windows_sys::Win32::Foundation::HANDLE,
}

impl FramePacer {
    pub(super) fn new() -> Self {
        use windows_sys::Win32::System::Threading::*;
        let timer = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        Self { timer }
    }

    pub(super) fn wait(&self, elapsed: Duration, sent: u64, fps: u32) {
        let due = Duration::from_nanos(
            (u128::from(sent) * 1_000_000_000 / u128::from(fps)).min(u128::from(u64::MAX)) as u64,
        );
        let wait = due
            .saturating_sub(elapsed)
            .min(Duration::from_millis(5))
            .max(Duration::from_micros(50));
        if !self.timer.is_null() {
            let ticks = -((wait.as_nanos() / 100).max(1) as i64);
            unsafe {
                use windows_sys::Win32::System::Threading::*;
                if SetWaitableTimer(self.timer, &ticks, 0, None, std::ptr::null(), 0) != 0
                    && WaitForSingleObject(self.timer, 100) == 0
                {
                    return;
                }
            }
        }
        thread::sleep(wait.min(Duration::from_millis(1)));
    }

    pub(super) fn wait_ready(&self, ready: &FrameReady, wait: Duration) {
        if !self.timer.is_null() {
            let ticks = -((wait.as_nanos() / 100).max(1) as i64);
            unsafe {
                use windows_sys::Win32::System::Threading::*;
                if SetWaitableTimer(self.timer, &ticks, 0, None, std::ptr::null(), 0) != 0 {
                    if ready.handle != 0 {
                        let handles = [ready.handle as _, self.timer];
                        if WaitForMultipleObjects(2, handles.as_ptr(), 0, 100) <= 1 {
                            return;
                        }
                    } else if WaitForSingleObject(self.timer, 100) == 0 {
                        return;
                    }
                }
            }
        }
        if ready.handle != 0 {
            unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(ready.handle as _, 1);
            }
        }
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        if !self.timer.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.timer);
            }
        }
    }
}

impl GraphicsCaptureApiHandler for Capture {
    type Flags = Arc<Mutex<Pixels>>;
    type Error = Error;
    fn new(ctx: Context<Self::Flags>) -> Result<Self, Error> {
        Ok(Self {
            pixels: ctx.flags,
            buffer: Vec::new(),
            gpu_buffer: None,
        })
    }
    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _: InternalCaptureControl,
    ) -> Result<(), Error> {
        let width = frame.width();
        let height = frame.height();
        {
            let mut pixels = self.pixels.lock().unwrap();
            if pixels.gpu_requested {
                if let Some(gpu) = &self.gpu_buffer {
                    drop(pixels);
                    gpu.update(frame);
                    let mut pixels = self.pixels.lock().unwrap();
                    std::mem::swap(&mut pixels.gpu, &mut self.gpu_buffer);
                    pixels.published(width, height);
                    return Ok(());
                } else {
                    match crate::gpu::GpuFrame::new(frame) {
                        Ok(gpu) => {
                            pixels.gpu_spare = Some(crate::gpu::GpuFrame::new(frame)?);
                            self.gpu_buffer = Some(crate::gpu::GpuFrame::new(frame)?);
                            pixels.gpu = Some(gpu);
                            pixels.published(width, height);
                            return Ok(());
                        }
                        Err(error) => {
                            pixels.gpu_error = Some(error);
                            pixels.gpu_requested = false;
                        }
                    }
                }
            }
        }
        let mut buffer = frame.buffer()?;
        let stride = buffer.row_pitch() as usize;
        let row = width as usize * 4;
        let rows = height as usize;
        self.buffer.resize(row * rows, 0);
        let source = buffer.as_raw_buffer();
        for y in 0..rows {
            self.buffer[y * row..(y + 1) * row]
                .copy_from_slice(&source[y * stride..y * stride + row]);
        }
        drop(buffer);
        let mut pixels = self.pixels.lock().unwrap();
        std::mem::swap(&mut pixels.bytes, &mut self.buffer);
        pixels.published(width, height);
        Ok(())
    }
    fn on_closed(&mut self) -> Result<(), Error> {
        let mut pixels = self.pixels.lock().unwrap();
        pixels.closed = true;
        pixels.ready.notify();
        Ok(())
    }
}

impl RunningCapture {
    pub(super) fn start(
        config: &Config,
        target: Target,
        pixels: &Arc<Mutex<Pixels>>,
        gpu_eligible: bool,
        stop: &AtomicBool,
    ) -> Result<Self, String> {
        let interval =
            if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
                MinimumUpdateIntervalSettings::Custom(Duration::ZERO)
            } else {
                MinimumUpdateIntervalSettings::Default
            };
        let make_settings = |item| {
            Settings::new(
                item,
                if config.cursor {
                    CursorCaptureSettings::WithCursor
                } else {
                    CursorCaptureSettings::WithoutCursor
                },
                if config.source == 0 {
                    DrawBorderSettings::WithoutBorder
                } else {
                    DrawBorderSettings::Default
                },
                SecondaryWindowSettings::Default,
                interval,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                pixels.clone(),
            )
        };
        match target {
            Target::Display(monitor) if gpu_eligible => {
                let mut handler = Capture {
                    pixels: pixels.clone(),
                    buffer: Vec::new(),
                    gpu_buffer: None,
                };
                let closed_pixels = pixels.clone();
                let internal_stop = Arc::new(AtomicBool::new(false));
                match crate::gpu::CaptureSession::new(
                    monitor,
                    config.encoder,
                    config.cursor,
                    stop,
                    move |frame| {
                        handler
                            .on_frame_arrived(
                                frame,
                                InternalCaptureControl::new(internal_stop.clone()),
                            )
                            .map_err(|e| e.to_string())
                    },
                    move || {
                        let mut p = closed_pixels.lock().unwrap();
                        p.closed = true;
                        p.ready.notify();
                    },
                ) {
                    Ok(capture) => Ok(RunningCapture::Gpu(capture)),
                    Err(error) => {
                        if stop.load(Ordering::Relaxed) {
                            return Err("Recording cancelled".into());
                        }
                        {
                            let mut p = pixels.lock().unwrap();
                            p.gpu_requested = false;
                            p.gpu = None;
                            p.bytes.clear();
                            p.gpu_spare = None;
                            p.closed = false;
                            p.gpu_error = Some(format!("GPU capture: {error}\nUsing BGRA capture"));
                        }
                        Capture::start_free_threaded(make_settings(monitor))
                            .map(RunningCapture::Standard)
                    }
                }
            }
            Target::Display(monitor) => {
                Capture::start_free_threaded(make_settings(monitor)).map(RunningCapture::Standard)
            }
            Target::Window(handle) => {
                let window = Window::from_raw_hwnd(handle as _);
                Capture::start_free_threaded(Settings::new(
                    window,
                    if config.cursor {
                        CursorCaptureSettings::WithCursor
                    } else {
                        CursorCaptureSettings::WithoutCursor
                    },
                    DrawBorderSettings::Default,
                    SecondaryWindowSettings::Default,
                    interval,
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    pixels.clone(),
                ))
                .map(RunningCapture::Standard)
            }
        }
        .map_err(|e| format!("Could not start capture: {e}"))
    }
}

pub(super) fn gpu_eligible(
    config: &Config,
    target: &Target,
    region: Option<&Mutex<Region>>,
    display: Region,
) -> bool {
    config.gpu_capture
        && !config.frame_generation_optimized()
        && matches!(target, Target::Display(_))
        && config.source == 0
        && region.is_none()
        && display.width >= 2
        && display.height >= 2
        && matches!(config.format, 0 | 3)
        && config.encoder != 4
}

pub(super) fn copy_frame(source: &Pixels, x: u32, y: u32, size: (u32, u32), output: &mut [u8]) {
    let width = size.0.min(source.width.saturating_sub(x)) as usize;
    let height = size.1.min(source.height.saturating_sub(y)) as usize;
    if width != size.0 as usize || height != size.1 as usize {
        output.fill(0);
    }
    if width == 0 || height == 0 {
        return;
    }
    if x == 0 && size.0 == source.width {
        let first = y as usize * source.width as usize * 4;
        let count = width * height * 4;
        output[..count].copy_from_slice(&source.bytes[first..first + count]);
        return;
    }
    for row in 0..height {
        let first = ((row + y as usize) * source.width as usize + x as usize) * 4;
        let dest = row * size.0 as usize * 4;
        output[dest..dest + width * 4].copy_from_slice(&source.bytes[first..first + width * 4]);
    }
}
