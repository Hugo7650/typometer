use crate::{
    capture::Capture,
    input::{Key, Keyboard},
    interaction::{Interaction, Progress},
    ns,
    results::{Sample, Status},
    vision::{Calibration, Cell, Frame, REFERENCE_DOTS, Roi},
};
use anyhow::{Context, Result, bail, ensure};
use std::time::{Duration, Instant};

pub struct Settings {
    pub count: usize,
    pub warmup: usize,
    pub batch_size: usize,
    pub interval: Duration,
    pub timeout: Duration,
    pub countdown: u64,
}

pub async fn run(
    capture: &mut Capture,
    input: &mut impl Keyboard,
    settings: &Settings,
    start: Instant,
    samples: &mut Vec<Sample>,
    measured_roi: &mut Option<Roi>,
    interaction: &Interaction,
) -> Result<()> {
    interaction.publish(Progress::Calibrating);
    let (_, baseline) = capture.frame(None, settings.timeout).await?;
    publish_capture_rates(capture, interaction);
    let mut checkpoints = Vec::with_capacity(REFERENCE_DOTS - 1);
    for _ in 1..REFERENCE_DOTS {
        interaction.ensure_editor_focus()?;
        let sent = input
            .press(Key::Period)
            .await
            .context("send calibration period")?;
        // Keep each prefix visible on streams that deliver frames more
        // slowly than the previous 80 ms key spacing.
        tokio::time::sleep(Duration::from_millis(320)).await;
        let (_, frame) = capture.frame(None, settings.timeout).await?;
        publish_capture_rates(capture, interaction);
        checkpoints.push((frame.at >= sent).then_some(frame));
    }
    let (mut sequence, _) = capture.frame(None, settings.timeout).await?;
    publish_capture_rates(capture, interaction);
    interaction.ensure_editor_focus()?;
    let last_key = input
        .press(Key::Period)
        .await
        .context("send final calibration period")?;
    let checkpoints: Vec<_> = checkpoints.iter().map(Option::as_deref).collect();

    let deadline = tokio::time::Instant::from_std(last_key) + settings.timeout;
    let mut rejection = None;
    let pattern = loop {
        let left = remaining(deadline);
        if left.is_zero() {
            break None;
        }
        let (index, frame) = match capture.latest_after(sequence, left).await {
            Ok(next) => next,
            Err(error) if is_timeout(&error) => break None,
            Err(error) => return Err(error).context("capture calibration frame"),
        };
        sequence = index;
        if frame.at < last_key {
            continue;
        }
        match Calibration::detect(&baseline, &frame, settings.batch_size, &checkpoints) {
            Ok(pattern) => break Some(pattern),
            Err(error) => rejection = Some(error),
        }
    };
    let mut calibration = pattern.with_context(|| match rejection {
        Some(reason) => format!(
            "could not locate five new periods: {reason}. Dismiss any popup over the test line and check that the caret stays at the end of the line"
        ),
        None => "no new frame after the calibration keys; check that the five periods appeared in the editor".to_owned(),
    })?;
    let region = capture.narrow(calibration.roi)?;
    *measured_roi = Some(region);
    eprintln!(
        "Calibrated at {},{} ({}×{} pixels). Up to {} samples per batch.",
        region.x, region.y, region.width, region.height, calibration.capacity
    );

    interaction.publish(Progress::Cleaning);
    clear_periods(
        capture,
        input,
        &calibration,
        REFERENCE_DOTS,
        settings.timeout,
        interaction,
    )
    .await
    .context("automatic cleanup after calibration stopped")?;

    let total = settings.count + settings.warmup;
    let mut sampled = 0;
    let mut batch = 0;
    while sampled < total {
        batch += 1;
        let size = settings
            .batch_size
            .min(calibration.capacity)
            .min(total - sampled);

        interaction.publish(Progress::Measuring);
        calibration.reset_positions();
        let mut previous_send = None;
        for index in 0..size {
            let (current, frame) =
                wait_for_line(capture, &calibration, index, settings.timeout).await?;
            publish_capture_rates(capture, interaction);
            interaction.ensure_editor_focus()?;
            let warmup = sampled < settings.warmup;
            samples.push(Sample {
                sample_index: sampled + 1,
                batch_index: batch,
                warmup,
                status: Status::Interrupted,
                send_ns: None,
                seen_ns: None,
                latency_ns: None,
                last_blank_ns: None,
                capture_read_ns: None,
                capture_gap_ns: None,
                interval_ns: None,
                dropped_frames: None,
            });
            let entry = samples.last_mut().unwrap();
            let sent = match input.press(Key::Period).await {
                Ok(sent) => sent,
                Err(error) => {
                    entry.status = Status::InputError;
                    return Err(error).context("send measurement period");
                }
            };
            entry.send_ns = Some(since(start, sent));
            entry.interval_ns = previous_send.map(|previous| ns(sent.duration_since(previous)));
            previous_send = Some(sent);
            entry.last_blank_ns = Some(since(start, frame.at));
            let deadline = tokio::time::Instant::from_std(sent) + settings.timeout;
            let mut sequence = current;
            let dropped = frame.dropped;
            let mut frames_seen = 0;
            let mut unmatched = 0;
            loop {
                let next = match capture.frame(Some(sequence), remaining(deadline)).await {
                    Ok(next) => next,
                    Err(error) if is_timeout(&error) => {
                        entry.status = if unmatched == 0 {
                            Status::Timeout
                        } else {
                            Status::Unrecognized
                        };
                        if frames_seen == 0 {
                            return Err(error).context("no new captured frame after the key");
                        }
                        bail!(
                            "period not confirmed in {frames_seen} post-key frames ({unmatched} with an unrecognized glyph or changed line); no further keys sent"
                        );
                    }
                    Err(error) => {
                        entry.status = Status::CaptureError;
                        return Err(error).context("wait for measured period");
                    }
                };
                sequence = next.0;
                let last = next.1;
                publish_capture_rates(capture, interaction);
                if last.at < sent {
                    continue;
                }
                frames_seen += 1;
                let cell = calibration.cell(&last, index);
                match cell {
                    Cell::Blank if check_line(&calibration, &last, index).is_ok() => {
                        entry.last_blank_ns = Some(since(start, last.at));
                        continue;
                    }
                    Cell::Dot(x) if check_line(&calibration, &last, index + 1).is_ok() => {
                        calibration.record_dot(x);
                    }
                    _ => {
                        unmatched += 1;
                        continue;
                    }
                }
                entry.status = Status::Ok;
                entry.seen_ns = Some(since(start, last.at));
                let latency = ns(last.at.duration_since(sent));
                entry.latency_ns = Some(latency);
                if !warmup {
                    interaction.publish(Progress::Sample(latency));
                }
                entry.capture_gap_ns = last.gap_ns;
                entry.capture_read_ns = Some(last.read_ns);
                entry.dropped_frames = Some(last.dropped.saturating_sub(dropped));
                break;
            }
            sampled += 1;
            if index + 1 < size {
                tokio::time::sleep(settings.interval).await;
            }
        }
        interaction.publish(Progress::Cleaning);
        clear_periods(
            capture,
            input,
            &calibration,
            size,
            settings.timeout,
            interaction,
        )
        .await
        .with_context(|| format!("automatic cleanup after batch {batch} stopped"))?;
        eprintln!("Completed {sampled}/{total} samples (including warmup).");
    }
    Ok(())
}

async fn clear_periods(
    capture: &mut Capture,
    input: &mut impl Keyboard,
    pattern: &Calibration,
    count: usize,
    timeout: Duration,
    interaction: &Interaction,
) -> Result<()> {
    for count in (1..=count).rev() {
        let (mut sequence, before) = capture.frame(None, timeout).await?;
        publish_capture_rates(capture, interaction);
        check_line(pattern, &before, count).context("line changed before Backspace")?;
        interaction.ensure_editor_focus()?;
        let sent = input
            .press(Key::Backspace)
            .await
            .context("send Backspace")?;
        let deadline = tokio::time::Instant::from_std(sent) + timeout;
        let mut last_rejection = None;
        loop {
            let (index, frame) = match capture.frame(Some(sequence), remaining(deadline)).await {
                Ok(frame) => frame,
                Err(error) if is_timeout(&error) => {
                    if let Some(rejection) = last_rejection {
                        return Err(error).context(format!(
                            "the editor did not confirm removal of the last period; latest frame rejected: {rejection:#}"
                        ));
                    }
                    return Err(error)
                        .context("the editor did not confirm removal of the last period");
                }
                Err(error) => return Err(error).context("capture cleanup frame"),
            };
            sequence = index;
            publish_capture_rates(capture, interaction);
            if frame.at < sent {
                continue;
            }
            match backspace_confirmed(pattern, &before, &frame, count) {
                Ok(true) => break,
                Ok(false) => {}
                // Editors can deliver an intermediate repaint frame after a
                // key. Keep waiting for a frame that proves exactly one
                // deletion; never send the next Backspace on a rejected frame.
                Err(error) => last_rejection = Some(error),
            }
        }
    }
    Ok(())
}

fn publish_capture_rates(capture: &Capture, interaction: &Interaction) {
    interaction.publish(Progress::CaptureRates(capture.rates()));
}

fn backspace_confirmed(
    pattern: &Calibration,
    before: &Frame,
    after: &Frame,
    count: usize,
) -> Result<bool> {
    let last = count - 1;
    ensure!(
        pattern.matches_backspace(before, after, last),
        "screen changed outside the last period and its caret"
    );
    if check_line(pattern, after, last).is_ok() {
        // A blinking caret can hide a glyph. Wait for the restored pixels.
        return Ok(pattern.glyph_area_restored(before, after, last));
    }
    check_line(pattern, after, count).context("screen changed unexpectedly after Backspace")?;
    Ok(false)
}

fn check_line(pattern: &Calibration, frame: &Frame, typed: usize) -> Result<()> {
    ensure!(
        pattern.line_visible(frame, typed),
        "screen changed since calibration"
    );
    ensure!(
        (0..typed).all(|index| matches!(pattern.cell(frame, index), Cell::Dot(_))),
        "previously measured cells changed"
    );
    ensure!(
        (typed..pattern.capacity).all(|index| pattern.cell(frame, index) == Cell::Blank),
        "test characters are still present or the caret moved from its calibrated position"
    );
    Ok(())
}

async fn wait_for_line(
    capture: &mut Capture,
    pattern: &Calibration,
    typed: usize,
    timeout: Duration,
) -> Result<(u64, std::sync::Arc<Frame>)> {
    let mut current = capture.frame(None, timeout).await?;
    let deadline = tokio::time::Instant::now() + timeout;
    while let Err(error) = check_line(pattern, &current.1, typed) {
        current = capture
            .latest_after(current.0, remaining(deadline))
            .await
            .with_context(|| format!("test line did not return to its expected state: {error}"))?;
    }
    Ok(current)
}

fn is_timeout(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<tokio::time::error::Elapsed>())
}

fn since(start: Instant, instant: Instant) -> u64 {
    ns(instant.saturating_duration_since(start))
}

fn remaining(deadline: tokio::time::Instant) -> Duration {
    deadline.saturating_duration_since(tokio::time::Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_confirms_one_removal_at_a_time_and_preserves_original_periods() {
        let mut original = Frame {
            width: 100,
            height: 24,
            pixels: vec![20; 2400],
            at: Instant::now(),
            gap_ns: None,
            read_ns: 0,
            dropped: 0,
            screen_refresh_hz: None,
        };
        let paint = |frame: &mut Frame, x: usize, value| {
            for y in 13..15 {
                let offset = y * frame.width + x;
                frame.pixels[offset..offset + 2].fill(value);
            }
        };
        paint(&mut original, 16, 230);
        let mut typed = original.clone();
        for x in [24, 32, 40, 48, 56] {
            paint(&mut typed, x, 230);
        }
        let pattern = Calibration::detect(&original, &typed, 1, &[]).unwrap();
        assert_eq!(pattern.capacity, REFERENCE_DOTS);
        let mut before = typed.crop(pattern.roi).unwrap();
        assert!(!backspace_confirmed(&pattern, &before, &before, 5).unwrap());

        let mut unexpected = before.clone();
        paint(&mut unexpected, 16 - pattern.roi.x, 20);
        assert!(backspace_confirmed(&pattern, &before, &unexpected, 5).is_err());

        let mut skipped = before.clone();
        paint(&mut skipped, 48 - pattern.roi.x, 20);
        paint(&mut skipped, 56 - pattern.roi.x, 20);
        assert!(backspace_confirmed(&pattern, &before, &skipped, 5).is_err());

        let mut obscured = before.clone();
        for y in 6..15 {
            obscured.pixels[y * obscured.width + 56 - pattern.roi.x] = 230;
            obscured.pixels[y * obscured.width + 57 - pattern.roi.x] = 230;
        }
        assert_eq!(pattern.cell(&obscured, 4), Cell::Blank);
        assert!(!backspace_confirmed(&pattern, &before, &obscured, 5).unwrap());

        for count in (1..=5).rev() {
            let mut after = before.clone();
            paint(&mut after, 24 + (count - 1) * 8 - pattern.roi.x, 20);
            assert!(backspace_confirmed(&pattern, &before, &after, count).unwrap());
            before = after;
        }
        assert_eq!(before.pixels, original.crop(pattern.roi).unwrap().pixels);
    }
}
