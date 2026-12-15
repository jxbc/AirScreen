use super::{
    Clip, Event, Recorded,
    encoder::{EncoderOwner, command, process_created, run_progress, validate_video},
};
use crate::settings::{Config, ENCODERS, FPS};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::mpsc,
};

pub(super) const AUDIO_FILTER: &str = "alimiter=limit=0.97:level=false:latency=true,apad";

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct RecordingInfo {
    app: String,
    version: u32,
    format: usize,
    pub(super) sample_rate: u32,
    audio_bitrate: u32,
    #[serde(default)]
    pub(super) video_start_ms: u64,
    #[serde(default)]
    pub(super) fps: u32,
    #[serde(default)]
    pub(super) gpu_video: bool,
}

impl RecordingInfo {
    pub(super) fn new(config: &Config) -> Self {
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

pub(super) fn regular(path: &Path, directory: bool) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        m.file_attributes() & 0x400 == 0 && if directory { m.is_dir() } else { m.is_file() }
    })
}

pub(super) fn session_lock(work: &Path, create: bool) -> Result<File, String> {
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

pub(super) fn claim(work: &Path) -> Result<(File, RecordingInfo), String> {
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

pub(super) fn publish(work: &Path, partial: &Path, extension: &str) -> Result<PathBuf, String> {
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

pub(super) fn publish_file(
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

pub(super) fn cleanup(work: &Path, partial: &Path, lock: File) {
    let _ = std::fs::remove_file(work.join("session.json"));
    let _ = std::fs::remove_file(work.join("session.json.tmp"));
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

pub(super) fn recover(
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

pub(super) fn save_info(work: &Path, info: &RecordingInfo) -> Result<(), String> {
    let temporary = work.join("session.json.tmp");
    let mut metadata = File::create(&temporary).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut metadata, info).map_err(|e| e.to_string())?;
    metadata.sync_all().map_err(|e| e.to_string())?;
    drop(metadata);
    use windows_sys::Win32::Storage::FileSystem::*;
    let moved = unsafe {
        MoveFileExW(
            crate::platform::wide(&temporary.to_string_lossy()).as_ptr(),
            crate::platform::wide(&work.join("session.json").to_string_lossy()).as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

pub(super) fn finish_recording(
    config: &Config,
    work: &Path,
    lock: File,
    info: &RecordingInfo,
    recorded: Recorded,
    encoder: &Path,
    events: &mpsc::Sender<Event>,
) -> Result<(), String> {
    let Recorded {
        frames: sent,
        failure,
        mut diagnostic,
    } = recorded;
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
