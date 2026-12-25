use super::Monitor;
use crate::{
    capture::{Capture, FrameSource, luma},
    ns,
    vision::{Frame, Roi},
};
use anyhow::{Context, Result, ensure};
use std::{
    io,
    mem::size_of,
    ptr::{self, NonNull},
    time::{Duration, Instant},
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
    SRCCOPY, SelectObject,
};

const POLL_INTERVAL: Duration = Duration::from_millis(8);

pub(super) fn start(monitor: Monitor, roi: Option<Roi>) -> Result<Capture> {
    monitor.region(roi)?;
    Capture::start("typometer-gdi", roi, move |source| capture(monitor, source))
}

fn capture(monitor: Monitor, source: FrameSource) -> Result<()> {
    let desktop = DesktopDc::open()?;
    let memory = MemoryDc::open(&desktop)?;
    let mut surface: Option<Surface> = None;
    let mut observed = None;
    while !source.is_closed() {
        let read_start = Instant::now();
        let roi = source.roi();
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
        std::thread::sleep(POLL_INTERVAL.saturating_sub(read_start.elapsed()));
    }
    Ok(())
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
        // SAFETY: flush GDI writes before creating a Rust slice of the DIB.
        ensure!(
            unsafe { GdiFlush() } != 0,
            "flush Windows screen capture failed"
        );
        let at = Instant::now();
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
