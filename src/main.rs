#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod benchmark;
mod capture;
mod diagnostics;
mod gui;
mod input;
mod interaction;
mod results;
mod session;
mod vision;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(windows)]
use windows as platform;
#[cfg(not(any(target_os = "linux", windows)))]
compile_error!("Typometer supports Linux and Windows");

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    time::Duration,
};
use vision::Roi;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Open the Typometer desktop interface.
    Gui,
    /// Measure typing latency in an editor on the target display.
    Run {
        /// Limit calibration to a screen area (defaults to the target display).
        #[arg(long, value_name = "X,Y,WIDTH,HEIGHT")]
        roi: Option<Roi>,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        count: u32,
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(0..=100))]
        warmup: u32,
        #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(u32).range(1..=100))]
        batch_size: u32,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(0..=60_000))]
        interval_ms: u64,
        #[arg(long, default_value_t = 3000, value_parser = clap::value_parser!(u64).range(100..=60_000))]
        timeout_ms: u64,
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=30))]
        countdown: u64,
        #[arg(long, default_value = "typometer.csv")]
        output: PathBuf,
        /// Leave calibration and measurement periods on the line.
        #[arg(long)]
        no_cleanup: bool,
    },
    /// Read frame dimensions and optionally save a PNG to locate the ROI.
    Probe {
        #[arg(long)]
        snapshot: Option<PathBuf>,
        /// Observe capture timing for this many seconds after the first frame.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=60))]
        seconds: Option<u64>,
        /// Compare capture methods on Windows or Wayland (default: 3 seconds per method).
        #[arg(long)]
        compare: bool,
    },
}

fn ns(duration: Duration) -> u64 {
    duration.as_nanos().try_into().unwrap_or(u64::MAX)
}

#[cfg(windows)]
fn attach_console_for_cli() -> Result<()> {
    use windows_sys::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, GetLastError},
        System::Console::{ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole},
    };

    // The GUI-subsystem executable has no console at startup. Attach the
    // invoking shell only for CLI commands, or create one when launched alone.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) != 0 || GetLastError() == ERROR_ACCESS_DENIED {
            return Ok(());
        }
        ensure!(
            AllocConsole() != 0,
            "could not create a console for CLI output"
        );
    }
    Ok(())
}

fn cli_runtime() -> Result<tokio::runtime::Runtime> {
    platform::initialize()?;
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn main() -> Result<()> {
    let parsed = Cli::try_parse();
    #[cfg(windows)]
    if !matches!(
        &parsed,
        Ok(Cli {
            command: None | Some(Command::Gui)
        })
    ) {
        attach_console_for_cli()?;
    }
    let cli = parsed.unwrap_or_else(|error| error.exit());

    match cli.command.unwrap_or(Command::Gui) {
        Command::Gui => gui::open(),
        Command::Probe {
            snapshot,
            seconds,
            compare,
        } => {
            let frame = cli_runtime()?
                .block_on(platform::probe(seconds.map(Duration::from_secs), compare))?;
            save_probe(frame, snapshot)
        }
        Command::Run {
            roi,
            count,
            warmup,
            batch_size,
            interval_ms,
            timeout_ms,
            countdown,
            output,
            no_cleanup,
        } => {
            ensure!(
                io::stdin().is_terminal(),
                "measurement requires an interactive terminal"
            );
            ensure!(
                roi.is_none_or(|roi| roi.width <= 8192 && roi.height <= 8192),
                "ROI width and height must be at most 8192 pixels"
            );

            let settings = benchmark::Settings {
                count: count as usize,
                warmup: warmup as usize,
                batch_size: batch_size as usize,
                interval: Duration::from_millis(interval_ms),
                timeout: Duration::from_millis(timeout_ms),
                countdown,
                auto_cleanup: !no_cleanup,
            };
            let report = cli_runtime()?.block_on(session::run(
                roi,
                &settings,
                Some(&output),
                &interaction::Interaction::Terminal,
                None,
            ));
            let summary = report.summary;
            if let Some(csv) = report.csv {
                eprintln!(
                    "Results: {} and {}",
                    csv.display(),
                    csv.with_extension("json").display()
                );
            }
            if let (Some(min), Some(mean), Some(median), Some(p95)) = (
                summary.min_ms,
                summary.mean_ms,
                summary.median_ms,
                summary.p95_ms,
            ) {
                println!(
                    "{} valid, {} failed | min {min:.2} ms | mean {mean:.2} ms | median {median:.2} ms | P95 {p95:.2} ms",
                    summary.valid, summary.failed
                );
            }
            report.error.map_or(Ok(()), Err)
        }
    }
}

fn save_probe(frame: std::sync::Arc<vision::Frame>, snapshot: Option<PathBuf>) -> Result<()> {
    println!("Capture frame: {}×{} pixels", frame.width, frame.height);
    if let Some(path) = snapshot {
        use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("create {}", path.display()))?;
        PngEncoder::new(file).write_image(
            &frame.pixels,
            frame.width as u32,
            frame.height as u32,
            ColorType::L8.into(),
        )?;
        println!("Saved {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_accepts_a_trailing_option_terminator() {
        let cli = Cli::try_parse_from(["typometer", "gui", "--"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Gui)));
    }
}
