mod capture;
mod encoder;
mod pipeline;
mod smoothing;
mod storage;

pub use crate::settings::Clip;
pub use capture::Target;
pub use encoder::find_encoder;
pub use storage::recoverable;

use crate::{audio::AudioShared, platform::Region, settings::Config};
use pipeline::{RecordingRequest, record};
use smoothing::smooth_clip;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
use storage::{claim, recover};

struct Recorded {
    frames: u64,
    failure: Option<String>,
    diagnostic: serde_json::Value,
}

pub enum Event {
    Started,
    Cancelled,
    Finished(PathBuf),
    Recovered(PathBuf, bool),
    Encoder(String, String),
    Diagnostic(String),
    Progress(&'static str, Option<f32>),
    Original(Clip, bool),
    Smoothed(PathBuf),
    Failed(String),
}

pub struct Session {
    pub stop: Arc<AtomicBool>,
    pub events: mpsc::Receiver<Event>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Session {
    fn spawn(task: impl FnOnce(Arc<AtomicBool>, mpsc::Sender<Event>) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (tx, events) = mpsc::channel();
        let worker = thread::spawn(move || task(flag, tx));
        Self {
            stop,
            events,
            worker: Some(worker),
        }
    }

    pub fn smooth(clip: Clip, method: usize) -> Result<Self, String> {
        let encoder = find_encoder().ok_or("FFmpeg not found")?;
        Ok(Self::spawn(move |cancel, tx| {
            let event = match smooth_clip(&encoder, &clip, method, cancel.clone(), &tx) {
                Ok(path) => Event::Smoothed(path),
                Err(_) if cancel.load(Ordering::Relaxed) => Event::Cancelled,
                Err(error) => Event::Failed(format!("{error}. Original: {}", clip.path.display())),
            };
            let _ = tx.send(event);
        }))
    }

    pub fn smooth_file(
        path: PathBuf,
        output: PathBuf,
        format: usize,
        quality: usize,
    ) -> Result<Self, String> {
        let encoder = find_encoder().ok_or("FFmpeg not found")?;
        Ok(Self::spawn(move |cancel, tx| {
            let _ = tx.send(Event::Progress("Smoothing", None));
            let event = match smoothing::smooth_file(
                &encoder,
                &path,
                &output,
                format,
                quality,
                cancel.clone(),
                &tx,
            ) {
                Ok(path) => Event::Smoothed(path),
                Err(_) if cancel.load(Ordering::Relaxed) => Event::Cancelled,
                Err(error) => Event::Failed(error),
            };
            let _ = tx.send(event);
        }))
    }

    pub fn recover(work: PathBuf) -> Result<Self, String> {
        let encoder = find_encoder().ok_or("FFmpeg not found")?;
        let (lock, info) = claim(&work)?;
        Ok(Self::spawn(move |_, tx| {
            let event = match recover(&work, &encoder, lock, info, Some(&tx)) {
                Ok((path, silent)) => Event::Recovered(path, silent),
                Err(error) => {
                    Event::Failed(format!("{error}. Original tracks: {}", work.display()))
                }
            };
            let _ = tx.send(event);
        }))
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
        let request = RecordingRequest {
            config,
            target,
            region,
            display,
            audio,
        };
        Ok(Self::spawn(move |stop, tx| {
            if let Err(error) = record(request, stop, &encoder, &tx) {
                let _ = tx.send(Event::Failed(error));
            }
        }))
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

#[cfg(test)]
mod tests;
