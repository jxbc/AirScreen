#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod audio;
mod gpu;
mod platform;
mod recorder;
mod settings;

use audio::{AudioEngine, AudioShared};
use platform::{Display, Keys, Overlay, Region, TargetWindow};
use settings::{Config, PRESETS, Shortcut};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::{
    cell::RefCell,
    path::PathBuf,
    process::Command,
    rc::Rc,
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

struct App {
    config: Config,
    displays: Vec<Display>,
    windows: Vec<TargetWindow>,
    window_index: usize,
    microphones: Vec<String>,
    outputs: Vec<String>,
    audio: AudioEngine,
    region: Arc<Mutex<Region>>,
    overlay: Option<Overlay>,
    quick_overlay: Option<platform::QuickOverlay>,
    fg_file: Option<PathBuf>,
    processing_file: bool,
    selecting: bool,
    session: Option<recorder::Session>,
    recoveries: Vec<PathBuf>,
    phase: i32,
    deadline: Option<Instant>,
    signaled: bool,
    keys: Keys,
    binding: Option<usize>,
    pending: Option<(usize, Shortcut, usize)>,
    close_after: bool,
    last_file: Option<PathBuf>,
    smoothing_source: Option<recorder::Clip>,
    pending_smoothing: bool,
    save_at: Option<Instant>,
}

fn model(values: impl IntoIterator<Item = impl Into<SharedString>>) -> ModelRc<SharedString> {
    Rc::new(VecModel::from(
        values.into_iter().map(Into::into).collect::<Vec<_>>(),
    ))
    .into()
}

fn append_diagnostic(ui: &AppWindow, message: &str) {
    if message.trim().is_empty() {
        return;
    }
    let previous = ui.get_diagnostics();
    let mut log = format!(
        "{}{}[{}]\n{}",
        previous,
        if previous.is_empty() { "" } else { "\n\n" },
        chrono::Local::now().format("%H:%M:%S"),
        message.trim(),
    );
    if log.len() > 262144 {
        let mut start = log.len() - 262144;
        while !log.is_char_boundary(start) {
            start += 1;
        }
        log.drain(..start);
    }
    ui.set_diagnostics(log.into());
}

impl App {
    fn begin_smoothing(&mut self, ui: &AppWindow) -> Result<(), String> {
        let clip = self
            .smoothing_source
            .clone()
            .ok_or("No original recording available")?;
        self.session = Some(recorder::Session::smooth(
            clip,
            self.config.smoothing_method,
        )?);
        self.phase = 5;
        ui.set_phase(5);
        ui.set_status("Smoothing".into());
        ui.set_processing_progress(0.0);
        ui.set_encoder_name("".into());
        ui.set_error("".into());
        Ok(())
    }

    fn refresh_recoveries(&mut self, ui: &AppWindow) {
        self.recoveries = recorder::recoverable(&self.config.output);
        ui.set_recovery_count(self.recoveries.len() as i32);
    }

    fn display(&self) -> Option<&Display> {
        self.displays.get(self.config.display)
    }

    fn refresh_sources(&mut self) -> Result<(), String> {
        let old_window = self.windows.get(self.window_index).map(|w| w.handle);
        let (displays, windows) = platform::sources()?;
        self.displays = displays;
        self.windows = windows;
        self.config.display = self
            .config
            .display
            .min(self.displays.len().saturating_sub(1));
        self.window_index = old_window
            .and_then(|handle| self.windows.iter().position(|w| w.handle == handle))
            .unwrap_or(0);
        Ok(())
    }

    fn sync(&self, ui: &AppWindow) {
        let c = &self.config;
        ui.set_displays(model(self.displays.iter().map(|d| d.label.as_str())));
        ui.set_windows(model(self.windows.iter().map(|w| w.label.as_str())));
        ui.set_microphones(model(
            std::iter::once("Default microphone")
                .chain(self.microphones.iter().map(String::as_str)),
        ));
        ui.set_outputs(model(
            std::iter::once("Default output").chain(self.outputs.iter().map(String::as_str)),
        ));
        ui.set_mic_index(
            self.microphones
                .iter()
                .position(|n| *n == c.mic)
                .map(|i| i + 1)
                .unwrap_or(0) as i32,
        );
        ui.set_sound_index(
            self.outputs
                .iter()
                .position(|n| *n == c.sound)
                .map(|i| i + 1)
                .unwrap_or(0) as i32,
        );
        ui.set_source_mode(c.source as i32);
        ui.set_display_index(c.display as i32);
        ui.set_window_index(self.window_index as i32);
        ui.set_region_preset(c.region_preset as i32);
        ui.set_region_width(c.region_size.0 as f32);
        ui.set_region_height(c.region_size.1 as f32);
        ui.set_timer_index(c.timer as i32);
        ui.set_fps_index(c.fps as i32);
        ui.set_format_index(c.format as i32);
        ui.set_encoder_index(c.encoder as i32);
        ui.set_encoder_options(model(settings::ENCODERS));
        ui.set_gpu_capture(c.gpu_capture);
        ui.set_recording_log(c.recording_log);
        ui.set_quick_overlay(c.quick_overlay);
        ui.set_overlay_mode(c.quick_overlay_mode as i32);
        ui.set_live_logs(c.live_logs);
        if !c.live_logs && ui.get_settings_tab() == 6 {
            ui.set_settings_tab(3);
        }
        ui.set_fg_format(c.fg_format as i32);
        ui.set_fg_quality(c.fg_quality as i32);
        ui.set_interpolation_enabled(c.interpolate);
        ui.set_smoothing_method(c.smoothing_method as i32);
        ui.set_frame_generation_optimization(c.frame_generation_optimization);
        ui.set_frame_generation_quality(c.frame_generation_quality as i32);
        ui.set_interpolation_target(format!("{} FPS (×2)", settings::FPS[c.fps] * 2).into());
        ui.set_resolution_index(c.resolution as i32);
        ui.set_priority_index(c.priority as i32);
        ui.set_audio_bitrate_index(c.audio_bitrate as i32);
        ui.set_sample_rate_index(c.sample_rate as i32);
        ui.set_mic_gain(c.mic_gain as f32);
        ui.set_sound_gain(c.sound_gain as f32);
        ui.set_mic_muted(c.mic_muted);
        ui.set_sound_muted(c.sound_muted);
        ui.set_auto_bitrate(c.auto_bitrate);
        ui.set_compression_index(c.compression as i32);
        ui.set_capture_cursor(c.cursor);
        ui.set_output_folder(c.output.to_string_lossy().as_ref().into());
        let source_size = self.source_size();
        ui.set_video_bitrate(c.video_bitrate(source_size) as f32);
        let estimated_size = c.estimated_mb_per_minute(source_size);
        ui.set_size_estimate(
            if c.frame_generation_optimized() || c.recording_quality().is_some() {
                "Variable size".into()
            } else if estimated_size >= 1000.0 {
                format!("~ {:.2} GB / min", estimated_size / 1000.0)
            } else {
                format!("~ {estimated_size:.0} MB / min")
            }
            .into(),
        );
        ui.set_source_label(
            match c.source {
                1 => "Window",
                2 => "Region",
                _ => "Full screen",
            }
            .into(),
        );
        let details = if c.source == 1 {
            self.windows
                .get(self.window_index)
                .map(|w| w.label.clone())
                .unwrap_or_else(|| "Choose a window".into())
        } else {
            let size = c.output_size(source_size);
            format!("{} × {}", size.0, size.1)
        };
        ui.set_source_detail(details.into());
        ui.set_bindings(model(
            c.shortcuts
                .iter()
                .map(|s| s.map(Shortcut::label).unwrap_or_default()),
        ));
        ui.set_binding_action(self.binding.map(|i| i as i32).unwrap_or(-1));
        for (i, (gain, muted)) in [(c.mic_gain, c.mic_muted), (c.sound_gain, c.sound_muted)]
            .into_iter()
            .enumerate()
        {
            self.audio.shared.tracks[i]
                .gain
                .store(gain, Ordering::Relaxed);
            self.audio.shared.tracks[i]
                .muted
                .store(muted, Ordering::Relaxed);
        }
    }

    fn source_size(&self) -> (u32, u32) {
        if self.config.source == 2 {
            let r = self.region.lock().unwrap();
            return (r.width.max(32), r.height.max(32));
        }
        if self.config.source == 1 {
            if let Some(w) = self.windows.get(self.window_index) {
                let w = windows_capture::window::Window::from_raw_hwnd(w.handle as _);
                return (
                    w.width().unwrap_or(1920).max(2) as u32,
                    w.height().unwrap_or(1080).max(2) as u32,
                );
            }
        }
        self.display()
            .map(|d| (d.bounds.width, d.bounds.height))
            .unwrap_or((1920, 1080))
    }

    fn fit_region(&mut self) {
        self.overlay = None;
        if let Some(display) = self.display() {
            *self.region.lock().unwrap() =
                platform::fit_region(display.bounds, self.config.region_size);
        }
    }

    fn show_region(&mut self, selecting: bool) -> Result<(), String> {
        self.overlay = None;
        let display = self.display().ok_or("No display available")?.bounds;
        if self.region.lock().unwrap().width < 32 {
            self.fit_region();
        }
        self.overlay = Some(Overlay::new(self.region.clone(), display, selecting)?);
        self.selecting = selecting;
        Ok(())
    }

    fn start(&mut self, ui: &AppWindow) -> Result<(), String> {
        if self.phase != 0 {
            return Ok(());
        }
        if recorder::find_encoder().is_none() {
            return Err("FFmpeg not found. Run setup-encoder.ps1 first.".into());
        }
        if self.config.source == 1 && self.windows.get(self.window_index).is_none() {
            return Err("Choose a window first".into());
        }
        if self.config.source != 1 && self.display().is_none() {
            return Err("No display available".into());
        }
        self.pending = None;
        self.binding = None;
        ui.set_binding_action(-1);
        ui.set_conflict("".into());
        ui.set_error("".into());
        ui.set_encoder_name("".into());
        ui.set_encoder_info("".into());
        ui.set_processing_progress(-1.0);
        self.pending_smoothing = false;
        ui.set_panel("".into());
        let delay = [0, 3, 5, 10][self.config.timer];
        self.deadline = Some(Instant::now() + Duration::from_secs(delay));
        self.signaled = false;
        self.phase = 1;
        ui.set_phase(1);
        ui.set_countdown(delay as i32);
        ui.set_status("Get ready".into());
        if self.config.source == 2 {
            self.show_region(false)?;
        } else {
            self.overlay = None;
        }
        Ok(())
    }

    fn begin_recording(&mut self) -> Result<(), String> {
        self.deadline = None;
        let target = if self.config.source == 1 {
            recorder::Target::Window(
                self.windows
                    .get(self.window_index)
                    .ok_or("Window is no longer available")?
                    .handle,
            )
        } else {
            recorder::Target::Display(
                self.display()
                    .ok_or("Display is no longer available")?
                    .monitor,
            )
        };
        let display = self.display().map(|d| d.bounds).unwrap_or_default();
        self.session = Some(recorder::Session::start(
            self.config.clone(),
            target,
            if self.config.source == 2 {
                Some(self.region.clone())
            } else {
                None
            },
            display,
            self.audio.shared.clone(),
        )?);
        Ok(())
    }

    fn stop(&mut self, ui: &AppWindow) {
        self.deadline = None;
        if let Some(session) = &self.session {
            if self.phase == 5 {
                session.stop.store(true, Ordering::Relaxed);
                ui.set_status("Cancelling".into());
                return;
            }
            self.audio.shared.clock.lock().unwrap().stop();
            session.stop.store(true, Ordering::Relaxed);
            self.phase = 4;
            ui.set_phase(4);
            ui.set_status("Saving".into());
        } else {
            self.phase = 0;
            ui.set_phase(0);
            ui.set_status("Ready".into());
        }
    }

    fn pause(&mut self, ui: &AppWindow) {
        if self.phase == 2 {
            self.audio.shared.clock.lock().unwrap().pause();
            self.phase = 3;
            ui.set_status("Paused".into());
        } else if self.phase == 3 {
            self.audio.shared.clock.lock().unwrap().resume();
            self.phase = 2;
            ui.set_status("Recording".into());
        }
        ui.set_phase(self.phase);
    }

    fn action(&mut self, name: &str, ui: &AppWindow) -> Result<(), String> {
        match name {
            "choose-fg-file" if self.phase == 0 => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Choose a video")
                    .pick_file()
                {
                    ui.set_fg_file(
                        path.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .as_ref()
                            .into(),
                    );
                    self.fg_file = Some(path);
                }
            }
            "process-fg-file" if self.phase == 0 => {
                let path = self.fg_file.clone().ok_or("Choose a video file")?;
                std::fs::create_dir_all(&self.config.output).map_err(|e| e.to_string())?;
                self.session = Some(recorder::Session::smooth_file(
                    path,
                    self.config.output.clone(),
                    self.config.fg_format,
                    self.config.fg_quality,
                )?);
                self.processing_file = true;
                self.phase = 5;
                ui.set_phase(5);
                ui.set_status("Smoothing".into());
                ui.set_processing_progress(-1.0);
                ui.set_encoder_name("".into());
                ui.set_error("".into());
                self.pending_smoothing = false;
            }
            "smooth" if self.phase == 0 => self.begin_smoothing(ui)?,
            "cancel-smoothing" if self.phase == 5 => self.stop(ui),
            "show-original" => {
                let path = ui.get_original_file();
                if !path.is_empty() {
                    let result = unsafe {
                        windows_sys::Win32::UI::Shell::ShellExecuteW(
                            std::ptr::null_mut(),
                            platform::wide("open").as_ptr(),
                            platform::wide(path.as_str()).as_ptr(),
                            std::ptr::null(),
                            std::ptr::null(),
                            1,
                        )
                    };
                    if result as isize <= 32 {
                        return Err("Could not open the original recording".into());
                    }
                }
            }
            "recover" if self.phase == 0 => {
                if let Some(work) = self.recoveries.first() {
                    self.session = Some(recorder::Session::recover(work.clone())?);
                    self.phase = 4;
                    ui.set_phase(4);
                    ui.set_error("".into());
                    ui.set_status("Recovering".into());
                    ui.set_processing_progress(-1.0);
                }
            }
            "defer-recovery" => {
                self.recoveries.clear();
                ui.set_recovery_count(0);
            }
            "recovery-folder" => {
                if let Some(work) = self.recoveries.first() {
                    let _ = Command::new("explorer.exe").arg(work).spawn();
                }
            }
            "record" => {
                if self.phase == 0 {
                    self.start(ui)?;
                } else if self.phase < 4 {
                    self.stop(ui);
                }
            }
            "clear-errors" => ui.set_diagnostics("".into()),
            "pause" => self.pause(ui),
            "refresh-sources" if self.phase == 0 => {
                self.refresh_sources()?;
                self.sync(ui);
            }
            "refresh-audio" if self.phase == 0 => {
                (self.microphones, self.outputs) = audio::devices();
                self.sync(ui);
            }
            "show-region" => self.show_region(false)?,
            "draw-region" => self.show_region(true)?,
            "choose-folder" => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_directory(&self.config.output)
                    .pick_folder()
                {
                    self.config.output = path;
                    self.refresh_recoveries(ui);
                    self.save_at = Some(Instant::now());
                    self.sync(ui);
                }
            }
            "open-folder" => {
                std::fs::create_dir_all(&self.config.output).map_err(|e| e.to_string())?;
                Command::new("explorer.exe")
                    .arg(&self.config.output)
                    .spawn()
                    .map_err(|e| e.to_string())?;
            }
            "show-file" => {
                if let Some(file) = &self.last_file {
                    Command::new("explorer.exe")
                        .arg(format!("/select,{}", file.display()))
                        .spawn()
                        .map_err(|e| e.to_string())?;
                }
            }
            "cancel-bind" => {
                self.pending = None;
                self.binding = None;
                ui.set_conflict("".into());
                self.sync(ui);
            }
            "combine-bind" => {
                if let Some((action, shortcut, other)) = self.pending.take() {
                    if action / 2 == other / 2 {
                        self.config.shortcuts[action] = Some(shortcut);
                        self.save_at = Some(Instant::now());
                    }
                    self.binding = None;
                    ui.set_conflict("".into());
                    self.sync(ui);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn change(&mut self, name: &str, value: i32, ui: &AppWindow) -> Result<(), String> {
        let n = value.max(0) as usize;
        if self.phase != 0
            && !matches!(
                name,
                "mic-muted"
                    | "sound-muted"
                    | "mic-gain"
                    | "sound-gain"
                    | "priority"
                    | "quick-overlay"
                    | "overlay-mode"
                    | "live-logs"
                    | "bind"
                    | "clear-bind"
            )
        {
            self.sync(ui);
            return Ok(());
        }
        match name {
            "fps" => self.config.fps = n.min(8),
            "encoder" => self.config.encoder = n.min(settings::ENCODERS.len() - 1),
            "interpolate" => self.config.interpolate = n != 0,
            "smoothing-method" => self.config.smoothing_method = n.min(1),
            "frame-generation-optimization" => self.config.frame_generation_optimization = n != 0,
            "frame-generation-quality" => self.config.frame_generation_quality = n.min(1),
            "gpu-capture" => self.config.gpu_capture = n != 0,
            "recording-log" => self.config.recording_log = n != 0,
            "quick-overlay" => self.config.quick_overlay = n != 0,
            "overlay-mode" => self.config.quick_overlay_mode = n.min(2),
            "live-logs" => self.config.live_logs = n != 0,
            "fg-format" => self.config.fg_format = n.min(3),
            "fg-quality" => self.config.fg_quality = n.min(2),
            "timer" => self.config.timer = n.min(3),
            "format" => {
                self.config.format = n.min(3);
                if self.config.format == 1 {
                    self.config.sample_rate = 1;
                }
            }
            "resolution" => self.config.resolution = n.min(6),
            "bitrate" => self.config.bitrate = n.clamp(1, 200) as u32,
            "auto-bitrate" => self.config.auto_bitrate = n != 0,
            "compression" => {
                self.config.compression = n.min(2);
                self.config.auto_bitrate = true;
            }
            "cursor" => self.config.cursor = n != 0,
            "audio-bitrate" => self.config.audio_bitrate = n.min(4),
            "sample-rate" => {
                self.config.sample_rate = if self.config.format == 1 { 1 } else { n.min(1) }
            }
            "mic-muted" => self.config.mic_muted = n != 0,
            "sound-muted" => self.config.sound_muted = n != 0,
            "mic-gain" => self.config.mic_gain = n.min(200) as u32,
            "sound-gain" => self.config.sound_gain = n.min(200) as u32,
            "source-mode" => {
                self.config.source = n.min(2);
                if n != 2 {
                    self.overlay = None;
                }
            }
            "display" => {
                self.config.display = n.min(self.displays.len().saturating_sub(1));
                self.fit_region();
            }
            "window" => self.window_index = n.min(self.windows.len().saturating_sub(1)),
            "region-preset" => {
                self.config.region_preset = n.min(5);
                if let Some(size) = PRESETS.get(n) {
                    self.config.region_size = *size;
                    self.fit_region();
                }
            }
            "mic" => {
                self.config.mic = self
                    .microphones
                    .get(n.wrapping_sub(1))
                    .cloned()
                    .unwrap_or_default();
                let errors = self.audio.reopen(&self.config.mic, &self.config.sound);
                if !errors.is_empty() {
                    ui.set_error(errors.join("; ").into());
                }
            }
            "sound" => {
                self.config.sound = self
                    .outputs
                    .get(n.wrapping_sub(1))
                    .cloned()
                    .unwrap_or_default();
                let errors = self.audio.reopen(&self.config.mic, &self.config.sound);
                if !errors.is_empty() {
                    ui.set_error(errors.join("; ").into());
                }
            }
            "priority" => {
                platform::priority(n)?;
                self.config.priority = n.min(3);
            }
            "bind" => {
                self.binding = Some(n.min(3));
                self.pending = None;
                self.keys.begin_binding();
                ui.set_conflict("".into());
            }
            "clear-bind" => {
                self.config.shortcuts[n.min(3)] = None;
                self.binding = None;
                self.pending = None;
                ui.set_conflict("".into());
            }
            _ => {}
        }
        self.sync(ui);
        self.save_at = Some(Instant::now() + Duration::from_millis(500));
        Ok(())
    }

    fn shortcut(&mut self, shortcut: Shortcut, ui: &AppWindow) {
        if let Some(action) = self.binding {
            if shortcut.key == 0x1b {
                let _ = self.action("cancel-bind", ui);
                return;
            }
            if self.pending.is_some() {
                return;
            }
            let conflicts = self
                .config
                .shortcuts
                .iter()
                .enumerate()
                .find(|(i, s)| *i != action && **s == Some(shortcut))
                .map(|(i, _)| i);
            if let Some(other) = conflicts {
                if action / 2 == other / 2 {
                    self.pending = Some((action, shortcut, other));
                    ui.set_conflict(
                        format!(
                            "{} is already used for {}. Combine {} and {}?",
                            shortcut.label(),
                            ["Start", "Stop", "Pause", "Resume"][other],
                            ["Start", "Stop", "Pause", "Resume"][action],
                            ["Start", "Stop", "Pause", "Resume"][other]
                        )
                        .into(),
                    );
                } else {
                    ui.set_error("Shortcut already used by another action".into());
                    self.binding = None;
                }
            } else {
                self.config.shortcuts[action] = Some(shortcut);
                self.binding = None;
                self.save_at = Some(Instant::now());
            }
            self.sync(ui);
            return;
        }
        let matches = |i| self.config.shortcuts[i] == Some(shortcut);
        let result = if self.phase == 0 && matches(0) {
            self.start(ui)
        } else if matches(1) && self.phase != 0 && self.phase != 4 {
            self.stop(ui);
            Ok(())
        } else if (self.phase == 2 && matches(2)) || (self.phase == 3 && matches(3)) {
            self.pause(ui);
            Ok(())
        } else {
            Ok(())
        };
        if let Err(error) = result {
            ui.set_error(error.into());
        }
    }

    fn keyboard_input(&mut self, text: &str, modifiers: u32, repeat: bool, ui: &AppWindow) -> bool {
        let binding = self.binding.is_some();
        let Some(shortcut) = platform::shortcut_from_text(text, modifiers) else {
            return binding;
        };
        if binding || self.config.shortcuts.contains(&Some(shortcut)) {
            self.keys.begin_binding();
            if !repeat {
                self.shortcut(shortcut, ui);
            }
            return true;
        }
        false
    }

    fn tick(&mut self, ui: &AppWindow) {
        if self.config.quick_overlay {
            if let Some(display) = self.display().map(|display| display.bounds) {
                if self.quick_overlay.is_none() {
                    match platform::QuickOverlay::new(display, self.config.quick_overlay_mode) {
                        Ok(overlay) => self.quick_overlay = Some(overlay),
                        Err(error) => {
                            self.config.quick_overlay = false;
                            ui.set_quick_overlay(false);
                            ui.set_error(error.into());
                        }
                    }
                }
                if self.quick_overlay.as_mut().is_some_and(|overlay| {
                    overlay.update(display, self.phase, self.config.quick_overlay_mode)
                }) {
                    if let Err(error) = self.action("record", ui) {
                        ui.set_error(error.into());
                    }
                }
            }
        } else {
            self.quick_overlay = None;
        }

        while let Some(key) = self.keys.poll() {
            if self.binding.is_none() {
                self.shortcut(key, ui);
            }
        }
        if let Some(deadline) = self.deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            ui.set_countdown(left.as_secs_f64().ceil() as i32);
            if !self.signaled && left <= Duration::from_secs(1) {
                self.signaled = true;
                std::thread::spawn(|| unsafe {
                    windows_sys::Win32::System::Diagnostics::Debug::Beep(880, 100);
                });
            }
            if left.is_zero() {
                ui.set_status("Starting".into());
                if let Err(error) = self.begin_recording() {
                    self.phase = 0;
                    ui.set_phase(0);
                    ui.set_status("Ready".into());
                    ui.set_error(error.into());
                }
            }
        }
        let mut events = Vec::new();
        let completed = self.session.as_ref().is_some_and(|s| s.completed());
        if let Some(session) = &self.session {
            while let Ok(event) = session.events.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            match event {
                recorder::Event::Started => {
                    if self.phase != 4 {
                        self.phase = 2;
                        ui.set_phase(2);
                        ui.set_status("Recording".into());
                    }
                }
                recorder::Event::Cancelled => {
                    ui.set_status(
                        if self.phase == 5 {
                            "Cancelled"
                        } else {
                            "Ready"
                        }
                        .into(),
                    );
                    ui.set_processing_progress(-1.0);
                    ui.set_encoder_name("".into());
                    ui.set_encoder_info("".into());
                }
                recorder::Event::Encoder(name, detail) => {
                    ui.set_encoder_name(name.into());
                    ui.set_encoder_info(detail.into());
                }
                recorder::Event::Diagnostic(message) => append_diagnostic(ui, &message),
                recorder::Event::Progress(stage, progress) => {
                    if self.phase == 5
                        && self
                            .session
                            .as_ref()
                            .is_some_and(|session| session.stop.load(Ordering::Relaxed))
                    {
                        continue;
                    }
                    self.phase = if stage == "Smoothing" { 5 } else { 4 };
                    ui.set_phase(self.phase);
                    ui.set_status(stage.into());
                    ui.set_processing_progress(progress.unwrap_or(-1.0));
                }
                recorder::Event::Original(clip, automatic) => {
                    ui.set_original_file(clip.path.to_string_lossy().as_ref().into());
                    ui.set_can_smooth(true);
                    self.config.last_original = Some(clip.clone());
                    self.save_at = Some(Instant::now());
                    self.smoothing_source = Some(clip);
                    self.pending_smoothing = automatic;
                }
                recorder::Event::Smoothed(path) => {
                    if self.processing_file {
                        if let Some(source) = &self.fg_file {
                            ui.set_original_file(source.to_string_lossy().as_ref().into());
                        }
                        ui.set_can_smooth(false);
                        self.smoothing_source = None;
                    }
                    ui.set_last_file(path.to_string_lossy().as_ref().into());
                    self.last_file = Some(path);
                    ui.set_status("Saved".into());
                    ui.set_processing_progress(100.0);
                }
                recorder::Event::Finished(path) => {
                    ui.set_last_file(path.to_string_lossy().as_ref().into());
                    self.last_file = Some(path);
                    ui.set_status("Saved".into());
                    ui.set_processing_progress(100.0);
                }
                recorder::Event::Recovered(path, silent) => {
                    ui.set_original_file(path.to_string_lossy().as_ref().into());
                    if self
                        .smoothing_source
                        .as_ref()
                        .is_none_or(|clip| clip.path != path)
                    {
                        self.smoothing_source = None;
                        self.config.last_original = None;
                        self.save_at = Some(Instant::now());
                        ui.set_can_smooth(false);
                    }
                    ui.set_last_file(path.to_string_lossy().as_ref().into());
                    self.last_file = Some(path);
                    ui.set_status("Saved".into());
                    ui.set_processing_progress(100.0);
                    if silent {
                        ui.set_error(
                            "Recovered without audio: the audio track is missing or damaged".into(),
                        );
                    }
                }
                recorder::Event::Failed(error) => {
                    self.pending_smoothing = false;
                    if ui.get_encoder_name().starts_with("Checking ") {
                        ui.set_encoder_name("".into());
                        ui.set_encoder_info(error.as_str().into());
                    }
                    ui.set_error(error.into());
                    ui.set_status("Error".into());
                    ui.set_processing_progress(-1.0);
                }
            }
        }
        if completed {
            self.session = None;
            self.processing_file = false;
            self.refresh_recoveries(ui);
            self.phase = 0;
            ui.set_phase(0);
            if self.close_after {
                let _ = slint::quit_event_loop();
            } else if self.pending_smoothing {
                self.pending_smoothing = false;
                if let Err(error) = self.begin_smoothing(ui) {
                    ui.set_error(error.into());
                    ui.set_status("Error".into());
                }
            }
        }
        if self.phase == 2 || self.phase == 3 || self.phase == 4 {
            let seconds = self.audio.shared.clock.lock().unwrap().elapsed().as_secs();
            ui.set_elapsed(
                format!(
                    "{:02}:{:02}:{:02}",
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60
                )
                .into(),
            );
        }
        ui.set_mic_level(f32::from_bits(
            self.audio.shared.tracks[0].peak.swap(0, Ordering::Relaxed),
        ));
        ui.set_sound_level(f32::from_bits(
            self.audio.shared.tracks[1].peak.swap(0, Ordering::Relaxed),
        ));
        let audio_error = self.audio.shared.error.lock().unwrap().take();
        if let Some(error) = audio_error {
            ui.set_error(error.into());
        }
        let selected = self
            .overlay
            .as_mut()
            .and_then(|overlay| overlay.selection());
        if let Some(region) = selected {
            *self.region.lock().unwrap() = region;
            self.config.region_preset = 5;
            self.config.region_size = (region.width, region.height);
            self.selecting = false;
            if let Err(error) = self.show_region(false) {
                ui.set_error(error.into());
            }
            self.sync(ui);
            self.save_at = Some(Instant::now());
        } else if self.selecting && self.overlay.as_ref().is_some_and(|o| o.cancelled()) {
            self.overlay = None;
            self.selecting = false;
        }
        if self.phase == 0 && self.overlay.as_mut().is_some_and(|o| o.take_resize()) {
            let r = *self.region.lock().unwrap();
            self.config.region_size = (r.width, r.height);
            self.config.region_preset = 5;
            self.sync(ui);
            self.save_at = Some(Instant::now());
        }
        if self.save_at.is_some_and(|at| Instant::now() >= at) {
            self.save_at = None;
            if let Err(error) = self.config.save() {
                ui.set_error(format!("Could not save settings: {error}").into());
            }
        }
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    let weak = ui.as_weak();
    ui.on_error_raised(move |message| {
        if let Some(ui) = weak.upgrade() {
            append_diagnostic(&ui, &message);
        }
    });
    ui.global::<swag_ui::SwagTheme>()
        .set_accent(slint::Color::from_rgb_u8(0, 216, 120));
    ui.global::<swag_ui::SwagTheme>().set_control_height(40.0);
    ui.global::<swag_ui::SwagTheme>().set_control_radius(10.0);
    let config = Config::load();
    let shared = Arc::new(AudioShared::default());
    let mut audio = AudioEngine::new(shared);
    let errors = audio.reopen(&config.mic, &config.sound);
    if !errors.is_empty() {
        ui.set_error(errors.join("; ").into());
    }
    let (microphones, outputs) = audio::devices();
    let mut app = App {
        config,
        displays: Vec::new(),
        windows: Vec::new(),
        window_index: 0,
        microphones,
        outputs,
        audio,
        region: Arc::new(Mutex::new(Region::default())),
        overlay: None,
        quick_overlay: None,
        fg_file: None,
        processing_file: false,
        selecting: false,
        session: None,
        recoveries: Vec::new(),
        phase: 0,
        deadline: None,
        signaled: false,
        keys: Keys::default(),
        binding: None,
        pending: None,
        close_after: false,
        last_file: None,
        smoothing_source: None,
        pending_smoothing: false,
        save_at: None,
    };
    if let Err(error) = app.refresh_sources() {
        ui.set_error(error.into());
    }
    if let Some(error) = &app.keys.error {
        ui.set_error(error.as_str().into());
    }
    let _ = platform::priority(app.config.priority);
    if let Some(clip) =
        app.config.last_original.clone().filter(|clip| {
            clip.path.is_file() && settings::FPS.contains(&clip.fps) && clip.frames > 0
        })
    {
        ui.set_original_file(clip.path.to_string_lossy().as_ref().into());
        ui.set_last_file(clip.path.to_string_lossy().as_ref().into());
        ui.set_can_smooth(true);
        app.last_file = Some(clip.path.clone());
        app.smoothing_source = Some(clip);
    }
    app.fit_region();
    app.refresh_recoveries(&ui);
    app.sync(&ui);
    let state = Rc::new(RefCell::new(app));
    let weak = ui.as_weak();
    let s = state.clone();
    ui.on_action(move |action| {
        if let Some(ui) = weak.upgrade() {
            if let Err(error) = s.borrow_mut().action(&action, &ui) {
                ui.set_error(error.into());
            }
        }
    });
    let weak = ui.as_weak();
    let s = state.clone();
    ui.on_change(move |name, value| {
        if let Some(ui) = weak.upgrade() {
            if let Err(error) = s.borrow_mut().change(&name, value, &ui) {
                ui.set_error(error.into());
            }
        }
    });
    let weak = ui.as_weak();
    let s = state.clone();
    ui.on_keyboard_input(move |text, modifiers, repeat| {
        weak.upgrade().is_some_and(|ui| {
            s.borrow_mut()
                .keyboard_input(&text, modifiers as u32, repeat, &ui)
        })
    });
    let weak = ui.as_weak();
    let s = state.clone();
    ui.on_text_change(move |name, value| {
        if let Some(ui) = weak.upgrade() {
            let mut app = s.borrow_mut();
            if app.phase != 0 {
                return;
            }
            if let Ok(value) = value.parse::<u32>() {
                let value = settings::even(value.clamp(32, 7680));
                if name == "region-width" {
                    app.config.region_size.0 = value;
                } else if name == "region-height" {
                    app.config.region_size.1 = value;
                }
                app.fit_region();
                app.sync(&ui);
                app.save_at = Some(Instant::now());
            } else {
                ui.set_error("Enter a size from 32 to 7680".into());
            }
        }
    });
    let weak = ui.as_weak();
    ui.on_minimize(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().set_minimized(true);
        }
    });
    let weak = ui.as_weak();
    let s = state.clone();
    ui.on_request_close(move || {
        if let Some(ui) = weak.upgrade() {
            let mut app = s.borrow_mut();
            if app.session.is_some() {
                app.close_after = true;
                app.stop(&ui);
            } else {
                let _ = slint::quit_event_loop();
            }
        }
    });
    let weak = ui.as_weak();
    let s = state.clone();
    ui.window().on_close_requested(move || {
        if let Some(ui) = weak.upgrade() {
            let mut app = s.borrow_mut();
            if app.session.is_some() {
                app.close_after = true;
                app.stop(&ui);
                return slint::CloseRequestResponse::KeepWindowShown;
            }
        }
        slint::CloseRequestResponse::HideWindow
    });
    ui.show()?;
    platform::prepare(ui.window());
    let weak = ui.as_weak();
    let s = state.clone();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(25),
        move || {
            if let Some(ui) = weak.upgrade() {
                s.borrow_mut().tick(&ui);
            }
        },
    );
    slint::run_event_loop()?;
    timer.stop();
    let app = state.borrow();
    let _ = app.config.save();
    if let Some(session) = &app.session {
        app.audio.shared.clock.lock().unwrap().stop();
        session.stop.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};

    struct TestPlatform(Rc<MinimalSoftwareWindow>, Rc<std::cell::Cell<Duration>>);

    impl slint::platform::Platform for TestPlatform {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }

        fn duration_since_start(&self) -> Duration {
            self.1.get()
        }
    }

    #[test]
    fn render_panels_and_preserve_shortcuts_when_conflicts_are_cancelled() {
        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let time = Rc::new(std::cell::Cell::new(Duration::ZERO));
        slint::platform::set_platform(Box::new(TestPlatform(adapter.clone(), time.clone())))
            .unwrap();
        let ui = AppWindow::new().unwrap();
        ui.global::<swag_ui::SwagTheme>()
            .set_accent(slint::Color::from_rgb_u8(0, 216, 120));
        ui.global::<swag_ui::SwagTheme>().set_control_height(40.0);
        ui.global::<swag_ui::SwagTheme>().set_control_radius(10.0);
        let mut app = App {
            config: Config::default(),
            displays: Vec::new(),
            windows: Vec::new(),
            window_index: 0,
            microphones: vec!["Microphone (USB Audio)".into()],
            outputs: vec!["Speakers (Realtek Audio)".into()],
            audio: AudioEngine::new(Arc::new(AudioShared::default())),
            region: Arc::new(Mutex::new(Region {
                x: 0,
                y: 0,
                width: 1240,
                height: 720,
            })),
            overlay: None,
            quick_overlay: None,
            fg_file: None,
            processing_file: false,
            selecting: false,
            session: None,
            recoveries: Vec::new(),
            phase: 0,
            deadline: None,
            signaled: false,
            keys: Keys::default(),
            binding: None,
            pending: None,
            close_after: false,
            last_file: None,
            smoothing_source: None,
            pending_smoothing: false,
            save_at: None,
        };
        app.sync(&ui);
        assert!(!ui.get_live_logs());
        app.change("live-logs", 1, &ui).unwrap();
        assert!(ui.get_live_logs());
        ui.set_settings_tab(6);
        app.change("live-logs", 0, &ui).unwrap();
        assert_eq!(ui.get_settings_tab(), 3);
        app.change("overlay-mode", 2, &ui).unwrap();
        assert_eq!(ui.get_overlay_mode(), 2);
        assert_eq!(app.config.quick_overlay_mode, 2);
        let balanced_estimate = ui.get_size_estimate();
        app.change("compression", 2, &ui).unwrap();
        assert!(ui.get_auto_bitrate());
        assert_ne!(ui.get_size_estimate(), balanced_estimate);
        app.change("auto-bitrate", 0, &ui).unwrap();
        app.change("bitrate", 20, &ui).unwrap();
        assert_eq!(ui.get_size_estimate(), "~ 151 MB / min");
        app.change("compression", 1, &ui).unwrap();
        assert_eq!(ui.get_size_estimate(), balanced_estimate);
        let bitrate_settings = (
            app.config.bitrate,
            app.config.auto_bitrate,
            app.config.compression,
        );
        app.change("frame-generation-optimization", 1, &ui).unwrap();
        assert!(ui.get_frame_generation_optimization());
        assert_eq!(ui.get_size_estimate(), balanced_estimate);
        app.change("interpolate", 1, &ui).unwrap();
        assert_eq!(ui.get_size_estimate(), balanced_estimate);
        app.change("smoothing-method", 1, &ui).unwrap();
        assert_eq!(ui.get_size_estimate(), "Variable size");
        assert_eq!(ui.get_frame_generation_quality(), 0);
        assert!(app.config.frame_generation_lossless());
        app.change("frame-generation-quality", 1, &ui).unwrap();
        assert_eq!(ui.get_frame_generation_quality(), 1);
        assert_eq!(app.config.recording_quality(), Some(14));
        app.change("frame-generation-quality", 0, &ui).unwrap();
        assert!(app.config.frame_generation_lossless());
        app.change("frame-generation-optimization", 0, &ui).unwrap();
        assert!(!ui.get_frame_generation_optimization());
        assert_eq!(ui.get_size_estimate(), balanced_estimate);
        assert_eq!(
            (
                app.config.bitrate,
                app.config.auto_bitrate,
                app.config.compression
            ),
            bitrate_settings
        );
        app.change("interpolate", 0, &ui).unwrap();
        app.change("smoothing-method", 0, &ui).unwrap();
        let old = app.config.shortcuts;
        let new = Shortcut {
            modifiers: 2,
            key: 0x31,
        };
        app.change("bind", 0, &ui).unwrap();
        app.shortcut(new, &ui);
        assert_eq!(app.config.shortcuts[0], Some(new));
        assert_eq!(app.binding, None);
        app.change("bind", 1, &ui).unwrap();
        app.shortcut(new, &ui);
        assert_eq!(app.config.shortcuts[1], old[1]);
        assert!(app.pending.is_some());
        app.action("cancel-bind", &ui).unwrap();
        assert_eq!(app.config.shortcuts[1], old[1]);
        app.binding = Some(1);
        app.shortcut(new, &ui);
        app.action("combine-bind", &ui).unwrap();
        assert_eq!(app.config.shortcuts[0], app.config.shortcuts[1]);
        app.binding = Some(2);
        app.shortcut(new, &ui);
        assert_eq!(app.config.shortcuts[2], old[2]);
        assert!(app.pending.is_none());
        let alt_p = Shortcut {
            modifiers: 1,
            key: 0x50,
        };
        app.change("bind", 2, &ui).unwrap();
        app.shortcut(alt_p, &ui);
        assert_eq!(app.config.shortcuts[2], Some(alt_p));
        let saved = serde_json::to_vec(&app.config).unwrap();
        let restored: Config = serde_json::from_slice(&saved).unwrap();
        assert_eq!(restored.shortcuts[0], Some(new));
        assert_eq!(restored.shortcuts[1], Some(new));
        assert_eq!(restored.shortcuts[2], Some(alt_p));
        ui.set_error("".into());
        let app = Rc::new(RefCell::new(app));
        let state = app.clone();
        let weak = ui.as_weak();
        ui.on_change(move |name, value| {
            state
                .borrow_mut()
                .change(&name, value, &weak.upgrade().unwrap())
                .unwrap();
        });
        let state = app.clone();
        let weak = ui.as_weak();
        ui.on_keyboard_input(move |text, modifiers, repeat| {
            state.borrow_mut().keyboard_input(
                &text,
                modifiers as u32,
                repeat,
                &weak.upgrade().unwrap(),
            )
        });
        let actions = Rc::new(RefCell::new(Vec::new()));
        let received = actions.clone();
        ui.on_action(move |action| received.borrow_mut().push(action.to_string()));
        adapter.set_size(slint::PhysicalSize::new(760, 164));
        ui.show().unwrap();
        let mut initial_pixels = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(760, 164);
        adapter.draw_if_needed(|renderer| {
            renderer.render(initial_pixels.make_mut_slice(), 760);
        });
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(49.0, 84.0),
            });
        for event in [
            slint::platform::WindowEvent::PointerPressed {
                position: slint::LogicalPosition::new(49.0, 84.0),
                button: slint::platform::PointerEventButton::Left,
            },
            slint::platform::WindowEvent::PointerReleased {
                position: slint::LogicalPosition::new(49.0, 84.0),
                button: slint::platform::PointerEventButton::Left,
            },
        ] {
            ui.window().dispatch_event(event);
        }
        assert_eq!(
            *actions.borrow(),
            ["record"],
            "Record button must receive pointer input"
        );
        let click = |x, y| {
            let position = slint::LogicalPosition::new(x, y);
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerPressed {
                    position,
                    button: slint::platform::PointerEventButton::Left,
                });
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                    position,
                    button: slint::platform::PointerEventButton::Left,
                });
        };
        ui.set_phase(2);
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(290.0, 21.0),
            });
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerPressed {
                position: slint::LogicalPosition::new(290.0, 21.0),
                button: slint::platform::PointerEventButton::Left,
            });
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(340.0, 54.0),
            });
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                position: slint::LogicalPosition::new(340.0, 54.0),
                button: slint::platform::PointerEventButton::Left,
            });
        click(49.0, 84.0);
        assert_eq!(*actions.borrow(), ["record", "record"]);
        click(222.0, 84.0);
        assert_eq!(*actions.borrow(), ["record", "record", "pause"]);
        click(661.0, 15.0);
        assert_eq!(ui.get_panel(), "settings");
        ui.set_panel("".into());
        let was_muted = ui.get_mic_muted();
        click(391.0, 84.0);
        assert_ne!(ui.get_mic_muted(), was_muted);
        ui.set_mic_muted(was_muted);
        ui.set_phase(0);
        ui.set_panel("settings".into());
        ui.set_settings_tab(2);
        adapter.set_size(slint::PhysicalSize::new(760, 650));
        adapter.request_redraw();
        adapter.draw_if_needed(|renderer| {
            let mut pixels = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(760, 650);
            renderer.render(pixels.make_mut_slice(), 760);
        });
        let chord = |modifier: char, key: &str| {
            for text in [modifier.to_string(), key.into()] {
                ui.window()
                    .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.into() });
            }
            for text in [key.to_string(), modifier.to_string()] {
                ui.window()
                    .dispatch_event(slint::platform::WindowEvent::KeyReleased {
                        text: text.into(),
                    });
            }
        };
        click(300.0, 291.0);
        assert_eq!(app.borrow().binding, Some(0));
        chord('\u{11}', "2");
        assert_eq!(
            app.borrow().config.shortcuts[0],
            Some(Shortcut {
                modifiers: 2,
                key: 0x32
            })
        );
        assert_eq!(app.borrow().binding, None);
        click(300.0, 403.0);
        assert_eq!(app.borrow().binding, Some(2));
        chord('\u{12}', "p");
        assert_eq!(app.borrow().config.shortcuts[2], Some(alt_p));
        assert_eq!(app.borrow().binding, None);
        click(300.0, 291.0);
        chord('\u{11}', "1");
        assert!(app.borrow().pending.is_some());
        app.borrow_mut().action("combine-bind", &ui).unwrap();
        ui.set_status("Saved".into());
        slint::platform::update_timers_and_animations();
        time.set(time.get() + Duration::from_millis(4900));
        slint::platform::update_timers_and_animations();
        assert!(ui.get_status_shown());
        time.set(time.get() + Duration::from_millis(200));
        slint::platform::update_timers_and_animations();
        assert!(!ui.get_status_shown());
        ui.set_status("Ready".into());
        slint::platform::update_timers_and_animations();
        assert!(ui.get_status_shown());
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/previews");
        std::fs::create_dir_all(&directory).unwrap();
        for (name, panel, tab, height) in [
            ("compact", "", 0, 164),
            ("video", "settings", 0, 650),
            ("audio", "settings", 1, 650),
            ("shortcuts", "settings", 2, 650),
            ("general", "settings", 3, 650),
            ("performance", "settings", 4, 650),
            ("nvidia-fg", "settings", 5, 650),
            ("capture-full", "source", 0, 350),
            ("capture-window", "source", 0, 350),
            ("capture", "source", 0, 500),
            ("microphone", "mic", 0, 370),
            ("fps", "fps", 0, 280),
            ("timer", "timer", 0, 280),
            ("recording", "", 0, 164),
            ("saved", "", 0, 164),
            ("recovery", "", 0, 164),
            ("recovery-error", "", 0, 164),
            ("encoder-ready", "settings", 0, 650),
            ("encoder-error", "settings", 0, 650),
            ("diagnostics", "", 0, 164),
            ("smoothing-off", "settings", 0, 650),
            ("smoothing-cpu", "settings", 0, 650),
            ("smoothing-tooltip", "settings", 0, 650),
            ("smoothing-revealed", "settings", 0, 650),
            ("frame-generation", "settings", 0, 650),
            ("frame-generation-compact", "settings", 0, 650),
            ("frame-generation-tooltip", "settings", 0, 650),
            ("settings-motion", "settings", 0, 650),
            ("capture-motion", "source", 0, 350),
        ] {
            ui.set_encoder_name(
                if name == "encoder-ready" || name == "diagnostics" {
                    "NVIDIA NVENC"
                } else {
                    ""
                }
                .into(),
            );
            ui.set_encoder_info(
                match name {
                    "encoder-ready" => "NVIDIA NVENC: 480 FPS checked at 1920×1080",
                    "encoder-error" => "AMD AMF: DLL amfrt64.dll failed to open",
                    _ => "",
                }
                .into(),
            );
            ui.set_recovery_count(if name.starts_with("recovery") { 1 } else { 0 });
            ui.set_error(
                if name == "recovery-error" {
                    "The video is empty or cannot be decoded. Original tracks were kept."
                } else {
                    ""
                }
                .into(),
            );
            ui.set_status(
                match name {
                    "recording" => "Recording",
                    "saved" => "Saved",
                    _ => "Ready",
                }
                .into(),
            );
            ui.set_source_mode(match name {
                "capture" => 2,
                "capture-window" => 1,
                _ => 0,
            });
            ui.set_panel(panel.into());
            ui.set_settings_tab(tab);
            if name.starts_with("frame-generation") {
                for (setting, value) in [
                    ("interpolate", 1),
                    ("smoothing-method", 1),
                    ("frame-generation-optimization", 1),
                    (
                        "frame-generation-quality",
                        i32::from(name == "frame-generation-compact"),
                    ),
                ] {
                    app.borrow_mut().change(setting, value, &ui).unwrap();
                }
            } else if name.starts_with("smoothing") {
                app.borrow_mut().change("smoothing-method", 0, &ui).unwrap();
                app.borrow_mut()
                    .change(
                        "interpolate",
                        i32::from(name != "smoothing-off" && name != "smoothing-revealed"),
                        &ui,
                    )
                    .unwrap();
            }
            adapter.set_size(slint::PhysicalSize::new(760, height));
            ui.show().unwrap();
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                    position: slint::LogicalPosition::new(450.0, 145.0),
                });
            slint::platform::update_timers_and_animations();
            time.set(time.get() + Duration::from_millis(200));
            slint::platform::update_timers_and_animations();
            let mut pixels = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(760, height);
            adapter.request_redraw();
            adapter.draw_if_needed(|renderer| {
                renderer.render(pixels.make_mut_slice(), 760);
            });
            if name.starts_with("frame-generation") || name.starts_with("smoothing") {
                ui.window()
                    .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                        position: slint::LogicalPosition::new(450.0, 450.0),
                        delta_x: 0.0,
                        delta_y: -2000.0,
                    });
                if name == "frame-generation" {
                    click(291.0, 525.0);
                    assert!(!app.borrow().config.frame_generation_optimization);
                    click(291.0, 525.0);
                    assert!(app.borrow().config.frame_generation_optimization);
                }
                if name == "frame-generation-tooltip" || name == "smoothing-tooltip" {
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                            position: if name == "frame-generation-tooltip" {
                                slint::LogicalPosition::new(210.0, 525.0)
                            } else {
                                slint::LogicalPosition::new(89.0, 469.0)
                            },
                        });
                }
                if name == "smoothing-revealed" {
                    click(291.0, 580.0);
                    assert!(app.borrow().config.interpolate);
                    assert_eq!(app.borrow().config.smoothing_method, 0);
                }
                slint::platform::update_timers_and_animations();
                time.set(time.get() + Duration::from_millis(1500));
                slint::platform::update_timers_and_animations();
                adapter.request_redraw();
                adapter.draw_if_needed(|renderer| {
                    renderer.render(pixels.make_mut_slice(), 760);
                });
            }
            if name == "settings-motion" || name == "capture-motion" {
                let before = pixels.as_bytes().to_vec();
                if name == "settings-motion" {
                    click(240.0, 239.0);
                    assert_eq!(ui.get_settings_tab(), 1);
                } else {
                    click(185.0, 237.0);
                    assert_eq!(ui.get_source_mode(), 1);
                    assert_eq!(app.borrow().config.source, 1);
                }
                slint::platform::update_timers_and_animations();
                time.set(time.get() + Duration::from_millis(80));
                slint::platform::update_timers_and_animations();
                adapter.request_redraw();
                adapter.draw_if_needed(|renderer| {
                    renderer.render(pixels.make_mut_slice(), 760);
                });
                assert_ne!(pixels.as_bytes(), before.as_slice());
                let moving = pixels.as_bytes().to_vec();
                time.set(time.get() + Duration::from_millis(240));
                slint::platform::update_timers_and_animations();
                let mut settled = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(760, height);
                adapter.request_redraw();
                adapter.draw_if_needed(|renderer| {
                    renderer.render(settled.make_mut_slice(), 760);
                });
                let header = 219 * 760 * 3..259 * 760 * 3;
                assert_ne!(
                    &moving[header.clone()],
                    &settled.as_bytes()[header],
                    "{name} indicator must animate"
                );
            }
            image::save_buffer(
                directory.join(format!("{name}.png")),
                pixels.as_bytes(),
                760,
                height,
                image::ColorType::Rgb8,
            )
            .unwrap();
        }
        ui.hide().unwrap();
    }
}
