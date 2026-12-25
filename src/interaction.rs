use crate::capture::CaptureRates;
use crate::{capture::Capture, diagnostics::Screenshots, gui::MeasurementEvent, vision::Frame};
use anyhow::{Result, ensure};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::{
    io::{self, IsTerminal},
    time::Duration,
};
pub enum Progress {
    #[cfg(target_os = "linux")]
    Authorizing,
    Countdown(u64),
    Calibrating,
    Measuring,
    Sample(u64),
    #[cfg(windows)]
    ProgramName(String),
    CaptureRates(CaptureRates),
    Cleaning,
}

pub enum Interaction {
    Terminal,
    Graphical {
        events: std::sync::mpsc::Sender<MeasurementEvent>,
        focused: Arc<AtomicBool>,
        wake: cpui::Waker,
        screenshots: Mutex<Screenshots>,
    },
}

impl Interaction {
    pub fn remember_baseline(&self, frame: &Arc<Frame>) {
        if let Self::Graphical { screenshots, .. } = self {
            screenshots.lock().unwrap().baseline = Some(frame.clone());
        }
    }

    pub fn remember_calibrated_frame(&self, frame: &Arc<Frame>) {
        if let Self::Graphical { screenshots, .. } = self {
            screenshots.lock().unwrap().calibrated = Some(frame.clone());
        }
    }

    pub fn finish_capture(&self, capture: &Capture) {
        if let Self::Graphical { screenshots, .. } = self {
            let mut screenshots = screenshots.lock().unwrap();
            (screenshots.last_roi, screenshots.last_frames) = capture.recent_frames();
            screenshots.rates = capture.rates();
        }
    }

    pub fn take_screenshots(&self) -> Option<Screenshots> {
        match self {
            Self::Graphical { screenshots, .. } => {
                Some(std::mem::take(&mut *screenshots.lock().unwrap()))
            }
            Self::Terminal => None,
        }
    }

    pub async fn confirm(&self, countdown: u64) -> Result<()> {
        if matches!(self, Self::Terminal) {
            ensure!(
                io::stdin().is_terminal(),
                "measurement requires an interactive terminal"
            );
            eprintln!(
                "Use a disposable test document. Keep the editor focused and leave the caret at the end of the test line throughout the run.\nPress Enter here, then switch to the editor before the countdown ends."
            );
            let (answer, confirmation) = tokio::sync::oneshot::channel();
            std::thread::Builder::new()
                .name("typometer-confirm".into())
                .spawn(move || {
                    let mut line = String::new();
                    let _ = answer.send(io::stdin().read_line(&mut line));
                })?;
            ensure!(confirmation.await?? > 0, "terminal input closed");
        }
        for second in (1..=countdown).rev() {
            self.publish(Progress::Countdown(second));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.ensure_editor_focus()
    }

    pub fn ensure_editor_focus(&self) -> Result<()> {
        if let Self::Graphical { focused, .. } = self {
            ensure!(
                !focused.load(Ordering::Acquire),
                "Typometer still has focus. Switch to the editor during the countdown."
            );
        }
        Ok(())
    }

    pub fn publish(&self, progress: Progress) {
        match self {
            Self::Terminal => match progress {
                Progress::Countdown(second) => eprintln!("{second}…"),
                Progress::Sample(nanoseconds) => {
                    let _ = nanoseconds;
                }
                Progress::CaptureRates(rates) => {
                    let _ = (rates.screen_hz, rates.capture_hz);
                }
                _ => {}
            },
            Self::Graphical { events, wake, .. } => {
                let _ = events.send(MeasurementEvent::Progress(progress));
                wake.wake();
            }
        }
    }
}
