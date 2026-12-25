use crate::vision::{Frame, Roi};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tokio::sync::watch;

pub(crate) const MEASUREMENT_POLL_INTERVAL: Duration = Duration::from_micros(500);
// Keep at least 128 ms of ordered history at the fastest polling rate.
const FRAME_HISTORY: usize = 256;
const CAPTURE_RATE_WINDOW: usize = 120;

#[derive(Default)]
struct State {
    frames: VecDeque<(u64, Arc<Frame>)>,
    spare_pixels: Option<Vec<u8>>,
    frame_intervals_ns: VecDeque<u64>,
    frame_interval_total_ns: u128,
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
    #[cfg(any(target_os = "linux", test))]
    pub fn roi(&self) -> Option<Roi> {
        self.state.lock().unwrap().roi
    }

    pub fn region(&self) -> (Option<Roi>, bool) {
        let state = self.state.lock().unwrap();
        (state.roi, state.calibrated)
    }

    pub fn is_closed(&self) -> bool {
        self.notify.is_closed()
    }

    pub fn pixel_buffer(&self, roi: Option<Roi>, size: usize) -> Vec<u8> {
        let recycled = {
            let mut state = self.state.lock().unwrap();
            if state.roi == roi {
                state.spare_pixels.take()
            } else {
                None
            }
        };
        let mut pixels = recycled.unwrap_or_default();
        pixels.reserve(size);
        pixels
    }

    pub fn publish(&self, roi: Option<Roi>, frame: Frame) {
        let mut state = self.state.lock().unwrap();
        if state.roi != roi {
            return;
        }
        if let Some(previous) = state.last_frame_at.replace(frame.at) {
            let interval_ns = frame.at.saturating_duration_since(previous).as_nanos() as u64;
            if interval_ns != 0 {
                if state.frame_intervals_ns.len() == CAPTURE_RATE_WINDOW {
                    let oldest = state.frame_intervals_ns.pop_front().unwrap();
                    state.frame_interval_total_ns -= u128::from(oldest);
                }
                state.frame_intervals_ns.push_back(interval_ns);
                state.frame_interval_total_ns += u128::from(interval_ns);
                state.capture_rate_hz = Some(
                    state.frame_intervals_ns.len() as f64 * 1_000_000_000.0
                        / state.frame_interval_total_ns as f64,
                );
            }
        }
        state.screen_refresh_hz = frame.screen_refresh_hz.filter(|rate| *rate > 0.0);
        state.sequence += 1;
        let sequence = state.sequence;
        let history = if state.calibrated { FRAME_HISTORY } else { 1 };
        if state.frames.len() == history
            && let Some((_, oldest)) = state.frames.pop_front()
            && let Some(mut oldest) = Arc::into_inner(oldest)
        {
            oldest.pixels.clear();
            state.spare_pixels = Some(oldest.pixels);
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
        state.spare_pixels = None;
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

    pub(crate) fn recent_frames(&self) -> (Option<Roi>, Vec<Arc<Frame>>) {
        let state = self.state.lock().unwrap();
        let start = state.frames.len().saturating_sub(3);
        let frames = state
            .frames
            .iter()
            .skip(start)
            .map(|(_, frame)| frame.clone())
            .collect();
        (state.roi, frames)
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
                        Some(sequence) => match state.frames.front() {
                            Some((oldest, _)) => {
                                ensure!(*oldest <= sequence + 1, "capture consumer missed frames");
                                state.frames.get((sequence + 1 - oldest) as usize)
                            }
                            None => None,
                        },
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

#[cfg(target_os = "linux")]
pub(crate) async fn trace(capture: &mut Capture, duration: Duration, pipewire: bool) -> Result<()> {
    // Keep the negotiated monitor stream and copy only a pixel for the timing probe.
    capture.narrow(Roi {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    })?;
    let (mut sequence, first) = capture.frame(None, Duration::ZERO).await?;
    let deadline = tokio::time::Instant::now() + duration;
    let mut observed = Vec::new();
    let mut source_gaps = Vec::new();
    let mut pts_to_dequeue = Vec::new();
    let mut reads = Vec::new();
    let mut dropped = first.dropped;

    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let (index, frame) = match capture.frame(Some(sequence), left).await {
            Ok(frame) => frame,
            Err(error)
                if error
                    .chain()
                    .any(|cause| cause.is::<tokio::time::error::Elapsed>()) =>
            {
                break;
            }
            Err(error) => return Err(error).context("observe captured frames"),
        };
        if frame.at > deadline.into_std() {
            break;
        }
        sequence = index;
        dropped = frame.dropped;
        reads.push(frame.read_ns as f64 / 1_000_000.0);
        if let Some(gap) = frame.gap_ns {
            observed.push(gap as f64 / 1_000_000.0);
        }
        if let Some(timing) = frame.source_timing {
            if let Some(gap) = timing.gap_ns {
                source_gaps.push(gap as f64 / 1_000_000.0);
            }
            pts_to_dequeue.push(
                timing.dequeue_monotonic_ns.saturating_sub(timing.pts_ns) as f64 / 1_000_000.0,
            );
        }
    }

    println!(
        "Received {} frames in {:.1} s ({:.1} FPS)",
        observed.len(),
        duration.as_secs_f64(),
        observed.len() as f64 / duration.as_secs_f64()
    );
    print_timing("Frame-ready intervals", &mut observed);
    print_timing("Frame read", &mut reads);
    if pipewire {
        println!(
            "PipeWire sequence gaps or invalid frames: {}",
            dropped.saturating_sub(first.dropped)
        );
        print_timing("PipeWire source PTS intervals", &mut source_gaps);
        print_timing(
            "Dequeue clock minus source PTS (same clock required)",
            &mut pts_to_dequeue,
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn print_timing(label: &str, values: &mut [f64]) {
    if values.is_empty() {
        println!("{label}: unavailable");
        return;
    }
    values.sort_by(f64::total_cmp);
    let average = values.iter().sum::<f64>() / values.len() as f64;
    let p95 = values[(values.len() * 95).div_ceil(100) - 1];
    println!(
        "{label}: mean {average:.2} ms, P95 {p95:.2} ms ({} readings)",
        values.len()
    );
}

pub fn luma(red: u8, green: u8, blue: u8) -> u8 {
    ((77 * u16::from(red) + 150 * u16::from(green) + 29 * u16::from(blue)) >> 8) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn recycles_only_unshared_frames_and_discards_full_screen_buffers_after_narrowing() {
        let state = Arc::new(Mutex::new(State::default()));
        let (notify, changed) = watch::channel(());
        let source = FrameSource {
            state: state.clone(),
            notify,
        };
        let mut capture = Capture {
            state,
            changed,
            worker: None,
        };
        let roi = Roi {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        let publish = || {
            let mut pixels = source.pixel_buffer(None, 32);
            pixels.resize(32, 10);
            source.publish(
                None,
                Frame {
                    width: 8,
                    height: 4,
                    pixels,
                    at: Instant::now(),
                    gap_ns: None,
                    read_ns: 0,
                    dropped: 0,
                    screen_refresh_hz: None,
                    source_timing: None,
                },
            );
        };
        publish();
        let first = capture.state.lock().unwrap().frames[0].1.clone();
        publish();
        assert!(capture.state.lock().unwrap().spare_pixels.is_none());
        let second_pixels = capture.state.lock().unwrap().frames[0].1.pixels.as_ptr();
        publish();
        let mut reused = source.pixel_buffer(None, 32);
        assert_eq!(reused.as_ptr(), second_pixels);
        assert!(reused.is_empty());
        reused.resize(32, 42);
        assert_eq!(first.pixels, [10; 32]);

        publish();
        assert!(capture.state.lock().unwrap().spare_pixels.is_some());
        assert_eq!(capture.narrow(roi).unwrap(), roi);
        assert!(capture.state.lock().unwrap().spare_pixels.is_none());
    }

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
                    source_timing: None,
                },
            );
        }
        let rates = source.state.lock().unwrap();
        assert_eq!(rates.screen_refresh_hz, Some(60.0));
        assert!((rates.capture_rate_hz.unwrap() - 60.0).abs() < 0.01);
        assert_eq!(rates.frame_intervals_ns.len(), 120);
    }
}
