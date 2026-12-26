use crate::{
    benchmark::Settings,
    platform,
    results::{Metadata, Output, Summary},
    vision::Roi,
};
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use tokio::sync::oneshot;

pub struct Report {
    pub summary: Summary,
    pub csv: Option<PathBuf>,
    pub error: Option<anyhow::Error>,
    pub diagnostics: Option<Box<crate::diagnostics::Bundle>>,
}

pub(crate) struct Backends {
    pub input: Option<&'static str>,
    pub capture: &'static str,
    pub memory_type: Option<&'static str>,
    pub time_basis: &'static str,
}

pub async fn run(
    roi: Option<Roi>,
    settings: &Settings,
    path: Option<&Path>,
    interaction: &crate::interaction::Interaction,
    cancel: Option<oneshot::Receiver<()>>,
) -> Report {
    let mut samples = Vec::new();
    let (platform_name, capture, time_basis) = platform::capture_metadata();
    let mut backends = Backends {
        input: None,
        capture,
        memory_type: None,
        time_basis,
    };
    let mut measured_roi = None;
    let (output, outcome) = match path.map(Output::create).transpose() {
        Ok(output) => {
            let outcome = platform::measure(
                roi,
                settings,
                &mut samples,
                &mut backends,
                &mut measured_roi,
                interaction,
                cancel,
            )
            .await;
            (output, outcome)
        }
        Err(error) => (None, Err(error)),
    };
    let summary = Summary::compute(&samples);
    let mut metadata = Metadata {
        schema_version: 4,
        typometer_version: env!("CARGO_PKG_VERSION"),
        platform: platform_name,
        desktop: platform::desktop(),
        capture_backend: backends.capture,
        memory_type: backends.memory_type,
        input_backend: backends.input,
        time_basis: backends.time_basis,
        requested_samples: settings.count,
        requested_warmup: settings.warmup,
        interval_ms: settings.interval.as_millis() as u64,
        timeout_ms: settings.timeout.as_millis() as u64,
        batch_size: settings.batch_size,
        auto_cleanup: settings.auto_cleanup,
        roi: measured_roi,
        requested_roi: roi,
        error: outcome.as_ref().err().map(|error| format!("{error:#}")),
        summary,
    };
    let mut error = outcome.err();
    let mut csv = None;
    if let Some(output) = output {
        let path = output.csv_path().to_owned();
        match output.write(&samples, &metadata) {
            Ok(()) => csv = Some(path),
            Err(write_error) => {
                let message = format!("save results to {}: {write_error:#}", path.display());
                error = Some(error.map_or_else(
                    || anyhow::anyhow!("{message}"),
                    |error| error.context(message.clone()),
                ));
                metadata.error = error.as_ref().map(|error| format!("{error:#}"));
            }
        }
    }
    Report {
        summary,
        csv,
        diagnostics: if error.is_some() {
            interaction.take_screenshots().map(|screenshots| {
                Box::new(crate::diagnostics::Bundle {
                    metadata,
                    samples,
                    screenshots,
                    countdown: settings.countdown,
                })
            })
        } else {
            None
        },
        error,
    }
}

pub async fn cancelled<T>(cancel: &mut Option<oneshot::Receiver<()>>) -> Result<T> {
    match cancel {
        Some(cancel) => {
            let _ = cancel.await;
        }
        None => tokio::signal::ctrl_c().await?,
    }
    bail!("measurement cancelled")
}
