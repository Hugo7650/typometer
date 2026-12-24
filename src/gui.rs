use crate::{
    benchmark::Settings,
    capture::CaptureRates,
    interaction::{Interaction, Progress},
    platform,
    session::{self, Report},
};
use anyhow::{Context as _, Result};
use cpui::{
    App, AppControl, FileDialog, FileDialogOutcome, Font, Options, Rect, Scrollbar, Sizing,
    TableColumn, Ui, Window,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    time::Duration,
};
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
enum Phase {
    Ready,
    Connecting,
    #[cfg(target_os = "linux")]
    Authorizing,
    Countdown(u64),
    Calibrating,
    Measuring,
    Cleaning,
    Stopping,
    Finished,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Connecting => "Connecting to capture services…",
            #[cfg(target_os = "linux")]
            Self::Authorizing => "Waiting for screen and keyboard permission…",
            Self::Countdown(_) => "Switch to your editor",
            Self::Calibrating => "Locating the test line…",
            Self::Measuring => "Measuring typing latency…",
            Self::Cleaning => "Removing test periods…",
            Self::Stopping => "Stopping…",
            Self::Finished => "Finished",
        }
    }

    fn countdown(self) -> Option<u64> {
        match self {
            Self::Countdown(seconds) => Some(seconds),
            _ => None,
        }
    }
}

struct MeasurementCommand {
    settings: Settings,
    path: Option<PathBuf>,
    interaction: Interaction,
    cancelled: oneshot::Receiver<()>,
    finished: mpsc::Sender<Result<Report>>,
    wake: cpui::Waker,
}

#[derive(Clone, Copy)]
struct ResponsiveBarLayout {
    capacity: usize,
    slot_px: usize,
    bar_px: usize,
    gap_px: usize,
    side_padding_px: usize,
}

#[derive(Clone, Copy)]
struct RunMetrics {
    median_ms: Option<f64>,
    p95_ms: Option<f64>,
    mean_ms: Option<f64>,
    valid: usize,
    failed: usize,
}

struct RunRecord {
    program_name: String,
    latencies: Vec<u64>,
    metrics: RunMetrics,
    screen_refresh_hz: Option<f64>,
    capture_rate_hz: Option<f64>,
}

fn responsive_bar_layout(plot_width_px: usize) -> Option<ResponsiveBarLayout> {
    const MAX_VISIBLE: usize = 64;
    const MIN_SLOT_PX: usize = 3;

    let capacity = (plot_width_px / MIN_SLOT_PX).min(MAX_VISIBLE);
    if capacity == 0 {
        return None;
    }
    let slot_px = plot_width_px / capacity;
    let bar_px = ((slot_px as f32 * 0.72).round() as usize).clamp(1, slot_px - 1);
    let gap_px = slot_px - bar_px;
    let used_width_px = capacity * slot_px;
    Some(ResponsiveBarLayout {
        capacity,
        slot_px,
        bar_px,
        gap_px,
        side_padding_px: (plot_width_px - used_width_px) / 2,
    })
}

fn format_ms(value: Option<f64>) -> String {
    value.map_or_else(|| "—".to_owned(), |value| format!("{value:.2} ms"))
}

struct Dashboard {
    worker: mpsc::Sender<MeasurementCommand>,
    phase: Phase,
    count: u64,
    interval: u64,
    path: Option<PathBuf>,
    choosing_path: bool,
    running: bool,
    close_after_stop: bool,
    cancel: Option<oneshot::Sender<()>>,
    events: Option<Receiver<Progress>>,
    finished: Option<Receiver<Result<Report>>>,
    focused: Arc<AtomicBool>,
    latencies: Vec<u64>,
    program_name: String,
    custom_program_name: bool,
    auto_detect_name_for_run: bool,
    history: Vec<RunRecord>,
    selected_run: Option<usize>,
    screen_refresh_hz: Option<f64>,
    capture_rate_hz: Option<f64>,
    report: Option<Report>,
    error: Option<String>,
}

impl Dashboard {
    fn new(worker: mpsc::Sender<MeasurementCommand>) -> Self {
        Self {
            worker,
            phase: Phase::Ready,
            count: 100,
            interval: 20,
            path: None,
            choosing_path: false,
            running: false,
            close_after_stop: false,
            cancel: None,
            events: None,
            finished: None,
            focused: Arc::new(AtomicBool::new(false)),
            latencies: Vec::new(),
            program_name: String::new(),
            custom_program_name: false,
            auto_detect_name_for_run: true,
            history: Vec::new(),
            selected_run: None,
            screen_refresh_hz: None,
            capture_rate_hz: None,
            report: None,
            error: None,
        }
    }
    fn start(&mut self, ui: &Ui<'_>) {
        if self.running || self.choosing_path {
            return;
        }
        self.latencies.clear();
        self.auto_detect_name_for_run = !self.custom_program_name;
        if self.auto_detect_name_for_run {
            self.program_name.clear();
        }
        self.screen_refresh_hz = None;
        self.capture_rate_hz = None;
        self.report = None;
        self.error = None;
        self.running = true;
        self.phase = Phase::Connecting;
        self.focused.store(ui.window_focused(), Ordering::Release);

        let settings = Settings {
            count: self.count as usize,
            warmup: 3,
            batch_size: 24,
            interval: Duration::from_millis(self.interval),
            timeout: Duration::from_secs(3),
            countdown: 3,
        };
        let path = self.path.clone();
        let focused = self.focused.clone();
        let (progress, receiver) = mpsc::channel();
        let (finish, result) = mpsc::channel();
        let wake = ui.waker();
        let interaction = Interaction::Graphical {
            progress,
            focused,
            wake: wake.clone(),
        };
        let (cancel, cancelled) = oneshot::channel();
        let request = MeasurementCommand {
            settings,
            path,
            interaction,
            cancelled,
            finished: finish,
            wake,
        };
        if self.worker.send(request).is_err() {
            self.error = Some("The measurement worker is unavailable.".into());
            self.running = false;
            self.phase = Phase::Finished;
            return;
        }
        self.cancel = Some(cancel);
        self.events = Some(receiver);
        self.finished = Some(result);
    }

    fn stop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
            self.phase = Phase::Stopping;
        }
    }

    fn apply_progress(&mut self, progress: Progress) {
        match progress {
            #[cfg(target_os = "linux")]
            Progress::Authorizing => self.phase = Phase::Authorizing,
            Progress::Countdown(seconds) => self.phase = Phase::Countdown(seconds),
            Progress::Calibrating => self.phase = Phase::Calibrating,
            Progress::Measuring => self.phase = Phase::Measuring,
            Progress::Cleaning => self.phase = Phase::Cleaning,
            Progress::Sample(nanoseconds) => self.latencies.push(nanoseconds),
            #[cfg(windows)]
            Progress::ProgramName(name) => {
                if self.auto_detect_name_for_run {
                    self.program_name = name;
                }
            }
            Progress::CaptureRates(CaptureRates {
                screen_hz,
                capture_hz,
            }) => {
                self.screen_refresh_hz = screen_hz;
                self.capture_rate_hz = capture_hz;
            }
        }
    }

    fn finish(&mut self, result: Result<Report>) {
        self.phase = Phase::Finished;
        self.running = false;
        self.cancel = None;
        match result {
            Ok(report) => {
                self.error = report.error.as_ref().map(|error| format!("{error:#}"));
                let metrics = RunMetrics {
                    median_ms: report.summary.median_ms,
                    p95_ms: report.summary.p95_ms,
                    mean_ms: report.summary.mean_ms,
                    valid: report.summary.valid,
                    failed: report.summary.failed,
                };
                self.report = Some(report);
                self.add_history_record(metrics);
            }
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                self.add_history_record(self.metrics_from_latencies());
            }
        }
    }

    fn metrics_from_latencies(&self) -> RunMetrics {
        let mut values = self
            .latencies
            .iter()
            .map(|ns| *ns as f64 / 1_000_000.0)
            .collect::<Vec<_>>();
        values.sort_by(f64::total_cmp);
        let valid = values.len();
        let median_ms = (valid != 0).then(|| {
            if valid % 2 == 0 {
                (values[valid / 2 - 1] + values[valid / 2]) / 2.0
            } else {
                values[valid / 2]
            }
        });
        RunMetrics {
            median_ms,
            p95_ms: (valid != 0).then(|| values[(valid * 95).div_ceil(100) - 1]),
            mean_ms: (valid != 0).then(|| values.iter().sum::<f64>() / valid as f64),
            valid,
            failed: 0,
        }
    }

    fn add_history_record(&mut self, metrics: RunMetrics) {
        if self.latencies.is_empty() && metrics.valid == 0 && metrics.failed == 0 {
            return;
        }
        let program_name = if self.program_name.trim().is_empty() {
            "Unknown application".to_owned()
        } else {
            self.program_name.trim().to_owned()
        };
        self.history.push(RunRecord {
            program_name,
            latencies: self.latencies.clone(),
            metrics,
            screen_refresh_hz: self.screen_refresh_hz,
            capture_rate_hz: self.capture_rate_hz,
        });
        self.selected_run = Some(self.history.len() - 1);
    }

    fn choose_path(&mut self, ui: &mut Ui<'_>) {
        if self.running || self.choosing_path {
            return;
        }
        let name = self
            .path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or("typometer.csv");
        ui.show_file_dialog(
            "results",
            FileDialog::save_file()
                .title("Save measurement results")
                .file_name(name)
                .filter("CSV", &["csv"]),
        );
        self.choosing_path = true;
    }

    fn read_file_dialog(&mut self, ui: &Ui<'_>) {
        if !self.choosing_path {
            return;
        }
        if let Some(outcome) = ui.file_dialog_outcome("results") {
            match outcome {
                FileDialogOutcome::Chosen(paths) => {
                    if let Some(path) = paths.first() {
                        self.path = Some(path.with_extension("csv"));
                    }
                }
                FileDialogOutcome::Unavailable => {
                    self.error = Some("The system file picker is unavailable.".into());
                }
                FileDialogOutcome::Cancelled => {}
                _ => {}
            }
            self.choosing_path = false;
        }
    }

    fn preference(
        ui: &mut Ui<'_>,
        label: &str,
        values: &[(u64, &str)],
        selected: u64,
        disabled: bool,
    ) -> Option<u64> {
        ui.column().gap(6).children(|ui| {
            ui.text(label).muted().text_sm();
            let mut changed = None;
            ui.row().gap(5).children(|ui| {
                for &(value, text) in values {
                    let button = ui.button(text).small().disabled(disabled);
                    let button = if selected == value {
                        button.primary()
                    } else {
                        button.outline()
                    };
                    if button.clicked() {
                        changed = Some(value);
                    }
                }
            });
            changed
        })
    }

    fn summary_card(&self, ui: &mut Ui<'_>, label: &str, value: Option<f64>) {
        ui.card().w_fill().children(|ui| {
            ui.text(label).muted().text_sm();
            ui.heading(
                value
                    .map(|ms| format!("{ms:.2} ms"))
                    .unwrap_or_else(|| "—".to_owned()),
            );
        });
    }

    fn latency_chart(&self, ui: &mut Ui<'_>) {
        const LEFT: f32 = 46.0;
        const RIGHT: f32 = 14.0;
        const TOP: f32 = 12.0;
        const BOTTOM: f32 = 26.0;

        let selected = (!self.running)
            .then(|| self.selected_run.and_then(|index| self.history.get(index)))
            .flatten();
        let source_latencies =
            selected.map_or(self.latencies.as_slice(), |run| run.latencies.as_slice());
        let screen_refresh_hz =
            selected.map_or(self.screen_refresh_hz, |run| run.screen_refresh_hz);
        let capture_rate_hz = selected.map_or(self.capture_rate_hz, |run| run.capture_rate_hz);
        let scale = ui.scale_factor().max(0.5);
        let available_width = ui.available_width().max(1.0);
        let plot_viewport = (available_width - LEFT - RIGHT).max(1.0);
        let plot_width_px = (plot_viewport * scale).round() as usize;
        let layout = responsive_bar_layout(plot_width_px);
        let capacity = layout.map_or(0, |layout| layout.capacity);
        let content_slots = source_latencies.len().max(capacity);
        let canvas_width = layout.map_or(available_width, |layout| {
            (content_slots * layout.slot_px) as f32 / scale + RIGHT
        });
        let millis = source_latencies
            .iter()
            .map(|ns| *ns as f64 / 1_000_000.0)
            .collect::<Vec<_>>();
        let mut sorted = millis.clone();
        sorted.sort_by(f64::total_cmp);
        let median = sorted
            .get(sorted.len().saturating_sub(1) / 2)
            .copied()
            .unwrap_or(0.0);
        let p95 = sorted
            .get(((sorted.len() as f64 * 0.95).ceil() as usize).saturating_sub(1))
            .copied()
            .unwrap_or(0.0);
        let has_samples = !millis.is_empty();
        let maximum = millis.iter().copied().fold(0.0_f64, f64::max);
        let screen_frame_ms = screen_refresh_hz.map(|rate| 1000.0 / rate);
        let capture_frame_ms = capture_rate_hz.map(|rate| 1000.0 / rate);
        let maximum = [
            maximum,
            screen_frame_ms.unwrap_or(0.0),
            capture_frame_ms.unwrap_or(0.0),
        ]
        .into_iter()
        .fold(0.0_f64, f64::max);
        let raw_step = (maximum.max(0.1) * 1.12) / 4.0;
        let magnitude = 10_f64.powf(raw_step.log10().floor());
        let scaled = raw_step / magnitude;
        let step = if scaled <= 1.0 {
            1.0
        } else if scaled <= 2.0 {
            2.0
        } else if scaled <= 5.0 {
            5.0
        } else {
            10.0
        } * magnitude;
        let axis_max = step * 4.0;

        let (hovered, visible_start, visible_end) =
            ui.row().w_fill().items_start().children(|ui| {
                ui.canvas(Sizing::Fixed(LEFT), 184).paint(|p| {
                    let (_, height) = p.size();
                    let plot_height = (height - TOP - BOTTOM).max(1.0);
                    let bottom = TOP + plot_height;
                    let theme = *p.theme();
                    let text = theme.muted_foreground;
                    let axis = theme.border_strong;
                    let font = Font::ui(10.0);
                    for tick in 0..=4 {
                        let value = step * tick as f64;
                        let y = bottom - plot_height * tick as f32 / 4.0;
                        let label = if axis_max >= 10.0 {
                            format!("{value:.0}")
                        } else if axis_max >= 1.0 {
                            format!("{value:.1}")
                        } else {
                            format!("{value:.2}")
                        };
                        let label_width = p.measure(font, &label);
                        p.text(font, (LEFT - label_width - 7.0, y - 6.0), label, text);
                    }
                    p.line((LEFT - 1.0, TOP), (LEFT - 1.0, bottom), 1.0, axis);
                    p.text(font, (4.0, 0.0), "ms", text);
                });

                let (response, scroll_area) = ui
                    .scroll()
                    .flex_row()
                    .w_fill()
                    .h(184)
                    .scrollbar(Scrollbar::Scroll)
                    .stick_to_end()
                    .children_with_response(|ui| {
                        ui.canvas(Sizing::Fixed(canvas_width), 184)
                            .track_pointer()
                            .aria_label("Latency by sample, in milliseconds")
                            .paint(|p| {
                                let (width, height) = p.size();
                                let plot_width =
                                    layout.map_or((width - RIGHT).max(1.0), |layout| {
                                        (layout.capacity.max(millis.len()) * layout.slot_px) as f32
                                            / scale
                                    });
                                let plot_height = (height - TOP - BOTTOM).max(1.0);
                                let bottom = TOP + plot_height;
                                let theme = *p.theme();
                                let grid = theme.border.alpha(0.75);
                                let text = theme.muted_foreground;
                                let axis = theme.border_strong;
                                let font = Font::ui(10.0);

                                for tick in 0..=4 {
                                    let y = bottom - plot_height * tick as f32 / 4.0;
                                    p.line((0.0, y), (plot_width, y), 1.0, grid);
                                }
                                p.line((0.0, bottom), (plot_width, bottom), 1.0, axis);

                                if millis.is_empty() {
                                    p.text(
                                        Font::ui(13.0),
                                        (10.0, TOP + plot_height * 0.45),
                                        if source_latencies.is_empty() {
                                            "Successful samples will appear here."
                                        } else {
                                            "Widen the window to show samples."
                                        },
                                        text,
                                    );
                                    return;
                                }

                                let layout = layout.expect("samples require a bar layout");
                                let slot = layout.slot_px as f32 / scale;
                                let series_left = layout.side_padding_px as f32 / scale;
                                let bar_width = layout.bar_px as f32 / scale;
                                let leading_gap = layout.gap_px / 2;
                                for (index, value) in millis.iter().enumerate() {
                                    let bar_height =
                                        (value.min(axis_max) / axis_max) as f32 * plot_height;
                                    let x = series_left
                                        + slot * index as f32
                                        + leading_gap as f32 / scale;
                                    p.rect(
                                        Rect::new(
                                            x,
                                            bottom - bar_height,
                                            bar_width,
                                            bar_height.max(1.5),
                                        ),
                                        theme.accent,
                                    );
                                }

                                for (value, color) in [(median, theme.warning), (p95, theme.danger)]
                                {
                                    if value <= axis_max {
                                        let y = bottom - (value / axis_max) as f32 * plot_height;
                                        let mut x = 0.0;
                                        while x < plot_width {
                                            let end = (x + 5.0).min(plot_width);
                                            p.line((x, y), (end, y), 1.5, color);
                                            x += 9.0;
                                        }
                                    }
                                }

                                for (value, color, dash, gap) in [
                                    (screen_frame_ms, theme.accent, 10.0, 5.0),
                                    (capture_frame_ms, theme.success, 2.0, 4.0),
                                ] {
                                    if let Some(value) =
                                        value.filter(|value| *value > 0.0 && *value <= axis_max)
                                    {
                                        let y = bottom - (value / axis_max) as f32 * plot_height;
                                        let mut x = 0.0;
                                        while x < plot_width {
                                            let end = (x + dash).min(plot_width);
                                            p.line((x, y), (end, y), 2.0, color);
                                            x += dash + gap;
                                        }
                                    }
                                }

                                let mut marks = vec![0];
                                for index in
                                    (layout.capacity..millis.len()).step_by(layout.capacity.max(1))
                                {
                                    marks.push(index);
                                }
                                if millis.len() > 1
                                    && marks.last().copied() != Some(millis.len() - 1)
                                {
                                    marks.push(millis.len() - 1);
                                }
                                let mut previous = None;
                                for index in marks {
                                    if previous == Some(index) {
                                        continue;
                                    }
                                    previous = Some(index);
                                    let label = (index + 1).to_string();
                                    let label_width = p.measure(font, &label);
                                    let x = series_left
                                        + slot * index as f32
                                        + (slot - label_width) * 0.5;
                                    p.text(font, (x.max(series_left), bottom + 8.0), label, text);
                                }
                            })
                    });

                let hovered = if response.hovered() && !millis.is_empty() {
                    ui.pointer().and_then(|(x, _)| {
                        let layout = layout?;
                        let local_x_px = (x - response.rect().x) * scale;
                        if local_x_px < layout.side_padding_px as f32
                            || local_x_px >= (millis.len() * layout.slot_px) as f32
                        {
                            return None;
                        }
                        let index = (local_x_px / layout.slot_px as f32) as usize;
                        (index < millis.len()).then(|| (index + 1, millis[index]))
                    })
                } else {
                    None
                };
                let scroll_metrics = ui.scroll_metrics_x(&scroll_area);
                let scroll_offset_px = ui.scroll_offset_x(&scroll_area) * scale;
                let viewport_width_px = scroll_metrics
                    .map_or(plot_viewport * scale, |metrics| metrics.viewport * scale);
                let visible_start = layout
                    .map_or(0, |layout| {
                        (scroll_offset_px / layout.slot_px as f32).floor() as usize
                    })
                    .min(millis.len());
                let visible_end = layout
                    .map_or(millis.len(), |layout| {
                        ((scroll_offset_px + viewport_width_px) / layout.slot_px as f32).ceil()
                            as usize
                    })
                    .min(millis.len());
                (hovered, visible_start, visible_end)
            });

        let (median_color, p95_color, screen_color, capture_color) = (
            ui.theme().warning,
            ui.theme().danger,
            ui.theme().accent,
            ui.theme().success,
        );
        ui.row().w_fill().items_center().gap(14).children(|ui| {
            if has_samples {
                ui.text(format!("Median {median:.2} ms"))
                    .text_sm()
                    .text_color(median_color);
                ui.text(format!("P95 {p95:.2} ms"))
                    .text_sm()
                    .text_color(p95_color);
            } else {
                ui.text("Median —").muted().text_sm();
                ui.text("P95 —").muted().text_sm();
            }
            ui.spacer();
            let status = hovered.map_or_else(
                || {
                    if has_samples {
                        let first = visible_start.min(source_latencies.len() - 1) + 1;
                        let last = visible_end.max(first).min(source_latencies.len());
                        format!("Samples {}–{} / {}", first, last, source_latencies.len())
                    } else {
                        "Waiting for samples".to_owned()
                    }
                },
                |(sample, value)| format!("Sample {sample} · {value:.2} ms"),
            );
            ui.text(status).muted().text_sm();
        });
        ui.row().w_fill().items_center().gap(14).children(|ui| {
            let screen = screen_refresh_hz.map_or_else(
                || "Screen refresh —".to_owned(),
                |rate| format!("Screen {rate:.1} Hz · {:.2} ms", 1000.0 / rate),
            );
            let capture = capture_rate_hz.map_or_else(
                || "Capture —".to_owned(),
                |rate| format!("Capture {rate:.1} fps · {:.2} ms", 1000.0 / rate),
            );
            ui.text(screen).text_sm().text_color(screen_color);
            ui.text(capture).text_sm().text_color(capture_color);
        });
    }
}

impl App for Dashboard {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.focused.store(ui.window_focused(), Ordering::Release);
        self.read_file_dialog(ui);

        ui.column().fill().p(22).gap(12).children(|ui| {
            ui.card().w_fill().children(|ui| {
                ui.row().w_fill().items_center().gap(10).children(|ui| {
                    ui.column().gap(4).children(|ui| {
                        ui.heading(self.phase.label());
                        if let Some(seconds) = self.phase.countdown() {
                            ui.text(format!("Switch to the editor · {seconds}s")).muted();
                        } else if self.running {
                            ui.text(format!("{} / {} samples", self.latencies.len(), self.count))
                                .muted();
                        } else {
                            let selected_metrics = self
                                .selected_run
                                .and_then(|index| self.history.get(index))
                                .map(|run| run.metrics);
                            let message = selected_metrics.map_or_else(
                                || format!("{} samples planned", self.count),
                                |metrics| {
                                    format!("{} valid · {} failed", metrics.valid, metrics.failed)
                                },
                            );
                            ui.text(message).muted();
                        }
                    });
                    ui.spacer();
                    if self.running {
                        let can_cancel = self.cancel.is_some();
                        let label = if can_cancel { "Cancel" } else { "Stopping…" };
                        if ui.button(label).danger().disabled(!can_cancel).clicked() {
                            self.stop();
                        }
                    } else if ui.button("Start measurement").primary().clicked() {
                        self.start(ui);
                    }
                });
            });

            ui.scroll()
                .w_fill()
                .h_fill()
                .scrollbar(Scrollbar::Scroll)
                .children(|ui| {
            ui.row().w_fill().gap(16).children(|ui| {
                ui.card().w(272).h_fill().children(|ui| {
                    ui.heading("Measurement");
                    ui.text("Program name").muted().text_sm();
                    let name_changed = ui
                        .text_input(&mut self.program_name)
                        .placeholder("Auto-detect or enter a name")
                        .disabled(self.running)
                        .response()
                        .changed();
                    if name_changed {
                        self.custom_program_name = !self.program_name.trim().is_empty();
                    }
                    if cfg!(windows) {
                        if ui
                            .button("Auto-detect")
                            .small()
                            .disabled(self.running)
                            .clicked()
                        {
                            self.program_name.clear();
                            self.custom_program_name = false;
                        }
                    } else {
                        ui.text("Enter the application name manually on Linux.")
                            .muted()
                            .text_sm();
                    }
                    if let Some(value) = Self::preference(
                        ui,
                        "Samples",
                        &[(25, "25"), (50, "50"), (100, "100"), (200, "200")],
                        self.count,
                        self.running,
                    ) && !self.running
                    {
                        self.count = value;
                    }
                    if let Some(value) = Self::preference(
                        ui,
                        "Pause after detection",
                        &[(0, "0 ms"), (20, "20 ms"), (50, "50 ms"), (100, "100 ms")],
                        self.interval,
                        self.running,
                    ) && !self.running
                    {
                        self.interval = value;
                    }
                    ui.separator();
                    ui.text("Results file").muted().text_sm();
                    ui.text(
                        self.path
                            .as_ref()
                            .map_or_else(|| "No file selected".to_owned(), |p| p.display().to_string()),
                    )
                    .truncate();
                    ui.row().gap(6).children(|ui| {
                        if ui
                            .button("Choose location")
                            .small()
                            .disabled(self.running || self.choosing_path)
                            .clicked()
                        {
                            self.choose_path(ui);
                        }
                        if self.path.is_some()
                            && ui
                                .button("Clear")
                                .small()
                                .disabled(self.running || self.choosing_path)
                                .clicked()
                        {
                            self.path = None;
                        }
                    });
                    ui.spacer();
                    ui.text("Use a disposable document. Place the caret at the end of a test line before starting.")
                        .muted()
                        .text_sm();
                });

                ui.column().w_fill().gap(14).children(|ui| {
                    ui.row().w_fill().gap(10).children(|ui| {
                        let selected_metrics = (!self.running)
                            .then(|| self.selected_run.and_then(|index| self.history.get(index)))
                            .flatten()
                            .map(|run| run.metrics);
                        let report_metrics = self.report.as_ref().map(|report| RunMetrics {
                            median_ms: report.summary.median_ms,
                            p95_ms: report.summary.p95_ms,
                            mean_ms: report.summary.mean_ms,
                            valid: report.summary.valid,
                            failed: report.summary.failed,
                        });
                        let metrics = selected_metrics.or(report_metrics);
                        self.summary_card(ui, "Median", metrics.and_then(|m| m.median_ms));
                        self.summary_card(ui, "P95", metrics.and_then(|m| m.p95_ms));
                        self.summary_card(ui, "Mean", metrics.and_then(|m| m.mean_ms));
                    });

                    ui.card().w_fill().children(|ui| {
                        ui.heading("Latency by sample");
                        self.latency_chart(ui);
                        ui.text("Time from key submission to first captured period.")
                            .muted()
                            .text_sm();
                    });

                    ui.card().w_fill().children(|ui| {
                        ui.heading("Recent measurements");
                        if self.history.is_empty() {
                            ui.text("Completed tests will appear here.").muted();
                        } else {
                            let columns = [
                                TableColumn::new("Program"),
                                TableColumn::new("Median").w(86),
                                TableColumn::new("P95").w(86),
                                TableColumn::new("Samples").w(86),
                            ];
                            let history = &self.history;
                            ui.table(&columns, history.len())
                                .h(148)
                                .snap_end()
                                .selected(&mut self.selected_run)
                                .show(|row, index| {
                                    let run = &history[index];
                                    row.text(&run.program_name);
                                    row.text(format_ms(run.metrics.median_ms));
                                    row.text(format_ms(run.metrics.p95_ms));
                                    row.text(format!(
                                        "{} / {}",
                                        run.metrics.valid,
                                        run.metrics.valid + run.metrics.failed
                                    ));
                                });
                        }
                    });

                    if let Some(error) = &self.error {
                        ui.card().w_fill().children(|ui| {
                            let danger = ui.theme().danger;
                            ui.text(error).text_color(danger);
                        });
                    }
                    if let Some(path) = self.report.as_ref().and_then(|r| r.csv.as_ref()) {
                        ui.card().w_fill().children(|ui| {
                            ui.text(format!("Saved {} and matching JSON", path.display()));
                        });
                    }
                });
            });
            });
        });
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        if self.running {
            self.close_after_stop = true;
            self.stop();
            false
        } else {
            true
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        let events = self
            .events
            .as_ref()
            .map(|receiver| receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for progress in events {
            self.apply_progress(progress);
        }
        let result = self
            .finished
            .as_ref()
            .and_then(|receiver| match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!(
                    "measurement worker exited without a result"
                ))),
            });
        let finished = result.is_some();
        if let Some(result) = result {
            self.finish(result);
        }
        if finished {
            self.events = None;
            self.finished = None;
            if self.close_after_stop {
                app.close_window(Window::MAIN);
            }
        }
        if app.windows().is_empty() {
            app.quit();
        }
    }
}

#[cfg(test)]
mod chart_tests {
    use super::responsive_bar_layout;

    #[test]
    fn responsive_bars_keep_identical_integer_widths_and_gaps() {
        assert!(responsive_bar_layout(2).is_none());
        let narrow = responsive_bar_layout(150).unwrap();
        assert_eq!(narrow.capacity, 50);
        assert_eq!(narrow.slot_px, 3);

        for width in 3..=2048 {
            let layout = responsive_bar_layout(width).unwrap();
            assert!(layout.slot_px >= 3);
            assert!(layout.bar_px > 0);
            assert!(layout.gap_px > 0);
            assert_eq!(layout.bar_px + layout.gap_px, layout.slot_px);
            assert!(layout.side_padding_px * 2 + layout.capacity * layout.slot_px <= width);
            assert!(width - (layout.side_padding_px * 2 + layout.capacity * layout.slot_px) <= 1);
        }
    }
}

pub fn open() -> Result<()> {
    #[cfg(target_os = "linux")]
    anyhow::ensure!(
        std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some(),
        "start the GUI from a graphical desktop session"
    );
    platform::initialize()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start the measurement runtime")?;
    let (worker, requests) = mpsc::channel::<MeasurementCommand>();
    let measurement_thread = std::thread::Builder::new()
        .name("typometer-measurement".into())
        .spawn(move || {
            for request in requests {
                let MeasurementCommand {
                    settings,
                    path,
                    interaction,
                    cancelled,
                    finished,
                    wake,
                } = request;
                let result = runtime.block_on(session::run(
                    None,
                    &settings,
                    path.as_deref(),
                    &interaction,
                    Some(cancelled),
                ));
                let _ = finished.send(result);
                wake.wake();
            }
        })
        .context("start the measurement worker")?;
    let app_result = cpui::run(
        Options::new("Typometer").size(1050, 700).min_size(820, 480),
        Dashboard::new(worker),
    )
    .context("open the Typometer desktop interface");
    measurement_thread
        .join()
        .map_err(|_| anyhow::anyhow!("measurement worker panicked"))?;
    app_result
}
