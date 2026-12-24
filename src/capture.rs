use crate::vision::{Frame, Roi};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tokio::sync::watch;

const FRAME_HISTORY: usize = 24;

#[derive(Default)]
struct State {
    frames: VecDeque<(u64, Arc<Frame>)>,
    frame_intervals_ns: VecDeque<u64>,
    last_frame_at: Option<std::time::Instant>,
    screen_refresh_hz: Option<f64>,
    capture_rate_hz: Option<f64>,
    roi: Option<Roi>,
    calibrated: bool,
    sequence: u64,
    error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CaptureRates {
    pub screen_hz: Option<f64>,
    pub capture_hz: Option<f64>,
}

pub struct Capture {
    state: Arc<Mutex<State>>,
    changed: watch::Receiver<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone)]
pub struct FrameSource {
    state: Arc<Mutex<State>>,
    notify: watch::Sender<()>,
}

impl FrameSource {
    pub fn roi(&self) -> Option<Roi> {
        self.state.lock().unwrap().roi
    }

    pub fn is_closed(&self) -> bool {
        self.notify.is_closed()
    }

    pub fn publish(&self, roi: Option<Roi>, frame: Frame) {
        let mut state = self.state.lock().unwrap();
        if state.roi != roi {
            return;
        }
        if let Some(previous) = state.last_frame_at.replace(frame.at) {
            let interval_ns = frame.at.saturating_duration_since(previous).as_nanos() as u64;
            if interval_ns != 0 {
                state.frame_intervals_ns.push_back(interval_ns);
                if state.frame_intervals_ns.len() > 120 {
                    state.frame_intervals_ns.pop_front();
                }
                let total = state
                    .frame_intervals_ns
                    .iter()
                    .map(|&interval| u128::from(interval))
                    .sum::<u128>();
                if total != 0 {
                    state.capture_rate_hz = Some(
                        state.frame_intervals_ns.len() as f64 * 1_000_000_000.0 / total as f64,
                    );
                }
            }
        }
        state.screen_refresh_hz = frame.screen_refresh_hz.filter(|rate| *rate > 0.0);
        state.sequence += 1;
        let sequence = state.sequence;
        let history = if state.calibrated { FRAME_HISTORY } else { 1 };
        if state.frames.len() == history {
            state.frames.pop_front();
        }
        state.frames.push_back((sequence, Arc::new(frame)));
        let _ = self.notify.send(());
    }

    fn fail(&self, error: &anyhow::Error) {
        self.state.lock().unwrap().error = Some(format!("{error:#}"));
        let _ = self.notify.send(());
    }
}

impl Capture {
    pub fn start(
        name: &str,
        roi: Option<Roi>,
        source: impl FnOnce(FrameSource) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let state = Arc::new(Mutex::new(State {
            roi,
            ..State::default()
        }));
        let (notify, changed) = watch::channel(());
        let worker = FrameSource {
            state: state.clone(),
            notify,
        };
        let worker = thread::Builder::new().name(name.into()).spawn(move || {
            if let Err(error) = source(worker.clone()) {
                worker.fail(&error);
            }
        })?;
        Ok(Self {
            state,
            changed,
            worker: Some(worker),
        })
    }

    pub fn narrow(&mut self, region: Roi) -> Result<Roi> {
        let mut state = self.state.lock().unwrap();
        let (index, latest) = state.frames.back().context("missing calibration frame")?;
        let cropped = (*index, Arc::new(latest.crop(region)?));
        let absolute = Roi {
            x: region.x + state.roi.map_or(0, |roi| roi.x),
            y: region.y + state.roi.map_or(0, |roi| roi.y),
            ..region
        };
        state.roi = Some(absolute);
        state.calibrated = true;
        state.frames.clear();
        state.frames.push_back(cropped);
        Ok(absolute)
    }

    pub async fn latest_after(
        &mut self,
        after: u64,
        timeout: Duration,
    ) -> Result<(u64, Arc<Frame>)> {
        self.wait_frame(Some(after), timeout, false).await
    }

    pub fn rates(&self) -> CaptureRates {
        let state = self.state.lock().unwrap();
        CaptureRates {
            screen_hz: state.screen_refresh_hz,
            capture_hz: state.capture_rate_hz,
        }
    }

    pub async fn frame(
        &mut self,
        after: Option<u64>,
        timeout: Duration,
    ) -> Result<(u64, Arc<Frame>)> {
        self.wait_frame(after, timeout, true).await
    }

    async fn wait_frame(
        &mut self,
        after: Option<u64>,
        timeout: Duration,
        ordered: bool,
    ) -> Result<(u64, Arc<Frame>)> {
        tokio::time::timeout(timeout, async {
            loop {
                {
                    let state = self.state.lock().unwrap();
                    if let Some(error) = &state.error {
                        bail!("{error}");
                    }
                    let next = match after {
                        None => state.frames.back(),
                        Some(sequence) if !ordered => {
                            state.frames.back().filter(|(index, _)| *index > sequence)
                        }
                        Some(sequence) => {
                            if let Some((oldest, _)) = state.frames.front() {
                                ensure!(*oldest <= sequence + 1, "capture consumer missed frames");
                            }
                            state.frames.iter().find(|(index, _)| *index > sequence)
                        }
                    };
                    if let Some(frame) = next {
                        return Ok(frame.clone());
                    }
                }
                self.changed
                    .changed()
                    .await
                    .context("screen capture closed")?;
            }
        })
        .await
        .context("timed out waiting for a captured frame")?
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let (_, empty) = watch::channel(());
        self.changed = empty;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn luma(red: u8, green: u8, blue: u8) -> u8 {
    ((77 * u16::from(red) + 150 * u16::from(green) + 29 * u16::from(blue)) >> 8) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn estimates_capture_rate_from_delivered_frame_timestamps() {
        let state = Arc::new(Mutex::new(State::default()));
        let (notify, _) = watch::channel(());
        let source = FrameSource {
            state: state.clone(),
            notify,
        };
        let start = Instant::now();
        for frame_index in 0..121_u64 {
            source.publish(
                None,
                Frame {
                    width: 1,
                    height: 1,
                    pixels: vec![0],
                    at: start + Duration::from_nanos(frame_index * 16_666_667),
                    gap_ns: None,
                    read_ns: 0,
                    dropped: 0,
                    screen_refresh_hz: Some(60.0),
                },
            );
        }
        let rates = source.state.lock().unwrap();
        assert_eq!(rates.screen_refresh_hz, Some(60.0));
        assert!((rates.capture_rate_hz.unwrap() - 60.0).abs() < 0.01);
        assert_eq!(rates.frame_intervals_ns.len(), 120);
    }
}
