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
}

pub async fn run(
    roi: Option<Roi>,
    settings: &Settings,
    path: Option<&Path>,
    interaction: &crate::interaction::Interaction,
    cancel: Option<oneshot::Receiver<()>>,
) -> Result<Report> {
    let output = path.map(Output::create).transpose()?;
    let csv = output.as_ref().map(|output| output.csv_path().to_owned());
    let mut samples = Vec::new();
    let mut backend = None;
    let mut measured_roi = None;
    let outcome = platform::measure(
        roi,
        settings,
        &mut samples,
        &mut backend,
        &mut measured_roi,
        interaction,
        cancel,
    )
    .await;
    let summary = Summary::compute(&samples);
    if let Some(output) = output {
        let error = outcome.as_ref().err().map(|error| format!("{error:#}"));
        output.write(
            &samples,
            &Metadata {
                schema_version: 2,
                platform: platform::PLATFORM,
                desktop: platform::desktop(),
                capture_backend: platform::CAPTURE_BACKEND,
                input_backend: backend,
                time_basis: platform::TIME_BASIS,
                requested_samples: settings.count,
                requested_warmup: settings.warmup,
                interval_ms: settings.interval.as_millis() as u64,
                timeout_ms: settings.timeout.as_millis() as u64,
                batch_size: settings.batch_size,
                roi: measured_roi,
                requested_roi: roi,
                error: error.as_deref(),
                summary: &summary,
            },
        )?;
    }
    Ok(Report {
        summary,
        csv,
        error: outcome.err(),
    })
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
