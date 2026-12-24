use crate::{
    capture::{Capture, FrameSource, luma},
    ns,
    vision::{Frame, Roi},
};
use anyhow::{Context, Result, ensure};
use pipewire::{
    self as pw,
    properties::properties,
    spa::{
        self,
        pod::{Pod, Value},
    },
};
use spa::param::{
    ParamType,
    format::FormatProperties,
    video::{VideoFormat, VideoInfoRaw},
};
use std::{
    io::Cursor,
    os::fd::OwnedFd,
    time::{Duration, Instant},
};

pub fn start(fd: OwnedFd, node: u32, roi: Option<Roi>) -> Result<Capture> {
    Capture::start("typometer-pipewire", roi, move |source| {
        capture(fd, node, source)
    })
}

#[derive(Default)]
struct Reader {
    format: Option<VideoInfoRaw>,
    geometry: Option<Roi>,
    last_at: Option<Instant>,
    last_source_sequence: Option<u64>,
    dropped: u64,
}

fn capture(fd: OwnedFd, node: u32, source: FrameSource) -> Result<()> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context
        .connect_fd_rc(fd, None)
        .context("connect to authorized PipeWire remote")?;
    let stream = pw::stream::StreamRc::new(
        core,
        "typometer-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    // Callbacks are dispatched on this thread by iterate().
    let failure = std::rc::Rc::new(std::cell::RefCell::new(None));
    let state_error = failure.clone();
    let format_error = failure.clone();
    let process_error = failure.clone();
    let frame_source = source.clone();
    let _listener = stream
        .add_local_listener_with_user_data(Reader::default())
        .state_changed(move |_, reader, _, next| {
            use pw::stream::StreamState;
            match next {
                StreamState::Error(message) => {
                    *state_error.borrow_mut() = Some(anyhow::anyhow!("PipeWire: {message}"))
                }
                StreamState::Unconnected | StreamState::Paused if reader.last_at.is_some() => {
                    *state_error.borrow_mut() =
                        Some(anyhow::anyhow!("PipeWire source paused or disconnected"));
                }
                _ => {}
            }
        })
        .param_changed(move |stream, reader, id, param| {
            if id != ParamType::Format.as_raw() {
                return;
            }
            let configured = (|| -> Result<()> {
                let Some(param) = param else {
                    ensure!(
                        reader.format.is_none(),
                        "PipeWire removed the negotiated format"
                    );
                    return Ok(());
                };
                let mut format = VideoInfoRaw::default();
                format.parse(param)?;
                if let Some(previous) = reader.format {
                    ensure!(
                        previous.size() == format.size() && previous.format() == format.format(),
                        "PipeWire changed its frame size or format"
                    );
                }
                reader.format = Some(format);
                let header = meta_param(
                    spa::sys::SPA_META_Header,
                    size_of::<spa::sys::spa_meta_header>(),
                )?;
                let crop = meta_param(
                    spa::sys::SPA_META_VideoCrop,
                    size_of::<spa::sys::spa_meta_region>(),
                )?;
                let transform = meta_param(
                    spa::sys::SPA_META_VideoTransform,
                    size_of::<spa::sys::spa_meta_videotransform>(),
                )?;
                let memory_types =
                    (1 << spa::sys::SPA_DATA_MemPtr) | (1 << spa::sys::SPA_DATA_MemFd);
                let buffers = serialize(spa::pod::Object {
                    type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
                    id: ParamType::Buffers.as_raw(),
                    properties: vec![spa::pod::Property::new(
                        spa::sys::SPA_PARAM_BUFFERS_dataType,
                        Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                            spa::utils::ChoiceFlags::empty(),
                            spa::utils::ChoiceEnum::Flags {
                                default: memory_types,
                                flags: vec![memory_types],
                            },
                        ))),
                    )],
                })?;
                stream.update_params(&mut [
                    pod(&buffers)?,
                    pod(&header)?,
                    pod(&crop)?,
                    pod(&transform)?,
                ])?;
                Ok(())
            })();
            if let Err(error) = configured {
                *format_error.borrow_mut() = Some(error);
            }
        })
        .process(move |stream, reader| {
            if process_error.borrow().is_some() {
                return;
            }
            // SAFETY: this buffer belongs to this stream, and is returned to
            // the same stream exactly once, after copying the borrowed pixels.
            unsafe {
                let raw = stream.dequeue_raw_buffer();
                if raw.is_null() {
                    return;
                }
                let at = Instant::now();
                let roi = frame_source.roi();
                let result = (*raw)
                    .buffer
                    .as_ref()
                    .context("missing SPA video buffer")
                    .and_then(|buffer| read_frame(buffer, reader, roi, at));
                stream.queue_raw_buffer(raw);
                match result {
                    Ok(Some(frame)) => frame_source.publish(roi, frame),
                    Ok(None) => {}
                    Err(error) => *process_error.borrow_mut() = Some(error),
                }
            }
        })
        .register()?;

    let format = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        spa::pod::property!(
            FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::RGBx,
            VideoFormat::BGRA,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle {
                width: 1920,
                height: 1080
            },
            spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            spa::utils::Rectangle {
                width: 8192,
                height: 8192
            }
        )
    );
    let bytes = serialize(format)?;
    stream.connect(
        spa::utils::Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut [pod(&bytes)?],
    )?;
    while !source.is_closed() {
        main_loop.loop_().iterate(Duration::from_millis(50));
        if let Some(error) = failure.borrow_mut().take() {
            return Err(error);
        }
    }
    Ok(())
}

fn serialize(object: spa::pod::Object) -> Result<Vec<u8>> {
    let (buffer, _) = spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &Value::Object(object),
    )?;
    Ok(buffer.into_inner())
}

fn pod(bytes: &[u8]) -> Result<&Pod> {
    Pod::from_bytes(bytes).context("invalid PipeWire parameter")
}

fn meta_param(kind: u32, size: usize) -> Result<Vec<u8>> {
    serialize(spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_META_type,
                Value::Id(spa::utils::Id(kind)),
            ),
            spa::pod::Property::new(spa::sys::SPA_PARAM_META_size, Value::Int(size as i32)),
        ],
    })
}

/// The dequeued PipeWire buffer and all its metadata must remain valid.
unsafe fn read_frame(
    buffer: &spa::sys::spa_buffer,
    reader: &mut Reader,
    roi: Option<Roi>,
    at: Instant,
) -> Result<Option<Frame>> {
    let Some(format) = reader.format else {
        return Ok(None);
    };
    ensure!(buffer.n_datas == 1, "expected one packed RGB video plane");
    // SAFETY: PipeWire owns the data array for the duration of the dequeue.
    let data = unsafe { buffer.datas.as_ref() }.context("missing PipeWire video plane")?;
    // SAFETY: the plane's chunk describes its currently dequeued contents.
    let chunk = unsafe { data.chunk.as_ref() }.context("missing PipeWire video chunk")?;
    if chunk.size == 0 {
        return Ok(None);
    }

    // SAFETY: metadata was requested with the matching SPA types and sizes
    // and remains borrowed only while this buffer is dequeued.
    unsafe {
        if let Some(header) =
            metadata::<spa::sys::spa_meta_header>(buffer, spa::sys::SPA_META_Header)
        {
            if header.flags
                & (spa::sys::SPA_META_HEADER_FLAG_CORRUPTED | spa::sys::SPA_META_HEADER_FLAG_GAP)
                != 0
            {
                reader.dropped += 1;
                reader.last_source_sequence = Some(header.seq);
                return Ok(None);
            }
            if let Some(previous) = reader.last_source_sequence {
                reader.dropped += header.seq.saturating_sub(previous).saturating_sub(1);
            }
            reader.last_source_sequence = Some(header.seq);
        }
        if let Some(transform) =
            metadata::<spa::sys::spa_meta_videotransform>(buffer, spa::sys::SPA_META_VideoTransform)
        {
            ensure!(
                transform.transform == 0,
                "PipeWire supplied an unapplied video transform"
            );
        }
    }
    let width = format.size().width as usize;
    let height = format.size().height as usize;
    let mut crop = Roi {
        x: 0,
        y: 0,
        width,
        height,
    };
    // SAFETY: as above, crop metadata is valid until the buffer is returned.
    if let Some(region) =
        unsafe { metadata::<spa::sys::spa_meta_region>(buffer, spa::sys::SPA_META_VideoCrop) }
        && region.region.size.width != 0
        && region.region.size.height != 0
    {
        crop = Roi {
            x: usize::try_from(region.region.position.x)?,
            y: usize::try_from(region.region.position.y)?,
            width: region.region.size.width as usize,
            height: region.region.size.height as usize,
        };
    }
    ensure!(crop.fits(width, height), "invalid PipeWire crop");
    if let Some(previous) = reader.geometry {
        ensure!(previous == crop, "PipeWire capture geometry changed");
    }
    reader.geometry = Some(crop);
    let roi = roi.unwrap_or(Roi {
        x: 0,
        y: 0,
        width: crop.width,
        height: crop.height,
    });
    ensure!(
        roi.fits(crop.width, crop.height),
        "ROI is outside the {}×{} frame",
        crop.width,
        crop.height
    );
    let stride = usize::try_from(chunk.stride).context("negative PipeWire frame stride")?;
    let max_size = usize::try_from(data.maxsize)?;
    ensure!(max_size != 0, "empty PipeWire video plane");
    let start = usize::try_from(chunk.offset)? % max_size;
    let size = usize::try_from(chunk.size)?.min(max_size);
    ensure!(
        stride >= width * 4
            && start <= data.maxsize as usize
            && size <= data.maxsize as usize - start,
        "invalid PipeWire frame layout"
    );
    ensure!(
        !data.data.is_null(),
        "PipeWire video plane is not CPU-mapped"
    );
    // SAFETY: data is CPU-mapped for maxsize bytes and validated above.
    let raw = unsafe { std::slice::from_raw_parts(data.data.cast::<u8>().add(start), size) };
    let bgr = matches!(format.format(), VideoFormat::BGRx | VideoFormat::BGRA);
    let x = crop.x + roi.x;
    let y = crop.y + roi.y;
    let mut pixels = Vec::with_capacity(roi.width * roi.height);
    for row in y..y + roi.height {
        let start = row * stride + x * 4;
        let line = raw
            .get(start..start + roi.width * 4)
            .context("truncated PipeWire frame")?;
        pixels.extend(line.as_chunks::<4>().0.iter().map(|pixel| {
            let (red, blue) = if bgr {
                (pixel[2], pixel[0])
            } else {
                (pixel[0], pixel[2])
            };
            luma(red, pixel[1], blue)
        }));
    }
    let gap_ns = reader
        .last_at
        .replace(at)
        .map(|last| ns(at.duration_since(last)));
    Ok(Some(Frame {
        width: roi.width,
        height: roi.height,
        pixels,
        at,
        gap_ns,
        read_ns: ns(at.elapsed()),
        dropped: reader.dropped,
        screen_refresh_hz: {
            let rate = format.framerate();
            (rate.num > 0 && rate.denom > 0).then_some(rate.num as f64 / rate.denom as f64)
        },
    }))
}

unsafe fn metadata<T>(buffer: &spa::sys::spa_buffer, kind: u32) -> Option<&T> {
    // SAFETY: the caller holds a live SPA buffer; verify size and alignment
    // before borrowing a value of the metadata type associated with kind.
    if buffer.n_metas == 0 || buffer.metas.is_null() {
        return None;
    }
    let metas = unsafe { std::slice::from_raw_parts(buffer.metas, buffer.n_metas as usize) };
    let meta = metas
        .iter()
        .find(|meta| meta.type_ == kind && meta.size as usize >= size_of::<T>())?;
    let data = meta.data.cast::<T>();
    if !data.is_aligned() {
        return None;
    }
    unsafe { data.as_ref() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_a_padded_cropped_frame_and_rejects_truncation() {
        let mut format = VideoInfoRaw::new();
        format.set_format(VideoFormat::BGRx);
        format.set_size(spa::utils::Rectangle {
            width: 2,
            height: 2,
        });
        let mut reader = Reader {
            format: Some(format),
            ..Reader::default()
        };

        let mut pixels = [0u8; 28];
        // Second pixel of row two, with a four-byte chunk offset and a
        // four-byte row pad. Make it red in BGRx to check channel order.
        pixels[4 + 12 + 4 + 2] = 255;
        let mut chunk = spa::sys::spa_chunk {
            offset: 4,
            size: 24,
            stride: 12,
            flags: 0,
        };
        let mut data = spa::sys::spa_data {
            type_: spa::sys::SPA_DATA_MemPtr,
            flags: 0,
            fd: -1,
            mapoffset: 0,
            maxsize: pixels.len() as u32,
            data: pixels.as_mut_ptr().cast(),
            chunk: &mut chunk,
        };
        let mut crop = spa::sys::spa_meta_region {
            region: spa::sys::spa_region {
                position: spa::sys::spa_point { x: 1, y: 1 },
                size: spa::sys::spa_rectangle {
                    width: 1,
                    height: 1,
                },
            },
        };
        let mut meta = spa::sys::spa_meta {
            type_: spa::sys::SPA_META_VideoCrop,
            size: size_of::<spa::sys::spa_meta_region>() as u32,
            data: std::ptr::from_mut(&mut crop).cast(),
        };
        let buffer = spa::sys::spa_buffer {
            n_metas: 1,
            n_datas: 1,
            metas: &mut meta,
            datas: &mut data,
        };

        // SAFETY: all buffer storage above lives until this test completes.
        let frame = unsafe { read_frame(&buffer, &mut reader, None, Instant::now()) }
            .unwrap()
            .unwrap();
        assert_eq!((frame.width, frame.height), (1, 1));
        assert_eq!(frame.pixels, [76]);
        // SAFETY: the chunk remains owned by this test; its resized view
        // still points to live buffer storage.
        unsafe {
            (*data.chunk).size = 16;
            assert!(read_frame(&buffer, &mut reader, None, Instant::now()).is_err());
        }
    }
}
