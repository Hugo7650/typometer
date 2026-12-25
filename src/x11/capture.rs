use super::{Monitor, connect};
use crate::{
    capture::{Capture, FrameSource, MEASUREMENT_POLL_INTERVAL, luma},
    ns,
    vision::{Frame, Roi},
};
use anyhow::{Context, Result, ensure};
use std::time::{Duration, Instant};
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConnectionExt, ImageFormat, ImageOrder, VisualClass},
    xcb_ffi::XCBConnection,
};

const CALIBRATION_INTERVAL: Duration = Duration::from_millis(8);

pub(super) fn start(monitor: Monitor, roi: Option<Roi>) -> Result<Capture> {
    monitor.capture_region(roi)?;
    Capture::start("typometer-x11", roi, move |source| capture(monitor, source))
}

fn capture(monitor: Monitor, source: FrameSource) -> Result<()> {
    let (connection, _) = connect()?;
    let format = PixelFormat::for_root(&connection, monitor.root)?;
    let mut observed = None;
    while !source.is_closed() {
        let read_start = Instant::now();
        let (roi, calibrated) = source.region();
        let interval = if calibrated {
            MEASUREMENT_POLL_INTERVAL
        } else {
            CALIBRATION_INTERVAL
        };
        let region = monitor.capture_region(roi)?;
        let image = connection
            .get_image(
                ImageFormat::Z_PIXMAP,
                monitor.root,
                i16::try_from(region.x)
                    .context("X11 capture x coordinate exceeds protocol range")?,
                i16::try_from(region.y)
                    .context("X11 capture y coordinate exceeds protocol range")?,
                u16::try_from(region.width)?,
                u16::try_from(region.height)?,
                u32::MAX,
            )?
            .reply()
            .context("read X11 screen pixels")?;
        let at = Instant::now();
        let mut pixels = source.pixel_buffer(roi, region.width * region.height);
        format.decode(region, &image.data, &mut pixels)?;
        let gap_ns = observed.replace(at).map(|previous| ns(at - previous));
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
                screen_refresh_hz: monitor.refresh_hz,
                source_timing: None,
            },
        );
        let remaining = interval.saturating_sub(read_start.elapsed());
        if !remaining.is_zero() {
            std::thread::sleep(remaining);
        }
    }
    Ok(())
}

struct PixelFormat {
    bytes_per_pixel: usize,
    row_alignment: usize,
    order: ImageOrder,
    masks: [u32; 3],
}

impl PixelFormat {
    fn for_root(connection: &XCBConnection, root: u32) -> Result<Self> {
        let setup = connection.setup();
        let screen = setup
            .roots
            .iter()
            .find(|screen| screen.root == root)
            .context("X11 capture screen no longer exists")?;
        let format = setup
            .pixmap_formats
            .iter()
            .find(|format| format.depth == screen.root_depth)
            .context("missing X11 screen pixel format")?;
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.visual_id == screen.root_visual)
            .context("missing X11 screen visual")?;
        ensure!(
            visual.class == VisualClass::TRUE_COLOR,
            "X11 capture requires a TrueColor screen visual"
        );
        ensure!(
            matches!(format.bits_per_pixel, 16 | 24 | 32)
                && matches!(format.scanline_pad, 8 | 16 | 32),
            "unsupported X11 pixel format ({} bits per pixel, {}-bit scanline padding)",
            format.bits_per_pixel,
            format.scanline_pad
        );
        let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
        ensure!(
            masks.iter().all(|&mask| mask != 0),
            "invalid X11 screen color masks"
        );
        Ok(Self {
            bytes_per_pixel: usize::from(format.bits_per_pixel / 8),
            row_alignment: usize::from(format.scanline_pad / 8),
            order: setup.image_byte_order,
            masks,
        })
    }

    fn decode(&self, region: Roi, data: &[u8], pixels: &mut Vec<u8>) -> Result<()> {
        let row_bytes = region.width * self.bytes_per_pixel;
        let stride = row_bytes.next_multiple_of(self.row_alignment);
        let data = data
            .get(..stride * region.height)
            .context("truncated X11 screen image")?;
        let little_endian = self.order == ImageOrder::LSB_FIRST;
        if little_endian && self.bytes_per_pixel == 4 && self.masks == [0xff0000, 0xff00, 0xff] {
            pixels.extend(
                data.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&[b, g, r, _]| luma(r, g, b)),
            );
        } else {
            let channels = self.masks.map(|mask| {
                let shift = mask.trailing_zeros();
                (mask, shift, u64::from(mask >> shift))
            });
            for row in data.chunks_exact(stride) {
                for bytes in row[..row_bytes].chunks_exact(self.bytes_per_pixel) {
                    let mut packed = [0; 4];
                    let value = if little_endian {
                        packed[..bytes.len()].copy_from_slice(bytes);
                        u32::from_le_bytes(packed)
                    } else {
                        packed[4 - bytes.len()..].copy_from_slice(bytes);
                        u32::from_be_bytes(packed)
                    };
                    let [r, g, b] = channels.map(|(mask, shift, max)| {
                        ((u64::from((value & mask) >> shift) * 255 + max / 2) / max) as u8
                    });
                    pixels.push(luma(r, g, b));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_big_endian_24_bit_rows_with_padding() -> Result<()> {
        let format = PixelFormat {
            bytes_per_pixel: 3,
            row_alignment: 4,
            order: ImageOrder::MSB_FIRST,
            masks: [0xff0000, 0xff00, 0xff],
        };
        let region = Roi {
            x: 0,
            y: 0,
            width: 1,
            height: 2,
        };
        let image = [255, 0, 0, 42, 0, 255, 0, 42];
        let mut pixels = Vec::new();
        format.decode(region, &image, &mut pixels)?;
        assert_eq!(pixels, [luma(255, 0, 0), luma(0, 255, 0)]);
        assert!(format.decode(region, &image[..7], &mut pixels).is_err());
        Ok(())
    }
}
