use super::*;
use super::{
    capture::{Pixels, copy_frame},
    encoder::{
        EncoderOwner, PipedInput, command, run_progress, select_encoder, spawn_encoder,
        validate_video, video_options,
    },
    storage::{AUDIO_FILTER, RecordingInfo, publish, session_lock},
};
use crate::settings::{ENCODERS, FPS};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn recording_event(session: &Session) -> Event {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let event = session
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        match event {
            Event::Encoder(name, detail) => println!("Encoder: {name}. {detail}"),
            Event::Diagnostic(message) => println!("Diagnostic: {message}"),
            Event::Progress(_, _) | Event::Original(_, _) => {}
            event => return event,
        }
    }
}

#[test]
#[ignore]
fn native_piped_processing_preserves_frames_and_propagates_feeder_errors() {
    let encoder = find_encoder().unwrap();
    for fail in [false, true] {
        let mut decoder = command(&encoder);
        decoder.args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=16x16:rate=2",
            "-frames:v",
            "4",
            "-pix_fmt",
            "bgra",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let input = PipedInput {
            decoder,
            feed: Box::new(move |mut decoded, mut encoded, _| {
                if fail {
                    return Err("test feeder failure".into());
                }
                std::io::copy(&mut decoded, &mut encoded).map_err(|error| error.to_string())?;
                Ok(())
            }),
        };
        let mut cmd = command(&encoder);
        cmd.args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "bgra",
            "-video_size",
            "16x16",
            "-framerate",
            "2",
            "-i",
            "pipe:0",
            "-f",
            "null",
            "-",
        ]);
        let result = run_progress(&mut cmd, None, None, None, Some(input));
        if fail {
            assert_eq!(result.unwrap_err(), "test feeder failure");
        } else {
            assert_eq!(result.unwrap(), 4);
        }
    }
}

#[test]
#[ignore]
fn optimized_originals_keep_lossless_frames_and_publish_all_formats() {
    let encoder = find_encoder().unwrap();
    for (codec, format, pixel_format) in [
        ("h264_nvenc", 0, "yuv444p"),
        ("libx264", 0, "yuv444p"),
        ("libvpx-vp9", 1, "yuv444p"),
        ("ffv1", 2, "gbrp"),
        ("libx264", 3, "yuv444p"),
    ] {
        let (root, work, lock, _) = recovery_fixture(&format!("optimized-{codec}-{format}"));
        let config = Config {
            format,
            frame_generation_optimization: true,
            interpolate: true,
            smoothing_method: 1,
            ..Config::default()
        };
        let mut info = RecordingInfo::new(&config);
        info.fps = 60;
        info.video_start_ms = 533;
        let mut encode = command(&encoder);
        encode.args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=256x144:rate=60,format=bgra",
            "-frames:v",
            "92",
        ]);
        video_options(&mut encode, codec, (256, 144), 16, &config);
        let result = encode
            .args(["-force_key_frames", "expr:eq(n,32)"])
            .arg(work.join("video.mkv"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{codec}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let reference = command(&encoder)
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=256x144:rate=60,format=bgra",
                "-frames:v",
                "92",
                "-pix_fmt",
                pixel_format,
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(reference.status.success());
        let decoded = command(&encoder)
            .arg("-i")
            .arg(work.join("video.mkv"))
            .args(["-pix_fmt", pixel_format, "-f", "rawvideo", "pipe:1"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        assert_eq!(
            decoded.stdout.len(),
            reference.stdout.len(),
            "{codec} frame count"
        );
        assert!(
            decoded.stdout == reference.stdout,
            "{codec} changed decoded pixels"
        );
        std::fs::write(work.join("audio.pcm"), vec![0; 48000 * 2 * 4]).unwrap();
        let (tx, events) = mpsc::channel();
        super::storage::finish_recording(
            &config,
            &work,
            lock,
            &info,
            Recorded {
                frames: 60,
                failure: None,
                diagnostic: serde_json::json!({}),
            },
            &encoder,
            &tx,
        )
        .unwrap();
        let output = events
            .try_iter()
            .find_map(|event| match event {
                Event::Finished(path) => Some(path),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            output.extension().unwrap(),
            ["mp4", "webm", "avi", "mkv"][format]
        );
        assert_eq!(
            validate_video(&encoder, &output, true).unwrap(),
            60,
            "{codec} preroll trimming"
        );
        assert!(!work.exists());
        println!(
            "Verified optimized {codec} format {format}: {}",
            root.display()
        );
    }
}

#[test]
#[ignore]
fn compact_originals_reduce_size_and_keep_detail() {
    let encoder = find_encoder().unwrap();
    let source = "testsrc2=size=640x360:rate=30,format=bgra,drawgrid=width=16:height=16:thickness=1:color=red";
    for codec in ["h264_nvenc", "libx264", "libvpx-vp9", "mpeg4"] {
        let (root, _, lock, _) = recovery_fixture(&format!("compact-{codec}"));
        let mut sizes = Vec::new();
        for mode in [0, 1] {
            let config = Config {
                interpolate: true,
                smoothing_method: 1,
                frame_generation_optimization: true,
                frame_generation_quality: mode,
                ..Config::default()
            };
            let path = root.join(format!("{mode}.mkv"));
            let selected = if codec == "mpeg4" && mode == 0 {
                "ffv1"
            } else {
                codec
            };
            let mut cmd = command(&encoder);
            cmd.args(["-f", "lavfi", "-i", source, "-frames:v", "60"]);
            video_options(&mut cmd, selected, (640, 360), 16, &config);
            let output = cmd.arg(&path).output().unwrap();
            assert!(
                output.status.success(),
                "{selected}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(validate_video(&encoder, &path, false).unwrap(), 60);
            sizes.push(std::fs::metadata(&path).unwrap().len());
        }
        let output = Command::new(&encoder)
            .args(["-hide_banner", "-f", "lavfi", "-i", source, "-i"])
            .arg(root.join("1.mkv"))
            .args([
                "-lavfi",
                "[0:v]scale=640:360:flags=lanczos,format=yuv420p,settb=1/30,setpts=N[ref];[1:v]format=yuv420p,settb=1/30,setpts=N[test];[ref][test]ssim",
                "-frames:v",
                "60",
                "-f",
                "null",
                "-",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stderr);
        let ssim: f64 = text
            .rsplit_once("All:")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(ssim > 0.98, "{codec} SSIM: {ssim}");
        assert!(sizes[1] < sizes[0] * 3 / 4, "{codec}: {sizes:?}");
        println!(
            "{codec}: lossless={} compact={} SSIM={ssim}",
            sizes[0], sizes[1]
        );
        if codec == "h264_nvenc" {
            let clip = Clip {
                path: root.join("1.mkv"),
                fps: 30,
                frames: 60,
            };
            let (tx, _) = mpsc::channel();
            let smoothed =
                smooth_clip(&encoder, &clip, 1, Arc::new(AtomicBool::new(false)), &tx).unwrap();
            assert_eq!(validate_video(&encoder, &smoothed, false).unwrap(), 120);
            println!("Compact NVIDIA FG verified: {}", smoothed.display());
        }
        drop(lock);
    }
}

#[test]
#[ignore]
fn webm_smoothing_uses_gpu_av1_with_nvidia_and_preserves_audio() {
    let encoder = find_encoder().unwrap();
    let (root, _, lock, _) = recovery_fixture("webm-smoothing");
    let original = root.join("source.webm");
    let output = command(&encoder)
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1",
            "-c:v",
            "libvpx-vp9",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
            "-c:a",
            "libopus",
        ])
        .arg(&original)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let clip = Clip {
        path: original.clone(),
        fps: 30,
        frames: 30,
    };
    let audio_packets = |path: &std::path::Path| {
        let output = Command::new(encoder.with_file_name("ffprobe.exe"))
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_packets",
                "-show_data_hash",
                "sha256",
                "-show_entries",
                "packet=pts,duration,data_hash",
                "-of",
                "json",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let data: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let packets = data["packets"].as_array().unwrap();
        let start = packets[0]["pts"].as_i64().unwrap();
        packets
            .iter()
            .map(|packet| {
                serde_json::json!({
                    "hash": packet["data_hash"],
                    "duration": packet["duration"],
                    "pts": packet["pts"].as_i64().unwrap() - start,
                })
            })
            .collect::<Vec<_>>()
    };
    let audio = audio_packets(&original);
    for method in [0, 1] {
        let (tx, events) = mpsc::channel();
        let path = smooth_clip(
            &encoder,
            &clip,
            method,
            Arc::new(AtomicBool::new(false)),
            &tx,
        )
        .unwrap();
        let reports: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                Event::Encoder(name, detail) => Some((name, detail)),
                _ => None,
            })
            .collect();
        let native = reports
            .last()
            .is_some_and(|(_, detail)| detail.contains("FRUC → NVENC"));
        assert_eq!(
            validate_video(&encoder, &path, true).unwrap(),
            if native { 59 } else { 60 }
        );
        assert_eq!(audio_packets(&path), audio);
        let probe = Command::new(encoder.with_file_name("ffprobe.exe"))
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_streams",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let data: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        assert_eq!(
            data["streams"][0]["codec_name"],
            if method == 1 { "av1" } else { "vp9" }
        );
        let (start, _) = super::encoder::video_info(&encoder, &path).unwrap();
        let (original_start, _) = super::encoder::video_info(&encoder, &original).unwrap();
        assert!((start - original_start).abs() < 0.002);
        if method == 1 {
            assert!(
                reports
                    .iter()
                    .all(|(name, _)| name == "Nvidia Frame Generation"
                        || name == "NVIDIA Frame Generation")
            );
            assert!(reports.iter().any(
                |(_, detail)| detail == "Encoding: GPU AV1" || detail.contains("FRUC → NVENC")
            ));
        }
        println!(
            "WebM method={method}: {:?}, {} frames and unchanged Opus packets: {}",
            reports,
            if native { 59 } else { 60 },
            path.display()
        );
    }
    drop(lock);
}

#[test]
#[ignore]
fn region_recordings_keep_fine_color_detail() {
    let encoder = find_encoder().unwrap();
    let source =
        "testsrc2=size=160x96:rate=30,format=bgra,drawgrid=width=4:height=4:thickness=1:color=red";
    for codec in ["h264_nvenc", "libx264", "libvpx-vp9"] {
        let (root, _, lock, _) = recovery_fixture(&format!("region-detail-{codec}"));
        let config = Config {
            source: 2,
            ..Config::default()
        };
        let path = root.join("region.mkv");
        let mut cmd = command(&encoder);
        cmd.args(["-f", "lavfi", "-i", source, "-frames:v", "30"]);
        video_options(
            &mut cmd,
            codec,
            (160, 96),
            config.video_bitrate((160, 96)),
            &config,
        );
        let output = cmd.arg(&path).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(validate_video(&encoder, &path, false).unwrap(), 30);
        let probe = Command::new(encoder.with_file_name("ffprobe.exe"))
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=pix_fmt",
                "-of",
                "csv=p=0",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&probe.stdout).trim(), "yuv444p");
        let output = Command::new(&encoder)
            .args(["-hide_banner", "-f", "lavfi", "-i", source, "-i"])
            .arg(&path)
            .args(["-lavfi", "[0:v]scale=160:96:flags=lanczos,format=yuv444p,settb=1/30,setpts=N[ref];[1:v]settb=1/30,setpts=N[test];[ref][test]ssim", "-frames:v", "30", "-f", "null", "-"])
            .output().unwrap();
        assert!(output.status.success());
        let text = String::from_utf8_lossy(&output.stderr);
        let ssim: f64 = text
            .rsplit_once("All:")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(ssim > 0.99, "{codec}: {ssim}");
        println!(
            "160x96 region {codec}: SSIM={ssim}, {} bytes",
            std::fs::metadata(&path).unwrap().len()
        );
        drop(lock);
    }
}

#[test]
#[ignore]
fn native_gpu_records_selected_resolution_and_fps() {
    let encoder = find_encoder().unwrap();
    let (displays, _) = crate::platform::sources().unwrap();
    let display = displays.first().unwrap();
    for (resolution, fps_index) in [(0, 0), (2, 5), (2, 6), (2, 8), (3, 3), (4, 1), (5, 3)] {
        let (root, _, lock, _) = recovery_fixture(&format!("gpu-{resolution}-{fps_index}"));
        let config = Config {
            output: root,
            gpu_capture: true,
            encoder: if resolution == 0 { 0 } else { 1 },
            resolution,
            fps: fps_index,
            cursor: false,
            ..Config::default()
        };
        let size = config.output_size((display.bounds.width, display.bounds.height));
        let session = Session::start(
            config,
            Target::Display(display.monitor),
            None,
            display.bounds,
            Arc::new(AudioShared::default()),
        )
        .unwrap();
        let mut native = false;
        loop {
            match session
                .events
                .recv_timeout(Duration::from_secs(40))
                .unwrap()
            {
                Event::Encoder(name, detail) => {
                    println!("{name}: {detail}");
                    native |= name.starts_with("GPU ");
                }
                Event::Started => break,
                Event::Failed(error) => panic!("{error}"),
                _ => {}
            }
        }
        thread::sleep(Duration::from_secs(1));
        session.stop.store(true, Ordering::Relaxed);
        let path = match recording_event(&session) {
            Event::Finished(path) => path,
            Event::Failed(error) => panic!("{error}"),
            _ => panic!("Expected saved recording"),
        };
        assert!(native, "GPU path fell back to BGRA");
        let probe = Command::new(encoder.with_file_name("ffprobe.exe"))
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-count_frames",
                "-show_streams",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let data: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let stream = &data["streams"][0];
        assert_eq!(stream["width"], size.0);
        assert_eq!(stream["height"], size.1);
        assert_eq!(stream["r_frame_rate"], format!("{}/1", FPS[fps_index]));
        let frames = validate_video(&encoder, &path, true).unwrap();
        println!(
            "GPU verified: {}x{} at {} FPS, {frames} frames: {}",
            size.0,
            size.1,
            FPS[fps_index],
            path.display()
        );
        drop(session);
        drop(lock);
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
fn frame_copy_replaces_stale_pixels_for_full_rows_crops_and_empty_regions() {
    let source = Pixels {
        width: 4,
        height: 2,
        bytes: (0..32).collect(),
        ..Pixels::default()
    };
    let cases = [
        (0, 0, (4, 2), (0..32).collect::<Vec<_>>()),
        (
            0,
            1,
            (4, 2),
            [(16..32).collect::<Vec<_>>(), vec![0; 16]].concat(),
        ),
        (
            1,
            0,
            (2, 2),
            [(4..12).collect::<Vec<_>>(), (20..28).collect()].concat(),
        ),
        (4, 0, (2, 2), vec![0; 16]),
        (0, 2, (2, 2), vec![0; 16]),
    ];
    for (x, y, size, expected) in cases {
        let mut output = vec![255; size.0 as usize * size.1 as usize * 4];
        copy_frame(&source, x, y, size, &mut output);
        assert_eq!(output, expected, "crop {x},{y} at {size:?}");
    }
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
        use windows_sys::Win32::{Foundation::RECT, Graphics::Gdi::*, UI::WindowsAndMessaging::*};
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
                let brush = CreateSolidBrush(if index & (1 << bit) != 0 { 0xffffff } else { 0 });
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

#[test]
fn metadata_replacement_preserves_the_last_committed_session() {
    let (_, work, lock, mut info) = recovery_fixture("atomic-metadata");
    storage::save_info(&work, &info).unwrap();
    let original = std::fs::read(work.join("session.json")).unwrap();
    std::fs::write(work.join("session.json.tmp"), b"{broken").unwrap();
    assert_eq!(std::fs::read(work.join("session.json")).unwrap(), original);
    info.gpu_video = true;
    storage::save_info(&work, &info).unwrap();
    let saved: RecordingInfo =
        serde_json::from_slice(&std::fs::read(work.join("session.json")).unwrap()).unwrap();
    assert!(saved.gpu_video);
    assert!(!work.join("session.json.tmp").exists());
    drop(lock);
}

#[test]
fn triple_buffer_keeps_the_read_frame_stable_and_selects_the_latest() {
    let mut mailbox = Pixels::default();
    let mut reader = Pixels::default();
    let mut producer = vec![1u8; 16];
    for sequence in 1..=100 {
        producer.resize(16, 0);
        producer.fill(sequence as u8);
        std::mem::swap(&mut producer, &mut mailbox.bytes);
        mailbox.sequence = sequence;
        mailbox.width = 2;
        mailbox.height = 2;
        if sequence % 3 == 0 {
            mailbox.consume(&mut reader);
            assert_eq!(reader.bytes, vec![sequence as u8; 16]);
        } else if sequence > 3 {
            assert_eq!(reader.bytes, vec![(sequence / 3 * 3) as u8; 16]);
        }
    }
}

#[test]
fn watchdog_interrupts_a_blocked_pipe_on_timeout_and_cancel() {
    for cancel in [false, true] {
        let mut child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ])
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stop = Arc::new(AtomicBool::new(cancel));
        let watchdog = encoder::Watchdog::new(&child, stop).unwrap();
        watchdog.arm(Duration::from_millis(if cancel { 5000 } else { 200 }), true);
        let started = Instant::now();
        let result = child
            .stdin
            .take()
            .unwrap()
            .write_all(&vec![0u8; 1024 * 1024]);
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!child.wait().unwrap().success());
    }
}

#[test]
#[ignore]
fn native_high_fps_records_a_moving_1080p_window() {
    for fps in [144u32, 240] {
        check_fps(FPS.iter().position(|value| *value == fps).unwrap(), 6);
    }
}

#[test]
#[ignore]
fn gpu_crash_worker() {
    let Some(root) = std::env::var_os("AIRSCREEN_CRASH_TEST") else {
        return;
    };
    let (displays, _) = crate::platform::sources().unwrap();
    let display = displays.first().unwrap();
    let session = Session::start(
        Config {
            output: PathBuf::from(&root),
            gpu_capture: true,
            fps: 6,
            resolution: 2,
            cursor: false,
            ..Config::default()
        },
        Target::Display(display.monitor),
        None,
        display.bounds,
        Arc::new(AudioShared::default()),
    )
    .unwrap();
    assert!(matches!(recording_event(&session), Event::Started));
    std::fs::write(PathBuf::from(root).join("ready"), b"ready").unwrap();
    thread::sleep(Duration::from_secs(30));
}

#[test]
#[ignore]
fn native_gpu_fragments_survive_process_termination() {
    use std::os::windows::process::CommandExt;
    let (root, _, lock, _) = recovery_fixture("gpu-crash");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "recorder::tests::gpu_crash_worker",
            "--ignored",
            "--nocapture",
        ])
        .env("AIRSCREEN_CRASH_TEST", &root)
        .creation_flags(0x08000000)
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !root.join("ready").exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "GPU crash worker failed"
        );
        if start.elapsed() > Duration::from_secs(45) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("GPU crash worker timed out");
        }
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_secs(4));
    child.kill().unwrap();
    child.wait().unwrap();
    let work = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.join("video.mp4").is_file())
        .expect("GPU path required");
    let encoder = find_encoder().unwrap();
    let bytes = std::fs::read(work.join("video.mp4")).unwrap();
    assert!(bytes.windows(4).any(|window| window == b"moof"));
    let (session_lock, info) = storage::claim(&work).unwrap();
    let (path, _) = storage::recover(&work, &encoder, session_lock, info, None).unwrap();
    let frames = validate_video(&encoder, &path, true).unwrap();
    assert!(frames >= 144, "Only {frames} frames survived");
    println!(
        "Recovered {frames} GPU frames after process termination: {}",
        path.display()
    );
    drop(lock);
}

#[test]
fn encoder_backlog_is_bounded_at_144_and_240_fps() {
    for fps in [144u32, 240] {
        assert!(!pipeline::encoder_lag_exceeded(1000, 1000, fps));
        assert!(!pipeline::encoder_lag_exceeded(
            1000 + u64::from(fps),
            1000,
            fps
        ));
        assert!(pipeline::encoder_lag_exceeded(
            1001 + u64::from(fps),
            1000,
            fps
        ));
    }
}

#[test]
fn watchdog_does_not_accumulate_successful_write_time_after_stop() {
    let mut child = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ])
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let watchdog = encoder::Watchdog::new(&child, Arc::new(AtomicBool::new(true))).unwrap();
    for _ in 0..12 {
        watchdog.arm(Duration::from_secs(8), true);
        child.stdin.as_mut().unwrap().write_all(&[0u8; 16]).unwrap();
        thread::sleep(Duration::from_millis(40));
        watchdog.disarm();
    }
    let status = child.try_wait().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(status.is_none());
}

#[test]
#[ignore]
fn native_imported_nvidia_fg_supports_formats_quality_and_fractional_fps() {
    let encoder = find_encoder().unwrap();
    let (root, _, lock, _) = recovery_fixture("imported-fg");
    let source = root.join("Відео 29.97.nut");
    let result = command(&encoder)
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=255x143:rate=30000/1001",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1.001",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "bgr0",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let original = std::fs::read(&source).unwrap();
    let (events, received) = mpsc::channel();
    let mut sizes = Vec::new();
    let mut high_fps_source = None;
    for format in 0..4 {
        for quality in 0..3 {
            let output = smoothing::smooth_file(
                &encoder,
                &source,
                &root,
                format,
                quality,
                Arc::default(),
                &events,
            )
            .unwrap();
            assert_eq!(
                output.extension().unwrap(),
                ["mp4", "webm", "avi", "mkv"][format]
            );
            assert_eq!(validate_video(&encoder, &output, true).unwrap(), 60);
            let probe = Command::new(encoder.with_file_name("ffprobe.exe"))
                .args(["-v", "error", "-show_streams", "-of", "json"])
                .arg(&output)
                .output()
                .unwrap();
            let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            let stream = &info["streams"][0];
            assert_eq!(stream["width"], 256);
            assert_eq!(stream["height"], 144);
            let rate = stream["r_frame_rate"]
                .as_str()
                .unwrap()
                .split_once('/')
                .unwrap();
            let rate = rate.0.parse::<f64>().unwrap() / rate.1.parse::<f64>().unwrap();
            assert!((rate - 60000.0 / 1001.0).abs() < 0.0001, "{stream}");
            if format == 0 && quality == 0 {
                high_fps_source = Some(output.clone());
            }
            if format == 0 {
                sizes.push(std::fs::metadata(&output).unwrap().len());
            }
            println!(
                "Imported FG: format={format}, quality={quality}, output={}",
                output.display()
            );
        }
    }
    let high_fps_output = smoothing::smooth_file(
        &encoder,
        &high_fps_source.unwrap(),
        &root,
        2,
        0,
        Arc::default(),
        &events,
    )
    .unwrap();
    let native = received
        .try_iter()
        .filter_map(|event| match event {
            Event::Encoder(_, detail) => Some(detail),
            _ => None,
        })
        .last()
        .is_some_and(|detail| detail.contains("FRUC → NVENC"));
    assert_eq!(
        validate_video(&encoder, &high_fps_output, true).unwrap(),
        if native { 119 } else { 120 }
    );
    assert!(
        sizes[0] > sizes[2],
        "Quality must affect output size: {sizes:?}"
    );
    assert_eq!(std::fs::read(&source).unwrap(), original);
    let cancel = Arc::new(AtomicBool::new(true));
    assert!(smoothing::smooth_file(&encoder, &source, &root, 0, 0, cancel, &events).is_err());
    assert!(
        !std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().contains(".partial."))
    );
    drop(lock);
}

#[test]
#[ignore]
fn native_gpu_resident_frame_generation_matrix() {
    let encoder = find_encoder().unwrap();
    assert!(
        encoder::find_gpu_encoder().is_some(),
        "Run setup-encoder.ps1 first"
    );
    let (root, _, lock, _) = recovery_fixture("gpu-resident-fg");
    let source = root.join("Відео 29.97.mp4");
    let status = command(&encoder)
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=30000/1001",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1.001",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ])
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success());
    let mut sizes = Vec::new();
    let mut reprocess_source = None;
    for format in 0..4 {
        for quality in 0..3 {
            let (events, received) = mpsc::channel();
            let path = smoothing::smooth_file(
                &encoder,
                &source,
                &root,
                format,
                quality,
                Arc::default(),
                &events,
            )
            .unwrap();
            let reports: Vec<_> = received
                .try_iter()
                .filter_map(|event| match event {
                    Event::Encoder(_, detail) => Some(detail),
                    _ => None,
                })
                .collect();
            assert_eq!(
                reports.last().unwrap(),
                "NVDEC → CUDA / VRAM → FRUC → NVENC",
                "{reports:?}"
            );
            assert_eq!(
                encoder::validate_gpu_video(&encoder, &path, Arc::default()).unwrap(),
                59
            );
            let probe = Command::new(encoder.with_file_name("ffprobe.exe"))
                .args(["-v", "error", "-show_streams", "-of", "json"])
                .arg(&path)
                .output()
                .unwrap();
            assert!(probe.status.success());
            let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            let stream = &info["streams"][0];
            assert_eq!(stream["width"], 320);
            assert_eq!(stream["height"], 180);
            let rate = stream["r_frame_rate"]
                .as_str()
                .unwrap()
                .split_once('/')
                .unwrap();
            let rate = rate.0.parse::<f64>().unwrap() / rate.1.parse::<f64>().unwrap();
            assert!((rate - 60000.0 / 1001.0).abs() < 0.001, "{stream}");
            assert!(
                info["streams"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|stream| stream["codec_type"] == "audio")
            );
            if format == 0 {
                sizes.push(std::fs::metadata(&path).unwrap().len());
                if quality == 0 {
                    reprocess_source = Some(path.clone());
                }
            }
            println!(
                "GPU resident: format={format}, quality={quality}, frames=59, path={}",
                path.display()
            );
        }
    }
    assert!(sizes[0] > sizes[2], "{sizes:?}");
    let (events, received) = mpsc::channel();
    let path = smoothing::smooth_file(
        &encoder,
        &reprocess_source.unwrap(),
        &root,
        0,
        0,
        Arc::default(),
        &events,
    )
    .unwrap();
    let reports: Vec<_> = received.try_iter().collect();
    assert!(reports.iter().any(|event| matches!(
        event, Event::Encoder(_, detail) if detail == "NVDEC → CUDA / VRAM → FRUC → NVENC"
    )));
    assert!(!reports.iter().any(|event| matches!(
        event, Event::Encoder(_, detail) if detail == "Compatibility mode"
    )));
    let probe = Command::new(encoder.with_file_name("ffprobe.exe"))
        .args([
            "-v",
            "error",
            "-count_frames",
            "-show_entries",
            "stream=codec_type,nb_read_frames",
            "-of",
            "json",
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(probe.status.success());
    let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    let streams = info["streams"].as_array().unwrap();
    assert!(
        streams
            .iter()
            .any(|stream| { stream["codec_type"] == "video" && stream["nb_read_frames"] == "117" })
    );
    assert!(streams.iter().any(|stream| {
        stream["codec_type"] == "audio"
            && stream["nb_read_frames"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                > 0
    }));
    for fps in [144u32, 240] {
        let source = root.join(format!("source-{fps}.mp4"));
        assert!(
            command(&encoder)
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=s=1920x1080:r={fps}"),
                    "-frames:v",
                    &(fps / 2).to_string(),
                    "-c:v",
                    "h264_nvenc",
                    "-preset",
                    "p1",
                    "-pix_fmt",
                    "yuv420p"
                ])
                .arg(&source)
                .status()
                .unwrap()
                .success()
        );
        let (events, received) = mpsc::channel();
        let started = Instant::now();
        let path = smoothing::smooth_file(&encoder, &source, &root, 0, 0, Arc::default(), &events)
            .unwrap();
        let elapsed = started.elapsed();
        let reports: Vec<_> = received
            .try_iter()
            .filter_map(|event| match event {
                Event::Encoder(_, detail) => Some(detail),
                _ => None,
            })
            .collect();
        assert_eq!(
            reports.last().unwrap(),
            "NVDEC → CUDA / VRAM → FRUC → NVENC",
            "{reports:?}"
        );
        assert_eq!(
            encoder::validate_gpu_video(&encoder, &path, Arc::default()).unwrap(),
            u64::from(fps - 1)
        );
        println!(
            "1080p {fps} → {} FPS: {} frames in {:.3}s",
            fps * 2,
            fps - 1,
            elapsed.as_secs_f64()
        );
    }
    drop(lock);
}

#[test]
fn gpu_process_errors_and_cancellation_are_propagated() {
    let (events, _) = mpsc::channel();
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "[Console]::Error.WriteLine('GPU test failure'); exit 7",
    ]);
    assert!(
        encoder::run_gpu_progress(&mut command, Arc::default(), &events)
            .unwrap_err()
            .contains("GPU test failure")
    );
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let worker = thread::spawn(move || {
        let mut command = Command::new("powershell.exe");
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ]);
        encoder::run_gpu_progress(&mut command, flag, &events)
    });
    thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(worker.join().unwrap().unwrap_err(), "Processing cancelled");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
#[ignore]
fn native_frame_generation_pipeline_benchmark() {
    let encoder = find_encoder().unwrap();
    let native = encoder::find_gpu_encoder().is_some();
    let (root, _, lock, _) = recovery_fixture(if native {
        "benchmark-vram"
    } else {
        "benchmark-ram"
    });
    for fps in [144u32, 240] {
        let source = root.join(format!("source-{fps}.mp4"));
        assert!(
            command(&encoder)
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=s=1920x1080:r={fps}"),
                    "-frames:v",
                    &fps.to_string(),
                    "-c:v",
                    "h264_nvenc",
                    "-preset",
                    "p1",
                    "-pix_fmt",
                    "yuv420p"
                ])
                .arg(&source)
                .status()
                .unwrap()
                .success()
        );
        let (events, received) = mpsc::channel();
        let started = Instant::now();
        let output =
            smoothing::smooth_file(&encoder, &source, &root, 0, 0, Arc::default(), &events)
                .unwrap();
        let elapsed = started.elapsed().as_secs_f64();
        let detail = received
            .try_iter()
            .filter_map(|event| match event {
                Event::Encoder(_, detail) => Some(detail),
                _ => None,
            })
            .last()
            .unwrap();
        assert_eq!(detail.contains("NVDEC →"), native, "{detail}");
        let frames = if native { fps * 2 - 1 } else { fps * 2 };
        println!(
            "FG_BENCH mode={}, input={fps}, output_frames={frames}, seconds={elapsed:.3}, output_fps={:.1}, file={}",
            if native { "VRAM" } else { "RAM" },
            f64::from(frames) / elapsed,
            output.display()
        );
    }
    drop(lock);
}

#[test]
#[ignore]
fn native_gpu_pipeline_supports_software_input_without_downloading_generated_frames() {
    let encoder = find_encoder().unwrap();
    assert!(encoder::find_gpu_encoder().is_some());
    let (root, _, lock, _) = recovery_fixture("software-input-gpu-fg");
    let source = root.join("source.mkv");
    assert!(
        command(&encoder)
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:r=30",
                "-frames:v",
                "30",
                "-c:v",
                "ffv1"
            ])
            .arg(&source)
            .status()
            .unwrap()
            .success()
    );
    let (events, received) = mpsc::channel();
    let path =
        smoothing::smooth_file(&encoder, &source, &root, 0, 0, Arc::default(), &events).unwrap();
    let detail = received
        .try_iter()
        .filter_map(|event| match event {
            Event::Encoder(_, detail) => Some(detail),
            _ => None,
        })
        .last()
        .unwrap();
    assert_eq!(detail, "CPU decode → CUDA / VRAM → FRUC → NVENC");
    assert_eq!(
        encoder::validate_gpu_video(&encoder, &path, Arc::default()).unwrap(),
        59
    );
    drop(lock);
}
