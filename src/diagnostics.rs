use crate::{
    capture::CaptureRates,
    ns,
    results::{Metadata, Sample, write_samples},
    vision::{Frame, Roi},
};
use anyhow::{Context, Result};
use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};
use serde::Serialize;
use std::{
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

#[derive(Default)]
pub struct Screenshots {
    pub baseline: Option<Arc<Frame>>,
    pub calibrated: Option<Arc<Frame>>,
    pub last_frames: Vec<Arc<Frame>>,
    pub last_roi: Option<Roi>,
    pub rates: CaptureRates,
}

pub struct Bundle {
    pub metadata: Metadata,
    pub samples: Vec<Sample>,
    pub screenshots: Screenshots,
    pub countdown: u64,
}

#[derive(Serialize)]
struct ScreenshotInfo {
    file: String,
    width: usize,
    height: usize,
    roi: Option<Roi>,
    since_first_screenshot_ns: u64,
    capture_gap_ns: Option<u64>,
    capture_read_ns: u64,
    dropped_frames: u64,
    source_pts_ns: Option<i64>,
    source_gap_ns: Option<u64>,
    capture_dequeue_monotonic_ns: Option<i64>,
}

#[derive(Serialize)]
struct Manifest<'a> {
    diagnostic_schema_version: u32,
    typometer_version: &'static str,
    os: &'static str,
    architecture: &'static str,
    exported_at_unix_ms: u128,
    program_name: &'a str,
    auto_cleanup: bool,
    countdown_seconds: u64,
    screen_refresh_hz: Option<f64>,
    capture_rate_hz: Option<f64>,
    measurement: &'a Metadata,
    screenshots: Vec<ScreenshotInfo>,
}

impl Bundle {
    pub fn write(&self, path: &Path, program_name: &str) -> Result<()> {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(directory)
            .with_context(|| format!("create diagnostic archive in {}", directory.display()))?;
        let mut archive = ZipWriter::new(file.as_file_mut());
        // PNGs are already compressed, so store their bytes without another compression pass.
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        archive.start_file("samples.csv", options)?;
        write_samples(&mut archive, &self.samples)?;

        let mut frames = Vec::new();
        if let Some(frame) = &self.screenshots.baseline {
            frames.push((
                "screenshots/calibration-baseline.png".to_owned(),
                frame,
                self.metadata.requested_roi,
            ));
        }
        if let Some(frame) = &self.screenshots.calibrated {
            frames.push((
                "screenshots/calibration-reference.png".to_owned(),
                frame,
                self.metadata.requested_roi,
            ));
        }
        for (index, frame) in self.screenshots.last_frames.iter().enumerate() {
            if !frames
                .iter()
                .any(|(_, existing, _)| Arc::ptr_eq(existing, frame))
            {
                frames.push((
                    format!("screenshots/last-{}.png", index + 1),
                    frame,
                    self.screenshots.last_roi,
                ));
            }
        }
        let first_at = frames.iter().map(|(_, frame, _)| frame.at).min();
        let mut screenshots = Vec::with_capacity(frames.len());
        for (file, frame, roi) in frames {
            archive.start_file(&file, options)?;
            PngEncoder::new(&mut archive)
                .write_image(
                    &frame.pixels,
                    frame.width as u32,
                    frame.height as u32,
                    ColorType::L8.into(),
                )
                .with_context(|| format!("encode {file}"))?;
            screenshots.push(ScreenshotInfo {
                file,
                width: frame.width,
                height: frame.height,
                roi,
                since_first_screenshot_ns: ns(frame
                    .at
                    .saturating_duration_since(first_at.unwrap_or(frame.at))),
                capture_gap_ns: frame.gap_ns,
                capture_read_ns: frame.read_ns,
                dropped_frames: frame.dropped,
                source_pts_ns: frame.source_timing.map(|timing| timing.pts_ns),
                source_gap_ns: frame.source_timing.and_then(|timing| timing.gap_ns),
                capture_dequeue_monotonic_ns: frame
                    .source_timing
                    .map(|timing| timing.dequeue_monotonic_ns),
            });
        }
        archive.start_file("diagnostic.json", options)?;
        serde_json::to_writer_pretty(
            &mut archive,
            &Manifest {
                diagnostic_schema_version: 1,
                typometer_version: self.metadata.typometer_version,
                os: std::env::consts::OS,
                architecture: std::env::consts::ARCH,
                exported_at_unix_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
                program_name,
                auto_cleanup: self.metadata.auto_cleanup,
                countdown_seconds: self.countdown,
                screen_refresh_hz: self.screenshots.rates.screen_hz,
                capture_rate_hz: self.screenshots.rates.capture_hz,
                measurement: &self.metadata,
                screenshots,
            },
        )?;
        archive.finish()?;
        file.persist_noclobber(path)
            .with_context(|| format!("save diagnostic archive to {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::{Status, Summary};
    use std::{fs::File, io::Read, time::Instant};

    #[test]
    fn exports_failed_runs_with_or_without_screenshots() -> Result<()> {
        let directory = tempfile::tempdir()?;
        for with_screenshot in [false, true] {
            let baseline = with_screenshot.then(|| {
                Arc::new(Frame {
                    width: 2,
                    height: 1,
                    pixels: vec![0, 220],
                    at: Instant::now(),
                    gap_ns: None,
                    read_ns: 1200,
                    dropped: 0,
                    screen_refresh_hz: Some(60.0),
                    source_timing: None,
                })
            });
            let samples = vec![Sample {
                sample_index: 1,
                batch_index: 1,
                warmup: false,
                status: Status::Timeout,
                send_ns: Some(12),
                seen_ns: None,
                latency_ns: None,
                last_blank_ns: None,
                capture_read_ns: None,
                capture_gap_ns: None,
                interval_ns: None,
                dropped_frames: None,
                source_pts_ns: None,
                source_gap_ns: None,
                capture_dequeue_monotonic_ns: None,
            }];
            let bundle = Bundle {
                metadata: Metadata {
                    schema_version: 4,
                    typometer_version: env!("CARGO_PKG_VERSION"),
                    platform: "test",
                    desktop: None,
                    capture_backend: "test",
                    memory_type: None,
                    input_backend: None,
                    time_basis: "test",
                    requested_samples: 10,
                    requested_warmup: 3,
                    interval_ms: 20,
                    timeout_ms: 3000,
                    batch_size: 24,
                    auto_cleanup: true,
                    roi: None,
                    requested_roi: None,
                    error: Some("calibration failed".into()),
                    summary: Summary::compute(&samples),
                },
                samples,
                screenshots: Screenshots {
                    last_frames: baseline.iter().cloned().collect(),
                    baseline,
                    ..Screenshots::default()
                },
                countdown: 3,
            };
            let path = directory
                .path()
                .join(format!("diagnostic-{with_screenshot}.zip"));
            bundle.write(&path, "Example editor")?;
            assert!(bundle.write(&path, "Other editor").is_err());
            let mut archive = zip::ZipArchive::new(File::open(&path)?)?;
            let mut entry = String::new();
            archive
                .by_name("diagnostic.json")?
                .read_to_string(&mut entry)?;
            let json: serde_json::Value = serde_json::from_str(&entry)?;
            assert_eq!(json["measurement"]["error"], "calibration failed");
            assert_eq!(json["program_name"], "Example editor");
            assert_eq!(
                json["screenshots"].as_array().unwrap().len(),
                usize::from(with_screenshot)
            );
            entry.clear();
            archive.by_name("samples.csv")?.read_to_string(&mut entry)?;
            assert!(entry.starts_with("sample_index,batch_index,"));
            assert!(
                entry
                    .lines()
                    .any(|row| row.starts_with("1,1,false,timeout,12,"))
            );
            if with_screenshot {
                let mut png = Vec::new();
                archive
                    .by_name("screenshots/calibration-baseline.png")?
                    .read_to_end(&mut png)?;
                assert_eq!(
                    image::load_from_memory(&png)?.into_luma8().into_raw(),
                    [0, 220]
                );
            }
        }
        Ok(())
    }
}
