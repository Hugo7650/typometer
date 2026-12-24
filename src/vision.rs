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
        })
    }

    fn pixel(&self, x: usize, y: usize) -> u8 {
        self.pixels[y * self.width + x]
    }
}

const DIFFERENCE: u8 = 24;
pub const REFERENCE_DOTS: usize = 5;
const MAX_DOTS_PER_TILE: usize = 512;
const MAX_BLOCKS_PER_TILE: usize = 512;

#[derive(Clone, Copy)]
struct Dot {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

fn components(before: &Frame, after: &Frame) -> (Vec<Dot>, Vec<Dot>) {
    let mut dots = Vec::new();
    let mut blocks = Vec::new();
    // Analyze zones independently so a scrolling panel cannot exhaust a
    // global change budget. The margin keeps glyphs intact at zone boundaries.
    const TILE: usize = 128;
    const MARGIN: usize = 48;
    let mut changed = Vec::new();
    let mut stack = Vec::new();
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
            let width = right - left;
            let height = bottom - top;
            changed.clear();
            for row in top..bottom {
                let start = row * before.width + left;
                changed.extend(
                    before.pixels[start..start + width]
                        .iter()
                        .zip(&after.pixels[start..start + width])
                        .map(|(a, b)| a.abs_diff(*b) >= DIFFERENCE),
                );
            }

            let dot_start = dots.len();
            let block_start = blocks.len();
            for start in 0..changed.len() {
                if !changed[start] {
                    continue;
                }
                changed[start] = false;
                stack.push(start);
                let (mut min_x, mut min_y) = (start % width, start / width);
                let (mut max_x, mut max_y) = (min_x, min_y);
                let mut area = 0;
                while let Some(index) = stack.pop() {
                    let (col, row) = (index % width, index / width);
                    min_x = min_x.min(col);
                    max_x = max_x.max(col);
                    min_y = min_y.min(row);
                    max_y = max_y.max(row);
                    area += 1;
                    for yy in row.saturating_sub(1)..=(row + 1).min(height - 1) {
                        for xx in col.saturating_sub(1)..=(col + 1).min(width - 1) {
                            let next = yy * width + xx;
                            if changed[next] {
                                changed[next] = false;
                                stack.push(next);
                            }
                        }
                    }
                }
                let bounds = Dot {
                    x: left + min_x,
                    y: top + min_y,
                    width: max_x - min_x + 1,
                    height: max_y - min_y + 1,
                };
                // Ignore clipped components rather than treating the edge of
                // a large repaint as a new punctuation mark.
                if !owner.contains(bounds.x, bounds.y)
                    || (min_x == 0 && left > 0)
                    || (max_x + 1 == width && right < before.width)
                    || (min_y == 0 && top > 0)
                    || (max_y + 1 == height && bottom < before.height)
                {
                    continue;
                }
                let (w, h) = (bounds.width, bounds.height);
                if w <= 100
                    && h <= 96
                    && (h >= 7 || w >= 6)
                    && blocks.len() - block_start < MAX_BLOCKS_PER_TILE
                {
                    // A blinking caret and the first glyph can form one diff
                    // component. Validate the caret in the original image later.
                    blocks.push(bounds);
                }
                if area <= 144 && w <= h * 3 && h <= w * 3 && area * 2 >= w * h {
                    if dots.len() - dot_start >= MAX_DOTS_PER_TILE {
                        dots.truncate(dot_start);
                        blocks.truncate(block_start);
                        break;
                    }
                    dots.push(bounds);
                }
            }
        }
    }
    dots.sort_unstable_by_key(|dot| (dot.x, dot.y));
    blocks.sort_unstable_by_key(|block| block.x);
    (dots, blocks)
}

pub struct Calibration {
    pub roi: Roi,
    pitch: f64,
    dot: Dot,
    foreground: Vec<(usize, usize, u8, u8)>,
    baseline: Frame,
    confirmed: Vec<usize>,
    pub capacity: usize,
}

#[derive(PartialEq, Eq, Debug)]
pub enum Cell {
    Blank,
    Dot(usize),
    Unexpected,
}

impl Calibration {
    pub fn detect(
        before: &Frame,
        after: &Frame,
        batch_limit: usize,
        checkpoints: &[Option<&Frame>],
    ) -> Result<Self> {
        ensure!(
            before.width == after.width && before.height == after.height,
            "capture geometry changed during calibration"
        );
        let (dots, blocks) = components(before, after);
        let mut candidates = Vec::new();
        let mut block_candidates = Vec::new();
        for (i, first) in dots.iter().enumerate() {
            for second in dots[i + 1..]
                .iter()
                .take_while(|second| second.x - first.x <= 100)
            {
                let pitch = second.x - first.x;
                if !(first.width + 1..=100).contains(&pitch) {
                    continue;
                }
                let mut sequence = vec![*first, *second];
                if !similar(first, second) {
                    continue;
                }
                for index in 2..REFERENCE_DOTS {
                    let expected = first.x + pitch * index;
                    let tolerance = index.div_ceil(2);
                    let start =
                        dots.partition_point(|dot| dot.x < expected.saturating_sub(tolerance));
                    let mut matches = dots[start..]
                        .iter()
                        .take_while(|dot| dot.x <= expected + tolerance)
                        .filter(|dot| dot.x > sequence[index - 1].x && similar(first, dot));
                    let Some(dot) = matches.next() else { break };
                    if matches.next().is_some() {
                        break;
                    }
                    sequence.push(*dot);
                }
                if sequence.len() == REFERENCE_DOTS {
                    candidates.push((*first, (sequence[4].x - first.x) as f64 / 4.0, None));
                } else if sequence.len() == REFERENCE_DOTS - 1 {
                    let pitch = (sequence[3].x - first.x) as f64 / 3.0;
                    let Some(x) = first.x.checked_sub(pitch.round() as usize) else {
                        continue;
                    };
                    for x in x.saturating_sub(1)..=x + 1 {
                        let dot = Dot { x, ..*first };
                        let min_x = x.saturating_sub(pitch.ceil() as usize + 2);
                        let start = blocks.partition_point(|block| block.x < min_x);
                        for &block in blocks[start..].iter().take_while(|block| block.x <= x) {
                            if let Some(caret) =
                                initial_caret(before, after, dot, *first, pitch, block)
                            {
                                block_candidates.push((dot, pitch, Some((caret, first.x))));
                            }
                        }
                    }
                }
            }
        }
        candidates.extend(block_candidates);
        if candidates.is_empty() {
            anyhow::bail!("no row of five evenly spaced periods was visible");
        }
        let mut accepted = None;
        for (dot, pitch, initial_block) in candidates {
            let Ok(pattern) =
                Self::from_candidate(before, after, batch_limit, dot, pitch, initial_block)
            else {
                continue;
            };
            if !checkpoints.is_empty() && !pattern.confirms_progress(checkpoints)? {
                continue;
            }
            ensure!(
                accepted.is_none(),
                "more than one row matches the calibration input"
            );
            accepted = Some(pattern);
        }
        accepted.context("no visible row could be confirmed as the five typed periods")
    }

    fn from_candidate(
        before: &Frame,
        after: &Frame,
        batch_limit: usize,
        dot: Dot,
        pitch: f64,
        initial_block: Option<(Dot, usize)>,
    ) -> Result<Self> {
        let sample = initial_block.map_or(dot.x, |(_, sample)| sample);
        let offset = sample - dot.x;
        let foreground: Vec<(usize, usize, u8, u8)> = (0..dot.height)
            .flat_map(|y| (0..dot.width).map(move |x| (x, y)))
            .filter_map(|(x, y)| {
                let old = before.pixel(sample + x, dot.y + y);
                let new = after.pixel(sample + x, dot.y + y);
                (old.abs_diff(new) >= DIFFERENCE).then_some((x, y, old, new))
            })
            .collect();
        ensure!(
            !foreground.is_empty(),
            "calibration glyph has no visible foreground"
        );
        let capacity = (0..batch_limit.max(REFERENCE_DOTS))
            .take_while(|&index| {
                let x = dot.x + (index as f64 * pitch).round() as usize;
                x + dot.width + pitch.ceil() as usize <= before.width
                    && foreground.iter().all(|&(dx, dy, bg, _)| {
                        let x = x + dx;
                        let y = dot.y + dy;
                        let source =
                            x + if initial_block.is_some_and(|(block, _)| block.contains(x, y)) {
                                offset
                            } else {
                                0
                            };
                        before.pixel(source, y).abs_diff(bg) < DIFFERENCE
                    })
            })
            .count();
        ensure!(
            capacity >= REFERENCE_DOTS,
            "leave space for all five calibration periods to the right of the caret"
        );
        let left = dot.x.saturating_sub(32);
        let top = dot.y.saturating_sub(32);
        let right = (dot.x + ((capacity + 1) as f64 * pitch).ceil() as usize + 2).min(before.width);
        let bottom = (dot.y + dot.height + 32).min(before.height);
        let roi = Roi {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        };
        let mut baseline = before.crop(roi)?;
        if let Some((block, _)) = initial_block {
            for y in block.y.max(top)..(block.y + block.height).min(bottom) {
                for x in block.x.max(left)..(block.x + block.width).min(right) {
                    baseline.pixels[(y - top) * roi.width + x - left] = before.pixel(x + offset, y);
                }
            }
        }
        Ok(Self {
            roi,
            pitch,
            dot: Dot {
                x: dot.x - left,
                y: dot.y - top,
                ..dot
            },
            foreground,
            baseline,
            confirmed: Vec::with_capacity(capacity),
            capacity,
        })
    }

    fn confirms_progress(&self, checkpoints: &[Option<&Frame>]) -> Result<bool> {
        let mut last = 0;
        let mut advances = 0;
        for (index, frame) in checkpoints.iter().enumerate() {
            let Some(frame) = frame else { continue };
            let frame = frame.crop(self.roi)?;
            let count = (0..REFERENCE_DOTS)
                .take_while(|&cell| matches!(self.cell(&frame, cell), Cell::Dot(_)))
                .count();
            // A popup containing punctuation can look like a finished row.
            // Require two distinct prefixes, each seen before later keys.
            if count > last
                && count <= index + 1
                && (count..REFERENCE_DOTS).all(|cell| self.cell(&frame, cell) == Cell::Blank)
            {
                last = count;
                advances += 1;
            }
        }
        // A streamed desktop frame can be coalesced between key events. One
        // observed prefix plus the final five-dot row still confirms input,
        // while a static punctuation popup cannot advance with the keys.
        Ok(advances >= 1)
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

    fn block_at(&self, frame: &Frame, cell: usize) -> Option<Dot> {
        let x = self.x(cell);
        let top = self.dot.y.checked_sub(2)?;
        let width = self.pitch.round() as usize;
        if width < 4 || x + self.dot.width > frame.width {
            return None;
        }
        for left in x.saturating_sub(width - 1)..=x {
            let color = frame.pixel(left, top);
            let filled = |xx, yy| {
                frame.pixel(xx, yy).abs_diff(color) < 12
                    && self.baseline.pixel(xx, yy).abs_diff(color) >= DIFFERENCE
            };
            if !filled(left, top) || (left > 0 && filled(left - 1, top)) {
                continue;
            }
            let right = (left..(left + width + 3).min(frame.width))
                .take_while(|&xx| filled(xx, top))
                .last()?
                + 1;
            if (right - left).abs_diff(width) > 2 || right < x + self.dot.width {
                continue;
            }
            let solid = |yy| (left..right).all(|xx| filled(xx, yy));
            let upper = (top.saturating_sub(48)..top)
                .rev()
                .take_while(|&yy| solid(yy))
                .last()
                .unwrap_or(top);
            let bottom = (top + 1..(top + 48).min(frame.height))
                .take_while(|&yy| solid(yy))
                .last()
                .unwrap_or(top)
                + 1;
            if bottom >= self.dot.y + self.dot.height
                && bottom - upper >= 7
                && self.dot.y - upper >= self.dot.height + 2
            {
                return Some(Dot {
                    x: left,
                    y: upper,
                    width: right - left,
                    height: bottom - upper,
                });
            }
        }
        None
    }

    pub fn cell(&self, frame: &Frame, index: usize) -> Cell {
        let Some(area) = self.cell_bounds(frame, index) else {
            return Cell::Unexpected;
        };
        let right = area.x + area.width;
        let bottom = area.y + area.height;
        let background_at =
            |x, y| frame.pixel(x, y).abs_diff(self.baseline.pixel(x, y)) < DIFFERENCE;
        let mut changed_columns = (area.x..right)
            .filter(|&x| (area.y..bottom).any(|y| !background_at(x, y)))
            .peekable();
        if changed_columns.peek().is_none() || self.block_at(frame, index).is_some() {
            return Cell::Blank;
        }
        // A blinking thin caret changes one or two continuous columns.
        let caret_top = area.y.saturating_sub(3);
        if area.y - caret_top == 3
            && changed_columns
                .take(3)
                .enumerate()
                .all(|(column, x)| column < 2 && (caret_top..area.y).all(|y| !background_at(x, y)))
        {
            return Cell::Blank;
        }

        // Match signed contrast against today's local background. The left and
        // right edges must agree, and at least one horizontal edge must be clear.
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
                    return Cell::Dot(x);
                }
            }
        }

        // A line highlight can change brightness without adding any glyph.
        if (area.y..bottom).all(|y| {
            let bg = frame.pixel(area.x, y);
            (area.x..right).all(|x| frame.pixel(x, y).abs_diff(bg) < 16)
        }) {
            return Cell::Blank;
        }
        Cell::Unexpected
    }

    fn matches_dot(&self, frame: &Frame, x: usize, y: usize) -> bool {
        let right = x + self.dot.width;
        let bottom = y + self.dot.height;
        let fringe = self
            .foreground
            .iter()
            .map(|&(_, _, bg, fg)| bg.abs_diff(fg))
            .max()
            .unwrap_or(0)
            / 5;
        let clear = |row| {
            let background = frame.pixel(x, row);
            let is_background = |x, y| frame.pixel(x, y).abs_diff(background) <= 18.max(fringe);
            ((x..right).all(|col| is_background(col, row))
                && (y..bottom).all(|row| is_background(x - 1, row) && is_background(right, row)))
            .then_some(background)
        };
        let Some(background) = y
            .checked_sub(1)
            .and_then(clear)
            .or_else(|| (bottom < frame.height).then(|| clear(bottom)).flatten())
        else {
            return false;
        };
        let matches = self
            .foreground
            .iter()
            .filter(|&&(dx, dy, bg, fg)| {
                let expected = i16::from(fg) - i16::from(bg);
                let pixel = frame.pixel(x + dx, y + dy);
                let actual = i16::from(pixel) - i16::from(background);
                expected.signum() == actual.signum()
                    && actual.abs() >= 18.max(expected.abs() / 4)
                    && pixel.abs_diff(self.baseline.pixel(x + dx, y + dy)) >= 16
            })
            .count();
        matches * 4 >= self.foreground.len() * 3
    }

    pub fn matches_backspace(&self, before: &Frame, after: &Frame, removed: usize) -> bool {
        if before.width != after.width || before.height != after.height {
            return false;
        }
        // Only the deleted glyph and the old/new caret should change.
        let mut left = self
            .x(removed)
            .saturating_sub(self.pitch.ceil() as usize - 1);
        let mut right = (self.x(removed + 1) + self.dot.width + 2).min(after.width);
        for caret in [
            self.block_at(before, removed + 1),
            self.block_at(after, removed),
        ]
        .into_iter()
        .flatten()
        {
            left = left.min(caret.x);
            right = right.max(caret.x + caret.width);
        }
        before
            .pixels
            .iter()
            .zip(&after.pixels)
            .enumerate()
            .all(|(index, (a, b))| {
                let x = index % after.width;
                let y = index / after.width;
                (left..right).contains(&x)
                    || !self.text_rows(after).contains(&y)
                    || a.abs_diff(*b) < DIFFERENCE
            })
    }

    pub fn glyph_area_restored(&self, before: &Frame, frame: &Frame, cell: usize) -> bool {
        if let (Some(old), Some(new)) =
            (self.block_at(before, cell + 1), self.block_at(frame, cell))
            && old.x > new.x
            && old.y.abs_diff(new.y) <= 1
            && old.width.abs_diff(new.width) <= 1
            && old.height.abs_diff(new.height) <= 1
            && before
                .pixel(old.x, old.y)
                .abs_diff(frame.pixel(new.x, new.y))
                < 12
            && self.block_at(frame, cell + 1).is_none()
        {
            return true;
        }
        let Some(area) = self.cell_bounds(frame, cell) else {
            return false;
        };
        (area.y..area.y + area.height).all(|y| {
            (area.x..area.x + area.width)
                .all(|x| frame.pixel(x, y).abs_diff(self.baseline.pixel(x, y)) < DIFFERENCE)
        })
    }

    fn text_rows(&self, frame: &Frame) -> std::ops::Range<usize> {
        self.dot.y.saturating_sub(4)..(self.dot.y + self.dot.height + 4).min(frame.height)
    }

    pub fn line_visible(&self, frame: &Frame, caret: usize) -> bool {
        if frame.width != self.baseline.width || frame.height != self.baseline.height {
            return false;
        }
        let block = self.block_at(frame, caret);
        let left = self.dot.x.saturating_sub(2);
        let right = (self.x(self.capacity) + self.dot.width + self.radius() + 1).min(frame.width);
        // Check the original text and margins around the measured line.
        // Changes above or below that strip can be editor chrome or animation.
        self.text_rows(frame).all(|y| {
            let changes = (0..left)
                .chain(right..frame.width)
                .filter(|&x| {
                    !block.is_some_and(|block| block.contains(x, y))
                        && frame.pixel(x, y).abs_diff(self.baseline.pixel(x, y)) >= DIFFERENCE
                })
                .take(3)
                .count();
            changes <= 2
        })
    }
}

impl Dot {
    fn contains(self, x: usize, y: usize) -> bool {
        x >= self.x && x - self.x < self.width && y >= self.y && y - self.y < self.height
    }
}

fn initial_caret(
    before: &Frame,
    after: &Frame,
    dot: Dot,
    sample: Dot,
    pitch: f64,
    changed: Dot,
) -> Option<Dot> {
    let offset = sample.x - dot.x;
    let width = pitch.round() as usize;
    if changed.x + changed.width + offset > before.width
        || changed.width > width + 3
        || !changed.contains(dot.x, dot.y)
    {
        return None;
    }
    // The difference can contain both the erased caret and the new period.
    // Isolate the caret from the before-frame using its untouched neighbor.
    let mut original = (changed.y..changed.y + changed.height).flat_map(|y| {
        (changed.x..changed.x + changed.width)
            .filter(move |&x| {
                before.pixel(x, y).abs_diff(before.pixel(x + offset, y)) >= DIFFERENCE
            })
            .map(move |x| (x, y))
    });
    let (mut left, mut top) = original.next()?;
    let (mut right, mut bottom) = (left, top);
    let mut pixels = 1;
    for (x, y) in original {
        left = left.min(x);
        right = right.max(x);
        top = top.min(y);
        bottom = bottom.max(y);
        pixels += 1;
    }
    let caret = Dot {
        x: left,
        y: top,
        width: right - left + 1,
        height: bottom - top + 1,
    };
    let tall = caret.height >= dot.height + 3
        && caret.y <= dot.y
        && (caret.width <= 3 || caret.width.abs_diff(width) <= 2);
    let underline = caret.height <= 4
        && caret.width.abs_diff(width) <= 2
        && caret.y >= dot.y
        && caret.y <= dot.y + dot.height + 2;
    if (!tall && !underline) || pixels * 4 < caret.width * caret.height * 3 {
        return None;
    }
    let same_glyph = (0..dot.height).all(|dy| {
        (0..dot.width).all(|dx| {
            after
                .pixel(dot.x + dx, dot.y + dy)
                .abs_diff(after.pixel(sample.x + dx, sample.y + dy))
                < DIFFERENCE
        })
    });
    same_glyph.then_some(caret)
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
            let checkpoints = checkpoints.iter().map(Some).collect::<Vec<_>>();
            let pattern = Calibration::detect(&before, &after, 20, &checkpoints).unwrap();
            let sample = after.crop(pattern.roi).unwrap();
            for index in 0..5 {
                assert!(matches!(pattern.cell(&sample, index), Cell::Dot(_)));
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
            assert_eq!(pattern.cell(&before, 0), Cell::Blank);
            assert!(matches!(pattern.cell(&after, 0), Cell::Dot(_)));
            for row in 4..15 {
                after.pixels[row * after.width + 48] = fg;
            }
            assert_eq!(pattern.cell(&after, 5), Cell::Blank);
            assert!(pattern.line_visible(&after, 5));
            after.pixels[..180].fill(fg);
            assert!(pattern.line_visible(&after, 5));
            let start = 10 * after.width;
            after.pixels[start..start + 8].fill(fg);
            assert!(!pattern.line_visible(&after, 5));
        }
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
        };
        let mut after = before.clone();
        for row in 0..10 {
            for column in 0..14 {
                mark(&mut after, 4 + column * 8, 2 + row * 8, 230);
            }
        }

        let (dots, _) = components(&before, &after);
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
        let checkpoint_refs = checkpoints.iter().map(Some).collect::<Vec<_>>();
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
        assert!(matches!(pattern.cell(&sample, 7), Cell::Dot(_)));
        assert_eq!(pattern.cell(&sample, 6), Cell::Blank);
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
            assert!(matches!(pattern.cell(&after, cell), Cell::Dot(_)));
            assert_eq!(pattern.cell(&before, cell), Cell::Blank);
        }
        assert!(pattern.line_visible(&before, 0));
        assert_eq!(before.pixel(x - 8 - pattern.roi.x, y - pattern.roi.y), 230);
    }

    #[test]
    fn recognizes_a_filled_block_caret_in_both_blink_phases() {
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
                    assert!(pattern.line_visible(&running, 5));
                    for index in 0..5 {
                        assert!(matches!(pattern.cell(&running, index), Cell::Dot(_)));
                    }
                    let mut cleaned = after;
                    for row in 2..14 {
                        let start = row * cleaned.width + 56;
                        cleaned.pixels[start..start + 16].fill(bg);
                    }
                    paint_caret(&mut cleaned, 56);
                    let cleaned = cleaned.crop(pattern.roi).unwrap();
                    assert_eq!(pattern.cell(&cleaned, 4), Cell::Blank);
                    assert!(pattern.line_visible(&cleaned, 4));
                    assert!(pattern.matches_backspace(&running, &cleaned, 4));
                    assert!(pattern.glyph_area_restored(&running, &cleaned, 4));
                    assert!(!pattern.glyph_area_restored(&cleaned, &cleaned, 4));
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
        };
        mark(&mut before, 18, 28, 210);
        let mut reference = before.clone();
        for x in [40, 48, 56, 64, 72] {
            mark(&mut reference, x, 28, 220);
        }
        let mut pattern = Calibration::detect(&before, &reference, 24, &[]).unwrap();
        let roi = pattern.roi;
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
            assert!(pattern.line_visible(&frame, index + 1));
            assert_eq!(
                pattern.cell(&frame, index),
                Cell::Dot(x - roi.x),
                "cell {index}"
            );
            pattern.record_dot(x - roi.x);
            assert!((0..=index).all(|i| matches!(pattern.cell(&frame, i), Cell::Dot(_))));
        }

        let next = pattern.x(12) + roi.x;
        for y in 23..35 {
            let start = y * image.width + next;
            image.pixels[start..start + 3].fill(119);
        }
        let obstruction = image.crop(roi).unwrap();
        assert!(!matches!(pattern.cell(&obstruction, 12), Cell::Dot(_)));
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
        let checkpoints: Vec<_> = frames[..REFERENCE_DOTS - 1].iter().map(Some).collect();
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
        let checkpoints = [Some(&before), Some(&before), Some(&before), Some(&before)];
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
        let pattern = Calibration::detect(&before, &after, 24, &[Some(&prefix)]).unwrap();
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
