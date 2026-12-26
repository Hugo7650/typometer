use super::Monitor;
use crate::{
    capture::{Capture, FrameSource, luma},
    ns,
    vision::{Frame, Roi},
};
use anyhow::{Context, Result, bail, ensure};
use std::time::Instant;
use windows::{
    Win32::Graphics::{
        Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
        Direct3D11::{
            D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_SAMPLE_DESC},
            CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
            DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
            IDXGIOutputDuplication,
        },
    },
    core::Interface,
};

pub(super) const BACKEND: &str = "dxgi-desktop-duplication";
pub(super) const TIME_BASIS: &str = "monotonic/dxgi-readback-complete";

pub(super) fn start(monitor: Monitor, roi: Option<Roi>) -> Result<Capture> {
    monitor.region(roi)?;
    Ok(Capture::start("typometer-dxgi", roi, move |source| {
        capture(monitor, source)
    })?
    .with_change_driven())
}

fn capture(monitor: Monitor, source: FrameSource) -> Result<()> {
    let (adapter, output) = find_output(monitor)?;
    let mut device = None;
    let mut context = None;
    // SAFETY: the adapter owns the output; both result slots are writable.
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .context("create desktop duplication D3D11 device")?;
    let device = device.context("D3D11 returned no device")?;
    let context = context.context("D3D11 returned no immediate context")?;
    // SAFETY: the device was created on this output's adapter.
    let duplication =
        unsafe { output.DuplicateOutput(&device) }.context("duplicate DXGI output")?;
    let mut staging = None;
    let mut previous = None;
    let mut dropped = 0;
    while !source.is_closed() {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: output slots are writable. Use a short wait to keep shutdown responsive.
        match unsafe { duplication.AcquireNextFrame(16, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
            Err(error) => return Err(error).context("acquire DXGI desktop frame"),
        }
        let acquired = AcquiredFrame(&duplication);
        if previous.is_some() && info.LastPresentTime == 0 {
            // Mouse-only updates do not contain a new image of the editor.
            continue;
        }
        let read_start = Instant::now();
        let desktop: ID3D11Texture2D = resource.context("missing DXGI desktop image")?.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the acquired texture is live and the descriptor is writable.
        unsafe { desktop.GetDesc(&mut desc) };
        ensure!(
            desc.Width as usize == monitor.width
                && desc.Height as usize == monitor.height
                && desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM,
            "DXGI desktop size or format changed"
        );
        let roi = source.region().0;
        let region = monitor.region(roi)?;
        let size = (region.width, region.height);
        if staging.as_ref().is_none_or(|(current, _)| *current != size) {
            staging = Some((size, staging_texture(&device, region)?));
        }
        let (_, staging) = staging.as_ref().context("missing DXGI staging texture")?;
        let pixels = source.pixel_buffer(roi, region.width * region.height);
        let (at, pixels) = read_region(&context, &desktop, staging, region, pixels)?;
        drop(desktop);
        let gap_ns = previous.replace(at).map(|previous| ns(at - previous));
        dropped += u64::from(info.AccumulatedFrames.saturating_sub(1));
        let frame = Frame {
            width: region.width,
            height: region.height,
            pixels,
            at,
            gap_ns,
            read_ns: ns(read_start.elapsed()),
            dropped,
            screen_refresh_hz: monitor.screen_refresh_hz.map(f64::from),
            source_timing: None,
        };
        // Release just before asking for the next desktop update.
        source.publish(roi, frame);
        drop(acquired);
    }
    Ok(())
}

fn find_output(monitor: Monitor) -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    // SAFETY: requesting the standard DXGI 1 factory interface.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.context("open DXGI factory")?;
    for index in 0.. {
        // SAFETY: DXGI validates the enumeration index against this factory.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(error).context("enumerate DXGI adapters"),
        };
        for index in 0.. {
            // SAFETY: DXGI validates the enumeration index against this adapter.
            let output = match unsafe { adapter.EnumOutputs(index) } {
                Ok(output) => output,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error).context("enumerate DXGI outputs"),
            };
            // SAFETY: the output interface is live.
            let desc = unsafe { output.GetDesc() }?;
            let rect = desc.DesktopCoordinates;
            if desc.AttachedToDesktop.as_bool()
                && desc.Monitor.0 as usize == monitor.handle
                && rect.left == monitor.x
                && rect.top == monitor.y
            {
                ensure!(
                    desc.Rotation == DXGI_MODE_ROTATION_IDENTITY,
                    "DXGI capture requires an unrotated output"
                );
                return Ok((adapter, output.cast()?));
            }
        }
    }
    bail!("DXGI could not find the selected monitor")
}

fn staging_texture(device: &ID3D11Device, region: Roi) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: region.width as u32,
        Height: region.height as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    // SAFETY: a validated region defines the texture size and the result slot is writable.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .context("allocate DXGI readback texture")?;
    texture.context("D3D11 returned no staging texture")
}

fn read_region(
    context: &ID3D11DeviceContext,
    desktop: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    region: Roi,
    mut pixels: Vec<u8>,
) -> Result<(Instant, Vec<u8>)> {
    let area = D3D11_BOX {
        left: region.x as u32,
        top: region.y as u32,
        front: 0,
        right: (region.x + region.width) as u32,
        bottom: (region.y + region.height) as u32,
        back: 1,
    };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: the box is in bounds, the textures have the same format, and
    // staging has the exact box dimensions. Map waits for the copy to finish.
    unsafe {
        context.CopySubresourceRegion(staging, 0, 0, 0, 0, desktop, 0, Some(&area));
        context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
    }
    let at = Instant::now();
    let row_bytes = region.width * 4;
    let pitch = mapped.RowPitch as usize;
    if pitch < row_bytes || mapped.pData.is_null() {
        // SAFETY: Map succeeded and must be paired with Unmap.
        unsafe { context.Unmap(staging, 0) };
        bail!("invalid DXGI readback layout");
    }
    for y in 0..region.height {
        // SAFETY: the mapped texture contains this row and pitch; read only its pixels.
        let row = unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(y * pitch), row_bytes)
        };
        pixels.extend(
            row.as_chunks::<4>()
                .0
                .iter()
                .map(|&[b, g, r, _]| luma(r, g, b)),
        );
    }
    // SAFETY: all borrows of the mapped texture have ended.
    unsafe { context.Unmap(staging, 0) };
    Ok((at, pixels))
}

struct AcquiredFrame<'a>(&'a IDXGIOutputDuplication);

impl Drop for AcquiredFrame<'_> {
    fn drop(&mut self) {
        // SAFETY: this guard represents one successful acquisition on this thread.
        let _ = unsafe { self.0.ReleaseFrame() };
    }
}
