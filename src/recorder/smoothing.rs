use super::{
    Clip, Event,
    encoder::{
        PipedInput, command, find_gpu_encoder, run_gpu_progress, run_progress, validate_gpu_video,
        validate_video_with_cancel, video_info,
    },
    storage::{publish_file, regular},
};
use crate::settings::FPS;
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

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
    let mut read = 0;
    while frames == 0 || read < frames {
        if cancel.load(Ordering::Relaxed) {
            return Err("Processing cancelled".into());
        }
        let mut first = [0u8; 1];
        match decoded.read(&mut first) {
            Ok(0) if frames == 0 => break,
            Ok(1) => original[0] = first[0],
            Ok(_) => return Err("The original video ended early".into()),
            Err(error) => return Err(error.to_string()),
        }
        decoded
            .read_exact(&mut original[1..])
            .map_err(|e| format!("Could not read the original video frame: {e}"))?;
        if fruc.process(&original, &mut generated)? {
            encoded.write_all(&generated).map_err(|e| e.to_string())?;
        }
        encoded.write_all(&original).map_err(|e| e.to_string())?;
        read += 1;
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Processing cancelled".into());
    }
    if read > 0 {
        encoded.write_all(&original).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(super) fn smooth_clip(
    encoder: &Path,
    clip: &Clip,
    method: usize,
    cancel: Arc<AtomicBool>,
    events: &mpsc::Sender<Event>,
) -> Result<PathBuf, String> {
    if !regular(&clip.path, false) || clip.frames == 0 || !FPS.contains(&clip.fps) {
        return Err("The original recording is unavailable".into());
    }
    let extension = clip
        .path
        .extension()
        .and_then(|value| value.to_str())
        .ok_or("Unsupported video format")?
        .to_ascii_lowercase();
    process_video(
        encoder,
        clip,
        method,
        VideoOptions {
            denominator: 1,
            extension: &extension,
            quality: 0,
            output: None,
            rotated: false,
            offset: None,
        },
        cancel,
        events,
    )
}

pub(super) fn smooth_file(
    encoder: &Path,
    path: &Path,
    output: &Path,
    format: usize,
    quality: usize,
    cancel: Arc<AtomicBool>,
    events: &mpsc::Sender<Event>,
) -> Result<PathBuf, String> {
    use super::encoder::Watchdog;
    use std::{
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        time::Duration,
    };
    if !regular(path, false) {
        return Err("Video file is unavailable".into());
    }
    let probe = encoder.with_file_name("ffprobe.exe");
    let child = Command::new(probe).creation_flags(0x08000000)
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=avg_frame_rate,r_frame_rate,nb_frames,duration,start_time:stream_side_data=rotation:format=duration,start_time", "-of", "json"])
        .arg(path).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("Could not open ffprobe: {e}"))?;
    let watchdog = Watchdog::new(&child, cancel.clone())?;
    watchdog.arm(Duration::from_secs(30), true);
    let probed = child.wait_with_output().map_err(|e| e.to_string())?;
    watchdog.disarm();
    if cancel.load(Ordering::Relaxed) {
        return Err("Processing cancelled".into());
    }
    if !probed.status.success() {
        return Err("Could not read this video".into());
    }
    let info: serde_json::Value =
        serde_json::from_slice(&probed.stdout).map_err(|e| e.to_string())?;
    let stream = info["streams"]
        .get(0)
        .ok_or("This file has no video stream")?;
    let rate = |key: &str| {
        stream[key]
            .as_str()
            .and_then(|s| s.split_once('/'))
            .and_then(|(n, d)| Some((n.parse::<u32>().ok()?, d.parse::<u32>().ok()?)))
            .filter(|(n, d)| *n > 0 && *d > 0 && f64::from(*n) / f64::from(*d) <= 1000.0)
    };
    let (mut fps, mut denominator) = rate("avg_frame_rate")
        .or_else(|| rate("r_frame_rate"))
        .ok_or("Could not read the frame rate")?;
    let (mut a, mut b) = (fps, denominator);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    fps /= a;
    denominator /= a;
    let rotated = stream["side_data_list"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["rotation"]
                .as_i64()
                .is_some_and(|angle| angle.rem_euclid(180) == 90)
        })
    });
    let start = |value: &serde_json::Value| {
        value
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite())
            .unwrap_or(0.0)
    };
    let offset = (start(&stream["start_time"]) - start(&info["format"]["start_time"])).max(0.0);
    let frames = stream["nb_frames"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| {
            let duration = stream["duration"]
                .as_str()
                .or_else(|| info["format"]["duration"].as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);
            (duration * f64::from(fps) / f64::from(denominator))
                .round()
                .max(0.0) as u64
        });
    let extension = ["mp4", "webm", "avi", "mkv"]
        .get(format)
        .ok_or("Unsupported output format")?;
    process_video(
        encoder,
        &Clip {
            path: path.to_path_buf(),
            fps,
            frames,
        },
        1,
        VideoOptions {
            denominator,
            extension,
            quality: quality.min(2),
            output: Some(output),
            rotated,
            offset: Some(offset),
        },
        cancel,
        events,
    )
}

struct VideoOptions<'a> {
    denominator: u32,
    extension: &'a str,
    quality: usize,
    output: Option<&'a Path>,
    rotated: bool,
    offset: Option<f64>,
}

fn process_video(
    encoder: &Path,
    clip: &Clip,
    method: usize,
    options: VideoOptions<'_>,
    cancel: Arc<AtomicBool>,
    events: &mpsc::Sender<Event>,
) -> Result<PathBuf, String> {
    let VideoOptions {
        denominator,
        extension,
        quality,
        output,
        rotated,
        offset: video_offset,
    } = options;
    let imported = output.is_some();
    let target = clip.fps.checked_mul(2).ok_or("Invalid frame rate")?;
    let rate = if denominator == 1 {
        target.to_string()
    } else {
        format!("{target}/{denominator}")
    };
    let cq = [18, 23, 28][quality].to_string();
    let frames = clip.frames.checked_mul(2).ok_or("Recording is too long")?;
    if !["mp4", "mkv", "webm", "avi"].contains(&extension) {
        return Err("Unsupported video format".into());
    }
    let folder = output
        .or_else(|| clip.path.parent())
        .ok_or("Missing save folder")?;
    let stem = format!(
        "{}_smooth_{}fps",
        clip.path
            .file_stem()
            .ok_or("Invalid file name")?
            .to_string_lossy(),
        rate.replace('/', "-")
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
        let (offset, mut size) = video_info(encoder, &clip.path)?;
        let offset = video_offset.unwrap_or(offset);
        if rotated {
            size = (size.1, size.0);
        }
        let even_input = size.0 % 2 == 0 && size.1 % 2 == 0;
        if imported {
            size = (size.0 + size.0 % 2, size.1 + size.1 % 2);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("Processing cancelled".into());
        }
        let pixels = u64::from(size.0) * u64::from(size.1);
        let pixel_rate = pixels * u64::from(target) / u64::from(denominator);
        let av1_level = if pixels <= 8_912_896 && pixel_rate <= 534_773_760 {
            "5.1"
        } else if pixels <= 8_912_896 && pixel_rate <= 1_069_547_520 {
            "5.2"
        } else {
            "6.3"
        };
        let mut gpu_fallback = false;
        let native = if method == 1 && !rotated && even_input {
            let result = find_gpu_encoder()
                .ok_or_else(|| {
                    let error = "NVEncC is unavailable; run setup-encoder.ps1".to_owned();
                    let _ = events.send(Event::Diagnostic(error.clone()));
                    error
                })
                .and_then(|backend| {
                    let codec = if extension == "webm" { "hevc" } else { "h264" };
                    let mut last_error = String::new();
                    for hardware_decode in [true, false] {
                        if cancel.load(Ordering::Relaxed) {
                            return Err("Processing cancelled".into());
                        }
                        let detail = if hardware_decode {
                            "NVDEC → CUDA / VRAM → FRUC → NVENC"
                        } else {
                            "CPU decode → CUDA / VRAM → FRUC → NVENC"
                        };
                        let _ = events.send(Event::Encoder(
                            "NVIDIA Frame Generation".into(),
                            detail.into(),
                        ));
                        let mut cmd = std::process::Command::new(&backend);
                        cmd.args([if hardware_decode { "--avhw" } else { "--avsw" }, "-i"])
                            .arg(&clip.path)
                            .args([
                                "--vpp-fruc",
                                "double",
                                "--codec",
                                codec,
                                "--qvbr",
                                &cq,
                                "--preset",
                                "p4",
                                "--bframes",
                                "0",
                                "--cuda-schedule",
                                "spin",
                                "--avsync",
                                "forcecfr",
                                "--fps",
                                &format!("{}/{denominator}", clip.fps),
                                "--log-level",
                                "error,core_progress=info,core_result=info",
                                "--log-opt",
                                "color=off",
                                "--output-format",
                                if extension == "webm" { "raw" } else { "mp4" },
                            ]);

                        let stage = partial.with_extension(if extension == "webm" {
                            "gpu.hevc"
                        } else {
                            "gpu.mp4"
                        });
                        if extension == "webm" {
                            cmd.arg("--lossless");
                        }
                        let result = (|| {
                            let count = run_gpu_progress(
                                cmd.arg("-o").arg(&stage),
                                cancel.clone(),
                                events,
                            )?;
                            let _ = events.send(Event::Progress("Smoothing", None));
                            let mut export = command(encoder);
                            if extension == "webm" {
                                export
                                    .args([
                                        "-hwaccel",
                                        "cuda",
                                        "-hwaccel_output_format",
                                        "cuda",
                                        "-r",
                                        &rate,
                                        "-i",
                                    ])
                                    .arg(&stage)
                                    .arg("-i")
                                    .arg(&clip.path)
                                    .args([
                                        "-map",
                                        "0:v:0",
                                        "-map",
                                        "1:a?",
                                        "-vf",
                                        &format!("setpts=PTS+{offset:.12}/TB"),
                                        "-c:v",
                                        "av1_nvenc",
                                        "-preset",
                                        "p4",
                                        "-cq",
                                        &cq,
                                        "-b:v",
                                        "0",
                                        "-bf",
                                        "0",
                                        "-level",
                                        av1_level,
                                        "-c:a",
                                        if imported { "libopus" } else { "copy" },
                                        "-fps_mode",
                                        "passthrough",
                                        "-enc_time_base:v",
                                        &format!(
                                            "1/{}",
                                            target
                                                .checked_mul(1000)
                                                .ok_or("Unsupported frame rate")?
                                        ),
                                    ]);
                            } else {
                                export
                                    .args(["-itsoffset", &format!("{offset:.12}"), "-i"])
                                    .arg(&stage)
                                    .arg("-i")
                                    .arg(&clip.path)
                                    .args([
                                        "-map",
                                        "0:v:0",
                                        "-map",
                                        "1:a?",
                                        "-c:v",
                                        "copy",
                                        "-c:a",
                                        if imported {
                                            if extension == "avi" {
                                                "libmp3lame"
                                            } else {
                                                "aac"
                                            }
                                        } else {
                                            "copy"
                                        },
                                    ]);
                                if extension == "mp4" {
                                    export.args([
                                        "-movflags",
                                        "+faststart",
                                        "-video_track_timescale",
                                        &target
                                            .checked_mul(1000)
                                            .ok_or("Unsupported frame rate")?
                                            .to_string(),
                                    ]);
                                }
                            }
                            if imported {
                                export.args(["-b:a", "192k"]);
                            }
                            let exported = run_progress(
                                export.arg(&partial),
                                None,
                                Some(cancel.clone()),
                                None,
                                None,
                            )?;
                            if exported != count {
                                return Err("GPU export did not preserve all frames".into());
                            }
                            Ok(count)
                        })();
                        let _ = std::fs::remove_file(&stage);
                        match result {
                            Ok(count) => return Ok(count),
                            Err(error) => {
                                if !cancel.load(Ordering::Relaxed) {
                                    let _ = events
                                        .send(Event::Diagnostic(format!("{detail}\n{error}")));
                                }
                                last_error = error;
                            }
                        }
                    }
                    Err(last_error)
                });
            match result {
                Ok(count) => Some(count),
                Err(_) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Processing cancelled".into());
                    }
                    gpu_fallback = true;
                    None
                }
            }
        } else {
            if method == 1 {
                gpu_fallback = true;
                let _ = events.send(Event::Diagnostic(format!(
                    "Compatibility mode: {}x{}, rotated: {rotated}",
                    size.0, size.1
                )));
            }
            None
        };
        let written = if let Some(count) = native {
            count
        } else {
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
                target.checked_mul(1000).ok_or("Unsupported frame rate")?
            };
            cmd.args(["-xerror", "-i"]).arg(&clip.path);
            let original_frames = if imported { 0 } else { clip.frames };
            let input = if method == 1 {
                cmd.args([
                    "-f",
                    "rawvideo",
                    "-pixel_format",
                    "nv12",
                    "-video_size",
                    &format!("{}x{}", size.0, size.1),
                    "-framerate",
                    &rate,
                    "-i",
                    "pipe:0",
                ]);
                let mut decoder = command(encoder);
                decoder.args(["-xerror", "-i"]).arg(&clip.path);
                if imported {
                    decoder.args([
                        "-vf",
                        &format!(
                            "fps={}/{denominator},pad=ceil(iw/2)*2:ceil(ih/2)*2",
                            clip.fps
                        ),
                    ]);
                }
                if !imported {
                    decoder.args(["-frames:v", &clip.frames.to_string()]);
                }
                decoder.args([
                    "-map",
                    "0:v:0",
                    "-an",
                    "-sn",
                    "-dn",
                    "-pix_fmt",
                    "nv12",
                    "-fps_mode",
                    "passthrough",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ]);
                Some(PipedInput {
                    decoder,
                    feed: Box::new(move |decoded, encoded, cancel| {
                        write_fruc(decoded, encoded, size, original_frames, cancel)
                    }),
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
                "-pix_fmt",
                "yuv420p",
                "-fps_mode",
                "passthrough",
                "-enc_time_base:v",
                &format!(
                    "{}/{timebase}",
                    if extension == "avi" { denominator } else { 1 }
                ),
            ]);
            if imported {
                cmd.args([
                    "-c:a",
                    match extension {
                        "webm" => "libopus",
                        "avi" => "libmp3lame",
                        _ => "aac",
                    },
                    "-b:a",
                    "192k",
                ]);
            } else {
                cmd.args(["-c:a", "copy"]);
            }
            let hardware_codec = if method == 1 && extension == "webm" {
                let _ = events.send(Event::Encoder(
                    "Nvidia Frame Generation".into(),
                    "Checking GPU AV1".into(),
                ));
                let mut probe = command(encoder);
                probe.args([
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=size={}x{}:rate={rate}", size.0, size.1),
                    "-frames:v",
                    "1",
                    "-c:v",
                    "av1_nvenc",
                    "-f",
                    "null",
                    "-",
                ]);
                match run_progress(&mut probe, None, Some(cancel.clone()), None, None) {
                    Ok(1) => Some("av1_nvenc"),
                    _ if cancel.load(Ordering::Relaxed) => {
                        return Err("Processing cancelled".into());
                    }
                    _ => None,
                }
            } else if method == 1
                && (matches!(extension, "mp4" | "mkv")
                    || (imported && extension == "avi" && target > 65535))
            {
                Some("h264_nvenc")
            } else {
                None
            };
            match extension {
                "webm" if hardware_codec.is_none() => {
                    let _ = events.send(Event::Encoder(
                        if method == 1 {
                            "Nvidia Frame Generation"
                        } else {
                            "CPU VP9"
                        }
                        .into(),
                        if method == 1 {
                            "Encoding: CPU VP9 (GPU AV1 unavailable)"
                        } else {
                            ""
                        }
                        .into(),
                    ));
                    cmd.args([
                        "-c:v",
                        "libvpx-vp9",
                        "-crf",
                        &[24, 30, 36][quality].to_string(),
                        "-b:v",
                        "0",
                        "-cpu-used",
                        "4",
                        "-row-mt",
                        "1",
                    ]);
                }
                "avi" if hardware_codec.is_none() => {
                    let _ = events.send(Event::Encoder(
                        if method == 1 {
                            "Nvidia Frame Generation"
                        } else {
                            "CPU MPEG-4"
                        }
                        .into(),
                        if method == 1 {
                            "Encoding: CPU MPEG-4"
                        } else {
                            ""
                        }
                        .into(),
                    ));
                    cmd.args([
                        "-c:v",
                        "mpeg4",
                        "-q:v",
                        &[2, 4, 7][quality].to_string(),
                        "-bf",
                        "0",
                    ]);
                }
                _ if hardware_codec.is_some() => {
                    let _ = events.send(Event::Encoder(
                        "Nvidia Frame Generation".into(),
                        if extension == "webm" {
                            "Encoding: GPU AV1"
                        } else {
                            "Encoding: GPU H.264"
                        }
                        .into(),
                    ));
                    cmd.args([
                        "-c:v",
                        hardware_codec.unwrap(),
                        "-preset",
                        "p4",
                        "-cq",
                        &cq,
                        "-b:v",
                        "0",
                        "-bf",
                        "0",
                    ]);
                    if hardware_codec == Some("av1_nvenc") {
                        cmd.args(["-level", av1_level]);
                    }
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
                    &timebase.to_string(),
                ]);
            }
            if gpu_fallback {
                let _ = events.send(Event::Encoder(
                    "NVIDIA Frame Generation".into(),
                    "Compatibility mode".into(),
                ));
            }
            run_progress(
                cmd.arg(&partial),
                None,
                Some(cancel.clone()),
                Some((events, "Smoothing", (frames > 0).then_some(frames))),
                input,
            )?
        };
        let expected = if native.is_some() {
            frames.saturating_sub(1)
        } else {
            frames
        };
        if written == 0 || (!imported && written != expected) {
            return Err("Smoothing did not preserve all video frames".into());
        }
        let _ = events.send(Event::Progress("Smoothing", None));
        let checked = if native.is_some() {
            validate_gpu_video(encoder, &partial, cancel.clone())?
        } else {
            validate_video_with_cancel(encoder, &partial, false, Some(cancel.clone()))?
        };
        if checked != written {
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
