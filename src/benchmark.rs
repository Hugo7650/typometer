use crate::{
    capture::Capture,
    input::{Key, Keyboard},
    interaction::{Interaction, Progress},
    ns,
    results::{Sample, Status},
    vision::{Calibration, DotMatch, Frame, REFERENCE_DOTS, Roi},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub struct Settings {
    pub count: usize,
    pub warmup: usize,
    pub batch_size: usize,
    pub interval: Duration,
    pub timeout: Duration,
    pub countdown: u64,
    pub auto_cleanup: bool,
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
    let (mut sequence, baseline) = wait_for_fresh_frame(capture, settings.timeout, |_| true)
        .await
        .context("wait for a fresh calibration baseline")?;
    interaction.remember_baseline(&baseline);
    publish_capture_rates(capture, interaction);
    let mut checkpoints = Vec::with_capacity(REFERENCE_DOTS - 1);
    for _ in 1..REFERENCE_DOTS {
        before_key(interaction).await?;
        let sent = input
            .press(Key::Period)
            .await
            .context("send calibration period")?;
        // Let slow capture streams deliver a frame with this prefix.
        tokio::time::sleep(Duration::from_millis(320).min(settings.timeout / 2)).await;
        let deadline = tokio::time::Instant::from_std(sent) + settings.timeout;
        loop {
            let (index, frame) = capture
                .latest_after(sequence, remaining(deadline))
                .await
                .context("wait for a new frame after a calibration key")?;
            sequence = index;
            ensure!(
                frame.at <= deadline.into_std(),
                "calibration frame arrived after the timeout"
            );
            if frame.at >= sent {
                checkpoints.push(frame);
                break;
            }
        }
    }
    publish_capture_rates(capture, interaction);
    before_key(interaction).await?;
    let last_key = input
        .press(Key::Period)
        .await
        .context("send final calibration period")?;
    let checkpoint_refs: Vec<_> = checkpoints.iter().map(Arc::as_ref).collect();
    let total = settings.count + settings.warmup;
    let batch_limit = if settings.auto_cleanup {
        settings.batch_size
    } else {
        total + REFERENCE_DOTS
    };

    let deadline = tokio::time::Instant::from_std(last_key) + settings.timeout;
    let mut rejection = None;
    let pattern = loop {
        let (index, frame) = match capture.latest_after(sequence, remaining(deadline)).await {
            Ok(next) => next,
            Err(error) if is_timeout(&error) => break None,
            Err(error) => return Err(error).context("capture calibration frame"),
        };
        sequence = index;
        if frame.at < last_key {
            continue;
        }
        if frame.at > deadline.into_std() {
            break None;
        }
        match Calibration::detect(&baseline, &frame, batch_limit, &checkpoint_refs) {
            Ok(pattern) => {
                interaction.remember_calibrated_frame(&frame);
                break Some(pattern);
            }
            Err(error) => rejection = Some(error),
        }
    };
    let mut calibration = pattern.with_context(|| match rejection {
        Some(reason) => format!(
            "could not locate five new periods: {reason}. Dismiss any popup over the test line and check that the caret stays at the end of the line"
        ),
        None => "no new frame after the calibration keys; check that the five periods appeared in the editor".to_owned(),
    })?;
    drop(checkpoints);
    drop(baseline);
    let region = capture.narrow(calibration.roi)?;
    *measured_roi = Some(region);
    let start_index = if settings.auto_cleanup {
        0
    } else {
        REFERENCE_DOTS
    };
    eprintln!(
        "Calibrated at {},{} ({}×{} pixels). Up to {} samples per batch.",
        region.x,
        region.y,
        region.width,
        region.height,
        calibration.capacity.min(batch_limit) - start_index
    );

    if settings.auto_cleanup {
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
        calibration.reset_positions();
    }

    let mut sampled = 0;
    let mut batch = 0;
    let mut previous_send = None;
    let mut next_sample = tokio::time::Instant::now();
    while sampled < total {
        batch += 1;
        let size = (calibration.capacity - start_index).min(total - sampled);
        let size = if settings.auto_cleanup {
            size.min(settings.batch_size)
        } else {
            size
        };

        interaction.publish(Progress::Measuring);
        for index in start_index..start_index + size {
            // Cleanup can consume part or all of the pause between batches.
            if next_sample > tokio::time::Instant::now() {
                tokio::time::sleep_until(next_sample).await;
            }
            let (current, frame) =
                wait_for_line(capture, &calibration, index, settings.timeout).await?;
            publish_capture_rates(capture, interaction);
            before_key(interaction).await?;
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
                source_pts_ns: None,
                source_gap_ns: None,
                capture_dequeue_monotonic_ns: None,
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
            if calibration.detect_dot(&frame, index) == DotMatch::Absent {
                entry.last_blank_ns = Some(since(start, frame.at));
            }
            let deadline = tokio::time::Instant::from_std(sent) + settings.timeout;
            let mut sequence = current;
            let dropped = frame.dropped;
            let mut frames_seen = 0;
            let mut unmatched = 0;
            loop {
                let last = match post_key_frame(capture, &mut sequence, sent, deadline).await {
                    Ok(Some(frame)) => frame,
                    Ok(None) => {
                        entry.status = if unmatched == 0 {
                            Status::Timeout
                        } else {
                            Status::Unrecognized
                        };
                        if frames_seen == 0 {
                            bail!("no new captured frame within the timeout after the key");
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
                publish_capture_rates(capture, interaction);
                frames_seen += 1;
                match calibration.detect_dot(&last, index) {
                    DotMatch::Absent => {
                        entry.last_blank_ns = Some(since(start, last.at));
                        continue;
                    }
                    DotMatch::Present(x) => {
                        calibration.record_dot(x);
                        if check_line(&calibration, &last, index + 1, true).is_err() {
                            calibration.forget_last_dot();
                            unmatched += 1;
                            continue;
                        }
                    }
                    DotMatch::Uncertain => {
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
                if let Some(source) = last.source_timing {
                    entry.source_pts_ns = Some(source.pts_ns);
                    entry.source_gap_ns = source.gap_ns;
                    entry.capture_dequeue_monotonic_ns = Some(source.dequeue_monotonic_ns);
                }
                break;
            }
            sampled += 1;
            next_sample = tokio::time::Instant::now() + settings.interval;
        }
        if settings.auto_cleanup {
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
            calibration.reset_positions();
        } else {
            ensure!(
                sampled == total,
                "no more room on the test line with automatic cleanup disabled ({sampled}/{total} samples including warmup)"
            );
        }
        eprintln!("Completed {sampled}/{total} samples (including warmup).");
    }
    Ok(())
}

async fn before_key(interaction: &Interaction) -> Result<()> {
    // Synchronous keyboard backends can complete an entire batch in one poll.
    // Let the platform's biased select poll cancellation before each press.
    tokio::task::yield_now().await;
    interaction.ensure_editor_focus()
}

async fn clear_periods(
    capture: &mut Capture,
    input: &mut impl Keyboard,
    pattern: &Calibration,
    count: usize,
    timeout: Duration,
    interaction: &Interaction,
) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    let (mut sequence, before) = wait_for_line(capture, pattern, count, timeout)
        .await
        .context("check test line before cleanup")?;
    publish_capture_rates(capture, interaction);

    let mut keys_left = count;
    let sent = loop {
        before_key(interaction).await?;
        let sent = input
            .press(Key::Backspace)
            .await
            .context("send Backspace")?;
        keys_left -= 1;
        if keys_left == 0 {
            break sent;
        }
    };

    let deadline = tokio::time::Instant::from_std(sent) + timeout;
    loop {
        // The capture stream may coalesce the individual deletions into one frame.
        let (index, frame) = capture
            .latest_after(sequence, remaining(deadline))
            .await
            .with_context(|| format!("the editor did not confirm removal of {count} periods"))?;
        sequence = index;
        ensure!(
            frame.at <= deadline.into_std(),
            "the editor did not confirm removal of {count} periods in time"
        );
        if frame.at < sent {
            continue;
        }
        publish_capture_rates(capture, interaction);
        // Exact recovery also covers an obstruction already present before calibration.
        if pattern.matches_baseline(&frame)
            || (check_line(pattern, &frame, 0, false).is_ok()
                && pattern.preserves_surroundings(&before, &frame))
        {
            return Ok(());
        }
    }
}

fn publish_capture_rates(capture: &Capture, interaction: &Interaction) {
    interaction.publish(Progress::CaptureRates(capture.rates()));
}

fn check_line(
    pattern: &Calibration,
    frame: &Frame,
    typed: usize,
    allow_obscured_next: bool,
) -> Result<()> {
    ensure!(
        pattern.surroundings_match(frame),
        "text around the test periods changed"
    );
    ensure!(
        (0..typed).all(|index| matches!(pattern.detect_dot(frame, index), DotMatch::Present(_))),
        "the expected periods are no longer visible"
    );
    ensure!(
        (typed..pattern.capacity).all(|index| {
            let state = pattern.detect_dot(frame, index);
            state == DotMatch::Absent
                || (allow_obscured_next && index == typed && state == DotMatch::Uncertain)
        }),
        "the next cells contain visible periods or their background could not be confirmed"
    );
    Ok(())
}

async fn wait_for_line(
    capture: &mut Capture,
    pattern: &Calibration,
    typed: usize,
    timeout: Duration,
) -> Result<(u64, Arc<Frame>)> {
    wait_for_fresh_frame(capture, timeout, |frame| {
        check_line(pattern, frame, typed, true).is_ok()
    })
    .await
    .context("wait for a fresh frame with the expected test line")
}

async fn wait_for_fresh_frame(
    capture: &mut Capture,
    timeout: Duration,
    matches: impl Fn(&Frame) -> bool,
) -> Result<(u64, Arc<Frame>)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut current = capture.frame(None, timeout).await?;
    loop {
        // A change-driven backend may omit frames while the test line stays idle.
        if (capture.is_change_driven() || current.1.at.elapsed() <= timeout) && matches(&current.1)
        {
            return Ok(current);
        }
        let left = remaining(deadline);
        ensure!(!left.is_zero(), "no matching frame before the timeout");
        current = capture.latest_after(current.0, left).await?;
    }
}

async fn post_key_frame(
    capture: &mut Capture,
    sequence: &mut u64,
    sent: Instant,
    deadline: tokio::time::Instant,
) -> Result<Option<Arc<Frame>>> {
    loop {
        let (index, frame) = match capture.frame(Some(*sequence), remaining(deadline)).await {
            Ok(frame) => frame,
            Err(error) if is_timeout(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        *sequence = index;
        if frame.at > deadline.into_std() {
            return Ok(None);
        }
        if frame.at >= sent {
            return Ok(Some(frame));
        }
    }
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
    use crate::capture::FrameSource;

    fn line(periods: usize) -> Frame {
        let mut frame = Frame {
            width: 160,
            height: 24,
            pixels: vec![20; 160 * 24],
            at: Instant::now(),
            gap_ns: None,
            read_ns: 0,
            dropped: 0,
            screen_refresh_hz: None,
            source_timing: None,
        };
        for index in 0..periods {
            let x = 24 + 8 * index;
            for y in 13..15 {
                let offset = y * frame.width + x;
                frame.pixels[offset..offset + 2].fill(230);
            }
        }
        frame
    }

    #[tokio::test]
    async fn change_driven_capture_accepts_idle_baseline_but_requires_a_post_key_frame()
    -> Result<()> {
        let mut capture = Capture::start("test-change-driven", None, |source| {
            let mut frame = line(0);
            frame.at -= Duration::from_secs(1);
            source.publish(None, frame);
            while !source.is_closed() {
                std::thread::park_timeout(Duration::from_millis(1));
            }
            Ok(())
        })?
        .with_change_driven();
        let timeout = Duration::from_millis(100);
        let (mut sequence, baseline) =
            wait_for_fresh_frame(&mut capture, timeout, |_| true).await?;
        let sent = Instant::now();
        assert!(sent - baseline.at > timeout);
        let deadline = tokio::time::Instant::from_std(sent) + timeout;
        assert!(
            post_key_frame(&mut capture, &mut sequence, sent, deadline)
                .await?
                .is_none()
        );
        Ok(())
    }

    enum Response {
        Normal,
        Stall,
        Late,
        ObscureRemoval,
        BlockCaret,
        MarksCellBoundary,
        CoalesceRemoval,
        IgnoreBackspace,
    }

    struct Editor {
        source: FrameSource,
        periods: usize,
        key_presses: usize,
        backspaces: usize,
        response: Response,
    }

    impl Keyboard for Editor {
        async fn press(&mut self, key: Key) -> Result<Instant> {
            let sent = Instant::now();
            self.key_presses += 1;
            match key {
                Key::Period => self.periods += 1,
                Key::Backspace => {
                    self.backspaces += 1;
                    if !matches!(self.response, Response::IgnoreBackspace) || self.backspaces != 2 {
                        self.periods -= 1;
                    }
                    if matches!(self.response, Response::CoalesceRemoval) && self.periods > 0 {
                        return Ok(sent);
                    }
                }
            }
            let mut frame = line(self.periods);
            match self.response {
                Response::Stall => return Ok(sent),
                Response::Late if self.key_presses == 6 => {
                    frame.at = sent + Duration::from_millis(101)
                }
                Response::ObscureRemoval if self.backspaces > 0 => {
                    let x = 24 + 8 * self.periods;
                    for y in 8..18 {
                        let offset = y * frame.width + x;
                        frame.pixels[offset..offset + 2].fill(230);
                    }
                }
                Response::BlockCaret => paint_block(&mut frame, self.periods),
                Response::MarksCellBoundary => {
                    let x = 24 + 8 * self.periods - 3;
                    for y in 8..18 {
                        frame.pixels[y * frame.width + x] = 230;
                    }
                }
                _ => {}
            }
            let roi = self.source.roi();
            if let Some(region) = roi {
                frame = frame.crop(region)?;
            }
            self.source.publish(roi, frame);
            Ok(sent)
        }
    }

    fn paint_block(frame: &mut Frame, periods: usize) {
        let x = 24 + 8 * periods - 3;
        for y in 8..18 {
            let offset = y * frame.width + x;
            frame.pixels[offset..offset + 8].fill(230);
        }
    }

    #[tokio::test]
    async fn cancellation_stops_a_synchronous_backspace_loop() -> Result<()> {
        struct CancelOnFirst {
            cancel: Option<tokio::sync::oneshot::Sender<()>>,
            presses: usize,
        }

        impl Keyboard for CancelOnFirst {
            async fn press(&mut self, key: Key) -> Result<Instant> {
                assert!(matches!(key, Key::Backspace));
                self.presses += 1;
                if let Some(cancel) = self.cancel.take() {
                    cancel.send(()).unwrap();
                }
                Ok(Instant::now())
            }
        }

        let pattern = Calibration::detect(&line(0), &line(5), 11, &[])?;
        let mut capture = Capture::start("cancel-cleanup", None, |source| {
            source.publish(None, line(11));
            Ok(())
        })?;
        let timeout = Duration::from_secs(1);
        capture.frame(None, timeout).await?;
        capture.narrow(pattern.roi)?;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut cancel = Some(receiver);
        let mut input = CancelOnFirst {
            cancel: Some(sender),
            presses: 0,
        };
        let result = tokio::select! {
            biased;
            stopped = crate::session::cancelled(&mut cancel) => stopped,
            result = clear_periods(
                &mut capture, &mut input, &pattern, 11, timeout, &Interaction::Terminal,
            ) => result,
        };
        assert_eq!(input.presses, 1);
        assert_eq!(result.unwrap_err().to_string(), "measurement cancelled");
        Ok(())
    }

    #[tokio::test]
    async fn cleanup_accepts_one_frame_for_the_entire_batch_and_stops_after_partial_removal() {
        let periods = 11;
        let pattern = Calibration::detect(&line(0), &line(5), periods, &[]).unwrap();
        for response in [Response::CoalesceRemoval, Response::IgnoreBackspace] {
            let successful = matches!(response, Response::CoalesceRemoval);
            let (send_source, source) = std::sync::mpsc::channel();
            let mut capture = Capture::start("test-cleanup", None, move |source| {
                source.publish(None, line(periods));
                send_source.send(source).unwrap();
                Ok(())
            })
            .unwrap();
            let mut editor = Editor {
                source: source.recv().unwrap(),
                periods,
                key_presses: 0,
                backspaces: 0,
                response,
            };
            capture.narrow(pattern.roi).unwrap();
            let result = clear_periods(
                &mut capture,
                &mut editor,
                &pattern,
                periods,
                Duration::from_millis(100),
                &Interaction::Terminal,
            )
            .await;
            if successful {
                result.unwrap();
                assert_eq!(editor.backspaces, periods);
                assert_eq!(editor.periods, 0);
            } else {
                assert!(format!("{:#}", result.unwrap_err()).contains("did not confirm removal"));
                assert_eq!(editor.backspaces, periods);
                assert_eq!(editor.periods, 1);
            }
        }
    }

    async fn run_fixture(
        count: usize,
        auto_cleanup: bool,
        response: Response,
    ) -> (Result<()>, Editor, Vec<Sample>) {
        run_with_interval(count, auto_cleanup, response, 2, Duration::ZERO).await
    }

    async fn run_with_interval(
        count: usize,
        auto_cleanup: bool,
        response: Response,
        batch_size: usize,
        interval: Duration,
    ) -> (Result<()>, Editor, Vec<Sample>) {
        let (send_source, source) = std::sync::mpsc::channel();
        let mut baseline = line(0);
        if matches!(response, Response::BlockCaret) {
            paint_block(&mut baseline, 0);
        }
        let mut capture = Capture::start("test-editor", None, move |source| {
            source.publish(None, baseline);
            send_source.send(source).unwrap();
            Ok(())
        })
        .unwrap();
        let mut editor = Editor {
            source: source.recv().unwrap(),
            periods: 0,
            key_presses: 0,
            backspaces: 0,
            response,
        };
        let settings = Settings {
            count,
            warmup: 1,
            batch_size,
            interval,
            timeout: Duration::from_millis(100),
            countdown: 1,
            auto_cleanup,
        };
        let mut samples = Vec::new();
        let result = run(
            &mut capture,
            &mut editor,
            &settings,
            Instant::now(),
            &mut samples,
            &mut None,
            &Interaction::Terminal,
        )
        .await;
        (result, editor, samples)
    }

    #[tokio::test]
    async fn pauses_and_records_send_intervals_across_single_sample_batches() -> Result<()> {
        let pause = Duration::from_millis(20);
        let (result, _, samples) = run_with_interval(2, true, Response::Normal, 1, pause).await;
        result?;
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0].interval_ns, None);
        for pair in samples.windows(2) {
            let sent = pair[1].send_ns.unwrap();
            assert!(sent - pair[0].seen_ns.unwrap() >= ns(pause));
            assert_eq!(pair[1].interval_ns, Some(sent - pair[0].send_ns.unwrap()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn measures_with_or_without_cleanup() {
        for auto_cleanup in [true, false] {
            let (result, editor, samples) = run_fixture(2, auto_cleanup, Response::Normal).await;
            result.unwrap();
            assert_eq!(samples.len(), 3);
            assert!(samples[0].warmup);
            assert!(samples.iter().all(|sample| sample.status == Status::Ok));
            assert_eq!(editor.backspaces, if auto_cleanup { 8 } else { 0 });
            assert_eq!(editor.periods, if auto_cleanup { 0 } else { 8 });
            assert_eq!(samples[2].batch_index, if auto_cleanup { 2 } else { 1 });
        }
    }

    #[tokio::test]
    async fn returns_partial_samples_when_the_line_fills_without_cleanup() {
        let (result, editor, samples) = run_fixture(30, false, Response::Normal).await;
        assert!(format!("{:#}", result.unwrap_err()).contains("no more room on the test line"));
        assert!(!samples.is_empty() && samples.len() < 31);
        assert!(samples.iter().all(|sample| sample.status == Status::Ok));
        assert_eq!(editor.backspaces, 0);
        assert_eq!(editor.periods, REFERENCE_DOTS + samples.len());
    }

    #[tokio::test]
    async fn cleans_up_with_a_narrow_mark_at_the_cell_boundary() {
        let (result, editor, samples) = run_fixture(2, true, Response::MarksCellBoundary).await;
        result.unwrap();
        assert_eq!(samples.len(), 3);
        assert_eq!(editor.periods, 0);
    }

    #[tokio::test]
    async fn resumes_measurement_when_cleanup_restores_the_block_caret_baseline() {
        let (result, editor, samples) = run_fixture(2, true, Response::BlockCaret).await;
        result.unwrap();
        assert_eq!(samples.len(), 3);
        assert_eq!(editor.backspaces, REFERENCE_DOTS + samples.len());
        assert_eq!(editor.periods, 0);
    }

    #[tokio::test]
    async fn waits_for_visible_background_before_resuming_measurement() {
        let (result, editor, samples) = run_fixture(2, true, Response::ObscureRemoval).await;
        assert!(format!("{:#}", result.unwrap_err()).contains("did not confirm removal"));
        assert_eq!(editor.backspaces, REFERENCE_DOTS);
        assert!(samples.is_empty());
    }

    #[tokio::test]
    async fn stops_calibration_when_capture_stalls() {
        let (result, editor, samples) = run_fixture(2, true, Response::Stall).await;
        assert!(format!("{:#}", result.unwrap_err()).contains("after a calibration key"));
        assert_eq!(editor.key_presses, 1);
        assert!(samples.is_empty());
    }

    #[tokio::test]
    async fn rejects_a_measurement_frame_after_the_deadline() {
        let (result, editor, samples) = run_fixture(2, false, Response::Late).await;
        assert!(result.is_err());
        assert_eq!(editor.key_presses, 6);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].status, Status::Timeout);
        assert!(samples[0].latency_ns.is_none());
    }

    #[test]
    fn cleanup_does_not_treat_a_faint_period_as_blank() {
        let mut background = line(0);
        background.pixels.fill(40);
        let mut reference = line(5);
        for pixel in &mut reference.pixels {
            *pixel = if *pixel == 20 { 40 } else { 80 };
        }
        let pattern = Calibration::detect(&background, &reference, 5, &[]).unwrap();
        let last = REFERENCE_DOTS - 1;
        let x = 24 + 8 * last;
        for (local_background, glyph) in [(40, 62), (30, 52)] {
            for y in 12..16 {
                let offset = y * reference.width + x;
                reference.pixels[offset - 3..offset + 5].fill(local_background);
                if (13..15).contains(&y) {
                    reference.pixels[offset..offset + 2].fill(glyph);
                }
            }
            let frame = reference.crop(pattern.roi).unwrap();
            assert!(matches!(
                pattern.detect_dot(&frame, last),
                DotMatch::Present(_)
            ));
            assert!(check_line(&pattern, &frame, last, false).is_err());
        }
    }

    #[test]
    fn cleanup_recognizes_removals_and_preserves_original_periods() {
        let mut original = Frame {
            width: 100,
            height: 24,
            pixels: vec![20; 2400],
            at: Instant::now(),
            gap_ns: None,
            read_ns: 0,
            dropped: 0,
            screen_refresh_hz: None,
            source_timing: None,
        };
        let paint = |frame: &mut Frame, x: usize, y: usize, value| {
            for y in y..y + 2 {
                let offset = y * frame.width + x;
                frame.pixels[offset..offset + 2].fill(value);
            }
        };
        paint(&mut original, 16, 13, 230);
        let mut typed = original.clone();
        for x in [24, 32, 40, 48, 56] {
            paint(&mut typed, x, 13, 230);
        }
        let pattern = Calibration::detect(&original, &typed, 1, &[]).unwrap();
        assert_eq!(pattern.capacity, REFERENCE_DOTS);
        let glyph_y = 13 - pattern.roi.y;
        let mut before = typed.crop(pattern.roi).unwrap();
        assert!(check_line(&pattern, &before, 4, false).is_err());

        let mut unexpected = before.clone();
        paint(&mut unexpected, 16 - pattern.roi.x, glyph_y, 20);
        paint(&mut unexpected, 56 - pattern.roi.x, glyph_y, 20);
        check_line(&pattern, &unexpected, 4, false).unwrap();
        assert!(!pattern.preserves_surroundings(&before, &unexpected));

        let mut skipped = before.clone();
        paint(&mut skipped, 48 - pattern.roi.x, glyph_y, 20);
        paint(&mut skipped, 56 - pattern.roi.x, glyph_y, 20);
        assert!(check_line(&pattern, &skipped, 4, false).is_err());

        let mut obscured = before.clone();
        for y in 0..glyph_y + 2 {
            obscured.pixels[y * obscured.width + 56 - pattern.roi.x] = 230;
            obscured.pixels[y * obscured.width + 57 - pattern.roi.x] = 230;
        }
        assert_eq!(pattern.detect_dot(&obscured, 4), DotMatch::Uncertain);
        assert!(check_line(&pattern, &obscured, 4, false).is_err());

        for count in (1..=5).rev() {
            let mut after = before.clone();
            paint(
                &mut after,
                24 + (count - 1) * 8 - pattern.roi.x,
                glyph_y,
                20,
            );
            check_line(&pattern, &after, count - 1, false).unwrap();
            before = after;
        }
        assert_eq!(before.pixels, original.crop(pattern.roi).unwrap().pixels);
    }
}
