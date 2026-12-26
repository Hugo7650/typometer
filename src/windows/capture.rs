use super::Monitor;
use crate::{
    capture::{
        Capture, FrameSource, MEASUREMENT_POLL_INTERVAL, ProbeStats, Timing, luma, print_timing,
    },
    ns,
    vision::{Frame, Roi},
};
use anyhow::{Context, Result, ensure};
use std::{
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{self, NonNull},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CLR_INVALID, CreateCompatibleDC,
        CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, GetPixel,
        HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
    },
    System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE,
        SYNCHRONIZATION_SYNCHRONIZE, SetWaitableTimer, TIMER_MODIFY_STATE, WaitForSingleObject,
    },
};

const CALIBRATION_INTERVAL: Duration = Duration::from_millis(4);

pub(super) fn start(monitor: Monitor, roi: Option<Roi>) -> Result<Capture> {
    monitor.region(roi)?;
    Capture::start("typometer-gdi", roi, move |source| capture(monitor, source))
}

fn capture(monitor: Monitor, source: FrameSource) -> Result<()> {
    let desktop = DesktopDc::open()?;
    let memory = MemoryDc::open(&desktop)?;
    let timer = high_resolution_timer();
    let mut surface: Option<Surface> = None;
    let mut observed = None;
    while !source.is_closed() {
        let read_start = Instant::now();
        let (roi, calibrated) = source.region();
        let region = monitor.region(roi)?;
        let (x, y) = monitor.origin(region)?;
        if surface
            .as_ref()
            .is_none_or(|buffer| buffer.dimensions != (region.width, region.height))
        {
            drop(surface.take());
            surface = Some(Surface::new(&desktop, &memory, region)?);
        }
        let buffer = surface.as_ref().context("missing Windows capture buffer")?;
        let pixels = source.pixel_buffer(roi, region.width * region.height);
        let (at, pixels) = buffer.read(&desktop, x, y, pixels)?;
        let gap_ns = observed
            .replace(at)
            .map(|previous| ns(at.duration_since(previous)));
        source.publish(
            roi,
            Frame {
                width: region.width,
                height: region.height,
                pixels,
                at,
                gap_ns,
                read_ns: ns(read_start.elapsed()),
                dropped: 0,
                screen_refresh_hz: monitor.screen_refresh_hz.map(f64::from),
                source_timing: None,
            },
        );
        let interval = if calibrated {
            MEASUREMENT_POLL_INTERVAL
        } else {
            CALIBRATION_INTERVAL
        };
        let deadline = read_start + interval;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero()
            || timer
                .as_ref()
                .is_some_and(|timer| wait_for_timer(timer, remaining))
        {
            continue;
        }
        if calibrated {
            // Older Windows builds can overshoot sub-millisecond sleeps by a full clock tick.
            while Instant::now() < deadline && !source.is_closed() {
                std::thread::yield_now();
            }
        } else {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
    }
    Ok(())
}

fn high_resolution_timer() -> Option<OwnedHandle> {
    // SAFETY: null attributes and name create a private, unnamed timer.
    let timer = unsafe {
        CreateWaitableTimerExW(
            ptr::null(),
            ptr::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            SYNCHRONIZATION_SYNCHRONIZE | TIMER_MODIFY_STATE,
        )
    };
    // SAFETY: a non-null return is a new handle owned by this worker.
    (!timer.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(timer) })
}

fn wait_for_timer(timer: &OwnedHandle, remaining: Duration) -> bool {
    // The capture intervals are at most 4 ms. Windows expects negative 100 ns
    // units for a relative due time.
    let due = -(remaining.as_nanos().div_ceil(100) as i64);
    let timer = timer.as_raw_handle();
    // SAFETY: the handle is live and due is valid for the call. No APC is installed.
    unsafe {
        SetWaitableTimer(timer, &due, 0, None, ptr::null(), 0) != 0
            && WaitForSingleObject(timer, INFINITE) == WAIT_OBJECT_0
    }
}

pub(super) fn compare(monitor: Monitor, duration: Duration) -> Result<()> {
    let desktop = DesktopDc::open()?;
    let memory = MemoryDc::open(&desktop)?;
    let region = Roi {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    let surface = Surface::new(&desktop, &memory, region)?;
    let (x, y) = monitor.origin(region)?;
    let timer = high_resolution_timer();
    println!(
        "Reading the same screen pixel for {:.1} s per method (0.5 ms target interval)",
        duration.as_secs_f64()
    );
    let bitblt = time_pixel_reads(duration, timer.as_ref(), Some(&surface), &desktop, x, y)?;
    let get_pixel = time_pixel_reads(duration, timer.as_ref(), None, &desktop, x, y)?;
    ProbeStats::compare(("BitBlt (1×1)", &bitblt), ("GetPixel", &get_pixel));
    Ok(())
}

fn time_pixel_reads(
    duration: Duration,
    timer: Option<&OwnedHandle>,
    surface: Option<&Surface<'_>>,
    desktop: &DesktopDc,
    x: i32,
    y: i32,
) -> Result<ProbeStats> {
    let mut intervals = Vec::new();
    let mut reads = Vec::new();
    let mut blits = Vec::new();
    let mut flushes = Vec::new();
    let mut previous = None;
    let end = Instant::now() + duration;
    loop {
        let started = Instant::now();
        if started >= end {
            break;
        }
        let blitted = if let Some(surface) = surface {
            surface.blit(desktop, x, y)?;
            let blitted = Instant::now();
            Surface::flush()?;
            // SAFETY: the one-pixel DIB is live and GDI finished writing to it.
            std::hint::black_box(unsafe { surface.bits.cast::<u32>().as_ptr().read_unaligned() });
            Some(blitted)
        } else {
            // SAFETY: the screen DC is live and the point is inside the chosen monitor.
            let pixel = unsafe { GetPixel(desktop.0, x, y) };
            ensure!(pixel != CLR_INVALID, "GetPixel failed at {x},{y}");
            std::hint::black_box(pixel);
            None
        };
        let ready = Instant::now();
        if ready > end {
            break;
        }
        if let Some(blitted) = blitted {
            blits.push((blitted - started).as_secs_f64() * 1000.0);
            flushes.push((ready - blitted).as_secs_f64() * 1000.0);
        }
        reads.push((ready - started).as_secs_f64() * 1000.0);
        if let Some(previous) = previous.replace(ready) {
            intervals.push((ready - previous).as_secs_f64() * 1000.0);
        }
        let deadline = (started + MEASUREMENT_POLL_INTERVAL).min(end);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() && !timer.is_some_and(|timer| wait_for_timer(timer, remaining)) {
            while Instant::now() < deadline {
                std::thread::yield_now();
            }
        }
    }
    if surface.is_some() {
        print_timing("BitBlt call", Timing::summary(&mut blits));
        print_timing("GdiFlush call", Timing::summary(&mut flushes));
    }
    Ok(ProbeStats::new(
        duration,
        reads.len(),
        &mut intervals,
        &mut reads,
        &mut [],
    ))
}

struct DesktopDc(HDC);
impl DesktopDc {
    fn open() -> Result<Self> {
        // SAFETY: a null HWND requests the screen DC, released on this thread.
        let dc = unsafe { GetDC(ptr::null_mut()) };
        if dc.is_null() {
            return Err(io::Error::last_os_error()).context("open Windows screen DC");
        }
        Ok(Self(dc))
    }
}

impl Drop for DesktopDc {
    fn drop(&mut self) {
        // SAFETY: this is the screen DC returned by GetDC(NULL).
        unsafe { ReleaseDC(ptr::null_mut(), self.0) };
    }
}

struct MemoryDc(HDC);
impl MemoryDc {
    fn open(desktop: &DesktopDc) -> Result<Self> {
        // SAFETY: the desktop DC is live.
        let dc = unsafe { CreateCompatibleDC(desktop.0) };
        if dc.is_null() {
            return Err(io::Error::last_os_error()).context("create Windows capture DC");
        }
        Ok(Self(dc))
    }
}

impl Drop for MemoryDc {
    fn drop(&mut self) {
        // SAFETY: the capture bitmap is deselected and deleted first.
        unsafe { DeleteDC(self.0) };
    }
}

struct Surface<'a> {
    memory: &'a MemoryDc,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: NonNull<u8>,
    dimensions: (usize, usize),
}

impl<'a> Surface<'a> {
    fn new(desktop: &DesktopDc, memory: &'a MemoryDc, region: Roi) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: i32::try_from(region.width)?,
                biHeight: -i32::try_from(region.height)?,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = ptr::null_mut();
        // SAFETY: info describes a top-down packed 32-bit DIB; no section
        // handle lets GDI own the pixel storage until DeleteObject.
        let bitmap = unsafe {
            CreateDIBSection(
                desktop.0,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                ptr::null_mut(),
                0,
            )
        };
        if bitmap.is_null() {
            return Err(io::Error::last_os_error()).context("allocate Windows capture bitmap");
        }
        let Some(bits) = NonNull::new(bits.cast()) else {
            // SAFETY: the bitmap exists and has not been selected.
            unsafe { DeleteObject(bitmap) };
            anyhow::bail!("Windows capture bitmap did not expose its pixels");
        };
        // SAFETY: the bitmap and memory DC are live and owned on this thread.
        let previous = unsafe { SelectObject(memory.0, bitmap) };
        if previous.is_null() || previous as isize == -1 {
            let error = io::Error::last_os_error();
            // SAFETY: selection failed, so GDI can release the bitmap now.
            unsafe { DeleteObject(bitmap) };
            return Err(error).context("select Windows capture bitmap");
        }
        Ok(Self {
            memory,
            bitmap,
            previous,
            bits,
            dimensions: (region.width, region.height),
        })
    }

    fn read(
        &self,
        desktop: &DesktopDc,
        x: i32,
        y: i32,
        mut luma_pixels: Vec<u8>,
    ) -> Result<(Instant, Vec<u8>)> {
        self.blit(desktop, x, y)?;
        Self::flush()?;
        let at = Instant::now();
        let (width, height) = self.dimensions;
        // SAFETY: 32-bit DIB rows are naturally aligned to four bytes, and
        // GDI has finished writing all width×height pixels.
        let pixels = unsafe { std::slice::from_raw_parts(self.bits.as_ptr(), width * height * 4) };
        luma_pixels.extend(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&[blue, green, red, _]| luma(red, green, blue)),
        );
        Ok((at, luma_pixels))
    }

    fn blit(&self, desktop: &DesktopDc, x: i32, y: i32) -> Result<()> {
        let (width, height) = self.dimensions;
        // SAFETY: the capture DC still has our packed DIB selected, and no
        // references to its pixels are live while GDI writes into it.
        if unsafe {
            BitBlt(
                self.memory.0,
                0,
                0,
                width as i32,
                height as i32,
                desktop.0,
                x,
                y,
                SRCCOPY | CAPTUREBLT,
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("read Windows screen pixels");
        }
        Ok(())
    }

    fn flush() -> Result<()> {
        // SAFETY: flush GDI writes before creating a Rust slice of the DIB.
        ensure!(
            unsafe { GdiFlush() } != 0,
            "flush Windows screen capture failed"
        );
        Ok(())
    }
}

impl Drop for Surface<'_> {
    fn drop(&mut self) {
        // SAFETY: the DC stays alive via the borrow and the selected bitmap
        // can be released once the previous object is restored.
        unsafe {
            SelectObject(self.memory.0, self.previous);
            DeleteObject(self.bitmap);
        }
    }
}
