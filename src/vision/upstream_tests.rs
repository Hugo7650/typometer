// Replays upstream screenshot fixtures supplied by a local checkout.
use super::*;
use std::{env, fs, path::Path};

fn open_frame(path: &Path) -> Result<Frame> {
    let image = image::open(path)?.into_rgb8();
    let (width, height) = (image.width() as usize, image.height() as usize);
    let pixels = image
        .pixels()
        .map(|pixel| {
            let [red, green, blue] = pixel.0;
            crate::capture::luma(red, green, blue)
        })
        .collect();
    Ok(Frame {
        width,
        height,
        pixels,
        at: Instant::now(),
        gap_ns: None,
        read_ns: 0,
        dropped: 0,
        screen_refresh_hz: None,
    })
}

fn fixture_directories(path: &Path, found: &mut Vec<std::path::PathBuf>) -> Result<()> {
    if path.join("1.png").is_file() {
        found.push(path.to_owned());
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fixture_directories(&entry.path(), found)?;
        }
    }
    Ok(())
}

fn check_fixture(folder: &Path) -> Result<()> {
    let before = open_frame(&folder.join("1.png"))?;
    let reference = open_frame(&folder.join("2.png"))?;
    let typed = open_frame(&folder.join("3.png"))?;
    let mut pattern =
        Calibration::detect(&before, &reference, 70, &[]).context("find the five-period row")?;
    ensure!(pattern.capacity >= 70, "expected at least 70 cells");
    let reference_crop = reference.crop(pattern.roi)?;
    for index in 0..70 {
        let has_period = matches!(pattern.cell(&reference_crop, index), Cell::Dot(_));
        ensure!(
            has_period == (index < REFERENCE_DOTS),
            "reference cell {} did not match",
            index + 1
        );
    }

    // Upstream supplies before, five-period and long-sequence screenshots.
    // Recreate intermediate prefixes using pixels from its reference screenshot.
    let mut prefixes = Vec::new();
    for visible in 1..REFERENCE_DOTS {
        let mut frame = before.clone();
        let boundary = pattern.roi.x + pattern.x(visible);
        for row in pattern.roi.y..pattern.roi.y + pattern.roi.height {
            let start = row * before.width + pattern.roi.x;
            let end = row * before.width + boundary;
            frame.pixels[start..end].copy_from_slice(&reference.pixels[start..end]);
        }
        prefixes.push(frame);
    }
    let checkpoints: Vec<_> = prefixes.iter().map(Some).collect();
    ensure!(
        pattern.confirms_progress(&checkpoints)?,
        "reconstructed prefixes did not confirm the input"
    );

    let typed = typed.crop(pattern.roi)?;
    for index in 0..70 {
        let Cell::Dot(x) = pattern.cell(&typed, index) else {
            anyhow::bail!("long sequence did not match cell {}", index + 1);
        };
        pattern.record_dot(x);
    }
    Ok(())
}

#[test]
#[ignore = "requires TYPOMETER_UPSTREAM pointing to a Typometer checkout"]
fn upstream_editor_screenshots() -> Result<()> {
    let checkout = env::var_os("TYPOMETER_UPSTREAM").context("set TYPOMETER_UPSTREAM")?;
    let metrics = Path::new(&checkout).join("src/test/resources/metrics");
    let mut fixtures = Vec::new();
    fixture_directories(&metrics, &mut fixtures)?;
    fixtures.sort();
    ensure!(!fixtures.is_empty(), "no upstream metrics fixtures found");
    let mut failed = 0;
    for fixture in &fixtures {
        let result = check_fixture(fixture);
        let name = fixture.strip_prefix(&metrics)?;
        match result {
            Ok(()) => println!("PASS {}", name.display()),
            Err(error) => {
                failed += 1;
                println!("FAIL {}: {error:#}", name.display());
            }
        }
    }
    ensure!(
        failed == 0,
        "{} of {} upstream metrics fixtures failed",
        failed,
        fixtures.len()
    );
    Ok(())
}
