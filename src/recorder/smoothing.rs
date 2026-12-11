use super::{
    Clip, Event,
    encoder::{PipedInput, command, run_progress, validate_video_with_cancel, video_info},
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
        let original_frames = clip.frames;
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
            "-c:a",
            "copy",
            "-pix_fmt",
            "yuv420p",
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            &format!("1/{timebase}"),
        ]);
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
                &format!("color=size={}x{}:rate={target}", size.0, size.1),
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
                _ if cancel.load(Ordering::Relaxed) => return Err("Processing cancelled".into()),
                _ => None,
            }
        } else if method == 1 && matches!(extension.as_str(), "mp4" | "mkv") {
            Some("h264_nvenc")
        } else {
            None
        };
        match extension.as_str() {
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
                cmd.args(["-c:v", "mpeg4", "-q:v", "2", "-bf", "0"]);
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
                    "18",
                    "-b:v",
                    "0",
                    "-bf",
                    "0",
                ]);
                if hardware_codec == Some("av1_nvenc") {
                    let pixels = u64::from(size.0) * u64::from(size.1);
                    let rate = pixels * u64::from(target);
                    let level = if pixels <= 8_912_896 && rate <= 534_773_760 {
                        "5.1"
                    } else if pixels <= 8_912_896 && rate <= 1_069_547_520 {
                        "5.2"
                    } else {
                        "6.3"
                    };
                    cmd.args(["-level", level]);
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
