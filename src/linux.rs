use crate::{
    benchmark::Settings,
    interaction::Interaction,
    results::Sample,
    vision::{Frame, Roi},
    wayland, x11,
};
use anyhow::Result;
use std::{ffi::OsStr, sync::Arc, time::Duration};
use tokio::sync::oneshot;

fn use_x11() -> bool {
    let session = std::env::var_os("XDG_SESSION_TYPE");
    if session.as_deref() == Some(OsStr::new("x11")) {
        return true;
    }
    session.as_deref() != Some(OsStr::new("wayland"))
        && std::env::var_os("WAYLAND_DISPLAY").is_none_or(|display| display.is_empty())
        && std::env::var_os("WAYLAND_SOCKET").is_none_or(|socket| socket.is_empty())
        && std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty())
}

pub fn initialize() -> Result<()> {
    Ok(())
}

pub fn desktop() -> Option<String> {
    std::env::var("XDG_CURRENT_DESKTOP").ok()
}

pub fn can_detect_program_name() -> bool {
    use_x11()
}

pub fn capture_metadata() -> (&'static str, &'static str, &'static str) {
    if use_x11() {
        ("x11", "x11-get-image", "monotonic/x11-get-image-reply")
    } else {
        (
            wayland::PLATFORM,
            wayland::CAPTURE_BACKEND,
            wayland::TIME_BASIS,
        )
    }
}

pub async fn measure(
    roi: Option<Roi>,
    settings: &Settings,
    samples: &mut Vec<Sample>,
    backends: &mut crate::session::Backends,
    measured_roi: &mut Option<Roi>,
    interaction: &Interaction,
    cancel: Option<oneshot::Receiver<()>>,
) -> Result<()> {
    if use_x11() {
        x11::measure(
            roi,
            settings,
            samples,
            backends,
            measured_roi,
            interaction,
            cancel,
        )
        .await
    } else {
        wayland::measure(
            roi,
            settings,
            samples,
            backends,
            measured_roi,
            interaction,
            cancel,
        )
        .await
    }
}

pub async fn probe(duration: Option<Duration>, compare: bool) -> Result<Arc<Frame>> {
    if use_x11() {
        anyhow::ensure!(
            !compare,
            "probe --compare is supported on Windows and Wayland"
        );
        x11::probe(duration).await
    } else {
        wayland::probe(duration, compare).await
    }
}
