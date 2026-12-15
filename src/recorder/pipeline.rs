use super::{
    Event, Recorded, Target,
    capture::{self, FramePacer, Pixels, RunningCapture, copy_frame},
    encoder::{Watchdog, command, native_owner, select_encoder, spawn_encoder, video_options},
    storage::{RecordingInfo, cleanup, finish_recording, save_info, session_lock},
};
use crate::{
    audio::{AudioShared, write_audio},
    platform::Region,
    settings::{Config, ENCODERS, FPS},
};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::windows::io::AsRawHandle,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const WARMUP_FRAMES: u64 = 32;

pub(super) fn encoder_lag_exceeded(expected: u64, submitted: u64, fps: u32) -> bool {
    expected.saturating_sub(submitted) > u64::from(fps.max(1))
}

pub(super) struct RecordingRequest {
    pub(super) config: Config,
    pub(super) target: Target,
    pub(super) region: Option<Arc<Mutex<Region>>>,
    pub(super) display: Region,
    pub(super) audio: Arc<AudioShared>,
}

pub(super) fn record(
    request: RecordingRequest,
    stop: Arc<AtomicBool>,
    encoder: &Path,
    events: &mpsc::Sender<Event>,
) -> Result<(), String> {
    let RecordingRequest {
        config,
        target,
        region,
        display,
        audio,
    } = request;
    let gpu_eligible = capture::gpu_eligible(&config, &target, region.as_deref(), display);
    let pixels = Arc::new(Mutex::new(Pixels {
        gpu_requested: gpu_eligible,
        ..Default::default()
    }));
    let capture = match RunningCapture::start(&config, target, &pixels, gpu_eligible, &stop) {
        Ok(capture) => capture,
        Err(_) if stop.load(Ordering::Relaxed) => {
            let _ = events.send(Event::Cancelled);
            return Ok(());
        }
        Err(error) => return Err(error),
    };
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
                config.output_size(input_size),
                FPS[config.fps],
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
                    native_owner(&work)?;
                    let _ = events.send(Event::Encoder(
                        gpu.label.into(),
                        format!("{}\nD3D11 → NV12 → Media Foundation", gpu.name),
                    ));
                    let recording = Recording {
                        config: &config,
                        pixels: &pixels,
                        capture: &capture,
                        audio: &audio,
                        stop: &stop,
                        work: &work,
                        info: &info,
                        encoder,
                        events,
                    };
                    let recorded = recording.record_gpu(gpu)?;
                    return finish_recording(
                        &config, &work, lock, &info, recorded, encoder, events,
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
        let recording = Recording {
            config: &config,
            pixels: &pixels,
            capture: &capture,
            audio: &audio,
            stop: &stop,
            work: &work,
            info: &info,
            encoder,
            events,
        };
        match recording.record_bgra(
            source_size,
            input_size,
            region.as_deref(),
            display,
            capture_fallback,
        )? {
            Some(recorded) => {
                finish_recording(&config, &work, lock, &info, recorded, encoder, events)
            }
            None => {
                cleanup(&work, &video, lock);
                let _ = events.send(Event::Cancelled);
                Ok(())
            }
        }
    })();

    let _ = capture.stop();
    result
}

fn prepare_gpu(
    pixels: &Mutex<Pixels>,
    path: &Path,
    bitrate: u32,
    selection: usize,
    output_size: (u32, u32),
    fps: u32,
    stop: &AtomicBool,
) -> Result<crate::gpu::Encoder, String> {
    let gpu = {
        let p = pixels.lock().unwrap();
        crate::gpu::Encoder::new(
            p.gpu.as_ref().ok_or("GPU frame unavailable")?,
            path,
            bitrate,
            selection,
            output_size,
            fps,
        )?
    };
    for index in 0..WARMUP_FRAMES {
        if stop.load(Ordering::Relaxed) {
            return Err("Recording cancelled".into());
        }
        let sample = gpu.allocate()?;
        {
            let _p = pixels.lock().unwrap();
            gpu.convert(&sample, _p.gpu.as_ref().ok_or("GPU frame unavailable")?)?;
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

struct Recording<'a> {
    config: &'a Config,
    pixels: &'a Mutex<Pixels>,
    capture: &'a RunningCapture,
    audio: &'a Arc<AudioShared>,
    stop: &'a Arc<AtomicBool>,
    work: &'a Path,
    info: &'a RecordingInfo,
    encoder: &'a Path,
    events: &'a mpsc::Sender<Event>,
}

impl Recording<'_> {
    fn record_bgra(
        &self,
        source_size: (u32, u32),
        input_size: (u32, u32),
        region: Option<&Mutex<Region>>,
        display: Region,
        capture_fallback: Option<String>,
    ) -> Result<Option<Recorded>, String> {
        let &Self {
            config,
            pixels,
            capture,
            audio,
            stop,
            work,
            info,
            encoder,
            events,
        } = self;
        let output_size = config.output_size(input_size);
        let bitrate = config.video_bitrate(input_size);
        let video = work.join("video.mkv");
        let wav = work.join("audio.pcm");
        let log = work.join("encoder.log");
        let codec = match select_encoder(
            encoder,
            config,
            input_size,
            stop,
            events,
            capture_fallback.as_deref(),
        ) {
            Ok(codec) => codec,
            Err(_) if stop.load(Ordering::Relaxed) => {
                return Ok(None);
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
        video_options(&mut cmd, codec, output_size, bitrate, config);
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
            work,
        )?;
        let watchdog = Watchdog::new(&child, stop.clone())?;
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
                watchdog.arm(Duration::from_secs(8), true);
                input.write_all(&buffer).map_err(|e| e.to_string())?;
                watchdog.disarm();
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
                return Ok(None);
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
        let mut last_crop = None;
        let mut reader = Pixels::default();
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
            if encoder_lag_exceeded(expected, sent, info.fps)
                || encoder_lag_exceeded(
                    sent + WARMUP_FRAMES,
                    encoded_frames.load(Ordering::Acquire),
                    info.fps,
                )
            {
                failure = Some("Encoder cannot keep up. Lower the FPS or resolution.".into());
                break;
            }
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
                    p.consume(&mut reader);
                    drop(p);
                    let p = &reader;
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
                        break;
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
                    if x == 0 && y == 0 && input_size == source_size {
                        last_crop = None;
                    } else if sequence != last_sequence || last_crop != Some((x, y)) {
                        copy_frame(p, x, y, input_size, &mut buffer);
                        last_crop = Some((x, y));
                    }
                }
                watchdog.arm(Duration::from_secs(8), true);
                let bytes = if last_crop.is_none() && input_size == source_size {
                    &reader.bytes
                } else {
                    &buffer
                };
                if let Err(error) = input.write_all(bytes) {
                    failure = Some(format!("Encoder stopped: {error}"));
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                watchdog.disarm();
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
        watchdog.arm(Duration::from_secs(8), false);
        let encoded = child.wait().map_err(|e| e.to_string());
        watchdog.disarm();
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
            "bitrate_mbps": if config.frame_generation_optimized() { None } else { Some(bitrate) },
            "frame_generation_optimization": config.frame_generation_optimized(),
            "requested_encoder": ENCODERS[config.encoder],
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
        Ok(Some(Recorded {
            frames: sent,
            failure,
            diagnostic,
        }))
    }

    fn record_gpu(&self, gpu: crate::gpu::Encoder) -> Result<Recorded, String> {
        let &Self {
            pixels,
            capture,
            audio,
            stop,
            work,
            info,
            events,
            ..
        } = self;
        let rate = info.sample_rate;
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
        let mut reader = Pixels::default();
        let ready = pixels.lock().unwrap().ready.clone();
        let pacer = FramePacer::new();
        loop {
            let stopping = stop.load(Ordering::Relaxed);
            if stopping {
                audio.clock.lock().unwrap().stop();
            }
            let elapsed = audio.clock.lock().unwrap().elapsed();
            let expected = ((elapsed.as_secs_f64() * info.fps as f64).ceil() as u64).max(1);
            if encoder_lag_exceeded(expected, sent, info.fps) {
                failure = Some("Encoder cannot keep up. Lower the FPS or resolution.".into());
                break;
            }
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
                            pacer.wait_ready(
                                &ready,
                                Duration::from_secs_f64(0.25 / info.fps as f64),
                            );
                            p = pixels.lock().unwrap();
                        }
                        if p.closed
                            || capture.is_finished()
                            || (p.width, p.height) != gpu.input_size
                            || !p.gpu_requested
                        {
                            return Err(
                                "Capture source changed. The recording was saved.".to_string()
                            );
                        }
                        p.consume(&mut reader);
                        drop(p);
                        let p = &reader;
                        sequence = p.sequence;
                        gpu.convert(&sample, p.gpu.as_ref().ok_or("GPU frame unavailable")?)?;
                    }
                    gpu.write(&sample, WARMUP_FRAMES + sent)?;
                    Ok::<_, String>(sequence)
                })();
                match result {
                    Ok(sequence) => {
                        max_lateness =
                            max_lateness.max(audio.clock.lock().unwrap().elapsed().saturating_sub(
                                Duration::from_secs_f64(sent as f64 / info.fps as f64),
                            ));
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
                pacer.wait(elapsed, sent, info.fps);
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
            "capture_path": "D3D11", "encoder": gpu.name, "fps": info.fps,
            "input_size": gpu.input_size, "output_size": gpu.output_size,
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
        Ok(Recorded {
            frames: sent,
            failure,
            diagnostic,
        })
    }
}
