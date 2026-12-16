use super::Event;
use crate::settings::{Config, ENCODERS, FPS};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    os::windows::{io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub(super) struct Watchdog {
    deadline: Arc<Mutex<Option<(Instant, bool, Instant)>>>,
    done: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Watchdog {
    pub(super) fn new(child: &Child, stop: Arc<AtomicBool>) -> Result<Self, String> {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        let handle = child
            .as_handle()
            .try_clone_to_owned()
            .map_err(|e| e.to_string())?;
        let deadline = Arc::new(Mutex::new(None::<(Instant, bool, Instant)>));
        let done = Arc::new(AtomicBool::new(false));
        let timer = deadline.clone();
        let finished = done.clone();
        let worker = thread::spawn(move || {
            while !finished.load(Ordering::Acquire) {
                let mut deadline = timer.lock().unwrap();
                if deadline.is_some_and(|(at, interruptible, started)| {
                    Instant::now() >= at
                        || (interruptible
                            && stop.load(Ordering::Relaxed)
                            && started.elapsed() >= Duration::from_millis(250))
                }) {
                    unsafe {
                        windows_sys::Win32::System::Threading::TerminateProcess(
                            handle.as_raw_handle(),
                            1,
                        );
                    }
                    *deadline = None;
                    break;
                }
                drop(deadline);
                thread::sleep(Duration::from_millis(10));
            }
        });
        Ok(Self {
            deadline,
            done,
            worker: Some(worker),
        })
    }

    pub(super) fn arm(&self, timeout: Duration, interruptible: bool) {
        *self.deadline.lock().unwrap() =
            Some((Instant::now() + timeout, interruptible, Instant::now()));
    }

    pub(super) fn disarm(&self) {
        *self.deadline.lock().unwrap() = None;
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct EncoderOwner {
    pub(super) pid: u32,
    pub(super) created: u64,
    #[serde(default)]
    pub(super) native: bool,
}

pub(super) fn process_created(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Result<u64, String> {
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

pub(super) fn spawn_encoder(cmd: &mut Command, work: &Path) -> Result<Child, String> {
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

pub(super) fn find_gpu_encoder() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("AIRSCREEN_NVENC") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.extend([
                parent.join("tools/nvenc/NVEncC64.exe"),
                parent.join("nvenc/NVEncC64.exe"),
            ]);
        }
    }
    candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/nvenc/NVEncC64.exe"));
    candidates.into_iter().find(|path| path.is_file())
}

pub(super) fn run_gpu_progress(
    cmd: &mut Command,
    cancel: Arc<AtomicBool>,
    events: &mpsc::Sender<Event>,
) -> Result<u64, String> {
    use std::sync::atomic::AtomicU64;
    if cancel.load(Ordering::Relaxed) {
        return Err("Processing cancelled".into());
    }
    let mut child = cmd
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let heartbeat = Arc::new(Mutex::new(Instant::now()));
    let frames = Arc::new(AtomicU64::new(0));
    let pulse = heartbeat.clone();
    let written = frames.clone();
    let events = events.clone();
    let mut stderr = child.stderr.take().unwrap();
    let reader = thread::spawn(move || {
        let mut log = Vec::new();
        let mut line = Vec::new();
        let mut buffer = [0u8; 4096];
        let mut percent = -1.0f32;
        while let Ok(count) = stderr.read(&mut buffer) {
            if count == 0 {
                break;
            }
            log.extend_from_slice(&buffer[..count]);
            if log.len() > 65536 {
                log.drain(..log.len() - 65536);
            }
            for byte in &buffer[..count] {
                if *byte == b'\r' || *byte == b'\n' {
                    let text = String::from_utf8_lossy(&line);
                    let progress = text.find("%]").and_then(|end| {
                        text[..end]
                            .rfind('[')
                            .and_then(|start| text[start + 1..end].trim().parse::<f32>().ok())
                    });
                    if let Some(value) =
                        progress.filter(|value| value.is_finite() && *value > percent)
                    {
                        percent = value;
                        *pulse.lock().unwrap() = Instant::now();
                        let _ =
                            events.send(Event::Progress("Smoothing", Some(value.clamp(0.0, 99.0))));
                    }
                    if (progress.is_some() || text.trim_start().starts_with("encoded "))
                        && let Some(count) = text.find(" frames").and_then(|end| {
                            text[..end].split_whitespace().last()?.parse::<u64>().ok()
                        })
                    {
                        if count > written.load(Ordering::Relaxed) {
                            *pulse.lock().unwrap() = Instant::now();
                        }
                        written.store(count, Ordering::Release);
                    }
                    line.clear();
                } else {
                    if line.len() >= 8192 {
                        line.clear();
                    }
                    line.push(*byte);
                }
            }
        }
        String::from_utf8_lossy(&log).into_owned()
    });
    let outcome = loop {
        if cancel.load(Ordering::Relaxed)
            || heartbeat.lock().unwrap().elapsed() > Duration::from_secs(120)
        {
            let _ = child.kill();
            let _ = child.wait();
            break Err(if cancel.load(Ordering::Relaxed) {
                "Processing cancelled"
            } else {
                "GPU processing stopped making progress"
            }
            .to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(error.to_string());
            }
        }
    };
    let log = reader.join().map_err(|_| "GPU progress reader stopped")?;
    if !outcome?.success() {
        return Err(if log.trim().is_empty() {
            "GPU processing failed".into()
        } else {
            log.trim().to_owned()
        });
    }
    let count = frames.load(Ordering::Acquire);
    if count == 0 {
        return Err("GPU encoder produced no frames".into());
    }
    Ok(count)
}

pub(super) fn command(encoder: &Path) -> Command {
    let mut command = Command::new(encoder);
    command.creation_flags(0x08000000);
    command.args(["-hide_banner", "-loglevel", "error", "-y"]);
    command
}

pub(super) fn run_progress(
    cmd: &mut Command,
    work: Option<&Path>,
    cancel: Option<Arc<AtomicBool>>,
    progress: Option<(&mpsc::Sender<Event>, &'static str, Option<u64>)>,
    input: Option<PipedInput>,
) -> Result<u64, String> {
    let report = progress.map(|(events, stage, total)| (events.clone(), stage, total));
    if let Some((events, stage, total)) = &report {
        let _ = events.send(Event::Progress(stage, total.map(|_| 0.0)));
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
    let heartbeat = Arc::new(Mutex::new(Instant::now()));
    let pulse = heartbeat.clone();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut feeder = input.map(|input| {
        let decoded = decoder.as_mut().unwrap().0.stdout.take().unwrap();
        let encoded = child.stdin.take().unwrap();
        let flag = cancel.clone().unwrap_or_default();
        thread::spawn(move || (input.feed)(decoded, encoded, flag))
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
                if frame > frames {
                    *pulse.lock().unwrap() = Instant::now();
                }
                frames = frame;
                if let Some((events, stage, total)) = &report {
                    let percent = total
                        .filter(|n| *n > 0)
                        .map(|n| (frame as f64 * 100.0 / n as f64).clamp(0.0, 99.0) as f32);
                    let _ = events.send(Event::Progress(stage, percent));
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
        if heartbeat.lock().unwrap().elapsed() > Duration::from_secs(120) {
            let _ = child.kill();
            if let Some(decoder) = &mut decoder {
                let _ = decoder.0.kill();
            }
            let _ = child.wait();
            break Err("FFmpeg stopped making progress".to_string());
        }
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
    if !outcome.as_ref().is_ok_and(|status| status.success())
        && let Some(decoder) = &mut decoder
    {
        let _ = decoder.0.kill();
    }
    let decoder_watchdog = decoder
        .as_ref()
        .map(|decoder| Watchdog::new(&decoder.0, Arc::default()))
        .transpose()?;
    if let Some(watchdog) = &decoder_watchdog {
        watchdog.arm(Duration::from_secs(8), false);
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
    if !outcome.success() && !error.trim().is_empty() {
        return Err(error.trim().to_owned());
    }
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

struct Decoder(Child);

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(super) fn video_info(encoder: &Path, path: &Path) -> Result<(f64, (u32, u32)), String> {
    let child = command(encoder)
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
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let watchdog = Watchdog::new(&child, Arc::default())?;
    watchdog.arm(Duration::from_secs(15), false);
    let result = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    watchdog.disarm();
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

pub(super) fn video_options(
    cmd: &mut Command,
    codec: &str,
    size: (u32, u32),
    bitrate: u32,
    config: &Config,
) {
    let quality = config.recording_quality();
    let lossless = config.frame_generation_lossless();
    let scaling = if quality.is_some() || lossless {
        "lanczos"
    } else {
        "fast_bilinear"
    };
    let pixel_format = if lossless || (quality.is_some() && !config.frame_generation_optimized()) {
        match codec {
            "h264_nvenc" | "libx264" | "libvpx-vp9" => "yuv444p",
            "ffv1" => "bgr0",
            _ => "yuv420p",
        }
    } else {
        "yuv420p"
    };
    cmd.args(["-an", "-vf", &format!("scale={}:{}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags={scaling},pad={}:{}:(ow-iw)/2:(oh-ih)/2,setsar=1", size.0, size.1, size.0, size.1), "-c:v", codec, "-b:v", &format!("{}M", if quality.is_some() || lossless { 0 } else { bitrate }), "-pix_fmt", pixel_format, "-bf", "0"]);
    match codec {
        "libx264" => {
            cmd.args([
                "-preset",
                if quality.is_some() {
                    "veryfast"
                } else {
                    "ultrafast"
                },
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
    if lossless {
        match codec {
            "h264_nvenc" => {
                cmd.args(["-tune", "lossless", "-rc", "constqp", "-qp", "0"]);
            }
            "libx264" => {
                cmd.args(["-qp", "0"]);
            }
            "h264_qsv" => {
                cmd.args(["-global_quality", "1"]);
            }
            "h264_amf" => {
                cmd.args(["-rc", "cqp", "-qp_i", "0", "-qp_p", "0", "-qp_b", "0"]);
            }
            "libvpx-vp9" => {
                cmd.args(["-lossless", "1"]);
            }
            "ffv1" => {
                cmd.args(["-g", "1"]);
            }
            _ => {}
        }
    } else if let Some(quality) = quality {
        let quality = quality.to_string();
        match codec {
            "h264_nvenc" => {
                cmd.args(["-preset", "p4", "-tune", "hq"]);
                if config.frame_generation_optimized() {
                    cmd.args(["-rc", "vbr", "-cq", &quality]);
                } else {
                    cmd.args(["-rc", "constqp", "-qp", &quality]);
                }
            }
            "libx264" => {
                cmd.args(["-crf", &quality]);
            }
            "h264_qsv" => {
                cmd.args(["-global_quality", &quality]);
            }
            "h264_amf" => {
                cmd.args([
                    "-rc", "cqp", "-qp_i", &quality, "-qp_p", &quality, "-qp_b", &quality,
                ]);
            }
            "libvpx-vp9" => {
                cmd.args(["-crf", &quality]);
            }
            "mpeg4" => {
                cmd.args(["-q:v", "2"]);
            }
            _ => {}
        }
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
            config,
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

pub(super) fn select_encoder(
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
        } else if config.frame_generation_lossless() {
            ("ffv1", "CPU FFV1")
        } else {
            ("mpeg4", "MPEG-4")
        };
        if config.frame_generation_optimized() {
            probe_encoder(encoder, codec, config, input, stop)?;
        }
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

type FrameFeeder = Box<
    dyn FnOnce(
            std::process::ChildStdout,
            std::process::ChildStdin,
            Arc<AtomicBool>,
        ) -> Result<(), String>
        + Send,
>;

pub(super) struct PipedInput {
    pub(super) decoder: Command,
    pub(super) feed: FrameFeeder,
}

pub(super) fn native_owner(work: &Path) -> Result<(), String> {
    let owner = EncoderOwner {
        pid: std::process::id(),
        created: process_created(unsafe {
            windows_sys::Win32::System::Threading::GetCurrentProcess()
        })?,
        native: true,
    };
    let mut metadata = File::create(work.join("encoder.json")).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut metadata, &owner).map_err(|e| e.to_string())?;
    metadata.sync_all().map_err(|e| e.to_string())
}

pub(super) fn validate_video(encoder: &Path, path: &Path, audio: bool) -> Result<u64, String> {
    validate_video_with_cancel(encoder, path, audio, None)
}

pub(super) fn validate_video_with_cancel(
    encoder: &Path,
    path: &Path,
    audio: bool,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<u64, String> {
    validate_video_inner(encoder, path, audio, cancel, false)
}

pub(super) fn validate_gpu_video(
    encoder: &Path,
    path: &Path,
    cancel: Arc<AtomicBool>,
) -> Result<u64, String> {
    validate_video_inner(encoder, path, false, Some(cancel), true)
}

fn validate_video_inner(
    encoder: &Path,
    path: &Path,
    audio: bool,
    cancel: Option<Arc<AtomicBool>>,
    gpu: bool,
) -> Result<u64, String> {
    let mut cmd = command(encoder);
    if gpu {
        cmd.args(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]);
    }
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
