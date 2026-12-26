use crate::{
    benchmark::Settings,
    capture::CaptureRates,
    diagnostics::Bundle,
    interaction::{Interaction, Progress},
    platform,
    results::Summary,
    session::{self, Report},
};
use anyhow::{Context as _, Result};
use cpui::{
    App, AppControl, FileDialog, FileDialogOutcome, Font, Options, Rect, Scrollbar, Sizing,
    TableColumn, Ui, Window,
};
use std::{
    ops::Range,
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
    events: mpsc::Sender<MeasurementEvent>,
    wake: cpui::Waker,
}

pub(crate) enum MeasurementEvent {
    Progress(Progress),
    Finished(Report),
}

#[derive(Clone, Copy)]
struct ResponsiveBarLayout {
    capacity: usize,
    slot_px: usize,
    bar_px: usize,
    gap_px: usize,
    side_padding_px: usize,
}

impl ResponsiveBarLayout {
    fn content_width_px(self, slots: usize) -> usize {
        slots * self.slot_px + 2 * self.side_padding_px
    }

    fn slot_at(self, x_px: f32) -> f32 {
        (x_px - self.side_padding_px as f32) / self.slot_px as f32
    }

    fn hovered_sample(self, x_px: f32, samples: usize) -> Option<usize> {
        let slot = self.slot_at(x_px);
        (slot >= 0.0 && slot < samples as f32).then_some(slot as usize)
    }

    fn visible_samples(self, left_px: f32, right_px: f32, samples: usize) -> Range<usize> {
        let start = (self.slot_at(left_px).floor() as usize).min(samples);
        let end = (self.slot_at(right_px).ceil() as usize).min(samples);
        start..end
    }
}

struct RunRecord {
    program_name: String,
    latencies: Vec<u64>,
    summary: Summary,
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
    auto_cleanup: bool,
    path: Option<PathBuf>,
    choosing_path: bool,
    choosing_diagnostic_path: bool,
    running: bool,
    close_after_stop: bool,
    cancel: Option<oneshot::Sender<()>>,
    events: Option<Receiver<MeasurementEvent>>,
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
    diagnostics: Option<(Arc<Bundle>, String)>,
    diagnostic_export: Option<Receiver<Result<PathBuf>>>,
    diagnostic_status: Option<Result<PathBuf, String>>,
}

impl Dashboard {
    fn new(worker: mpsc::Sender<MeasurementCommand>) -> Self {
        Self {
            worker,
            phase: Phase::Ready,
            count: 100,
            interval: 20,
            auto_cleanup: true,
            path: None,
            choosing_path: false,
            choosing_diagnostic_path: false,
            running: false,
            close_after_stop: false,
            cancel: None,
            events: None,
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
            diagnostics: None,
            diagnostic_export: None,
            diagnostic_status: None,
        }
    }
    fn start(&mut self, ui: &Ui<'_>) {
        if self.running
            || self.choosing_path
            || self.choosing_diagnostic_path
            || self.diagnostic_export.is_some()
        {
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
        self.diagnostics = None;
        self.diagnostic_status = None;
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
            auto_cleanup: self.auto_cleanup,
        };
        let path = self.path.clone();
        let focused = self.focused.clone();
        let (events, receiver) = mpsc::channel();
        let wake = ui.waker();
        let interaction = Interaction::Graphical {
            events: events.clone(),
            focused,
            wake: wake.clone(),
            screenshots: Default::default(),
        };
        let (cancel, cancelled) = oneshot::channel();
        let request = MeasurementCommand {
            settings,
            path,
            interaction,
            cancelled,
            events,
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

    fn consume_events(&mut self) -> Option<Result<Report>> {
        loop {
            match self.events.as_ref()?.try_recv() {
                Ok(MeasurementEvent::Progress(progress)) => self.apply_progress(progress),
                Ok(MeasurementEvent::Finished(report)) => return Some(Ok(report)),
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Some(Err(anyhow::anyhow!(
                        "measurement worker exited without a result"
                    )));
                }
            }
        }
    }

    fn finish(&mut self, result: Result<Report>) {
        self.phase = Phase::Finished;
        self.running = false;
        self.cancel = None;
        match result {
            Ok(mut report) => {
                self.error = report.error.as_ref().map(|error| format!("{error:#}"));
                self.diagnostics = report
                    .diagnostics
                    .take()
                    .map(|bundle| (Arc::from(bundle), self.program_name.trim().to_owned()));
                let summary = report.summary;
                self.report = Some(report);
                self.add_history_record(summary);
            }
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                self.add_history_record(Summary::from_latencies(self.latencies.clone(), 0));
            }
        }
    }

    fn add_history_record(&mut self, summary: Summary) {
        if summary.valid == 0 && summary.failed == 0 {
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
            summary,
            screen_refresh_hz: self.screen_refresh_hz,
            capture_rate_hz: self.capture_rate_hz,
        });
        self.selected_run = Some(self.history.len() - 1);
    }

    fn choose_path(&mut self, ui: &mut Ui<'_>) {
        if self.running || self.choosing_path || self.choosing_diagnostic_path {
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

    fn choose_diagnostic_path(&mut self, ui: &mut Ui<'_>) {
        ui.show_file_dialog(
            "diagnostics",
            FileDialog::save_file()
                .title("Save diagnostics")
                .file_name("typometer-diagnostics.zip")
                .filter("ZIP archive", &["zip"]),
        );
        self.choosing_diagnostic_path = true;
    }

    fn read_diagnostic_dialog(&mut self, ui: &Ui<'_>) {
        if !self.choosing_diagnostic_path {
            return;
        }
        let Some(outcome) = ui.file_dialog_outcome("diagnostics") else {
            return;
        };
        self.choosing_diagnostic_path = false;
        match outcome {
            FileDialogOutcome::Chosen(paths) => {
                let (Some(path), Some((bundle, program))) = (paths.first(), &self.diagnostics)
                else {
                    return;
                };
                let path = path.with_extension("zip");
                let bundle = bundle.clone();
                let program = program.clone();
                let wake = ui.waker();
                let (sender, receiver) = mpsc::channel();
                self.diagnostic_status = None;
                match std::thread::Builder::new()
                    .name("typometer-diagnostics".into())
                    .spawn(move || {
                        let result = bundle.write(&path, &program).map(|()| path);
                        let _ = sender.send(result);
                        wake.wake();
                    }) {
                    Ok(_) => self.diagnostic_export = Some(receiver),
                    Err(error) => {
                        self.diagnostic_status =
                            Some(Err(format!("Could not start diagnostic export: {error}")))
                    }
                }
            }
            FileDialogOutcome::Unavailable => {
                self.diagnostic_status = Some(Err("The system file picker is unavailable.".into()));
            }
            _ => {}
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

    fn measurement_status(&mut self, ui: &mut Ui<'_>) {
        ui.card().children(|ui| {
            ui.column().gap(4).children(|ui| {
                ui.heading(self.phase.label()).w_fill();
                let message = if let Some(seconds) = self.phase.countdown() {
                    format!("{seconds} s remaining")
                } else if self.running {
                    format!("{} / {} samples", self.latencies.len(), self.count)
                } else {
                    self.selected_run
                        .and_then(|index| self.history.get(index))
                        .map_or_else(
                            || format!("{} samples planned", self.count),
                            |run| {
                                format!(
                                    "{} valid · {} failed",
                                    run.summary.valid, run.summary.failed
                                )
                            },
                        )
                };
                ui.text(message).muted();
            });
            if self.running {
                let can_cancel = self.cancel.is_some();
                let label = if can_cancel { "Cancel" } else { "Stopping…" };
                if ui
                    .button(label)
                    .w_fill()
                    .danger()
                    .disabled(!can_cancel)
                    .clicked()
                {
                    self.stop();
                }
            } else if ui
                .button("Start measurement")
                .w_fill()
                .primary()
                .disabled(
                    self.choosing_path
                        || self.choosing_diagnostic_path
                        || self.diagnostic_export.is_some(),
                )
                .clicked()
            {
                self.start(ui);
            }
        });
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
            layout.content_width_px(content_slots) as f32 / scale + RIGHT
        });
        let millis = source_latencies
            .iter()
            .map(|ns| *ns as f64 / 1_000_000.0)
            .collect::<Vec<_>>();
        let summary = selected.map_or_else(
            || Summary::from_latencies(source_latencies.to_vec(), 0),
            |run| run.summary,
        );
        let median = summary.median_ms;
        let p95 = summary.p95_ms;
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
                                let plot_width = layout
                                    .map_or((width - RIGHT).max(1.0), |layout| {
                                        layout.content_width_px(content_slots) as f32 / scale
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

                                let Some(layout) = layout.filter(|_| has_samples) else {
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
                                };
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
                                    if let Some(value) = value.filter(|value| *value <= axis_max) {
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
                        layout
                            .hovered_sample(local_x_px, millis.len())
                            .map(|index| (index + 1, millis[index]))
                    })
                } else {
                    None
                };
                let scroll_metrics = ui.scroll_metrics_x(&scroll_area);
                let scroll_offset_px = ui.scroll_offset_x(&scroll_area) * scale;
                let viewport_width_px = scroll_metrics
                    .map_or(plot_viewport * scale, |metrics| metrics.viewport * scale);
                let visible = layout.map_or(0..0, |layout| {
                    layout.visible_samples(
                        scroll_offset_px,
                        scroll_offset_px + viewport_width_px,
                        millis.len(),
                    )
                });
                (hovered, visible.start, visible.end)
            });

        let (median_color, p95_color, screen_color, capture_color) = (
            ui.theme().warning,
            ui.theme().danger,
            ui.theme().accent,
            ui.theme().success,
        );
        ui.row().w_fill().items_center().gap(14).children(|ui| {
            ui.text(format!("Median {}", format_ms(median)))
                .text_sm()
                .text_color(median_color);
            ui.text(format!("P95 {}", format_ms(p95)))
                .text_sm()
                .text_color(p95_color);
            ui.spacer();
            let status = hovered.map_or_else(
                || {
                    if visible_start < visible_end {
                        format!(
                            "Samples {}–{} / {}",
                            visible_start + 1,
                            visible_end,
                            source_latencies.len()
                        )
                    } else if has_samples {
                        format!("{} samples", source_latencies.len())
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
        self.read_diagnostic_dialog(ui);

        ui.row().fill().p(22).gap(16).items_start().children(|ui| {
            ui.column().w(272).h_fill().gap(14).children(|ui| {
                self.measurement_status(ui);
                ui.scroll().w_fill().h_fill().gap(14).scrollbar(Scrollbar::Scroll).children(|ui| {
                    ui.card().w_fill().children(|ui| {
                        ui.heading("Measurement");
                        ui.text("Program name").muted().text_sm();
                        let can_detect_name = platform::can_detect_program_name();
                        let placeholder = if can_detect_name {
                            "Auto-detect or enter a name"
                        } else {
                            "Enter an application name"
                        };
                        let name_changed = ui
                            .text_input(&mut self.program_name)
                            .placeholder(placeholder)
                            .disabled(self.running)
                            .response()
                            .changed();
                        if name_changed {
                            self.custom_program_name = !self.program_name.trim().is_empty();
                        }
                        if can_detect_name
                            && ui
                                .button("Auto-detect")
                                .small()
                                .disabled(self.running)
                                .clicked()
                        {
                            self.program_name.clear();
                            self.custom_program_name = false;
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
                        ui.checkbox(&mut self.auto_cleanup, "Automatically remove test periods")
                            .disabled(self.running);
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
                    });

                    if let Some(error) = &self.error {
                        let save = ui.card().w_fill().children(|ui| {
                            let danger = ui.theme().danger;
                            ui.text(error).w_fill().selectable().text_sm().text_color(danger);
                            if self.diagnostics.is_some() {
                                let exporting = self.diagnostic_export.is_some();
                                let label = if exporting { "Saving diagnostics…" } else { "Save diagnostics…" };
                                return ui.button(label).outline()
                                    .disabled(self.choosing_path || self.choosing_diagnostic_path || exporting)
                                    .clicked();
                            }
                            false
                        });
                        if save {
                            ui.open_dialog("diagnostic-privacy");
                        }
                        if let Some((bundle, _)) = &self.diagnostics {
                            let screenshots = &bundle.screenshots;
                            let warning = if screenshots.baseline.is_some()
                                || screenshots.calibrated.is_some()
                                || !screenshots.last_frames.is_empty()
                            {
                                "Screenshots in this ZIP may show private content from the selected display. The ZIP also includes the app name, system details and error messages. Review it before sharing."
                            } else {
                                "This ZIP includes the app name, system details and error messages that may reveal private information. Review it before sharing."
                            };
                            if ui
                                .alert_dialog("diagnostic-privacy", "Save diagnostic ZIP?")
                                .description(warning)
                                .confirm("Choose location…")
                                .confirmed()
                            {
                                self.choose_diagnostic_path(ui);
                            }
                        }
                    }
                    if let Some(status) = &self.diagnostic_status {
                        ui.card().w_fill().children(|ui| {
                            match status {
                                Ok(path) => { ui.text(format!("Saved diagnostics to {}", path.display())).w_fill().selectable().text_sm(); }
                                Err(error) => {
                                    let danger = ui.theme().danger;
                                    ui.text(error).w_fill().selectable().text_sm().text_color(danger);
                                }
                            }
                        });
                    }
                });
            });

            ui.scroll().w_fill().h_fill().gap(14).scrollbar(Scrollbar::Scroll).children(|ui| {
                ui.row().w_fill().gap(10).children(|ui| {
                    let selected_metrics = (!self.running)
                        .then(|| self.selected_run.and_then(|index| self.history.get(index)))
                        .flatten()
                        .map(|run| run.summary);
                    let report_metrics = self.report.as_ref().map(|report| report.summary);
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
                                row.text(format_ms(run.summary.median_ms));
                                row.text(format_ms(run.summary.p95_ms));
                                row.text(format!(
                                    "{} / {}",
                                    run.summary.valid,
                                    run.summary.valid + run.summary.failed
                                ));
                            });
                    }
                });

                if let Some(path) = self.report.as_ref().and_then(|r| r.csv.as_ref()) {
                    ui.card().w_fill().children(|ui| {
                        ui.text(format!("Saved {} and matching JSON", path.display()));
                    });
                }
            });
        });
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        if self.running {
            self.close_after_stop = true;
            self.stop();
            false
        } else if self.diagnostic_export.is_some() {
            self.close_after_stop = true;
            false
        } else {
            true
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        let export =
            self.diagnostic_export
                .as_ref()
                .and_then(|receiver| match receiver.try_recv() {
                    Ok(result) => Some(result.map_err(|error| format!("{error:#}"))),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Some(Err("Diagnostic export stopped before it completed.".into()))
                    }
                });
        if let Some(export) = export {
            self.diagnostic_status = Some(export);
            self.diagnostic_export = None;
            if self.close_after_stop {
                app.close_window(Window::MAIN);
            }
        }
        if let Some(result) = self.consume_events() {
            self.finish(result);
            self.events = None;
            if self.close_after_stop {
                app.close_window(Window::MAIN);
            }
        }
        if app.windows().is_empty() {
            app.quit();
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
                    events,
                    wake,
                } = request;
                let result = runtime.block_on(session::run(
                    None,
                    &settings,
                    path.as_deref(),
                    &interaction,
                    Some(cancelled),
                ));
                let _ = events.send(MeasurementEvent::Finished(result));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chart_coordinates_include_padding_at_both_ends() {
        let layout = responsive_bar_layout(600).unwrap();
        assert_eq!(layout.side_padding_px, 12);
        assert_eq!(layout.slot_px, 9);
        assert_eq!(layout.content_width_px(64), 600);
        assert_eq!(layout.hovered_sample(11.0, 64), None);
        assert_eq!(layout.hovered_sample(16.0, 64), Some(0));
        assert_eq!(layout.hovered_sample(583.0, 64), Some(63));
        assert_eq!(layout.hovered_sample(588.0, 64), None);
        assert_eq!(layout.visible_samples(21.0, 39.0, 64), 1..3);
        assert_eq!(layout.visible_samples(12.0, 12.1, 64), 0..1);
        assert_eq!(layout.visible_samples(587.0, 600.0, 64), 63..64);
    }

    #[test]
    fn history_includes_progress_delivered_with_completion() {
        let (worker, _) = mpsc::channel();
        let mut dashboard = Dashboard::new(worker);
        let (sender, receiver) = mpsc::channel();
        dashboard.events = Some(receiver);
        let latencies = vec![10_000_000, 20_000_000, 30_000_000, 40_000_000];

        for &latency in &latencies[..3] {
            sender
                .send(MeasurementEvent::Progress(Progress::Sample(latency)))
                .unwrap();
        }
        assert!(dashboard.consume_events().is_none());
        sender
            .send(MeasurementEvent::Progress(Progress::Sample(latencies[3])))
            .unwrap();
        sender
            .send(MeasurementEvent::Finished(Report {
                summary: Summary::from_latencies(latencies.clone(), 0),
                csv: None,
                error: None,
                diagnostics: None,
            }))
            .unwrap();

        let result = dashboard.consume_events().unwrap();
        dashboard.finish(result);
        let run = &dashboard.history[0];
        assert_eq!(run.latencies, latencies);
        assert_eq!(run.summary.valid, run.latencies.len());
        assert_eq!(run.summary.median_ms, Some(25.0));
        assert_eq!(run.summary.p95_ms, Some(40.0));
    }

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
