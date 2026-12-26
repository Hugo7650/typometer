use crate::vision::Roi;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Timeout,
    InputError,
    CaptureError,
    Interrupted,
    Unrecognized,
}

#[derive(Serialize)]
pub struct Sample {
    pub sample_index: usize,
    pub batch_index: usize,
    pub warmup: bool,
    pub status: Status,
    pub send_ns: Option<u64>,
    pub seen_ns: Option<u64>,
    pub latency_ns: Option<u64>,
    pub last_blank_ns: Option<u64>,
    pub capture_read_ns: Option<u64>,
    pub capture_gap_ns: Option<u64>,
    pub interval_ns: Option<u64>,
    pub dropped_frames: Option<u64>,
    pub source_pts_ns: Option<i64>,
    pub source_gap_ns: Option<u64>,
    pub capture_dequeue_monotonic_ns: Option<i64>,
}

#[derive(Clone, Copy, Serialize, Debug)]
pub struct Summary {
    pub valid: usize,
    pub failed: usize,
    pub failure_rate: Option<f64>,
    pub min_ms: Option<f64>,
    pub mean_ms: Option<f64>,
    pub median_ms: Option<f64>,
    pub p95_ms: Option<f64>,
}

impl Summary {
    pub fn compute(samples: &[Sample]) -> Self {
        let latencies: Vec<u64> = samples
            .iter()
            .filter(|sample| !sample.warmup && sample.status == Status::Ok)
            .filter_map(|sample| sample.latency_ns)
            .collect();
        let count = samples.iter().filter(|sample| !sample.warmup).count();
        let failed = count - latencies.len();
        Self::from_latencies(latencies, failed)
    }

    pub fn from_latencies(mut latencies: Vec<u64>, failed: usize) -> Self {
        latencies.sort_unstable();
        let valid = latencies.len();
        let count = valid + failed;
        let ms = |value: u64| value as f64 / 1_000_000.0;
        Self {
            valid,
            failed,
            failure_rate: (count != 0).then(|| failed as f64 / count as f64),
            min_ms: latencies.first().copied().map(ms),
            mean_ms: (valid != 0)
                .then(|| latencies.iter().map(|&value| ms(value)).sum::<f64>() / valid as f64),
            median_ms: (valid != 0)
                .then(|| (ms(latencies[(valid - 1) / 2]) + ms(latencies[valid / 2])) / 2.0),
            p95_ms: (valid != 0).then(|| ms(latencies[(valid * 95).div_ceil(100) - 1])),
        }
    }
}

#[derive(Serialize)]
pub struct Metadata {
    pub schema_version: u32,
    pub typometer_version: &'static str,
    pub platform: &'static str,
    pub desktop: Option<String>,
    pub capture_backend: &'static str,
    pub memory_type: Option<&'static str>,
    pub input_backend: Option<&'static str>,
    pub time_basis: &'static str,
    pub requested_samples: usize,
    pub requested_warmup: usize,
    pub interval_ms: u64,
    pub timeout_ms: u64,
    pub batch_size: usize,
    pub auto_cleanup: bool,
    pub roi: Option<Roi>,
    pub requested_roi: Option<Roi>,
    pub error: Option<String>,
    pub summary: Summary,
}

pub struct Output {
    csv: NamedTempFile,
    json: NamedTempFile,
    csv_path: PathBuf,
}

fn path_occupied(path: &Path) -> std::io::Result<bool> {
    // A dangling symlink also prevents a no-clobber publish.
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

impl Output {
    pub fn create(path: &Path) -> Result<Self> {
        ensure!(
            path.extension().is_some_and(|extension| extension == "csv"),
            "output filename must end in .csv"
        );
        let stem = path
            .file_stem()
            .context("output filename is missing a stem")?;
        let directory = path.parent().context("missing output directory")?;
        for suffix in 0..10_000 {
            let csv_path = if suffix == 0 {
                path.to_owned()
            } else {
                let mut name = stem.to_os_string();
                name.push(format!("-{suffix}.csv"));
                path.with_file_name(name)
            };
            // A deterministic, exclusively created staging file reserves the pair
            // for this run without exposing an empty CSV or JSON file.
            let mut prefix = std::ffi::OsString::from(".");
            prefix.push(csv_path.file_stem().context("missing output filename")?);
            let csv = match tempfile::Builder::new()
                .prefix(&prefix)
                .rand_bytes(0)
                .suffix(".tmp")
                .tempfile_in(directory)
            {
                Ok(csv) => csv,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("stage {}", csv_path.display()));
                }
            };
            if path_occupied(&csv_path)? || path_occupied(&csv_path.with_extension("json"))? {
                continue;
            }
            let json = NamedTempFile::new_in(directory)?;
            return Ok(Self {
                csv,
                json,
                csv_path,
            });
        }
        anyhow::bail!(
            "could not find an available output filename for {}",
            path.display()
        )
    }

    pub fn csv_path(&self) -> &Path {
        &self.csv_path
    }

    pub fn write(mut self, samples: &[Sample], metadata: &Metadata) -> Result<()> {
        write_samples(&mut self.csv, samples)?;
        serde_json::to_writer_pretty(&mut self.json, metadata)?;
        self.csv.as_file().sync_all()?;
        self.json.as_file().sync_all()?;
        self.publish()
    }

    fn publish(self) -> Result<()> {
        let json_path = self.csv_path.with_extension("json");
        // Publish the CSV last so readers can open its metadata immediately.
        self.json
            .persist_noclobber(&json_path)
            .with_context(|| format!("save {}", json_path.display()))?;
        if let Err(error) = self.csv.persist_noclobber(&self.csv_path) {
            fs::remove_file(&json_path).with_context(|| {
                format!(
                    "could not save CSV ({error}) or roll back {}",
                    json_path.display()
                )
            })?;
            return Err(error).with_context(|| format!("save {}", self.csv_path.display()));
        }
        Ok(())
    }
}

pub(crate) fn write_samples(output: impl Write, samples: &[Sample]) -> Result<()> {
    let mut writer = csv::WriterBuilder::new()
        .has_headers(false)
        .from_writer(output);
    writer.write_record([
        "sample_index",
        "batch_index",
        "warmup",
        "status",
        "send_ns",
        "seen_ns",
        "latency_ns",
        "last_blank_ns",
        "capture_read_ns",
        "capture_gap_ns",
        "interval_ns",
        "dropped_frames",
        "source_pts_ns",
        "source_gap_ns",
        "capture_dequeue_monotonic_ns",
    ])?;
    for sample in samples {
        writer.serialize(sample)?;
    }
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_a_free_pair_when_either_output_file_exists() -> Result<()> {
        let directory = std::env::current_dir()?.join("target").join(format!(
            "output-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir_all(&directory)?;
        let csv = directory.join("results.csv");
        let json = directory.join("results-1.json");
        fs::write(&csv, "existing CSV")?;
        fs::write(&json, "existing JSON")?;
        let first = Output::create(&csv)?;
        let second = Output::create(&csv)?;
        assert_eq!(first.csv_path, directory.join("results-2.csv"));
        assert_eq!(second.csv_path, directory.join("results-3.csv"));
        assert_eq!(fs::read_to_string(csv)?, "existing CSV");
        assert_eq!(fs::read_to_string(json)?, "existing JSON");
        assert!(!directory.join("results-1.csv").exists());
        drop((first, second));
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn rolls_back_if_either_destination_is_created_during_measurement() -> Result<()> {
        for extension in ["csv", "json"] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("results.csv");
            let mut output = Output::create(&path)?;
            assert!(!path.exists());
            assert!(!path.with_extension("json").exists());
            output.csv.write_all(b"sample_index")?;
            output.json.write_all(b"{}")?;

            let existing = path.with_extension(extension);
            fs::write(&existing, "concurrent writer")?;
            assert!(output.publish().is_err());
            assert_eq!(fs::read_to_string(&existing)?, "concurrent writer");
            assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn excludes_warmup_and_failed_samples_from_latency_statistics() {
        let sample = |status, latency_ns, warmup| Sample {
            sample_index: 1,
            batch_index: 1,
            warmup,
            status,
            send_ns: None,
            seen_ns: None,
            latency_ns,
            last_blank_ns: None,
            capture_read_ns: None,
            capture_gap_ns: None,
            interval_ns: None,
            dropped_frames: None,
            source_pts_ns: None,
            source_gap_ns: None,
            capture_dequeue_monotonic_ns: None,
        };
        let result = Summary::compute(&[
            sample(Status::Ok, Some(1_000_000), false),
            sample(Status::Ok, Some(9_000_000), false),
            sample(Status::Ok, Some(30_000_000), true),
            sample(Status::Timeout, None, false),
        ]);
        assert_eq!(result.valid, 2);
        assert_eq!(result.failed, 1);
        assert_eq!(result.failure_rate, Some(1.0 / 3.0));
        assert_eq!(result.median_ms, Some(5.0));
        assert_eq!(result.p95_ms, Some(9.0));
    }
}
