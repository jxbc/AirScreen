use crate::{
    audio::AudioShared,
    platform::Region,
    settings::{Config, ENCODERS, FPS},
};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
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

type Error = Box<dyn std::error::Error + Send + Sync>;
pub use crate::settings::Clip;
const AUDIO_FILTER: &str = "alimiter=limit=0.97:level=false:latency=true,apad";
const WARMUP_FRAMES: u64 = 32;

pub enum Target {
    Display(Monitor),
    Window(usize),
}

#[derive(Default)]
struct Pixels {
    width: u32,
    height: u32,
    bytes: Vec<u8>,
    closed: bool,
    sequence: u64,
    gpu_requested: bool,
    gpu: Option<crate::gpu::GpuFrame>,
    gpu_error: Option<String>,
    ready: Arc<FrameReady>,
    updated_at: Option<Instant>,
    max_gap: Duration,
}

impl Pixels {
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

    fn begin_measurement(&mut self) -> u64 {
        self.updated_at = Some(Instant::now());
        self.max_gap = Duration::ZERO;
        self.sequence
    }
}

struct Capture {
    pixels: Arc<Mutex<Pixels>>,
    buffer: Vec<u8>,
}

enum RunningCapture {
    Standard(CaptureControl<Capture, Error>),
    Gpu(crate::gpu::CaptureSession),
}

struct FrameReady {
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

    fn reset(&self) {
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
    fn is_finished(&self) -> bool {
        match self {
            Self::Standard(capture) => capture.is_finished(),
            Self::Gpu(capture) => capture.is_finished(),
        }
    }

    fn error(&self) -> Option<String> {
        match self {
            Self::Standard(_) => None,
            Self::Gpu(capture) => capture.error(),
        }
    }

    fn adapter_name(&self) -> Option<&str> {
        match self {
            Self::Standard(_) => None,
            Self::Gpu(capture) => Some(&capture.adapter_name),
        }
    }

    fn stop(self) -> Result<(), String> {
        match self {
            Self::Standard(capture) => capture.stop().map_err(|e| e.to_string()),
            Self::Gpu(_) => Ok(()),
        }
    }
}

struct FramePacer {
    timer: windows_sys::Win32::Foundation::HANDLE,
}

impl FramePacer {
    fn new() -> Self {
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

    fn wait(&self, elapsed: Duration, sent: u64, fps: u32) {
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

    fn wait_ready(&self, ready: &FrameReady, wait: Duration) {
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
                if width != 1920 || height != 1080 {
                    pixels.gpu_error = Some("GPU capture requires a 1920 × 1080 display".into());
                    pixels.gpu_requested = false;
                } else if let Some(gpu) = &pixels.gpu {
                    gpu.update(frame);
                    pixels.published(width, height);
                    return Ok(());
                } else {
                    match crate::gpu::GpuFrame::new(frame) {
                        Ok(gpu) => {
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

pub enum Event {
    Started,
    Cancelled,
    Finished(PathBuf),
    Recovered(PathBuf, bool),
    Encoder(String, String),
    Progress(&'static str, Option<f32>),
    Original(Clip, bool),
    Smoothed(PathBuf),
    Failed(String),
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RecordingInfo {
    app: String,
    version: u32,
    format: usize,
    sample_rate: u32,
    audio_bitrate: u32,
    #[serde(default)]
    video_start_ms: u64,
    #[serde(default)]
    fps: u32,
    #[serde(default)]
    gpu_video: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EncoderOwner {
    pid: u32,
    created: u64,
    #[serde(default)]
    native: bool,
}

fn process_created(handle: windows_sys::Win32::Foundation::HANDLE) -> Result<u64, String> {
    let mut created = windows_sys::Win32::Foundation::FILETIME::default();
    let mut exit = windows_sys::Win32::Foundation::FILETIME::default();
    let mut kernel = windows_sys::Win32::Foundation::FILETIME::default();
    let mut user = windows_sys::Win32::Foundation::FILETIME::default();
    if unsafe {
        windows_sys::Win32::System::Threading::GetProcessTimes(
            handle,
            &mut created,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err("Could not determine encoder ownership".into());
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn encoder_active(work: &Path) -> Result<bool, String> {
    let path = work.join("encoder.json");
    if !regular(&path, false) || std::fs::metadata(&path).map_err(|e| e.to_string())?.len() > 4096 {
        return Err("Encoder ownership is unknown".into());
    }
    let owner: EncoderOwner =
        serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?)
            .map_err(|_| "Encoder ownership is unknown")?;
    if owner.native {
        return Ok(false);
    }
    unsafe {
        use windows_sys::Win32::System::Threading::*;
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            owner.pid,
        );
        if handle.is_null() {
            return if windows_sys::Win32::Foundation::GetLastError() == 87 {
                Ok(false)
            } else {
                Err("Encoder ownership is unknown".into())
            };
        }
        let created = process_created(handle);
        let wait = WaitForSingleObject(handle, 0);
        windows_sys::Win32::Foundation::CloseHandle(handle);
        let same = created? == owner.created;
        match wait {
            0 => Ok(false),
            258 => Ok(same),
            _ => Err("Encoder ownership is unknown".into()),
        }
    }
}

fn spawn_encoder(cmd: &mut Command, work: &Path) -> Result<Child, String> {
    let path = work.join("encoder.json");
    let mut metadata = File::create(&path).map_err(|e| e.to_string())?;
    metadata.sync_all().map_err(|e| e.to_string())?;
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let result = (|| {
        let owner = EncoderOwner {
            pid: child.id(),
            created: process_created(child.as_raw_handle())?,
            native: false,
        };
        serde_json::to_writer(&mut metadata, &owner).map_err(|e| e.to_string())?;
        metadata.sync_all().map_err(|e| e.to_string())
    })();
    if let Err(error) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child)
}

impl RecordingInfo {
    fn new(config: &Config) -> Self {
        Self {
            app: "AirScreen".into(),
            version: 1,
            format: config.format,
            sample_rate: if config.sample_rate == 0 && config.format != 1 {
                44100
            } else {
                48000
            },
            audio_bitrate: [96, 128, 192, 256, 320][config.audio_bitrate],
            video_start_ms: 0,
            fps: 0,
            gpu_video: false,
        }
    }

    fn extension(&self) -> &str {
        ["mp4", "webm", "avi", "mkv"][self.format]
    }

    fn video_path(&self, work: &Path) -> PathBuf {
        work.join(if self.gpu_video {
            "video.mp4"
        } else {
            "video.mkv"
        })
    }
}

fn regular(path: &Path, directory: bool) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        m.file_attributes() & 0x400 == 0 && if directory { m.is_dir() } else { m.is_file() }
    })
}

fn session_lock(work: &Path, create: bool) -> Result<File, String> {
    let path = work.join("session.lock");
    if !create && !regular(&path, false) {
        return Err("Session ownership is unknown".into());
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(create)
        .share_mode(0)
        .open(path)
        .map_err(|_| "This recording is in use by another AirScreen instance".into())
}

fn claim(work: &Path) -> Result<(File, RecordingInfo), String> {
    let name = work.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !regular(work, true)
        || !name.starts_with(".AirScreen_")
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        return Err("Not an AirScreen session".into());
    }
    let lock = session_lock(work, false)?;
    let metadata = work.join("session.json");
    if !regular(&metadata, false)
        || std::fs::metadata(&metadata)
            .map_err(|e| e.to_string())?
            .len()
            > 4096
    {
        return Err("Session metadata is missing or invalid".into());
    }
    let info: RecordingInfo =
        serde_json::from_slice(&std::fs::read(metadata).map_err(|e| e.to_string())?)
            .map_err(|_| "Session metadata is invalid")?;
    if info.app != "AirScreen"
        || info.version != 1
        || info.format > 3
        || ![44100, 48000].contains(&info.sample_rate)
        || ![96, 128, 192, 256, 320].contains(&info.audio_bitrate)
        || info.video_start_ms > 3000
        || (info.fps != 0 && !FPS.contains(&info.fps))
    {
        return Err("Unsupported session metadata".into());
    }
    if encoder_active(work)? {
        return Err("The recording encoder is still running".into());
    }
    let mut artifacts: Vec<PathBuf> = [
        "video.mkv",
        "video.mp4",
        "audio.pcm",
        "encoder.log",
        "finished.mp4",
        "finished.webm",
        "finished.avi",
        "finished.mkv",
    ]
    .into_iter()
    .map(|name| work.join(name))
    .collect();
    for entry in std::fs::read_dir(work).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_name().to_string_lossy().starts_with("recovery-") {
            artifacts.push(entry.path());
        }
    }
    for path in artifacts {
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
            Ok(_) if !regular(&path, false) => return Err("Unsafe session file".into()),
            _ => {}
        }
        let _file = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .map_err(|_| "The recording is still in use")?;
    }
    Ok((lock, info))
}

pub fn recoverable(output: &Path) -> Vec<PathBuf> {
    let mut sessions = Vec::new();
    if let Ok(entries) = std::fs::read_dir(output) {
        for entry in entries.flatten() {
            let path = entry.path();
            if claim(&path).is_ok() {
                sessions.push(path);
            }
        }
    }
    sessions.sort();
    sessions
}

fn mux_tracks(
    encoder: &Path,
    work: &Path,
    info: &RecordingInfo,
    duration: Option<f64>,
    audio: bool,
    events: Option<&mpsc::Sender<Event>>,
) -> Result<PathBuf, String> {
    let partial = if duration.is_some() {
        work.join(format!("finished.{}", info.extension()))
    } else {
        let path = work.join(format!(
            "recovery-{}-{}.{}",
            std::process::id(),
            chrono::Utc::now()
                .timestamp_nanos_opt()
                .ok_or("Invalid clock")?,
            info.extension()
        ));
        drop(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|e| e.to_string())?,
        );
        path
    };
    let mut mux = command(encoder);
    if info.video_start_ms > 0 {
        mux.args([
            "-ss",
            &format!("{:.3}", info.video_start_ms as f64 / 1000.0),
        ]);
    }
    mux.arg("-i").arg(info.video_path(work));
    if audio {
        mux.args([
            "-f",
            "f32le",
            "-ar",
            &info.sample_rate.to_string(),
            "-ac",
            "2",
            "-i",
        ])
        .arg(work.join("audio.pcm"));
    }
    mux.args(["-map", "0:v:0", "-c:v", "copy"]);
    if info.fps > 0 && info.format == 0 {
        let timescale = info.fps * 1000;
        mux.args([
            "-bsf:v",
            &format!(
                "setts=time_base=1/{timescale}:prescale=1:pts=N*1000:dts=N*1000:duration=1000"
            ),
            "-video_track_timescale",
            &timescale.to_string(),
        ]);
    }
    if audio {
        mux.args([
            "-map",
            "1:a:0",
            "-c:a",
            if info.format == 1 {
                "libopus"
            } else if info.format == 2 {
                "libmp3lame"
            } else {
                "aac"
            },
            "-b:a",
            &format!("{}k", info.audio_bitrate),
            "-ar",
            &info.sample_rate.to_string(),
            "-af",
            AUDIO_FILTER,
        ]);
    } else {
        mux.arg("-an");
    }
    if let Some(duration) = duration {
        mux.args(["-t", &format!("{duration:.6}")]);
    } else if audio {
        mux.arg("-shortest");
    }
    if info.format == 0 {
        mux.args(["-movflags", "+faststart"]);
    }
    let total = duration
        .filter(|_| info.fps > 0)
        .map(|seconds| (seconds * f64::from(info.fps)).round() as u64);
    let stage = if duration.is_some() {
        "Saving"
    } else {
        "Recovering"
    };
    run_progress(
        mux.arg(&partial),
        Some(work),
        None,
        events.map(|tx| (tx, stage, total)),
        None,
    )
    .map_err(|error| format!("Could not assemble recording: {error}"))?;
    Ok(partial)
}

fn validate_video(encoder: &Path, path: &Path, audio: bool) -> Result<u64, String> {
    validate_video_with_cancel(encoder, path, audio, None)
}

fn validate_video_with_cancel(
    encoder: &Path,
    path: &Path,
    audio: bool,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<u64, String> {
    let mut cmd = command(encoder);
    cmd.args(["-xerror", "-i"])
        .arg(path)
        .args(["-map", "0:v:0"]);
    if audio {
        cmd.args(["-map", "0:a"]);
    } else {
        cmd.args(["-map", "0:a?"]);
    }
    let frames = run_progress(cmd.args(["-f", "null", "-"]), None, cancel, None, None)?;
    if frames == 0 {
        return Err("The video is empty or cannot be decoded".into());
    }
    Ok(frames)
}

fn usable_audio(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.len() >= 8 && m.len() % 8 == 0)
    {
        return false;
    }
    let mut buffer = [0u8; 32768];
    loop {
        let Ok(count) = file.read(&mut buffer) else {
            return false;
        };
        if count == 0 {
            return true;
        }
        if count % 4 != 0
            || buffer[..count]
                .chunks_exact(4)
                .any(|v| !f32::from_le_bytes(v.try_into().unwrap()).is_finite())
        {
            return false;
        }
    }
}

fn publish(work: &Path, partial: &Path, extension: &str) -> Result<PathBuf, String> {
    let stem = work
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("Invalid session name")?
        .trim_start_matches('.');
    publish_file(
        work.parent().ok_or("Missing save folder")?,
        stem,
        partial,
        extension,
    )
}

fn publish_file(
    folder: &Path,
    stem: &str,
    partial: &Path,
    extension: &str,
) -> Result<PathBuf, String> {
    for index in 0..10000 {
        let suffix = if index == 0 {
            String::new()
        } else {
            format!("_{index}")
        };
        let output = folder.join(format!("{stem}{suffix}.{extension}"));
        let moved = unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(
                crate::platform::wide(&partial.to_string_lossy()).as_ptr(),
                crate::platform::wide(&output.to_string_lossy()).as_ptr(),
                0,
            )
        };
        match if moved != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        } {
            Ok(()) => return Ok(output),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Could not publish recording: {e}")),
        }
    }
    Err("Could not find an unused file name".into())
}

fn cleanup(work: &Path, partial: &Path, lock: File) {
    let _ = std::fs::remove_file(work.join("session.json"));
    for name in [
        "video.mkv",
        "video.mp4",
        "audio.pcm",
        "encoder.log",
        "encoder.json",
    ] {
        let _ = std::fs::remove_file(work.join(name));
    }
    let _ = std::fs::remove_file(partial);
    if let Ok(entries) = std::fs::read_dir(work) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (name.starts_with("recovery-")
                || [
                    "finished.mp4",
                    "finished.mkv",
                    "finished.avi",
                    "finished.webm",
                ]
                .contains(&name.as_ref()))
                && regular(&entry.path(), false)
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    drop(lock);
    let _ = std::fs::remove_file(work.join("session.lock"));
    let _ = std::fs::remove_dir(work);
}

fn recover(
    work: &Path,
    encoder: &Path,
    lock: File,
    info: RecordingInfo,
    events: Option<&mpsc::Sender<Event>>,
) -> Result<(PathBuf, bool), String> {
    let audio = usable_audio(&work.join("audio.pcm"));
    let attempt = |audio| {
        let partial = mux_tracks(encoder, work, &info, None, audio, events)?;
        let frames = validate_video(encoder, &partial, audio)?;
        Ok::<_, String>((partial, frames))
    };
    let ((partial, frames), silent) = match attempt(audio) {
        Ok(result) => (result, !audio),
        Err(_) if audio => (attempt(false)?, true),
        Err(error) => return Err(error),
    };
    let output = publish(work, &partial, info.extension())?;
    cleanup(work, &partial, lock);
    if let Some(events) = events.filter(|_| info.fps > 0) {
        let _ = events.send(Event::Original(
            Clip {
                path: output.clone(),
                fps: info.fps,
                frames,
            },
            false,
        ));
    }
    Ok((output, silent))
}

pub struct Session {
    pub stop: Arc<AtomicBool>,
    pub events: mpsc::Receiver<Event>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Session {
    pub fn smooth(clip: Clip, method: usize) -> Result<Self, String> {
        let encoder = find_encoder().ok_or("FFmpeg not found")?;
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let (tx, events) = mpsc::channel();
        let worker = thread::spawn(move || {
            let event = match smooth_clip(&encoder, &clip, method, cancel.clone(), &tx) {
                Ok(path) => Event::Smoothed(path),
                Err(_) if cancel.load(Ordering::Relaxed) => Event::Cancelled,
                Err(error) => Event::Failed(format!("{error}. Original: {}", clip.path.display())),
            };
            let _ = tx.send(event);
        });
        Ok(Self {
            stop,
            events,
            worker: Some(worker),
        })
    }

    pub fn recover(work: PathBuf) -> Result<Self, String> {
        let encoder = find_encoder().ok_or("FFmpeg not found")?;
        let (lock, info) = claim(&work)?;
        let (tx, events) = mpsc::channel();
        let worker = thread::spawn(move || {
            let event = match recover(&work, &encoder, lock, info, Some(&tx)) {
                Ok((path, silent)) => Event::Recovered(path, silent),
                Err(error) => {
                    Event::Failed(format!("{error}. Original tracks: {}", work.display()))
                }
            };
            let _ = tx.send(event);
        });
        Ok(Self {
            stop: Arc::new(AtomicBool::new(false)),
            events,
            worker: Some(worker),
        })
    }

    pub fn start(
        config: Config,
        target: Target,
        region: Option<Arc<Mutex<Region>>>,
        display: Region,
        audio: Arc<AudioShared>,
    ) -> Result<Self, String> {
        let encoder = find_encoder().ok_or("FFmpeg not found. Run setup-encoder.ps1 first.")?;
        std::fs::create_dir_all(&config.output)
            .map_err(|e| format!("Could not open save folder: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (tx, events) = mpsc::channel();
        let worker = thread::spawn(move || {
            if let Err(error) = record(config, target, region, display, audio, flag, &encoder, &tx)
            {
                let _ = tx.send(Event::Failed(error));
            }
        });
        Ok(Self {
            stop,
            events,
            worker: Some(worker),
        })
    }

    pub fn completed(&self) -> bool {
        self.worker.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn find_encoder() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("AIRSCREEN_FFMPEG") {
        candidates.push(PathBuf::from(path));
    }
    if let Ok(exe) = std::env::current_exe() {
        let parent = exe.parent().unwrap();
        candidates.push(parent.join("ffmpeg.exe"));
        candidates.push(parent.join("tools/ffmpeg.exe"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/ffmpeg.exe"));
    if let Some(paths) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&paths).map(|p| p.join("ffmpeg.exe")));
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn command(encoder: &Path) -> Command {
    let mut command = Command::new(encoder);
    command.creation_flags(0x08000000);
    command.args(["-hide_banner", "-loglevel", "error", "-y"]);
    command
}

fn run_progress(
    cmd: &mut Command,
    work: Option<&Path>,
    cancel: Option<Arc<AtomicBool>>,
    progress: Option<(&mpsc::Sender<Event>, &'static str, Option<u64>)>,
    input: Option<FrucInput>,
) -> Result<u64, String> {
    let report = progress.map(|(events, stage, total)| (events.clone(), stage, total));
    if let Some((events, stage, total)) = &report {
        let _ = events.send(Event::Progress(*stage, total.map(|_| 0.0)));
    }
    let mut input = input;
    let mut decoder = input
        .as_mut()
        .map(|input| {
            input
                .decoder
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map(Decoder)
                .map_err(|e| e.to_string())
        })
        .transpose()?;
    cmd.args(["-stats_period", "0.2", "-progress", "pipe:1"])
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = if let Some(work) = work {
        spawn_encoder(cmd, work)?
    } else {
        cmd.spawn().map_err(|e| e.to_string())?
    };
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut feeder = input.map(|input| {
        let decoded = decoder.as_mut().unwrap().0.stdout.take().unwrap();
        let encoded = child.stdin.take().unwrap();
        let flag = cancel.clone().unwrap_or_default();
        thread::spawn(move || write_fruc(decoded, encoded, input.size, input.frames, flag))
    });
    let decoder_errors = decoder.as_mut().map(|decoder| {
        let stderr = decoder.0.stderr.take().unwrap();
        thread::spawn(move || {
            let mut text = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut text);
            text
        })
    });
    let reader = thread::spawn(move || {
        let mut frames = 0;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(frame) = line
                .strip_prefix("frame=")
                .and_then(|n| n.trim().parse::<u64>().ok())
            {
                frames = frame;
                if let Some((events, stage, total)) = &report {
                    let percent = total
                        .filter(|n| *n > 0)
                        .map(|n| (frame as f64 * 100.0 / n as f64).clamp(0.0, 99.0) as f32);
                    let _ = events.send(Event::Progress(*stage, percent));
                }
            }
        }
        frames
    });
    let errors = thread::spawn(move || {
        let mut text = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut text);
        text
    });
    let outcome = loop {
        if cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            let _ = child.kill();
            if let Some(decoder) = &mut decoder {
                let _ = decoder.0.kill();
            }
            let _ = child.wait();
            break Err("Processing cancelled".to_string());
        }
        if feeder.as_ref().is_some_and(|worker| worker.is_finished()) {
            let result = feeder
                .take()
                .unwrap()
                .join()
                .map_err(|_| "Frame generation stopped".to_string())
                .and_then(|r| r);
            if let Err(error) = result {
                let _ = child.kill();
                if let Some(decoder) = &mut decoder {
                    let _ = decoder.0.kill();
                }
                let _ = child.wait();
                break Err(error);
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                let _ = child.kill();
                if let Some(decoder) = &mut decoder {
                    let _ = decoder.0.kill();
                }
                let _ = child.wait();
                break Err(error.to_string());
            }
        }
    };
    if !outcome.as_ref().is_ok_and(|status| status.success()) {
        if let Some(decoder) = &mut decoder {
            let _ = decoder.0.kill();
        }
    }
    let fed = feeder
        .map(|worker| {
            worker
                .join()
                .map_err(|_| "Frame generation stopped".to_string())
                .and_then(|r| r)
        })
        .transpose();
    let decoded = decoder.as_mut().map(|decoder| decoder.0.wait()).transpose();
    let decoder_error = decoder_errors
        .map(|reader| reader.join().unwrap_or_default())
        .unwrap_or_default();
    let frames = reader.join().map_err(|_| "Progress reader stopped")?;
    let error = errors.join().map_err(|_| "Error reader stopped")?;
    let outcome = outcome?;
    fed?;
    if decoded
        .map_err(|e| e.to_string())?
        .is_some_and(|status| !status.success())
    {
        return Err(if decoder_error.trim().is_empty() {
            "Could not decode the original video".into()
        } else {
            decoder_error.trim().to_owned()
        });
    }
    if !outcome.success() {
        return Err(if error.trim().is_empty() {
            "FFmpeg could not finish processing".into()
        } else {
            error.trim().to_owned()
        });
    }
    Ok(frames)
}

struct FrucInput {
    decoder: Command,
    size: (u32, u32),
    frames: u64,
}

struct Decoder(Child);

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn write_fruc(
    mut decoded: impl Read,
    mut encoded: impl Write,
    size: (u32, u32),
    frames: u64,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut fruc = crate::gpu::Fruc::new(size.0, size.1)?;
    let mut original = vec![0; fruc.frame_bytes()];
    let mut generated = vec![0; original.len()];
    for _ in 0..frames {
        if cancel.load(Ordering::Relaxed) {
            return Err("Processing cancelled".into());
        }
        decoded
            .read_exact(&mut original)
            .map_err(|e| format!("Could not read the original video frame: {e}"))?;
        if fruc.process(&original, &mut generated)? {
            encoded.write_all(&generated).map_err(|e| e.to_string())?;
        }
        encoded.write_all(&original).map_err(|e| e.to_string())?;
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Processing cancelled".into());
    }
    if frames > 0 {
        encoded.write_all(&original).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn smooth_clip(
    encoder: &Path,
    clip: &Clip,
    method: usize,
    cancel: Arc<AtomicBool>,
    events: &mpsc::Sender<Event>,
) -> Result<PathBuf, String> {
    if !regular(&clip.path, false) || clip.frames == 0 || !FPS.contains(&clip.fps) {
        return Err("The original recording is unavailable".into());
    }
    let target = clip.fps.checked_mul(2).ok_or("Invalid frame rate")?;
    let frames = clip.frames.checked_mul(2).ok_or("Recording is too long")?;
    let extension = clip
        .path
        .extension()
        .and_then(|value| value.to_str())
        .ok_or("Unsupported video format")?
        .to_ascii_lowercase();
    if !["mp4", "mkv", "webm", "avi"].contains(&extension.as_str()) {
        return Err("Unsupported video format".into());
    }
    let folder = clip.path.parent().ok_or("Missing save folder")?;
    let stem = format!(
        "{}_smooth_{target}fps",
        clip.path
            .file_stem()
            .ok_or("Invalid file name")?
            .to_string_lossy()
    );
    let partial = folder.join(format!(
        ".{stem}-{}-{}.partial.{extension}",
        std::process::id(),
        chrono::Utc::now()
            .timestamp_nanos_opt()
            .ok_or("Invalid clock")?
    ));
    drop(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
            .map_err(|error| error.to_string())?,
    );
    let result = (|| {
        let (offset, size) = video_info(encoder, &clip.path)?;
        if cancel.load(Ordering::Relaxed) {
            return Err("Processing cancelled".into());
        }
        let filter = if method == 1 {
            format!("setpts=PTS+{offset:.12}/TB")
        } else {
            format!(
                "setpts=PTS-STARTPTS,tpad=start=2:start_mode=clone:stop=3:stop_mode=clone,minterpolate=fps={target}:mi_mode=mci:mc_mode=aobmc:me_mode=bidir:vsbmc=1,setpts=PTS-2/{}/TB,trim=start=0,setpts=PTS-STARTPTS,trim=end_frame={frames},setpts=PTS+{offset:.12}/TB",
                clip.fps
            )
        };
        let mut cmd = command(encoder);
        let timebase = if extension == "avi" {
            target
        } else {
            target * 1000
        };
        cmd.args(["-xerror", "-i"]).arg(&clip.path);
        let input = if method == 1 {
            cmd.args([
                "-f",
                "rawvideo",
                "-pixel_format",
                "nv12",
                "-video_size",
                &format!("{}x{}", size.0, size.1),
                "-framerate",
                &target.to_string(),
                "-i",
                "pipe:0",
            ]);
            let mut decoder = command(encoder);
            decoder.args(["-xerror", "-i"]).arg(&clip.path).args([
                "-map",
                "0:v:0",
                "-an",
                "-sn",
                "-dn",
                "-pix_fmt",
                "nv12",
                "-fps_mode",
                "passthrough",
                "-frames:v",
                &clip.frames.to_string(),
                "-f",
                "rawvideo",
                "pipe:1",
            ]);
            Some(FrucInput {
                decoder,
                size,
                frames: clip.frames,
            })
        } else {
            None
        };
        cmd.args([
            "-map",
            if method == 1 { "1:v:0" } else { "0:v:0" },
            "-map",
            "0:a?",
            "-map_metadata",
            "0",
            "-vf",
            &filter,
            "-c:a",
            "copy",
            "-pix_fmt",
            "yuv420p",
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            &format!("1/{timebase}"),
        ]);
        match extension.as_str() {
            "webm" => {
                let _ = events.send(Event::Encoder("CPU VP9".into(), String::new()));
                cmd.args([
                    "-c:v",
                    "libvpx-vp9",
                    "-crf",
                    "24",
                    "-b:v",
                    "0",
                    "-cpu-used",
                    "4",
                    "-row-mt",
                    "1",
                ]);
            }
            "avi" => {
                let _ = events.send(Event::Encoder("CPU MPEG-4".into(), String::new()));
                cmd.args(["-c:v", "mpeg4", "-q:v", "2", "-bf", "0"]);
            }
            _ if method == 1 => {
                let _ = events.send(Event::Encoder(
                    "Nvidia Frame Generation".into(),
                    String::new(),
                ));
                cmd.args([
                    "-c:v",
                    "h264_nvenc",
                    "-preset",
                    "p4",
                    "-cq",
                    "18",
                    "-b:v",
                    "0",
                    "-bf",
                    "0",
                ]);
            }
            _ => {
                let _ = events.send(Event::Encoder("CPU x264".into(), String::new()));
                cmd.args(["-c:v", "libx264", "-preset", "fast", "-crf", "18"]);
            }
        }
        if extension == "mp4" {
            cmd.args([
                "-movflags",
                "+faststart",
                "-video_track_timescale",
                &(target * 1000).to_string(),
            ]);
        }
        let written = run_progress(
            cmd.arg(&partial),
            None,
            Some(cancel.clone()),
            Some((events, "Smoothing", Some(frames))),
            input,
        )?;
        if written != frames {
            return Err("Smoothing did not preserve all video frames".into());
        }
        let _ = events.send(Event::Progress("Smoothing", None));
        if validate_video_with_cancel(encoder, &partial, false, Some(cancel.clone()))? != frames {
            return Err("The smoothed video is incomplete".into());
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("Processing cancelled".into());
        }
        publish_file(folder, &stem, &partial, &extension)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

fn video_info(encoder: &Path, path: &Path) -> Result<(f64, (u32, u32)), String> {
    let result = command(encoder)
        .arg("-i")
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-c:v",
            "copy",
            "-frames:v",
            "1",
            "-f",
            "framehash",
            "-",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if !result.status.success() {
        return Err("Could not read the original video timing".into());
    }
    let mut timebase = None;
    let mut size = None;
    for line in String::from_utf8_lossy(&result.stdout).lines() {
        if line.starts_with("#tb") {
            timebase = line
                .split_once(':')
                .and_then(|(_, value)| value.trim().split_once('/'))
                .and_then(|(n, d)| {
                    let numerator = n.parse::<f64>().ok()?;
                    let denominator = d.parse::<f64>().ok()?;
                    (denominator > 0.0).then_some(numerator / denominator)
                });
        } else if line.starts_with("#dimensions") {
            size = line
                .split_once(':')
                .and_then(|(_, s)| s.trim().split_once('x'))
                .and_then(|(w, h)| {
                    Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?))
                });
        } else if !line.starts_with('#') {
            let fields: Vec<_> = line.split(',').collect();
            let timestamp = |index| {
                fields
                    .get(index)
                    .and_then(|value: &&str| value.trim().parse::<i64>().ok())
                    .filter(|value| *value != i64::MIN)
            };
            if let Some(pts) = timestamp(2).or_else(|| timestamp(1)) {
                let value = pts as f64 * timebase.ok_or("Missing video time base")?;
                if value.is_finite() {
                    return Ok((value, size.ok_or("Missing video dimensions")?));
                }
            }
        }
    }
    Err("Could not read the original video timing".into())
}

fn video_options(cmd: &mut Command, codec: &str, size: (u32, u32), bitrate: u32) {
    cmd.args(["-an", "-vf", &format!("scale={}:{}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,pad={}:{}:(ow-iw)/2:(oh-ih)/2,setsar=1", size.0, size.1, size.0, size.1), "-c:v", codec, "-b:v", &format!("{bitrate}M"), "-pix_fmt", "yuv420p", "-bf", "0"]);
    match codec {
        "libx264" => {
            cmd.args([
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-forced-idr",
                "1",
            ]);
        }
        "libvpx-vp9" => {
            cmd.args([
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-row-mt",
                "1",
                "-lag-in-frames",
                "0",
            ]);
        }
        "h264_qsv" | "h264_amf" => {
            cmd.args(["-forced_idr", "1"]);
        }
        "h264_nvenc" => {
            cmd.args(["-forced-idr", "1"]);
        }
        _ => {}
    }
}

fn probe_encoder(
    encoder: &Path,
    codec: &str,
    config: &Config,
    input: (u32, u32),
    stop: &AtomicBool,
) -> Result<f64, String> {
    let fps = FPS[config.fps];
    let mut frames = (fps * 2).max(60);
    loop {
        let mut cmd = command(encoder);
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=s={}x{}:r={fps},format=bgra", input.0, input.1),
            "-frames:v",
            &frames.to_string(),
        ]);
        video_options(
            &mut cmd,
            codec,
            config.output_size(input),
            config.video_bitrate(input),
        );
        let mut child = cmd
            .args([
                "-stats_period",
                "0.05",
                "-progress",
                "pipe:1",
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let progress = thread::spawn(move || {
            let mut first = None;
            let mut last = None;
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(frame) = line
                    .strip_prefix("frame=")
                    .and_then(|n| n.trim().parse::<u64>().ok())
                    .filter(|n| *n > 0)
                {
                    let sample = (frame, Instant::now());
                    first.get_or_insert(sample);
                    last = Some(sample);
                }
            }
            first.zip(last)
        });
        let errors = thread::spawn(move || {
            let mut error = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut error);
            error
        });
        let started = Instant::now();
        let outcome = loop {
            if stop.load(Ordering::Relaxed) || started.elapsed() > Duration::from_secs(12) {
                let _ = child.kill();
                let _ = child.wait();
                break Err(if stop.load(Ordering::Relaxed) {
                    "Recording cancelled"
                } else {
                    "Encoder check timed out"
                }
                .to_string());
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(error.to_string());
                }
            }
        };
        let samples = progress.join().unwrap_or_default();
        let error = errors.join().unwrap_or_default();
        if !outcome?.success() {
            let reason = error
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("Encoder unavailable");
            return Err(reason
                .split_once("] ")
                .map_or(reason, |(_, text)| text)
                .chars()
                .take(220)
                .collect());
        }
        let ((first, start), (last, end)) = samples.ok_or("Encoder produced no frames")?;
        let elapsed = end.duration_since(start).as_secs_f64();
        if last != u64::from(frames) {
            return Err("Encoder did not finish the test frames".into());
        }
        let speed = if last > first && elapsed > 0.0 {
            (last - first) as f64 / elapsed
        } else {
            last as f64 / started.elapsed().as_secs_f64()
        };
        if last <= first && speed < fps as f64 * 1.1 && frames < (fps * 16).max(960) {
            frames *= 4;
            continue;
        }
        if speed < fps as f64 * 1.1 {
            return Err(format!(
                "Only {speed:.0} FPS at {}×{}; {fps} FPS needs more headroom",
                config.output_size(input).0,
                config.output_size(input).1
            ));
        }
        return Ok(speed);
    }
}

fn select_encoder(
    encoder: &Path,
    config: &Config,
    input: (u32, u32),
    stop: &AtomicBool,
    events: &mpsc::Sender<Event>,
    capture_fallback: Option<&str>,
) -> Result<&'static str, String> {
    if config.format == 1 || config.format == 2 {
        let (codec, name) = if config.format == 1 {
            ("libvpx-vp9", "VP9")
        } else {
            ("mpeg4", "MPEG-4")
        };
        let _ = events.send(Event::Encoder(name.into(), String::new()));
        return Ok(codec);
    }
    let codecs = ["h264_nvenc", "h264_qsv", "h264_amf", "libx264"];
    let choices: Vec<usize> = if config.encoder == 0 {
        (0..codecs.len()).collect()
    } else {
        vec![config.encoder - 1]
    };
    let mut failures: Vec<String> = capture_fallback.into_iter().map(String::from).collect();
    for index in choices {
        let name = ENCODERS[index + 1];
        let _ = events.send(Event::Encoder(
            format!("Checking {name}"),
            failures.join("\n"),
        ));
        match probe_encoder(encoder, codecs[index], config, input, stop) {
            Ok(speed) => {
                let mut detail = format!(
                    "{name}: {speed:.0} FPS checked at {}×{}",
                    config.output_size(input).0,
                    config.output_size(input).1
                );
                if !failures.is_empty() {
                    detail.push_str(&format!("\n{}", failures.join("\n")));
                }
                let _ = events.send(Event::Encoder(name.into(), detail));
                return Ok(codecs[index]);
            }
            Err(reason) => {
                if stop.load(Ordering::Relaxed) {
                    return Err(reason);
                }
                failures.push(format!("{name}: {reason}"));
            }
        }
    }
    Err(failures.join("\n"))
}

fn record(
    config: Config,
    target: Target,
    region: Option<Arc<Mutex<Region>>>,
    display: Region,
    audio: Arc<AudioShared>,
    stop: Arc<AtomicBool>,
    encoder: &Path,
    events: &mpsc::Sender<Event>,
) -> Result<(), String> {
    let gpu_eligible = config.gpu_capture
        && matches!(&target, Target::Display(_))
        && config.source == 0
        && region.is_none()
        && (display.width, display.height) == (1920, 1080)
        && config.output_size((display.width, display.height)) == (1920, 1080)
        && FPS[config.fps] == 60
        && matches!(config.format, 0 | 3)
        && config.encoder != 4;
    let pixels = Arc::new(Mutex::new(Pixels {
        gpu_requested: gpu_eligible,
        ..Default::default()
    }));
    let interval = if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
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
    let capture = match target {
        Target::Display(monitor) if gpu_eligible => {
            let mut handler = Capture {
                pixels: pixels.clone(),
                buffer: Vec::new(),
            };
            let closed_pixels = pixels.clone();
            let internal_stop = Arc::new(AtomicBool::new(false));
            match crate::gpu::CaptureSession::new(
                monitor,
                config.encoder,
                config.cursor,
                &stop,
                move |frame| {
                    handler
                        .on_frame_arrived(frame, InternalCaptureControl::new(internal_stop.clone()))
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
                        let _ = events.send(Event::Cancelled);
                        return Ok(());
                    }
                    {
                        let mut p = pixels.lock().unwrap();
                        p.gpu_requested = false;
                        p.gpu = None;
                        p.bytes.clear();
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
    .map_err(|e| format!("Could not start capture: {e}"))?;
    let result = (|| {
        let wait = Instant::now();
        while {
            let p = pixels.lock().unwrap();
            p.bytes.is_empty() && p.gpu.is_none()
        } {
            if stop.load(Ordering::Relaxed) {
                let _ = events.send(Event::Cancelled);
                return Ok(());
            }
            if capture.is_finished() || wait.elapsed() > Duration::from_secs(8) {
                return Err(capture.error().unwrap_or_else(|| {
                    "No frames received. Restore the selected window and try again.".into()
                }));
            }
            thread::sleep(Duration::from_millis(10));
        }
        let source_size = {
            let p = pixels.lock().unwrap();
            (p.width, p.height)
        };
        let input_size = region
            .as_ref()
            .map(|r| {
                let r = r.lock().unwrap();
                (r.width, r.height)
            })
            .unwrap_or(source_size);
        let output_size = config.output_size(input_size);
        let bitrate = config.video_bitrate(input_size);
        let id = chrono::Local::now()
            .format("%Y-%m-%d_%H-%M-%S_%3f")
            .to_string();
        let stem = format!("AirScreen_{id}");
        let work = config.output.join(format!(".{stem}"));
        std::fs::create_dir(&work).map_err(|e| e.to_string())?;
        let lock = session_lock(&work, true)?;
        let mut info = RecordingInfo::new(&config);
        info.fps = FPS[config.fps];
        info.video_start_ms =
            (WARMUP_FRAMES as f64 * 1000.0 / FPS[config.fps] as f64).round() as u64;
        save_info(&work, &info)?;
        let video = work.join("video.mkv");
        let wav = work.join("audio.pcm");
        let log = work.join("encoder.log");

        let mut capture_fallback = if config.gpu_capture && !gpu_eligible {
            Some("GPU capture unavailable for these settings; using BGRA capture".to_string())
        } else {
            pixels.lock().unwrap().gpu_error.clone()
        };
        if pixels.lock().unwrap().gpu.is_some() {
            let gpu_video = work.join("video.mp4");
            let prepared = prepare_gpu(
                &pixels,
                &gpu_video,
                bitrate * 1_000_000,
                config.encoder,
                &stop,
            );
            if stop.load(Ordering::Relaxed) {
                drop(prepared);
                cleanup(&work, &gpu_video, lock);
                let _ = events.send(Event::Cancelled);
                return Ok(());
            }
            match prepared {
                Ok(gpu) => {
                    info.gpu_video = true;
                    save_info(&work, &info)?;
                    let owner = EncoderOwner {
                        pid: std::process::id(),
                        created: process_created(unsafe {
                            windows_sys::Win32::System::Threading::GetCurrentProcess()
                        })?,
                        native: true,
                    };
                    let mut metadata =
                        File::create(work.join("encoder.json")).map_err(|e| e.to_string())?;
                    serde_json::to_writer(&mut metadata, &owner).map_err(|e| e.to_string())?;
                    metadata.sync_all().map_err(|e| e.to_string())?;
                    drop(metadata);
                    let _ = events.send(Event::Encoder(
                        gpu.label.into(),
                        format!("{}\nD3D11 → NV12 → Media Foundation", gpu.name),
                    ));
                    let (sent, failure, diagnostic) = record_gpu(
                        gpu,
                        &pixels,
                        &capture,
                        &audio,
                        &stop,
                        &work,
                        info.sample_rate,
                        events,
                    )?;
                    return finish_recording(
                        &config, &work, lock, &info, sent, failure, diagnostic, encoder, events,
                    );
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&gpu_video);
                    capture_fallback = Some(format!("GPU capture: {error}\nUsing BGRA capture"));
                    let mut p = pixels.lock().unwrap();
                    p.gpu_requested = false;
                    p.gpu = None;
                }
            }
        }
        let wait = Instant::now();
        while pixels.lock().unwrap().bytes.is_empty() {
            if stop.load(Ordering::Relaxed) {
                cleanup(&work, &video, lock);
                let _ = events.send(Event::Cancelled);
                return Ok(());
            }
            if capture.is_finished() || wait.elapsed() > Duration::from_secs(8) {
                return Err("Could not restart BGRA capture".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        let codec = match select_encoder(
            encoder,
            &config,
            input_size,
            &stop,
            events,
            capture_fallback.as_deref(),
        ) {
            Ok(codec) => codec,
            Err(_) if stop.load(Ordering::Relaxed) => {
                cleanup(&work, &video, lock);
                let _ = events.send(Event::Cancelled);
                return Ok(());
            }
            Err(error) => return Err(error),
        };

        let mut cmd = command(encoder);
        cmd.args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "bgra",
            "-video_size",
            &format!("{}x{}", input_size.0, input_size.1),
            "-framerate",
            &FPS[config.fps].to_string(),
            "-i",
            "pipe:0",
        ]);
        video_options(&mut cmd, codec, output_size, bitrate);
        cmd.args([
            "-bf",
            "0",
            "-force_key_frames",
            &format!("expr:eq(n,{WARMUP_FRAMES})"),
            "-stats_period",
            "0.1",
            "-progress",
            "pipe:1",
        ]);
        let mut child = spawn_encoder(
            cmd.arg(&video)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(std::fs::File::create(&log).map_err(|e| e.to_string())?),
            &work,
        )?;
        let mut input = child.stdin.take().unwrap();
        let frame_bytes = input_size.0 as usize * input_size.1 as usize * 4;
        let mut buffer = vec![0u8; frame_bytes];
        {
            let p = pixels.lock().unwrap();
            copy_frame(&p, 0, 0, input_size, &mut buffer);
        }
        let encoded_frames = Arc::new(AtomicU64::new(0));
        let encoded_frame = encoded_frames.clone();
        let progress = child.stdout.take().unwrap();
        let progress_worker = thread::spawn(move || {
            for line in BufReader::new(progress).lines().map_while(Result::ok) {
                if let Some(frame) = line
                    .strip_prefix("frame=")
                    .and_then(|n| n.trim().parse::<u64>().ok())
                {
                    encoded_frame.store(frame, Ordering::Release);
                }
            }
        });
        let warmup = (|| {
            for _ in 0..WARMUP_FRAMES {
                if stop.load(Ordering::Relaxed) {
                    return Err("Recording cancelled".into());
                }
                input.write_all(&buffer).map_err(|e| e.to_string())?;
            }
            let wait = Instant::now();
            while encoded_frames.load(Ordering::Acquire) == 0 {
                if stop.load(Ordering::Relaxed) {
                    return Err("Recording cancelled".into());
                }
                if child.try_wait().map_err(|e| e.to_string())?.is_some()
                    || wait.elapsed() > Duration::from_secs(8)
                {
                    return Err(format!("Encoder did not start. Details: {}", log.display()));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Ok::<_, String>(())
        })();
        if let Err(error) = warmup {
            drop(input);
            let _ = child.kill();
            let _ = child.wait();
            let _ = progress_worker.join();
            if stop.load(Ordering::Relaxed) {
                cleanup(&work, &video, lock);
                let _ = events.send(Event::Cancelled);
                return Ok(());
            }
            return Err(error);
        }
        let rate = info.sample_rate;
        audio.sample_rate.store(rate, Ordering::Relaxed);
        let app_cpu_start =
            cpu_ticks(unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() });
        let encoder_cpu_start = cpu_ticks(child.as_raw_handle());
        let measured_at = Instant::now();
        audio.reset();
        audio.clock.lock().unwrap().start();
        let audio_state = audio.clone();
        let audio_stop = stop.clone();
        let audio_worker = thread::spawn(move || write_audio(&wav, rate, audio_state, audio_stop));
        let _ = events.send(Event::Started);
        let mut sent = 0u64;
        let first_sequence = pixels.lock().unwrap().begin_measurement();
        let (mut last_sequence, mut repeated) = (0, 0u64);
        let mut failure = None;
        let mut late_frames = 0u64;
        let mut max_lateness = Duration::ZERO;
        let mut fresh_waits = 0u64;
        let ready = pixels.lock().unwrap().ready.clone();
        let pacer = FramePacer::new();
        loop {
            let stopping = stop.load(Ordering::Relaxed);
            if stopping {
                audio.clock.lock().unwrap().stop();
            }
            let elapsed = audio.clock.lock().unwrap().elapsed();
            let expected = ((elapsed.as_secs_f64() * FPS[config.fps] as f64).ceil() as u64).max(1);
            if sent < expected {
                late_frames += u64::from(expected.saturating_sub(sent) > 1);
                let sequence;
                {
                    let mut p = pixels.lock().unwrap();
                    if p.sequence == last_sequence && !stopping && !p.closed {
                        fresh_waits += 1;
                        ready.reset();
                        drop(p);
                        pacer.wait_ready(
                            &ready,
                            Duration::from_secs_f64(0.25 / FPS[config.fps] as f64),
                        );
                        p = pixels.lock().unwrap();
                    }
                    sequence = p.sequence;
                    if p.closed || capture.is_finished() {
                        failure =
                            Some("Capture source closed. The recording was saved.".to_string());
                        stop.store(true, Ordering::Relaxed);
                    }
                    if (p.width, p.height) != source_size {
                        failure =
                            Some("Capture size changed. The recording was saved.".to_string());
                        stop.store(true, Ordering::Relaxed);
                    }
                    let r = region.as_ref().map(|r| *r.lock().unwrap());
                    let (x, y) = r
                        .map(|r| {
                            (
                                (r.x - display.x).max(0) as u32,
                                (r.y - display.y).max(0) as u32,
                            )
                        })
                        .unwrap_or((0, 0));
                    copy_frame(&p, x, y, input_size, &mut buffer);
                }
                if let Err(error) = input.write_all(&buffer) {
                    failure = Some(format!("Encoder stopped: {error}"));
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                max_lateness =
                    max_lateness.max(audio.clock.lock().unwrap().elapsed().saturating_sub(
                        Duration::from_secs_f64(sent as f64 / FPS[config.fps] as f64),
                    ));
                repeated += u64::from(last_sequence == sequence);
                last_sequence = sequence;
                sent += 1;
            } else if stopping {
                break;
            } else {
                pacer.wait(elapsed, sent, FPS[config.fps]);
            }
        }
        stop.store(true, Ordering::Relaxed);
        audio.clock.lock().unwrap().stop();
        let (captured, max_capture_gap) = {
            let p = pixels.lock().unwrap();
            (p.sequence - first_sequence, p.max_gap)
        };
        #[cfg(test)]
        println!(
            "Capture diagnostics: target={} FPS, encoded={sent}, received={}, distinct inputs={}, repeated={repeated}, active={:.3}s",
            FPS[config.fps],
            pixels.lock().unwrap().sequence - first_sequence,
            sent.saturating_sub(repeated),
            audio.clock.lock().unwrap().elapsed().as_secs_f64()
        );
        drop(input);
        let encoded = child.wait().map_err(|e| e.to_string());
        let _ = progress_worker.join();
        let written = encoded_frames
            .load(Ordering::Acquire)
            .saturating_sub(WARMUP_FRAMES);
        if let Ok(mut diagnostic) = OpenOptions::new().append(true).open(&log) {
            let _ = writeln!(
                diagnostic,
                "Captured {captured}, written {written}, repeated {repeated}"
            );
        }
        let audio_result = audio_worker
            .join()
            .map_err(|_| "Audio writer stopped".to_owned())?;
        audio_result?;
        if !encoded?.success() {
            return Err(format!("Encoding failed. Details: {}", log.display()));
        }
        #[cfg(test)]
        assert_eq!(written, sent);
        let diagnostic = serde_json::json!({
            "capture_path": "BGRA", "encoder": codec, "fps": FPS[config.fps],
            "input_size": [input_size.0, input_size.1], "output_size": [output_size.0, output_size.1],
            "bitrate_mbps": bitrate, "requested_encoder": ENCODERS[config.encoder],
            "received": captured, "submitted": sent, "encoded": written,
            "repeated_inputs": repeated, "late_submissions": late_frames,
            "fresh_frame_waits": fresh_waits, "capture_adapter": capture.adapter_name(),
            "max_capture_gap_ms": max_capture_gap.as_secs_f64() * 1000.0,
            "max_submission_lateness_ms": max_lateness.as_secs_f64() * 1000.0,
            "high_resolution_timer": !pacer.timer.is_null(),
            "active_seconds": audio.clock.lock().unwrap().elapsed().as_secs_f64(),
            "wall_seconds": measured_at.elapsed().as_secs_f64(),
            "app_cpu_seconds": cpu_delta(app_cpu_start, unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() }),
            "encoder_cpu_seconds": cpu_delta(encoder_cpu_start, child.as_raw_handle()),
            "gpu_utilization": null,
            "fallback": capture_fallback,
        });
        finish_recording(
            &config, &work, lock, &info, sent, failure, diagnostic, encoder, events,
        )
    })();
    let _ = capture.stop();
    result
}

fn save_info(work: &Path, info: &RecordingInfo) -> Result<(), String> {
    let mut metadata = File::create(work.join("session.json")).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut metadata, info).map_err(|e| e.to_string())?;
    metadata.sync_all().map_err(|e| e.to_string())
}

fn prepare_gpu(
    pixels: &Mutex<Pixels>,
    path: &Path,
    bitrate: u32,
    selection: usize,
    stop: &AtomicBool,
) -> Result<crate::gpu::Encoder, String> {
    let gpu = {
        let p = pixels.lock().unwrap();
        crate::gpu::Encoder::new(
            p.gpu.as_ref().ok_or("GPU frame unavailable")?,
            path,
            bitrate,
            selection,
        )?
    };
    for index in 0..WARMUP_FRAMES {
        if stop.load(Ordering::Relaxed) {
            return Err("Recording cancelled".into());
        }
        let sample = gpu.allocate()?;
        {
            let _p = pixels.lock().unwrap();
            gpu.convert(&sample)?;
        }
        gpu.write(&sample, index)?;
    }
    let wait = Instant::now();
    while gpu.encoded()? < WARMUP_FRAMES {
        if stop.load(Ordering::Relaxed) {
            return Err("Recording cancelled".into());
        }
        if wait.elapsed() > Duration::from_secs(8) {
            return Err("GPU encoder did not finish initialization".into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    gpu.force_keyframe()?;
    Ok(gpu)
}

fn record_gpu(
    gpu: crate::gpu::Encoder,
    pixels: &Mutex<Pixels>,
    capture: &RunningCapture,
    audio: &Arc<AudioShared>,
    stop: &Arc<AtomicBool>,
    work: &Path,
    rate: u32,
    events: &mpsc::Sender<Event>,
) -> Result<(u64, Option<String>, serde_json::Value), String> {
    let cpu_start =
        cpu_ticks(unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() });
    let measured_at = Instant::now();
    audio.sample_rate.store(rate, Ordering::Relaxed);
    audio.reset();
    audio.clock.lock().unwrap().start();
    let audio_state = audio.clone();
    let audio_stop = stop.clone();
    let wav = work.join("audio.pcm");
    let audio_worker = thread::spawn(move || write_audio(&wav, rate, audio_state, audio_stop));
    let _ = events.send(Event::Started);
    let first_sequence = pixels.lock().unwrap().begin_measurement();
    let (mut sent, mut repeated, mut last_sequence, mut late_frames) = (0u64, 0u64, 0u64, 0u64);
    let mut failure = None;
    let mut fresh_waits = 0u64;
    let mut max_lateness = Duration::ZERO;
    let ready = pixels.lock().unwrap().ready.clone();
    let pacer = FramePacer::new();
    loop {
        let stopping = stop.load(Ordering::Relaxed);
        if stopping {
            audio.clock.lock().unwrap().stop();
        }
        let elapsed = audio.clock.lock().unwrap().elapsed();
        let expected = ((elapsed.as_secs_f64() * 60.0).ceil() as u64).max(1);
        if sent < expected {
            late_frames += u64::from(expected.saturating_sub(sent) > 1);
            let result = (|| {
                let sample = gpu.allocate()?;
                let sequence;
                {
                    let mut p = pixels.lock().unwrap();
                    if p.sequence == last_sequence && !stopping && !p.closed {
                        fresh_waits += 1;
                        ready.reset();
                        drop(p);
                        pacer.wait_ready(&ready, Duration::from_millis(4));
                        p = pixels.lock().unwrap();
                    }
                    if p.closed
                        || capture.is_finished()
                        || p.width != 1920
                        || p.height != 1080
                        || !p.gpu_requested
                    {
                        return Err("Capture source changed. The recording was saved.".to_string());
                    }
                    sequence = p.sequence;
                    gpu.convert(&sample)?;
                }
                gpu.write(&sample, WARMUP_FRAMES + sent)?;
                Ok::<_, String>(sequence)
            })();
            match result {
                Ok(sequence) => {
                    max_lateness = max_lateness.max(
                        audio
                            .clock
                            .lock()
                            .unwrap()
                            .elapsed()
                            .saturating_sub(Duration::from_secs_f64(sent as f64 / 60.0)),
                    );
                    repeated += u64::from(last_sequence == sequence);
                    last_sequence = sequence;
                    sent += 1;
                }
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        } else if stopping {
            break;
        } else {
            pacer.wait(elapsed, sent, 60);
        }
    }
    stop.store(true, Ordering::Relaxed);
    audio.clock.lock().unwrap().stop();
    let (captured, max_capture_gap) = {
        let p = pixels.lock().unwrap();
        (p.sequence.saturating_sub(first_sequence), p.max_gap)
    };
    let encoded = gpu.finish();
    let audio_result = audio_worker
        .join()
        .map_err(|_| "Audio writer stopped".to_string())?;
    audio_result?;
    let written = encoded
        .map_err(|e| {
            format!(
                "GPU encoding failed: {e}. Original tracks: {}",
                work.display()
            )
        })?
        .saturating_sub(WARMUP_FRAMES);
    let diagnostic = serde_json::json!({
        "capture_path": "D3D11", "encoder": gpu.name, "fps": 60,
        "input_size": [1920, 1080], "output_size": [1920, 1080],
        "received": captured, "submitted": sent, "encoded": written,
        "repeated_inputs": repeated, "late_submissions": late_frames,
        "fresh_frame_waits": fresh_waits, "capture_adapter": capture.adapter_name(),
        "max_capture_gap_ms": max_capture_gap.as_secs_f64() * 1000.0,
        "max_submission_lateness_ms": max_lateness.as_secs_f64() * 1000.0,
        "high_resolution_timer": !pacer.timer.is_null(),
        "active_seconds": audio.clock.lock().unwrap().elapsed().as_secs_f64(),
        "wall_seconds": measured_at.elapsed().as_secs_f64(),
        "app_cpu_seconds": cpu_delta(cpu_start, unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() }),
        "encoder_cpu_seconds": 0.0, "gpu_utilization": null,
    });
    if let Ok(mut log) = File::create(work.join("encoder.log")) {
        let _ = serde_json::to_writer_pretty(&mut log, &diagnostic);
    }
    drop(gpu);
    if written != sent || sent == 0 {
        return Err(format!(
            "GPU frame count mismatch: submitted {sent}, encoded {written}. Original tracks: {}",
            work.display()
        ));
    }
    Ok((sent, failure, diagnostic))
}

fn finish_recording(
    config: &Config,
    work: &Path,
    lock: File,
    info: &RecordingInfo,
    sent: u64,
    failure: Option<String>,
    mut diagnostic: serde_json::Value,
    encoder: &Path,
    events: &mpsc::Sender<Event>,
) -> Result<(), String> {
    let partial = mux_tracks(
        encoder,
        work,
        info,
        Some(sent as f64 / FPS[config.fps] as f64),
        true,
        Some(events),
    )
    .map_err(|e| format!("{e}. Original tracks: {}", work.display()))?;
    let output = publish(work, &partial, info.extension())?;
    if info.gpu_video {
        diagnostic["bitrate_mbps"] = serde_json::json!(config.video_bitrate((1920, 1080)));
        diagnostic["requested_encoder"] = serde_json::json!(ENCODERS[config.encoder]);
    }
    if config.recording_log
        && let Ok(bytes) = serde_json::to_vec_pretty(&diagnostic)
    {
        let _ = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output.with_extension("diagnostics.json"))
            .and_then(|mut file| file.write_all(&bytes));
    }
    cleanup(work, &partial, lock);
    let _ = events.send(Event::Finished(output.clone()));
    let _ = events.send(Event::Original(
        Clip {
            path: output,
            fps: FPS[config.fps],
            frames: sent,
        },
        config.interpolate && failure.is_none(),
    ));
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(())
}

fn cpu_ticks(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
    let mut created = windows_sys::Win32::Foundation::FILETIME::default();
    let mut exit = windows_sys::Win32::Foundation::FILETIME::default();
    let mut kernel = windows_sys::Win32::Foundation::FILETIME::default();
    let mut user = windows_sys::Win32::Foundation::FILETIME::default();
    if unsafe {
        windows_sys::Win32::System::Threading::GetProcessTimes(
            handle,
            &mut created,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return None;
    }
    Some(
        ((u64::from(kernel.dwHighDateTime) << 32) | u64::from(kernel.dwLowDateTime))
            + ((u64::from(user.dwHighDateTime) << 32) | u64::from(user.dwLowDateTime)),
    )
}

fn cpu_delta(start: Option<u64>, handle: windows_sys::Win32::Foundation::HANDLE) -> Option<f64> {
    Some(cpu_ticks(handle)?.saturating_sub(start?) as f64 / 10_000_000.0)
}

fn copy_frame(source: &Pixels, x: u32, y: u32, size: (u32, u32), output: &mut [u8]) {
    output.fill(0);
    let width = size.0.min(source.width.saturating_sub(x)) as usize;
    let height = size.1.min(source.height.saturating_sub(y)) as usize;
    if width == 0 || height == 0 {
        return;
    }
    for row in 0..height {
        let first = ((row + y as usize) * source.width as usize + x as usize) * 4;
        let dest = row * size.0 as usize * 4;
        output[dest..dest + width * 4].copy_from_slice(&source.bytes[first..first + width * 4]);
    }
}

fn write_audio(
    path: &Path,
    rate: u32,
    audio: Arc<AudioShared>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut writer =
        std::io::BufWriter::new(std::fs::File::create(path).map_err(|e| e.to_string())?);
    let mut written = 0;
    loop {
        let stopping = stop.load(Ordering::Relaxed);
        let elapsed = audio.clock.lock().unwrap().elapsed();
        let available = ((if stopping {
            elapsed
        } else {
            elapsed.saturating_sub(Duration::from_millis(250))
        })
        .as_secs_f64()
            * rate as f64) as u64;
        let count = available.saturating_sub(written).min(rate as u64 / 10) as usize;
        for value in audio.mix(written, count) {
            writer
                .write_all(&value.to_le_bytes())
                .map_err(|e| e.to_string())?;
        }
        written += count as u64;
        if stopping && written >= available {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    writer.flush().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording_event(session: &Session) -> Event {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let event = session
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            match event {
                Event::Encoder(name, detail) => println!("Encoder: {name}. {detail}"),
                Event::Progress(_, _) | Event::Original(_, _) => {}
                event => return event,
            }
        }
    }

    #[test]
    #[ignore]
    fn native_encoder_modes_keep_manual_choice_and_report_fallback() {
        let encoder = find_encoder().unwrap();
        let stop = AtomicBool::new(false);
        let codecs = ["h264_nvenc", "h264_qsv", "h264_amf", "libx264"];
        for mode in 0..=4 {
            let config = Config {
                encoder: mode,
                ..Config::default()
            };
            let (tx, events) = mpsc::channel();
            let result = select_encoder(&encoder, &config, (1920, 1080), &stop, &tx, None);
            drop(tx);
            let reports: Vec<_> = events
                .into_iter()
                .filter_map(|event| match event {
                    Event::Encoder(name, detail) => Some((name, detail)),
                    _ => None,
                })
                .collect();
            match result {
                Ok(codec) => {
                    if mode > 0 {
                        assert_eq!(codec, codecs[mode - 1]);
                    }
                    let index = codecs
                        .iter()
                        .position(|candidate| *candidate == codec)
                        .unwrap();
                    assert_eq!(reports.last().unwrap().0, ENCODERS[index + 1]);
                    if mode == 0 && index > 0 {
                        assert!(reports.last().unwrap().1.contains(ENCODERS[1]));
                    }
                    println!(
                        "{} selected {codec}: {}",
                        ENCODERS[mode],
                        reports.last().unwrap().1
                    );
                }
                Err(error) => {
                    assert!(mode > 0 || error.contains(ENCODERS[1]));
                    assert!(error.contains(ENCODERS[mode]));
                    assert!(
                        reports
                            .iter()
                            .all(|(name, _)| name.starts_with("Checking "))
                    );
                    println!("{} refused without fallback: {error}", ENCODERS[mode]);
                }
            }
        }
    }

    fn recovery_fixture(label: &str) -> (PathBuf, PathBuf, File, RecordingInfo) {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/recovery-tests")
            .join(format!(
                "{label}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap()
            ));
        let work = root.join(".AirScreen_test");
        std::fs::create_dir_all(&work).unwrap();
        let lock = session_lock(&work, true).unwrap();
        let info = RecordingInfo::new(&Config::default());
        std::fs::write(
            work.join("session.json"),
            serde_json::to_vec(&info).unwrap(),
        )
        .unwrap();
        std::fs::write(
            work.join("encoder.json"),
            serde_json::to_vec(&EncoderOwner {
                pid: std::process::id(),
                created: 1,
                native: false,
            })
            .unwrap(),
        )
        .unwrap();
        (root, work, lock, info)
    }

    #[test]
    fn recovery_ignores_active_unknown_and_open_artifacts() {
        let (root, work, lock, _) = recovery_fixture("ownership");
        assert!(recoverable(&root).is_empty());
        drop(lock);
        assert_eq!(recoverable(&root), vec![work.clone()]);
        let (lease, _) = claim(&work).unwrap();
        assert!(Session::recover(work.clone()).is_err());
        drop(lease);
        let active = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(work.join("audio.pcm"))
            .unwrap();
        assert!(recoverable(&root).is_empty());
        drop(active);
        assert_eq!(recoverable(&root), vec![work.clone()]);
        std::fs::write(work.join("session.json"), b"{}").unwrap();
        assert!(recoverable(&root).is_empty());
        assert!(work.join("audio.pcm").exists());
        let unknown = root.join(".AirScreen_legacy");
        std::fs::create_dir(&unknown).unwrap();
        std::fs::write(unknown.join("video.mkv"), b"leave me").unwrap();
        assert!(recoverable(&root).is_empty());
    }

    #[test]
    fn publishing_never_replaces_an_existing_file() {
        let (root, work, lock, _) = recovery_fixture("collision");
        let existing = root.join("AirScreen_test.mp4");
        std::fs::write(&existing, b"user video").unwrap();
        let partial = work.join("finished.mp4");
        std::fs::write(&partial, b"recovered video").unwrap();
        let output = publish(&work, &partial, "mp4").unwrap();
        assert_eq!(output, root.join("AirScreen_test_1.mp4"));
        assert_eq!(std::fs::read(existing).unwrap(), b"user video");
        assert_eq!(std::fs::read(output).unwrap(), b"recovered video");
        drop(lock);
    }

    #[test]
    #[ignore]
    fn native_recovery_preserves_failures_and_recovers_interrupted_tracks() {
        let encoder = find_encoder().unwrap();
        let (root, work, lock, _) = recovery_fixture("interrupted");
        let video = work.join("video.mkv");
        let mut child = spawn_encoder(
            command(&encoder)
                .args([
                    "-re",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=s=320x240:r=30",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                ])
                .arg(&video)
                .stdin(Stdio::null())
                .stderr(Stdio::null()),
            &work,
        )
        .unwrap();
        thread::sleep(Duration::from_secs(7));
        drop(lock);
        assert!(recoverable(&root).is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(recoverable(&root), vec![work.clone()]);
        let session = Session::recover(work.clone()).unwrap();
        let recovered = match recording_event(&session) {
            Event::Recovered(path, true) => path,
            Event::Failed(error) => panic!("{error}"),
            _ => panic!("Expected a silent recovery"),
        };
        validate_video(&encoder, &recovered, false).unwrap();
        assert!(!work.exists());
        println!("Recovered interrupted capture: {}", recovered.display());

        for mode in [
            "mux",
            "missing",
            "damaged",
            "invalid-video",
            "empty-video",
            "preroll",
        ] {
            let (root, work, lock, mut info) = recovery_fixture(mode);
            if mode == "invalid-video" || mode == "empty-video" {
                std::fs::write(
                    work.join("video.mkv"),
                    if mode == "empty-video" {
                        &b""[..]
                    } else {
                        &b"broken"[..]
                    },
                )
                .unwrap();
            } else {
                let mut generate = command(&encoder);
                generate.args([
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=s=320x240:r=30",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                ]);
                if mode == "preroll" {
                    info.video_start_ms = 1067;
                    info.fps = 30;
                    std::fs::write(
                        work.join("session.json"),
                        serde_json::to_vec(&info).unwrap(),
                    )
                    .unwrap();
                    generate.args([
                        "-frames:v",
                        "92",
                        "-bf",
                        "0",
                        "-force_key_frames",
                        "expr:eq(n,32)",
                        "-forced-idr",
                        "1",
                    ]);
                } else {
                    generate.args(["-t", "2"]);
                }
                let result = generate.arg(work.join("video.mkv")).output().unwrap();
                assert!(result.status.success());
            }
            if mode == "mux" {
                let audio = command(&encoder)
                    .args([
                        "-f",
                        "lavfi",
                        "-i",
                        "sine=frequency=440:sample_rate=48000",
                        "-t",
                        "2",
                        "-ac",
                        "2",
                        "-f",
                        "f32le",
                    ])
                    .arg(work.join("audio.pcm"))
                    .output()
                    .unwrap();
                assert!(audio.status.success());
                let mut child = command(&encoder)
                    .args(["-re", "-i"])
                    .arg(work.join("video.mkv"))
                    .args(["-c:v", "copy"])
                    .arg(work.join("finished.mp4"))
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                thread::sleep(Duration::from_millis(500));
                child.kill().unwrap();
                child.wait().unwrap();
                assert!(validate_video(&encoder, &work.join("finished.mp4"), false).is_err());
            } else if mode == "damaged" {
                std::fs::write(work.join("audio.pcm"), f32::NAN.to_le_bytes().repeat(2)).unwrap();
            }
            let original = std::fs::read(work.join("video.mkv")).unwrap();
            let existing = root.join("AirScreen_test.mp4");
            std::fs::write(&existing, b"user video").unwrap();
            let result = recover(&work, &encoder, lock, info, None);
            if mode == "invalid-video" || mode == "empty-video" {
                assert!(result.is_err());
                assert_eq!(std::fs::read(work.join("video.mkv")).unwrap(), original);
                assert!(work.join("session.json").exists());
                assert_eq!(recoverable(&root), vec![work.clone()]);
            } else {
                let (path, silent) = result.unwrap();
                assert_eq!(silent, mode != "mux");
                validate_video(&encoder, &path, !silent).unwrap();
                if mode == "preroll" {
                    let probe = Command::new(encoder.with_file_name("ffprobe.exe"))
                        .args([
                            "-v",
                            "error",
                            "-count_frames",
                            "-show_entries",
                            "stream=nb_read_frames,duration",
                            "-of",
                            "json",
                        ])
                        .arg(&path)
                        .output()
                        .unwrap();
                    let data: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
                    assert_eq!(data["streams"][0]["nb_read_frames"], "60");
                    assert_eq!(data["streams"][0]["duration"], "2.000000");
                }
                assert_eq!(path, root.join("AirScreen_test_1.mp4"));
                assert!(!work.exists());
            }
            assert_eq!(std::fs::read(existing).unwrap(), b"user video");
            println!("Verified recovery case: {mode}");
        }
    }

    #[test]
    #[ignore]
    fn encoded_audio_keeps_headroom_without_hard_clipping() {
        let encoder = find_encoder().unwrap();
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/audio-check");
        std::fs::create_dir_all(&directory).unwrap();
        let raw = directory.join("mixed.f32");
        let mut writer = std::io::BufWriter::new(std::fs::File::create(&raw).unwrap());
        for frame in 0..48000 {
            let value = (frame as f64 * 440.0 * std::f64::consts::TAU / 48000.0).sin() as f32 * 1.6;
            for _ in 0..2 {
                writer.write_all(&value.to_le_bytes()).unwrap();
            }
        }
        writer.flush().unwrap();
        for (codec, extension) in [("aac", "m4a"), ("libopus", "webm"), ("libmp3lame", "mp3")] {
            let output = directory.join(format!("limited.{extension}"));
            let encoded = command(&encoder)
                .args(["-f", "f32le", "-ar", "48000", "-ac", "2", "-i"])
                .arg(&raw)
                .args([
                    "-af",
                    AUDIO_FILTER,
                    "-t",
                    "1",
                    "-c:a",
                    codec,
                    "-b:a",
                    "192k",
                ])
                .arg(&output)
                .output()
                .unwrap();
            assert!(
                encoded.status.success(),
                "{}",
                String::from_utf8_lossy(&encoded.stderr)
            );
            let decoded = command(&encoder)
                .arg("-i")
                .arg(&output)
                .args(["-f", "f32le", "-ac", "2", "pipe:1"])
                .output()
                .unwrap();
            assert!(decoded.status.success());
            let samples: Vec<_> = decoded
                .stdout
                .chunks_exact(4)
                .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
                .collect();
            let peak = samples.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
            assert!(
                peak > 0.8 && peak < 1.01,
                "{codec} peak {peak} indicates clipping or missing audio"
            );
            assert!(samples.len().abs_diff(96000) < 2500);
            println!(
                "{codec}: peak {peak:.4}, {:.3}s",
                samples.len() as f64 / 96000.0
            );
        }
    }

    #[test]
    fn movable_crop_copies_the_selected_pixels_and_pads_edges() {
        let source = Pixels {
            width: 4,
            height: 2,
            bytes: (0..32).collect(),
            closed: false,
            ..Pixels::default()
        };
        let mut output = vec![0; 16];
        copy_frame(&source, 3, 0, (2, 2), &mut output);
        assert_eq!(&output[0..4], &[12, 13, 14, 15]);
        assert_eq!(&output[4..8], &[0; 4]);
        assert_eq!(&output[8..12], &[28, 29, 30, 31]);
    }

    #[test]
    #[ignore]
    fn native_60fps_records_a_moving_1080p_window() {
        check_fps(3, 6);
    }

    #[test]
    #[ignore]
    fn native_fps_matrix_records_a_moving_1080p_window() {
        for index in 0..FPS.len() {
            check_fps(index, 4);
        }
    }

    fn check_fps(fps_index: usize, seconds: u64) {
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/fps-tests");
        let running = Arc::new(AtomicBool::new(true));
        let active = running.clone();
        let (tx, rx) = mpsc::channel();
        let window_thread = thread::spawn(move || unsafe {
            use windows_sys::Win32::{
                Foundation::RECT, Graphics::Gdi::*, UI::WindowsAndMessaging::*,
            };
            let handle = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                crate::platform::wide("STATIC").as_ptr(),
                crate::platform::wide("AirScreen FPS test").as_ptr(),
                WS_POPUP,
                0,
                0,
                1920,
                1080,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            assert!(!handle.is_null());
            ShowWindow(handle, SW_SHOWNOACTIVATE);
            tx.send(handle as usize).unwrap();
            let dc = GetDC(handle);
            let mut index = 0u32;
            let mut message = MSG::default();
            while active.load(Ordering::Relaxed) {
                while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) > 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                let background = CreateSolidBrush(0x201010);
                FillRect(
                    dc,
                    &RECT {
                        left: 0,
                        top: 0,
                        right: 1920,
                        bottom: 1080,
                    },
                    background,
                );
                DeleteObject(background);
                for bit in 0..16 {
                    let brush =
                        CreateSolidBrush(if index & (1 << bit) != 0 { 0xffffff } else { 0 });
                    FillRect(
                        dc,
                        &RECT {
                            left: bit * 64,
                            top: 64,
                            right: bit * 64 + 64,
                            bottom: 128,
                        },
                        brush,
                    );
                    DeleteObject(brush);
                }
                let brush = CreateSolidBrush(0x30c0f0);
                let x = (index as i32 * 19) % 1700;
                FillRect(
                    dc,
                    &RECT {
                        left: x,
                        top: 200,
                        right: x + 200,
                        bottom: 1000,
                    },
                    brush,
                );
                DeleteObject(brush);
                GdiFlush();
                windows_sys::Win32::Graphics::Dwm::DwmFlush();
                index += 1;
            }
            ReleaseDC(handle, dc);
            DestroyWindow(handle);
            index
        });
        let handle = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let audio = Arc::new(AudioShared::default());
        let session = Session::start(
            Config {
                output: folder,
                source: 1,
                fps: fps_index,
                cursor: false,
                timer: 0,
                ..Config::default()
            },
            Target::Window(handle),
            None,
            Region::default(),
            audio,
        )
        .unwrap();
        let result = (|| {
            match recording_event(&session) {
                Event::Started => {}
                Event::Failed(error) => return Err(error),
                _ => return Err("Expected capture start".into()),
            }
            thread::sleep(Duration::from_secs(seconds));
            session.stop.store(true, Ordering::Relaxed);
            match recording_event(&session) {
                Event::Finished(path) => Ok(path),
                Event::Failed(error) => Err(error),
                _ => Err("Expected saved recording".into()),
            }
        })();
        drop(session);
        running.store(false, Ordering::Relaxed);
        let updates = window_thread.join().unwrap();
        let path = result.unwrap();
        let encoder = find_encoder().unwrap();
        let probe = Command::new(encoder.with_file_name("ffprobe.exe"))
            .args([
                "-v",
                "error",
                "-count_frames",
                "-show_streams",
                "-show_format",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(probe.status.success());
        std::fs::write(path.with_extension("probe.json"), &probe.stdout).unwrap();
        let data: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let stream = data["streams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["codec_type"] == "video")
            .unwrap();
        assert_eq!(stream["width"], 1920);
        assert_eq!(stream["height"], 1080);
        let fps = FPS[fps_index];
        assert_eq!(stream["r_frame_rate"], format!("{fps}/1"));
        let frames: u64 = stream["nb_read_frames"].as_str().unwrap().parse().unwrap();
        let duration: f64 = stream["duration"].as_str().unwrap().parse().unwrap();
        assert!((frames as f64 - duration * fps as f64).abs() < 1.1);
        let packets = Command::new(encoder.with_file_name("ffprobe.exe"))
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts,dts,duration",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(packets.status.success());
        let packets: serde_json::Value = serde_json::from_slice(&packets.stdout).unwrap();
        assert_eq!(stream["time_base"], format!("1/{}", fps * 1000));
        for (index, packet) in packets["packets"].as_array().unwrap().iter().enumerate() {
            assert_eq!(packet["pts"], (index * 1000) as u64);
            assert_eq!(packet["dts"], (index * 1000) as u64);
            assert_eq!(packet["duration"], 1000);
        }
        let decoded = command(&encoder)
            .arg("-i")
            .arg(&path)
            .args([
                "-an",
                "-vf",
                "crop=1024:64:0:64,scale=16:1:flags=area,format=gray",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        let ids: Vec<u16> = decoded
            .stdout
            .chunks_exact(16)
            .map(|row| {
                row.iter().enumerate().fold(0u16, |id, (bit, value)| {
                    id | (u16::from(*value > 128) << bit)
                })
            })
            .collect();
        let repeated = ids.windows(2).filter(|w| w[0] == w[1]).count();
        std::fs::write(
            path.with_extension("frames.json"),
            serde_json::to_vec(&ids).unwrap(),
        )
        .unwrap();
        println!(
            "{fps} FPS result: frames={frames}, duration={duration:.3}s, burned-in duplicates={repeated}/{}, window updates={updates}, file={}",
            ids.len(),
            path.display()
        );
        validate_video(&encoder, &path, true).unwrap();
    }

    #[test]
    #[ignore]
    fn native_recording_saves_all_formats_with_audio_and_excludes_pause() {
        use crate::audio::AudioEngine;
        let (displays, _) = crate::platform::sources().unwrap();
        let display = displays.first().unwrap();
        let shared = Arc::new(AudioShared::default());
        shared.tracks[0].gain.store(100, Ordering::Relaxed);
        shared.tracks[1].gain.store(100, Ordering::Relaxed);
        let mut audio = AudioEngine::new(shared.clone());
        let errors = audio.reopen("", "");
        println!("Audio setup: {errors:?}");
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/capture-tests");
        let (ready, window_ready) = mpsc::sync_channel(1);
        let window_thread = thread::spawn(move || unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            let handle = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                crate::platform::wide("STATIC").as_ptr(),
                crate::platform::wide("AirScreen Capture Test").as_ptr(),
                WS_OVERLAPPEDWINDOW,
                60,
                60,
                640,
                400,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            assert!(!handle.is_null());
            ShowWindow(handle, SW_SHOWNOACTIVATE);
            ready
                .send((
                    handle as usize,
                    windows_sys::Win32::System::Threading::GetCurrentThreadId(),
                ))
                .unwrap();
            let mut message = MSG::default();
            while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            DestroyWindow(handle);
        });
        let (test_window, window_thread_id) = window_ready.recv().unwrap();
        for format in 0..4 {
            let config = Config {
                output: folder.clone(),
                format,
                fps: 0,
                source: 2,
                region_preset: 0,
                region_size: (320, 240),
                ..Config::default()
            };
            let region = Arc::new(Mutex::new(Region {
                x: display.bounds.x + 40,
                y: display.bounds.y + 40,
                width: 320,
                height: 240,
            }));
            let session = Session::start(
                config,
                if format == 0 {
                    Target::Window(test_window)
                } else {
                    Target::Display(display.monitor)
                },
                if format < 2 {
                    None
                } else {
                    Some(region.clone())
                },
                display.bounds,
                shared.clone(),
            )
            .unwrap();
            match recording_event(&session) {
                Event::Started => {}
                Event::Failed(error) => panic!("{error}"),
                _ => panic!("Unexpected event"),
            }
            thread::sleep(Duration::from_millis(650));
            shared.clock.lock().unwrap().pause();
            let paused = shared.clock.lock().unwrap().elapsed();
            thread::sleep(Duration::from_millis(600));
            assert_eq!(paused, shared.clock.lock().unwrap().elapsed());
            shared.clock.lock().unwrap().resume();
            region.lock().unwrap().x += 200;
            thread::sleep(Duration::from_millis(650));
            shared.clock.lock().unwrap().stop();
            session.stop.store(true, Ordering::Relaxed);
            match recording_event(&session) {
                Event::Finished(path) => {
                    assert!(std::fs::metadata(&path).unwrap().len() > 1000);
                    let probe = find_encoder().unwrap().with_file_name("ffprobe.exe");
                    let result = Command::new(probe)
                        .args([
                            "-v",
                            "error",
                            "-show_streams",
                            "-show_format",
                            "-of",
                            "json",
                        ])
                        .arg(&path)
                        .output()
                        .unwrap();
                    assert!(result.status.success());
                    let data: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
                    let streams = data["streams"].as_array().unwrap();
                    let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
                    assert_eq!(video["width"], 320);
                    assert_eq!(video["height"], 240);
                    assert!(streams.iter().any(|s| s["codec_type"] == "audio"));
                    let duration: f64 = data["format"]["duration"]
                        .as_str()
                        .unwrap()
                        .parse()
                        .unwrap();
                    assert!(
                        (1.2..1.65).contains(&duration),
                        "Pause leaked into video: {duration}"
                    );
                    let decoded = command(&find_encoder().unwrap())
                        .arg("-i")
                        .arg(&path)
                        .args(["-f", "null", "-"])
                        .output()
                        .unwrap();
                    assert!(
                        decoded.status.success(),
                        "{}",
                        String::from_utf8_lossy(&decoded.stderr)
                    );
                    println!("Verified {}: {duration:.3}s", path.display());
                }
                Event::Failed(error) => panic!("{error}"),
                _ => panic!("Unexpected event"),
            }
        }
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                window_thread_id,
                windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT,
                0,
                0,
            );
        }
        window_thread.join().unwrap();
    }
}
