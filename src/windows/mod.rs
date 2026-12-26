use crate::{
    interaction::{Interaction, Progress},
    session::cancelled,
};
mod capture;
mod duplication;
mod input;

use crate::{
    benchmark,
    results::Sample,
    vision::{Frame, Roi},
};
use anyhow::{Context, Result, ensure};
use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HWND, POINT},
    Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, HMONITOR,
        MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow,
    },
    System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    },
    UI::{
        HiDpi::{
            AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetThreadDpiAwarenessContext,
            SetProcessDpiAwarenessContext,
        },
        WindowsAndMessaging::{GetCursorPos, GetForegroundWindow},
    },
};

pub const PLATFORM: &str = "windows";
pub const CAPTURE_BACKEND: &str = "gdi";
pub const TIME_BASIS: &str = "monotonic/gdi-capture-complete";

pub fn can_detect_program_name() -> bool {
    true
}

pub fn capture_metadata() -> (&'static str, &'static str, &'static str) {
    (PLATFORM, CAPTURE_BACKEND, TIME_BASIS)
}

pub fn initialize() -> Result<()> {
    // SAFETY: called before any Windows display coordinates are queried.
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            let error = io::Error::last_os_error();
            let current = GetThreadDpiAwarenessContext();
            ensure!(
                AreDpiAwarenessContextsEqual(current, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE) != 0
                    || AreDpiAwarenessContextsEqual(
                        current,
                        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
                    ) != 0,
                "cannot enable per-monitor DPI awareness: {error}"
            );
        }
    }
    Ok(())
}

pub fn desktop() -> Option<String> {
    std::env::var("SESSIONNAME").ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Monitor {
    handle: usize,
    x: i32,
    y: i32,
    width: usize,
    height: usize,
    screen_refresh_hz: Option<u32>,
}

impl Monitor {
    fn read(monitor: HMONITOR) -> Result<Self> {
        ensure!(!monitor.is_null(), "no active display found");
        let mut info = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: info has the correct ABI size and is writable.
        if unsafe {
            GetMonitorInfoW(
                monitor,
                (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("read display geometry");
        }
        let rect = info.monitorInfo.rcMonitor;
        let width = usize::try_from(i64::from(rect.right) - i64::from(rect.left))?;
        let height = usize::try_from(i64::from(rect.bottom) - i64::from(rect.top))?;
        ensure!(
            (1..=8192).contains(&width) && (1..=8192).contains(&height),
            "Windows capture supports display dimensions from 1 to 8192 pixels"
        );
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let screen_refresh_hz = (unsafe {
            EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode)
        } != 0
            && mode.dmDisplayFrequency > 1)
            .then_some(mode.dmDisplayFrequency);
        Ok(Self {
            handle: monitor as usize,
            x: rect.left,
            y: rect.top,
            width,
            height,
            screen_refresh_hz,
        })
    }

    fn window(window: HWND) -> Result<Self> {
        // SAFETY: the handle is checked by User32. A destroyed window gives
        // no meaningful target and is also checked by the input backend.
        Self::read(unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) })
    }

    fn pointer() -> Result<Self> {
        let mut point = POINT::default();
        // SAFETY: point is initialized and writable.
        if unsafe { GetCursorPos(&mut point) } == 0 {
            return Err(io::Error::last_os_error()).context("read mouse position");
        }
        Self::read(unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) })
    }

    fn region(self, roi: Option<Roi>) -> Result<Roi> {
        let region = roi.unwrap_or(Roi {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        });
        ensure!(
            region.fits(self.width, self.height),
            "ROI is outside the {}×{} target display",
            self.width,
            self.height
        );
        Ok(region)
    }

    fn origin(self, region: Roi) -> Result<(i32, i32)> {
        Ok((
            self.x
                .checked_add(i32::try_from(region.x)?)
                .context("display x coordinate overflow")?,
            self.y
                .checked_add(i32::try_from(region.y)?)
                .context("display y coordinate overflow")?,
        ))
    }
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
    // SAFETY: GetForegroundWindow returns an opaque HWND without transferring ownership.
    let console = unsafe { GetForegroundWindow() };
    let mut active_capture = None;
    let run = async {
        interaction.confirm(settings.countdown).await?;
        if let Some(name) = foreground_application_name() {
            interaction.publish(Progress::ProgramName(name));
        }
        let mut keyboard = input::Input::new(console)?;
        let monitor = keyboard.monitor();
        let (capture, _, capture_backend, time_basis) = open_capture(monitor, roi).await?;
        backends.capture = capture_backend;
        backends.time_basis = time_basis;
        let capture = active_capture.insert(capture);
        backends.input = Some("send-input");
        eprintln!(
            "Capturing the editor display ({}×{} at {},{}) via {capture_backend}.",
            monitor.width, monitor.height, monitor.x, monitor.y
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

fn foreground_application_name() -> Option<String> {
    // SAFETY: these Win32 calls query the foreground window and a temporary process handle.
    unsafe {
        let window = GetForegroundWindow();
        if window.is_null() {
            return None;
        }

        let mut process_id = 0;
        if windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
            window,
            &mut process_id,
        ) == 0
            || process_id == 0
        {
            return foreground_window_title(window);
        }

        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id);
        if !process.is_null() {
            let mut path = [0u16; 32_768];
            let mut length = path.len() as u32;
            let queried =
                QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut length) != 0;
            CloseHandle(process);
            if queried {
                let image = String::from_utf16_lossy(&path[..length as usize]);
                if let Some(name) = std::path::Path::new(&image)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .filter(|name| !name.trim().is_empty())
                {
                    return Some(name.to_owned());
                }
            }
        }

        foreground_window_title(window)
    }
}

unsafe fn foreground_window_title(window: HWND) -> Option<String> {
    let mut title = [0u16; 512];
    let length = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextW(
            window,
            title.as_mut_ptr(),
            title.len() as i32,
        )
    };
    (length > 0).then(|| String::from_utf16_lossy(&title[..length as usize]))
}

async fn open_capture(
    monitor: Monitor,
    roi: Option<Roi>,
) -> Result<(
    crate::capture::Capture,
    Arc<Frame>,
    &'static str,
    &'static str,
)> {
    if std::env::var_os("TYPOMETER_WINDOWS_GDI").is_none_or(|value| value != "1") {
        match open_duplication(monitor, roi).await {
            Ok((capture, frame)) => {
                return Ok((
                    capture,
                    frame,
                    duplication::BACKEND,
                    duplication::TIME_BASIS,
                ));
            }
            Err(error) => eprintln!("DXGI Desktop Duplication unavailable ({error:#}); using GDI"),
        }
    }
    let mut capture = capture::start(monitor, roi)?;
    let (_, frame) = capture.frame(None, Duration::from_secs(5)).await?;
    Ok((capture, frame, CAPTURE_BACKEND, TIME_BASIS))
}

async fn open_duplication(
    monitor: Monitor,
    roi: Option<Roi>,
) -> Result<(crate::capture::Capture, Arc<Frame>)> {
    let mut capture = duplication::start(monitor, roi)?;
    let (_, frame) = capture.frame(None, Duration::from_secs(2)).await?;
    Ok((capture, frame))
}

pub async fn probe(duration: Option<Duration>, compare: bool) -> Result<Arc<Frame>> {
    let monitor = Monitor::pointer()?;
    println!(
        "Display origin: {},{} (monitor under the pointer)",
        monitor.x, monitor.y
    );
    if compare {
        let duration = duration.unwrap_or(Duration::from_secs(3));
        let mut gdi = capture::start(monitor, None)?;
        let (_, frame) = gdi.frame(None, Duration::from_secs(5)).await?;
        drop(gdi);
        capture::compare(monitor, duration)?;
        println!("DXGI Desktop Duplication. Keep the display visibly changing.");
        match open_duplication(monitor, None).await {
            Ok((mut capture, _)) => {
                crate::capture::trace(&mut capture, duration, false).await?;
            }
            Err(error) => println!("DXGI comparison unavailable: {error:#}"),
        }
        return Ok(frame);
    }
    let (mut capture, frame, backend, _) = open_capture(monitor, None).await?;
    println!("Capture backend: {backend}");
    if let Some(duration) = duration {
        crate::capture::trace(&mut capture, duration, false).await?;
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_roi_from_a_negative_monitor_origin() -> Result<()> {
        let monitor = Monitor {
            handle: 0,
            x: -1920,
            y: -200,
            width: 1920,
            height: 1080,
            screen_refresh_hz: Some(60),
        };
        let roi = monitor.region(Some("120,80,800,40".parse()?))?;
        assert_eq!(monitor.origin(roi)?, (-1800, -120));
        assert!(monitor.region(Some("1800,80,800,40".parse()?)).is_err());
        Ok(())
    }
}
