use crate::capture::CaptureRates;
use anyhow::{Result, ensure};
#[cfg(feature = "gui")]
use std::sync::{
    Arc,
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
    #[cfg(feature = "gui")]
    Graphical {
        progress: std::sync::mpsc::Sender<Progress>,
        focused: Arc<AtomicBool>,
        wake: cpui::Waker,
    },
}

impl Interaction {
    pub async fn confirm(&self, countdown: u64) -> Result<()> {
        if matches!(self, Self::Terminal) {
            ensure!(
                io::stdin().is_terminal(),
                "measurement requires an interactive terminal"
            );
            eprintln!(
                "Use a disposable test document with the caret at the end of the test line. Keep the editor focused while Typometer types and removes periods.\nPress Enter here, then switch to the editor before the countdown ends."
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
        #[cfg(feature = "gui")]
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
            #[cfg(feature = "gui")]
            Self::Graphical {
                progress: sender,
                wake,
                ..
            } => {
                let _ = sender.send(progress);
                wake.wake();
            }
        }
    }
}
