use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{str::FromStr, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Roi {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl FromStr for Roi {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let values: Vec<usize> = text
            .split(',')
            .map(str::parse)
            .collect::<Result<_, _>>()
            .context("ROI must contain four nonnegative integers")?;
        let [x, y, width, height] = values.as_slice() else {
            anyhow::bail!("ROI must have the form x,y,width,height");
        };
        ensure!(*width > 0 && *height > 0, "ROI dimensions must be positive");
        Ok(Self {
            x: *x,
            y: *y,
            width: *width,
            height: *height,
        })
    }
}

impl Roi {
    fn contains(self, x: usize, y: usize) -> bool {
        x >= self.x && x - self.x < self.width && y >= self.y && y - self.y < self.height
    }

    pub fn fits(self, width: usize, height: usize) -> bool {
        self.x <= width
            && self.y <= height
            && self.width <= width - self.x
            && self.height <= height - self.y
    }
}

#[derive(Clone)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
    pub at: Instant,
    pub gap_ns: Option<u64>,
    pub read_ns: u64,
    pub dropped: u64,
    pub screen_refresh_hz: Option<f64>,
    pub source_timing: Option<SourceTiming>,
}

#[derive(Clone, Copy)]
pub struct SourceTiming {
    pub pts_ns: i64,
    pub gap_ns: Option<u64>,
    pub dequeue_monotonic_ns: i64,
}

impl Frame {
    pub fn crop(&self, roi: Roi) -> Result<Self> {
        ensure!(
            roi.fits(self.width, self.height),
            "calibrated region is outside the captured frame"
        );
        let mut pixels = Vec::with_capacity(roi.width * roi.height);
        for y in roi.y..roi.y + roi.height {
            let start = y * self.width + roi.x;
            pixels.extend_from_slice(&self.pixels[start..start + roi.width]);
        }
        Ok(Self {
            width: roi.width,
            height: roi.height,
            pixels,
            at: self.at,
            gap_ns: self.gap_ns,
            read_ns: self.read_ns,
            dropped: self.dropped,
            screen_refresh_hz: self.screen_refresh_hz,
            source_timing: self.source_timing,
        })
    }

    fn pixel(&self, x: usize, y: usize) -> u8 {
        self.pixels[y * self.width + x]
    }
}

const DIFFERENCE: u8 = 24;
const MIN_GLYPH_CONTRAST: u8 = 18;
pub const REFERENCE_DOTS: usize = 5;
const MAX_DOTS_PER_TILE: usize = 512;
const TEXT_MARGIN_Y: usize = 4;

#[derive(Clone, Copy)]
struct Dot {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

#[derive(Clone, Copy)]
struct Component {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
    area: usize,
    parent: usize,
}

fn root(components: &mut [Component], mut index: usize) -> usize {
    while components[index].parent != index {
        let parent = components[index].parent;
        components[index].parent = components[parent].parent;
        index = parent;
    }
    index
}

fn join(components: &mut [Component], a: usize, b: usize) {
    let a = root(components, a);
    let b = root(components, b);
    if a == b {
        return;
    }
    // Attach the smaller component to keep the tree shallow.
    let (larger, smaller) = if components[a].area >= components[b].area {
        (a, b)
    } else {
        (b, a)
    };
    let other = components[smaller];
    components[smaller].parent = larger;
    let component = &mut components[larger];
    component.left = component.left.min(other.left);
    component.top = component.top.min(other.top);
    component.right = component.right.max(other.right);
    component.bottom = component.bottom.max(other.bottom);
    component.area += other.area;
}

struct Run {
    left: usize,
    right: usize,
    component: usize,
}

fn components(before: &Frame, after: &Frame) -> Vec<Dot> {
    // Tile ownership keeps busy zones from consuming the candidate budget.
    // Overlap keeps small components intact at a tile boundary.
    const TILE: usize = 128;
    const MARGIN: usize = 48;
    let mut dots = Vec::new();
    let mut components = Vec::new();
    let mut previous: Vec<Run> = Vec::new();
    let mut current = Vec::new();
    for y in (0..before.height).step_by(TILE) {
        for x in (0..before.width).step_by(TILE) {
            let owner = Roi {
                x,
                y,
                width: TILE.min(before.width - x),
                height: TILE.min(before.height - y),
            };
            let left = x.saturating_sub(MARGIN);
            let top = y.saturating_sub(MARGIN);
            let right = (x + TILE + MARGIN).min(before.width);
            let bottom = (y + TILE + MARGIN).min(before.height);
            components.clear();
            previous.clear();
            for row in top..bottom {
                current.clear();
                let start = row * before.width;
                let a = &before.pixels[start + left..start + right];
                let b = &after.pixels[start + left..start + right];
                if a == b {
                    previous.clear();
                    continue;
                }
                let mut column = 0;
                let mut runs = previous.as_slice();
                while column < a.len() {
                    if a[column].abs_diff(b[column]) < DIFFERENCE {
                        column += 1;
                        continue;
                    }
                    let run_left = column;
                    column += 1;
                    while column < a.len() && a[column].abs_diff(b[column]) >= DIFFERENCE {
                        column += 1;
                    }
                    let run_left = left + run_left;
                    let run_right = left + column;
                    let index = components.len();
                    components.push(Component {
                        left: run_left,
                        top: row,
                        right: run_right,
                        bottom: row + 1,
                        area: run_right - run_left,
                        parent: index,
                    });
                    // Exclusive endpoints can touch when two pixels are diagonally adjacent.
                    runs = &runs[runs.partition_point(|run| run.right < run_left)..];
                    for run in runs.iter().take_while(|run| run.left <= run_right) {
                        join(&mut components, index, run.component);
                    }
                    current.push(Run {
                        left: run_left,
                        right: run_right,
                        component: index,
                    });
                }
                std::mem::swap(&mut previous, &mut current);
            }

            let dot_start = dots.len();
            for (index, component) in components.iter().enumerate() {
                if component.parent != index || component.area > 144 {
                    continue;
                }
                let bounds = Dot {
                    x: component.left,
                    y: component.top,
                    width: component.right - component.left,
                    height: component.bottom - component.top,
                };
                // Ignore clipped components at the outside of a tile's overlap.
                if !owner.contains(bounds.x, bounds.y)
                    || (component.left == left && left > 0)
                    || (component.right == right && right < before.width)
                    || (component.top == top && top > 0)
                    || (component.bottom == bottom && bottom < before.height)
                {
                    continue;
                }
                let (w, h) = (bounds.width, bounds.height);
                if w <= h * 3 && h <= w * 3 && component.area * 2 >= w * h {
                    if dots.len() - dot_start >= MAX_DOTS_PER_TILE {
                        dots.truncate(dot_start);
                        break;
                    }
                    dots.push(bounds);
                }
            }
        }
    }
    dots.sort_unstable_by_key(|dot| (dot.x, dot.y));
    dots
}

pub struct Calibration {
    pub roi: Roi,
    pitch: f64,
    dot: Dot,
    foreground: Vec<(usize, usize, u8, u8)>,
    fringe: u8,
    baseline: Frame,
    background: u8,
    confirmed: Vec<usize>,
    pub capacity: usize,
}

#[derive(PartialEq, Eq, Debug)]
pub enum DotMatch {
    Present(usize),
    Absent,
    Uncertain,
}

impl Calibration {
    pub fn detect(
        before: &Frame,
        after: &Frame,
        batch_limit: usize,
        checkpoints: &[&Frame],
    ) -> Result<Self> {
        ensure!(
            before.width == after.width && before.height == after.height,
            "capture geometry changed during calibration"
        );
        let dots = components(before, after);
        // The component list is ordered by x, so each row supports binary searches.
        let mut rows = vec![Vec::new(); before.height];
        for dot in &dots {
            rows[dot.y].push(*dot);
        }
        let mut candidates = Vec::new();
        let mut suffix_candidates = Vec::new();
        for first in dots {
            let nearby_rows =
                &rows[first.y.saturating_sub(1)..=(first.y + 1).min(before.height - 1)];
            let nearby_dots = |left, right| {
                nearby_rows.iter().flat_map(move |row| {
                    let start = row.partition_point(|dot| dot.x < left);
                    row[start..].iter().take_while(move |dot| dot.x <= right)
                })
            };
            for second in nearby_dots(first.x + first.width + 1, first.x + 100) {
                let pitch = second.x - first.x;
                if !similar(&first, second) {
                    continue;
                }
                let mut last = second.x;
                let mut count = 2;
                for index in 2..REFERENCE_DOTS {
                    let expected = first.x + pitch * index;
                    let tolerance = index.div_ceil(2);
                    let mut matches = nearby_dots(
                        expected.saturating_sub(tolerance).max(last + 1),
                        expected + tolerance,
                    )
                    .filter(|dot| similar(&first, dot));
                    let Some(dot) = matches.next() else { break };
                    if matches.next().is_some() {
                        break;
                    }
                    last = dot.x;
                    count += 1;
                }
                if count == REFERENCE_DOTS {
                    candidates.push((first, (last - first.x) as f64 / 4.0, *second));
                } else if count == REFERENCE_DOTS - 1 {
                    // The initial diff may merge the first period with another change.
                    // Use the four visible periods to predict it and check the final pixels.
                    let pitch = (last - first.x) as f64 / 3.0;
                    let Some(x) = first.x.checked_sub(pitch.round() as usize) else {
                        continue;
                    };
                    suffix_candidates.push((Dot { x, ..first }, pitch, first));
                }
            }
        }
        candidates.extend(suffix_candidates);
        if candidates.is_empty() {
            anyhow::bail!("no row of five evenly spaced periods was visible");
        }
        let mut accepted: Option<(usize, Self)> = None;
        for (dot, pitch, sample) in candidates {
            let Ok(mut pattern) =
                Self::from_candidate(before, batch_limit, dot, pitch, after, sample)
            else {
                continue;
            };
            let reference = after.crop(pattern.roi)?;
            for index in 0..REFERENCE_DOTS {
                let DotMatch::Present(x) = pattern.detect_dot(&reference, index) else {
                    break;
                };
                pattern.record_dot(x);
            }
            if pattern.confirmed.len() != REFERENCE_DOTS
                || matches!(
                    pattern.detect_dot(&pattern.baseline, 0),
                    DotMatch::Present(_)
                )
                || (!checkpoints.is_empty() && !pattern.confirms_progress(checkpoints)?)
            {
                continue;
            }
            let row = pattern.roi.y + pattern.dot.y;
            if let Some((accepted_row, existing)) = &accepted {
                // Antialiasing can shift the matched edge of the same glyph by a pixel.
                ensure!(
                    row.abs_diff(*accepted_row) <= 1
                        && existing
                            .confirmed
                            .iter()
                            .zip(&pattern.confirmed)
                            .all(|(a, b)| (existing.roi.x + a).abs_diff(pattern.roi.x + b) <= 1),
                    "more than one row matches the calibration input"
                );
                continue;
            }
            accepted = Some((row, pattern));
        }
        accepted
            .map(|(_, pattern)| pattern)
            .context("no visible row could be confirmed as the five typed periods")
    }

    fn from_candidate(
        before: &Frame,
        batch_limit: usize,
        dot: Dot,
        pitch: f64,
        after: &Frame,
        sample: Dot,
    ) -> Result<Self> {
        let background = before.pixel(sample.x, sample.y);
        let foreground: Vec<(usize, usize, u8, u8)> = (0..sample.height)
            .flat_map(|y| (0..sample.width).map(move |x| (x, y)))
            .filter_map(|(x, y)| {
                let old = before.pixel(sample.x + x, sample.y + y);
                let new = after.pixel(sample.x + x, sample.y + y);
                (old.abs_diff(new) >= DIFFERENCE).then_some((x, y, old, new))
            })
            .collect();
        ensure!(
            !foreground.is_empty(),
            "calibration glyph has no visible foreground"
        );
        let dot = Dot {
            width: sample.width,
            height: sample.height,
            ..dot
        };
        let capacity = (0..batch_limit.max(REFERENCE_DOTS))
            .take_while(|&index| {
                let x = dot.x + (index as f64 * pitch).round() as usize;
                x + dot.width + pitch.ceil() as usize <= before.width
                    && dot.y + dot.height <= before.height
                    && (index == 0
                        || foreground.iter().all(|&(dx, dy, bg, _)| {
                            before.pixel(x + dx, dot.y + dy).abs_diff(bg) < DIFFERENCE
                        }))
            })
            .count();
        ensure!(
            capacity >= REFERENCE_DOTS,
            "leave space for all five calibration periods"
        );
        let left = dot.x.saturating_sub(32);
        let top = dot.y.saturating_sub(TEXT_MARGIN_Y);
        let right = (dot.x + ((capacity + 1) as f64 * pitch).ceil() as usize + 2).min(before.width);
        let bottom = (dot.y + dot.height + TEXT_MARGIN_Y).min(before.height);
        let roi = Roi {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        };
        let fringe = foreground
            .iter()
            .map(|&(_, _, bg, fg)| bg.abs_diff(fg))
            .max()
            .unwrap_or(0)
            / 5;
        Ok(Self {
            roi,
            pitch,
            dot: Dot {
                x: dot.x - left,
                y: dot.y - top,
                ..dot
            },
            foreground,
            fringe,
            baseline: before.crop(roi)?,
            background,
            confirmed: Vec::with_capacity(capacity),
            capacity,
        })
    }

    fn confirms_progress(&self, checkpoints: &[&Frame]) -> Result<bool> {
        for (index, frame) in checkpoints.iter().enumerate() {
            let frame = frame.crop(self.roi)?;
            let count = (0..REFERENCE_DOTS)
                .take_while(|&index| matches!(self.detect_dot(&frame, index), DotMatch::Present(_)))
                .count();
            if count <= index + 1
                && count > 0
                && (count..REFERENCE_DOTS).all(|index| {
                    let state = self.detect_dot(&frame, index);
                    state == DotMatch::Absent || (index == count && state == DotMatch::Uncertain)
                })
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn nominal_x(&self, index: usize) -> usize {
        self.dot.x + (index as f64 * self.pitch).round() as usize
    }

    fn x(&self, index: usize) -> usize {
        if let Some(&x) = self.confirmed.get(index) {
            return x;
        }
        let nominal = self.nominal_x(index);
        if let Some(&last) = self.confirmed.last() {
            let expected = self.nominal_x(self.confirmed.len() - 1);
            return nominal.saturating_add_signed(last as isize - expected as isize);
        }
        nominal
    }

    pub fn record_dot(&mut self, x: usize) {
        self.confirmed.push(x);
    }

    pub fn forget_last_dot(&mut self) {
        self.confirmed.pop();
    }

    pub fn reset_positions(&mut self) {
        self.confirmed.clear();
    }

    fn radius(&self) -> usize {
        ((self.pitch.floor() as usize).saturating_sub(self.dot.width + 2) / 2).min(3)
    }

    fn cell_bounds(&self, frame: &Frame, index: usize) -> Option<Dot> {
        let x = self.x(index);
        let y = self.dot.y;
        if x + self.dot.width > frame.width || y + self.dot.height > frame.height {
            return None;
        }
        let left = x.saturating_sub(self.radius());
        let right = (x + self.dot.width + self.radius()).min(frame.width);
        let top = y.saturating_sub(1);
        let bottom = (y + self.dot.height + 1).min(frame.height);
        Some(Dot {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        })
    }

    pub fn detect_dot(&self, frame: &Frame, index: usize) -> DotMatch {
        let Some(area) = self.cell_bounds(frame, index) else {
            return DotMatch::Uncertain;
        };
        let right = area.x + area.width;
        let bottom = area.y + area.height;
        // Include the calibrated background and the local contrast in the blank check.
        let mut darkest = self.background;
        let mut lightest = self.background;
        let is_blank = (area.y..bottom).all(|y| {
            let row = y * frame.width;
            frame.pixels[row + area.x..row + right]
                .iter()
                .all(|&pixel| {
                    darkest = darkest.min(pixel);
                    lightest = lightest.max(pixel);
                    lightest - darkest < MIN_GLYPH_CONTRAST
                })
        });
        if is_blank {
            return DotMatch::Absent;
        }

        let center = self.x(index);
        for shift in std::iter::once(0).chain((1..=self.radius() as isize).flat_map(|d| [-d, d])) {
            let Some(x) = center.checked_add_signed(shift) else {
                continue;
            };
            if x == 0 || x + self.dot.width >= frame.width {
                continue;
            }
            for y in [self.dot.y, area.y, bottom - self.dot.height] {
                if self.matches_dot(frame, x, y) {
                    return DotMatch::Present(x);
                }
            }
        }

        DotMatch::Uncertain
    }

    fn matches_dot(&self, frame: &Frame, x: usize, y: usize) -> bool {
        let right = x + self.dot.width;
        let bottom = y + self.dot.height;
        let background = if y > 0 {
            frame.pixel(x, y - 1)
        } else {
            frame.pixel(x - 1, y)
        };
        let is_background =
            |x, y| frame.pixel(x, y).abs_diff(background) < DIFFERENCE.max(self.fringe);
        if !(y..bottom).all(|row| is_background(x - 1, row) && is_background(right, row))
            || (y > 0 && !(x..right).all(|col| is_background(col, y - 1)))
            || (bottom < frame.height && !(x..right).all(|col| is_background(col, bottom)))
        {
            return false;
        }
        let matches = self
            .foreground
            .iter()
            .filter(|&&(dx, dy, bg, fg)| {
                let expected = i16::from(fg) - i16::from(bg);
                let pixel = frame.pixel(x + dx, y + dy);
                let actual = i16::from(pixel) - i16::from(background);
                expected.signum() == actual.signum()
                    && actual.abs() >= i16::from(MIN_GLYPH_CONTRAST).max(expected.abs() / 4)
            })
            .count();
        matches * 4 >= self.foreground.len() * 3
    }

    pub fn matches_baseline(&self, frame: &Frame) -> bool {
        frame.width == self.baseline.width
            && frame.height == self.baseline.height
            && frame.pixels == self.baseline.pixels
    }

    pub fn surroundings_match(&self, frame: &Frame) -> bool {
        if frame.width != self.baseline.width || frame.height != self.baseline.height {
            return false;
        }
        self.matches_margins(&self.baseline, frame, 2)
    }

    pub fn preserves_surroundings(&self, before: &Frame, after: &Frame) -> bool {
        self.matches_margins(before, after, 0)
    }

    fn matches_margins(&self, before: &Frame, after: &Frame, allowed_changes: usize) -> bool {
        let left = self.x(0).saturating_sub((self.pitch / 2.0).ceil() as usize);
        let right = (self.x(self.capacity) + self.dot.width + self.radius() + 1).min(after.width);
        // Check the original text and margins around the measured line.
        // Changes above or below that strip can be editor chrome or animation.
        let mut rows = self.dot.y.saturating_sub(TEXT_MARGIN_Y)
            ..(self.dot.y + self.dot.height + TEXT_MARGIN_Y).min(after.height);
        rows.all(|y| {
            let row = y * after.width;
            let end = row + after.width;
            let a = &before.pixels[row..end];
            let b = &after.pixels[row..end];
            let changes = [0..left, right..after.width]
                .into_iter()
                .filter(|range| a[range.clone()] != b[range.clone()])
                .flat_map(|range| a[range.clone()].iter().zip(&b[range]))
                .filter(|(a, b)| a.abs_diff(**b) >= DIFFERENCE)
                .take(allowed_changes + 1)
                .count();
            changes <= allowed_changes
        })
    }
}

fn similar(left: &Dot, right: &Dot) -> bool {
    left.y.abs_diff(right.y) <= 1
        && left.width.abs_diff(right.width) <= 1
        && left.height.abs_diff(right.height) <= 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(value: u8) -> Frame {
        Frame {
            width: 90,
            height: 20,
            pixels: vec![value; 1800],
            at: Instant::now(),
            gap_ns: None,
            read_ns: 0,
            dropped: 0,
            screen_refresh_hz: None,
            source_timing: None,
        }
    }

    fn mark(frame: &mut Frame, x: usize, y: usize, value: u8) {
        mark_rect(frame, x, y, 2, 2, value);
    }

    fn mark_rect(frame: &mut Frame, x: usize, y: usize, width: usize, height: usize, value: u8) {
        for dy in 0..height {
            for dx in 0..width {
                frame.pixels[(y + dy) * frame.width + x + dx] = value;
            }
        }
    }

    #[test]
    fn detects_narrow_periods_in_small_editor_fonts() {
        for (background, foreground) in [(24, 220), (232, 18)] {
            let before = blank(background);
            let mut checkpoints = Vec::new();
            for count in 1..=4 {
                let mut frame = before.clone();
                for index in 0..count {
                    mark_rect(&mut frame, 8 + index * 7, 8, 1, 3, foreground);
                }
                checkpoints.push(frame);
            }
            let mut after = before.clone();
            for index in 0..5 {
                mark_rect(&mut after, 8 + index * 7, 8, 1, 3, foreground);
            }
            let checkpoints = checkpoints.iter().collect::<Vec<_>>();
            let pattern = Calibration::detect(&before, &after, 20, &checkpoints).unwrap();
            let sample = after.crop(pattern.roi).unwrap();
            for index in 0..5 {
                assert!(matches!(
                    pattern.detect_dot(&sample, index),
                    DotMatch::Present(_)
                ));
            }
        }
    }

    #[test]
    fn finds_dots_in_light_and_dark_themes() {
        for (bg, fg) in [(240, 10), (15, 220)] {
            let before = blank(bg);
            let mut after = before.clone();
            for i in 0..5 {
                mark(&mut after, 8 + 8 * i, 10, fg);
            }
            let pattern = Calibration::detect(&before, &after, 20, &[]).unwrap();
            assert_eq!(pattern.capacity, 10);
            let before = before.crop(pattern.roi).unwrap();
            let mut after = after.crop(pattern.roi).unwrap();
            assert_eq!(pattern.detect_dot(&before, 0), DotMatch::Absent);
            assert!(matches!(
                pattern.detect_dot(&after, 0),
                DotMatch::Present(_)
            ));
            for row in 0..after.height {
                after.pixels[row * after.width + 48] = fg;
            }
            assert_eq!(pattern.detect_dot(&after, 5), DotMatch::Uncertain);
            assert!(pattern.surroundings_match(&after));
            let start = (10 - pattern.roi.y) * after.width;
            after.pixels[start..start + 8].fill(fg);
            assert!(!pattern.surroundings_match(&after));
        }
    }

    #[test]
    fn joins_adjacent_runs_across_a_tile_corner() {
        let mut before = blank(20);
        before.width = 160;
        before.height = 160;
        before.pixels.resize(160 * 160, 20);
        let mut after = before.clone();
        mark_rect(&mut after, 125, 127, 3, 1, 230);
        mark_rect(&mut after, 128, 128, 2, 1, 230);
        mark_rect(&mut after, 126, 129, 3, 1, 230);
        mark_rect(&mut after, 132, 130, 2, 2, 230);
        let dots = components(&before, &after);
        let bounds: Vec<_> = dots
            .iter()
            .map(|dot| (dot.x, dot.y, dot.width, dot.height))
            .collect();
        assert_eq!(bounds, [(125, 127, 5, 3), (132, 130, 2, 2)]);
    }

    #[test]
    fn keeps_dense_period_components_in_a_busy_terminal_tile() {
        let before = Frame {
            width: 128,
            height: 128,
            pixels: vec![18; 128 * 128],
            at: Instant::now(),
            gap_ns: None,
            read_ns: 0,
            dropped: 0,
            screen_refresh_hz: None,
            source_timing: None,
        };
        let mut after = before.clone();
        for row in 0..10 {
            for column in 0..14 {
                mark(&mut after, 4 + column * 8, 2 + row * 8, 230);
            }
        }

        let dots = components(&before, &after);
        assert_eq!(dots.len(), 140);
    }

    #[test]
    fn finds_new_periods_after_a_dense_terminal_line_is_repainted() {
        let mut before = Frame {
            width: 128,
            height: 128,
            pixels: vec![18; 128 * 128],
            at: Instant::now(),
            gap_ns: None,
            read_ns: 0,
            dropped: 0,
            screen_refresh_hz: None,
            source_timing: None,
        };
        for row in 0..10 {
            for column in 0..14 {
                mark(&mut before, 4 + column * 8, 2 + row * 8, 230);
            }
        }

        let paint_terminal = |count| {
            let mut frame = before.clone();
            for row in 0..10 {
                for column in 0..14 {
                    mark(&mut frame, 4 + column * 8, 2 + row * 8, 170);
                }
            }
            for index in 0..count {
                mark(&mut frame, 72 + index * 8, 112, 230);
            }
            frame
        };
        let checkpoints = (1..REFERENCE_DOTS).map(paint_terminal).collect::<Vec<_>>();
        let checkpoint_refs = checkpoints.iter().collect::<Vec<_>>();
        let final_frame = paint_terminal(REFERENCE_DOTS);

        let pattern = Calibration::detect(&before, &final_frame, 24, &checkpoint_refs).unwrap();
        assert_eq!(pattern.roi.y + pattern.dot.y, 112);
    }

    #[test]
    fn tolerates_a_one_pixel_offset_from_fractional_glyph_positions() {
        let before = blank(0);
        let mut after = before.clone();
        for x in [8, 15, 23, 30, 38] {
            mark(&mut after, x, 10, 255);
        }
        let pattern = Calibration::detect(&before, &after, 20, &[]).unwrap();
        let mut sample = before.clone();
        mark(&mut sample, 62, 10, 255);
        let sample = sample.crop(pattern.roi).unwrap();
        assert!(matches!(
            pattern.detect_dot(&sample, 7),
            DotMatch::Present(_)
        ));
        assert_eq!(pattern.detect_dot(&sample, 6), DotMatch::Absent);
    }

    #[test]
    fn locates_added_periods_on_a_full_display_with_existing_periods() {
        let mut before = Frame {
            width: 2560,
            height: 1440,
            pixels: vec![18; 2560 * 1440],
            at: Instant::now(),
            gap_ns: None,
            read_ns: 0,
            dropped: 0,
            screen_refresh_hz: None,
            source_timing: None,
        };
        let (x, y) = (710, 930);
        for distance in [8, 16, 24] {
            mark(&mut before, x - distance, y, 230);
        }
        let mut after = before.clone();
        for offset in [0, 8, 16, 24, 32] {
            mark(&mut after, x + offset, y, 230);
        }
        let pattern = Calibration::detect(&before, &after, 24, &[]).unwrap();
        assert!(pattern.roi.x < x && pattern.roi.width < 2560);
        assert!(pattern.roi.y < y && pattern.roi.height < 1440);
        assert_eq!(pattern.capacity, 24);
        let before = before.crop(pattern.roi).unwrap();
        let after = after.crop(pattern.roi).unwrap();
        for cell in 0..5 {
            assert!(matches!(
                pattern.detect_dot(&after, cell),
                DotMatch::Present(_)
            ));
            assert_eq!(pattern.detect_dot(&before, cell), DotMatch::Absent);
        }
        assert!(pattern.surroundings_match(&before));
        assert_eq!(before.pixel(x - 8 - pattern.roi.x, y - pattern.roi.y), 230);
    }

    #[test]
    fn distinguishes_periods_from_solid_obstructions() {
        for (bg, fg) in [(18, 235), (242, 17)] {
            let paint_caret = |frame: &mut Frame, left| {
                for row in 2..14 {
                    let start = row * frame.width + left;
                    frame.pixels[start..start + 8].fill(fg);
                }
            };
            for initially_visible in [false, true] {
                for finally_visible in [false, true] {
                    let mut before = blank(bg);
                    mark(&mut before, 18, 10, fg); // Existing text immediately left of the caret.
                    let mut after = before.clone();
                    for x in [26, 34, 42, 50, 58] {
                        mark(&mut after, x, 10, fg);
                    }
                    if initially_visible {
                        paint_caret(&mut before, 24);
                    }
                    if finally_visible {
                        paint_caret(&mut after, 64);
                    }
                    let pattern = Calibration::detect(&before, &after, 5, &[]).unwrap();
                    let mut running = after.clone();
                    paint_caret(&mut running, 64);
                    let running = running.crop(pattern.roi).unwrap();
                    assert!(pattern.surroundings_match(&running));
                    for index in 0..5 {
                        assert!(matches!(
                            pattern.detect_dot(&running, index),
                            DotMatch::Present(_)
                        ));
                    }
                    let mut cleaned = after;
                    for row in 2..14 {
                        let start = row * cleaned.width + 56;
                        cleaned.pixels[start..start + 16].fill(bg);
                    }
                    paint_caret(&mut cleaned, 56);
                    let mut cleaned = cleaned.crop(pattern.roi).unwrap();
                    assert_eq!(pattern.detect_dot(&cleaned, 4), DotMatch::Uncertain);
                    assert!(pattern.surroundings_match(&cleaned));
                    for row in 0..cleaned.height {
                        let start = row * cleaned.width + 56 - pattern.roi.x;
                        cleaned.pixels[start..start + 8].fill(bg);
                    }
                    assert_eq!(pattern.detect_dot(&cleaned, 4), DotMatch::Absent);
                    assert_eq!(cleaned.pixel(18 - pattern.roi.x, 10 - pattern.roi.y), fg);
                }
            }
        }
    }

    #[test]
    fn keeps_tracking_shifted_periods_when_the_editor_chrome_repaints() {
        let mut before = Frame {
            width: 280,
            height: 70,
            pixels: vec![25; 280 * 70],
            at: Instant::now(),
            gap_ns: None,
            read_ns: 0,
            dropped: 0,
            screen_refresh_hz: None,
            source_timing: None,
        };
        mark(&mut before, 18, 28, 210);
        let mut reference = before.clone();
        for x in [40, 48, 56, 64, 72] {
            mark(&mut reference, x, 28, 220);
        }
        let mut pattern = Calibration::detect(&before, &reference, 24, &[]).unwrap();
        let roi = pattern.roi;
        pattern.reset_positions();
        let mut image = before;
        for (index, x) in [40, 48, 56, 64, 72, 81, 90, 99, 108, 117, 126, 135]
            .into_iter()
            .enumerate()
        {
            // UI activity away from the glyph band and an antialiased
            // glyph with a different contrast and a one-pixel vertical shift.
            image.pixels[3 * 280..6 * 280].fill(if index % 2 == 0 { 60 } else { 105 });
            for row in 26..34 {
                let start = row * 280 + x;
                image.pixels[start - 3..start + 5].fill(57);
            }
            mark(&mut image, x, 29, 119);
            let frame = image.crop(roi).unwrap();
            assert!(pattern.surroundings_match(&frame));
            assert_eq!(
                pattern.detect_dot(&frame, index),
                DotMatch::Present(x - roi.x),
                "cell {index}"
            );
            pattern.record_dot(x - roi.x);
            assert!(
                (0..=index).all(|i| matches!(pattern.detect_dot(&frame, i), DotMatch::Present(_)))
            );
        }

        let next = pattern.x(12) + roi.x;
        for y in 23..35 {
            let start = y * image.width + next;
            image.pixels[start..start + 3].fill(119);
        }
        let obstruction = image.crop(roi).unwrap();
        assert!(!matches!(
            pattern.detect_dot(&obstruction, 12),
            DotMatch::Present(_)
        ));
    }

    #[test]
    fn finds_the_growing_row_despite_large_repaints_and_a_popup_with_periods() {
        let baseline = Frame {
            width: 640,
            height: 420,
            pixels: vec![24; 640 * 420],
            at: Instant::now(),
            gap_ns: None,
            read_ns: 0,
            dropped: 0,
            screen_refresh_hz: None,
            source_timing: None,
        };
        let mut frames = Vec::new();
        for count in 1..=REFERENCE_DOTS {
            let mut frame = baseline.clone();
            // More than 60,000 pixels change in a different part of the window.
            for y in 8..208 {
                frame.pixels[y * frame.width + 300..y * frame.width + 620]
                    .fill(70 + count as u8 * 10);
            }
            // A stationary row of punctuation appears in a popup.
            for index in 0..REFERENCE_DOTS {
                mark(&mut frame, 42 + 8 * index, 260, 225);
            }
            // The measured text crosses tile boundaries during calibration.
            for index in 0..count {
                mark(&mut frame, 123 + 8 * index, 127, 225);
            }
            frames.push(frame);
        }
        let checkpoints: Vec<_> = frames[..REFERENCE_DOTS - 1].iter().collect();
        let pattern = Calibration::detect(&baseline, &frames[4], 24, &checkpoints).unwrap();
        assert_eq!(pattern.roi.x + pattern.dot.x, 123);
        assert_eq!(pattern.roi.y + pattern.dot.y, 127);
    }

    #[test]
    fn rejects_a_candidate_that_appears_only_after_the_last_key() {
        let before = blank(0);
        let mut after = before.clone();
        for i in 0..REFERENCE_DOTS {
            mark(&mut after, 8 + 8 * i, 10, 230);
        }
        let checkpoints = [&before; REFERENCE_DOTS - 1];
        assert!(Calibration::detect(&before, &after, 24, &checkpoints).is_err());
    }

    #[test]
    fn accepts_a_single_delivered_prefix_frame() {
        let before = blank(0);
        let mut prefix = before.clone();
        mark(&mut prefix, 8, 10, 230);
        let mut after = before.clone();
        for i in 0..REFERENCE_DOTS {
            mark(&mut after, 8 + 8 * i, 10, 230);
        }
        let pattern = Calibration::detect(&before, &after, 24, &[&prefix]).unwrap();
        assert_eq!(pattern.capacity, 10);
    }

    #[test]
    fn rejects_ambiguous_reference_rows() {
        let before = blank(0);
        let mut after = before.clone();
        for y in [5, 12] {
            for i in 0..5 {
                mark(&mut after, 8 + 8 * i, y, 255);
            }
        }
        assert!(Calibration::detect(&before, &after, 20, &[]).is_err());
    }
}

#[cfg(test)]
mod upstream_tests;
