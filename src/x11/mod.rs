mod capture;
mod input;

use crate::{
    benchmark,
    interaction::{Interaction, Progress},
    results::Sample,
    session::cancelled,
    vision::{Frame, Roi},
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        randr::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _},
    },
    xcb_ffi::XCBConnection,
};

#[derive(Clone, Copy)]
struct Monitor {
    root: xproto::Window,
    region: Roi,
    refresh_hz: Option<f64>,
}

fn connect() -> Result<(XCBConnection, usize)> {
    XCBConnection::connect(None).context("connect to the X11 display")
}

fn root_for_window(
    connection: &XCBConnection,
    window: xproto::Window,
) -> Result<(xproto::Window, Roi)> {
    let geometry = connection
        .get_geometry(window)?
        .reply()
        .context("read X11 window geometry")?;
    let origin = connection
        .translate_coordinates(window, geometry.root, 0, 0)?
        .reply()?;
    let x = i32::from(origin.dst_x);
    let y = i32::from(origin.dst_y);
    let width = (x + i32::from(geometry.width) - x.max(0)).max(0) as usize;
    let height = (y + i32::from(geometry.height) - y.max(0)).max(0) as usize;
    ensure!(
        width > 0 && height > 0,
        "the X11 editor window is outside the display"
    );
    Ok((
        geometry.root,
        Roi {
            x: x.max(0) as usize,
            y: y.max(0) as usize,
            width,
            height,
        },
    ))
}

impl Monitor {
    fn under_pointer(connection: &XCBConnection, screen_index: usize) -> Result<Self> {
        // A display can have multiple independent X screens, each with a distinct root.
        let screens = &connection.setup().roots;
        for screen in screens[screen_index..]
            .iter()
            .chain(&screens[..screen_index])
        {
            let pointer = connection.query_pointer(screen.root)?.reply()?;
            if pointer.same_screen && pointer.root_x >= 0 && pointer.root_y >= 0 {
                let region = Roi {
                    x: pointer.root_x as usize,
                    y: pointer.root_y as usize,
                    width: 1,
                    height: 1,
                };
                return Self::select(connection, screen.root, region);
            }
        }
        anyhow::bail!("could not locate the X11 pointer on a screen")
    }

    fn select(connection: &XCBConnection, root: xproto::Window, target: Roi) -> Result<Self> {
        let geometry = connection.get_geometry(root)?.reply()?;
        let screen = Roi {
            x: 0,
            y: 0,
            width: geometry.width as usize,
            height: geometry.height as usize,
        };
        if let Some(version) = connection.extension_information(randr::X11_EXTENSION_NAME)?
            && version.major_opcode != 0
        {
            let version = connection.randr_query_version(1, 3)?.reply()?;
            if (version.major_version, version.minor_version) >= (1, 2) {
                let (crtcs, modes, timestamp) =
                    if (version.major_version, version.minor_version) >= (1, 3) {
                        let resources = connection
                            .randr_get_screen_resources_current(root)?
                            .reply()?;
                        (resources.crtcs, resources.modes, resources.config_timestamp)
                    } else {
                        let resources = connection.randr_get_screen_resources(root)?.reply()?;
                        (resources.crtcs, resources.modes, resources.config_timestamp)
                    };
                let requests = crtcs
                    .into_iter()
                    .map(|crtc| connection.randr_get_crtc_info(crtc, timestamp))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut best = None;
                for request in requests {
                    let crtc = request.reply()?;
                    if crtc.mode == 0 || crtc.x < 0 || crtc.y < 0 {
                        continue;
                    }
                    let region = Roi {
                        x: crtc.x as usize,
                        y: crtc.y as usize,
                        width: crtc.width as usize,
                        height: crtc.height as usize,
                    };
                    let overlap = overlap(target, region);
                    if overlap > 0
                        && region.fits(screen.width, screen.height)
                        && best.as_ref().is_none_or(|(area, _)| overlap > *area)
                    {
                        let rate = modes
                            .iter()
                            .find(|mode| mode.id == crtc.mode)
                            .and_then(refresh_rate);
                        best = Some((
                            overlap,
                            Self {
                                root,
                                region,
                                refresh_hz: rate,
                            },
                        ));
                    }
                }
                if let Some((_, monitor)) = best {
                    return Ok(monitor);
                }
            }
        }
        ensure!(
            overlap(target, screen) > 0,
            "the X11 target is outside the display"
        );
        Ok(Self {
            root,
            region: screen,
            refresh_hz: None,
        })
    }

    fn capture_region(self, roi: Option<Roi>) -> Result<Roi> {
        let mut region = roi.unwrap_or(Roi {
            x: 0,
            y: 0,
            ..self.region
        });
        ensure!(
            region.width > 0
                && region.height > 0
                && region.fits(self.region.width, self.region.height),
            "ROI is outside the X11 display"
        );
        region.x += self.region.x;
        region.y += self.region.y;
        Ok(region)
    }
}

fn overlap(a: Roi, b: Roi) -> usize {
    let width = (a.x + a.width)
        .min(b.x + b.width)
        .saturating_sub(a.x.max(b.x));
    let height = (a.y + a.height)
        .min(b.y + b.height)
        .saturating_sub(a.y.max(b.y));
    width * height
}

fn refresh_rate(mode: &randr::ModeInfo) -> Option<f64> {
    if mode.dot_clock == 0 || mode.htotal == 0 || mode.vtotal == 0 {
        return None;
    }
    let mut hz = f64::from(mode.dot_clock) / (f64::from(mode.htotal) * f64::from(mode.vtotal));
    if mode.mode_flags.contains(randr::ModeFlag::INTERLACE) {
        hz *= 2.0;
    }
    if mode.mode_flags.contains(randr::ModeFlag::DOUBLE_SCAN) {
        hz /= 2.0;
    }
    Some(hz)
}

pub async fn measure(
    roi: Option<Roi>,
    settings: &benchmark::Settings,
    samples: &mut Vec<Sample>,
    backends: &mut crate::session::Backends,
    measured_roi: &mut Option<Roi>,
    interaction: &Interaction,
    mut cancel: Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result<()> {
    let (connection, _) = connect()?;
    let previous_focus = connection.get_input_focus()?.reply()?.focus;
    let mut active_capture = None;
    let run = async {
        interaction.confirm(settings.countdown).await?;
        let (mut keyboard, name) = input::Input::new(connection, previous_focus)?;
        if let Some(name) = name {
            interaction.publish(Progress::ProgramName(name));
        }
        let monitor = keyboard.monitor();
        let capture = active_capture.insert(capture::start(monitor, roi)?);
        backends.input = Some("x11-xtest");
        eprintln!(
            "Capturing the X11 editor display ({}×{} at {},{}).",
            monitor.region.width, monitor.region.height, monitor.region.x, monitor.region.y
        );
        benchmark::run(
            capture,
            &mut keyboard,
            settings,
            Instant::now(),
            samples,
            measured_roi,
            interaction,
        )
        .await
    };
    let result = tokio::select! {
        biased;
        stopped = cancelled(&mut cancel) => stopped,
        result = run => result,
    };
    if let Some(capture) = &active_capture {
        interaction.finish_capture(capture);
    }
    result
}

pub async fn probe(duration: Option<Duration>) -> Result<Arc<Frame>> {
    let (connection, screen) = connect()?;
    let monitor = Monitor::under_pointer(&connection, screen)?;
    let mut capture = capture::start(monitor, None)?;
    let (_, frame) = capture.frame(None, Duration::from_secs(5)).await?;
    println!(
        "Display origin: {},{} (monitor under the pointer)",
        monitor.region.x, monitor.region.y
    );
    if let Some(hz) = monitor.refresh_hz {
        println!("Display refresh rate: {hz:.2} Hz");
    }
    if let Some(duration) = duration {
        crate::capture::trace(&mut capture, duration, false).await?;
    }
    Ok(frame)
}
