use crate::{
    capture::{BufferInfo, Capture, FrameSource, luma},
    ns,
    vision::{Frame, Roi, SourceTiming},
};
use anyhow::{Context, Result, ensure};
use pipewire::{
    self as pw,
    properties::properties,
    spa::{
        self,
        pod::{ChoiceValue, Pod, Property, PropertyFlags, Value},
    },
};
use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::{SeekFrom, seek},
    ioctl::{Setter, ioctl, opcode},
    mm::{MapFlags, ProtFlags, mmap, munmap},
    time::{ClockId, Timespec, clock_gettime},
};
use spa::param::{
    ParamType,
    format::FormatProperties,
    video::{VideoFormat, VideoInfoRaw},
};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    io::Cursor,
    os::fd::{BorrowedFd, OwnedFd},
    ptr::NonNull,
    rc::Rc,
    time::{Duration, Instant},
};

pub fn start(fd: OwnedFd, node: u32, roi: Option<Roi>) -> Result<Capture> {
    let mode = if std::env::var_os("TYPOMETER_PIPEWIRE_SHM").is_some_and(|value| value == "1") {
        Mode::SharedMemory
    } else {
        Mode::Automatic
    };
    start_with_mode(fd, node, roi, mode)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Automatic,
    DmaBuf,
    SharedMemory,
}

pub(super) fn start_with_mode(
    fd: OwnedFd,
    node: u32,
    roi: Option<Roi>,
    mode: Mode,
) -> Result<Capture> {
    // Compositors can stop delivering buffers while the desktop is idle.
    Ok(Capture::start("typometer-pipewire", roi, move |source| {
        capture(fd, node, source, mode)
    })?
    .with_change_driven())
}

#[derive(Default)]
struct Reader {
    format: Option<VideoInfoRaw>,
    dmabuf: Option<bool>,
    geometry: Option<Roi>,
    last_at: Option<Instant>,
    last_source_sequence: Option<u64>,
    last_source_pts_ns: Option<i64>,
    dropped: u64,
    mappings: HashMap<*const spa::sys::spa_buffer, DmaBufMapping>,
}

impl Reader {
    fn source_timing(&mut self, pts_ns: i64, dequeue_monotonic_ns: i64) -> Option<SourceTiming> {
        let pts_ns = (pts_ns > 0).then_some(pts_ns);
        let previous = std::mem::replace(&mut self.last_source_pts_ns, pts_ns);
        let pts_ns = pts_ns?;
        let gap_ns = previous
            .filter(|&previous| previous < pts_ns)
            .map(|previous| (pts_ns - previous) as u64);
        Some(SourceTiming {
            pts_ns,
            gap_ns,
            dequeue_monotonic_ns,
        })
    }
}

fn capture(fd: OwnedFd, node: u32, source: FrameSource, mode: Mode) -> Result<()> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context
        .connect_fd_rc(fd, None)
        .context("connect to authorized PipeWire remote")?;
    let has_frame = Rc::new(Cell::new(false));
    let result = capture_stream(&main_loop, &core, node, &source, mode, has_frame.clone());
    match result {
        Err(error) if mode == Mode::Automatic && !has_frame.get() && !source.is_closed() => {
            eprintln!("PipeWire DMA-BUF unavailable ({error:#}); using shared memory");
            capture_stream(
                &main_loop,
                &core,
                node,
                &source,
                Mode::SharedMemory,
                has_frame,
            )
        }
        result => result,
    }
}

fn capture_stream(
    main_loop: &pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
    node: u32,
    source: &FrameSource,
    mode: Mode,
    has_frame: Rc<Cell<bool>>,
) -> Result<()> {
    let prefer_dmabuf = mode != Mode::SharedMemory;
    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "typometer-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::NODE_LATENCY => "128/48000",
        },
    )?;

    // Callbacks are dispatched on this thread by iterate().
    let failure = Rc::new(RefCell::new(None));
    let state_error = failure.clone();
    let format_error = failure.clone();
    let process_error = failure.clone();
    let frame_source = source.clone();
    let published = has_frame.clone();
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
                let dmabuf = format.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER != 0;
                if dmabuf
                    && format.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED
                        != 0
                {
                    return Ok(());
                }
                ensure!(
                    !dmabuf || (prefer_dmabuf && format.modifier() == 0),
                    "expected a linear DMA-BUF modifier"
                );
                ensure!(
                    mode != Mode::DmaBuf || dmabuf,
                    "the compositor did not negotiate linear DMA-BUF"
                );
                if reader.format.is_none_or(|previous| {
                    previous.framerate() != format.framerate()
                        || previous.max_framerate() != format.max_framerate()
                }) {
                    let rate = format.framerate();
                    let max = format.max_framerate();
                    eprintln!(
                        "PipeWire {} stream rate {}/{} fps, maximum {}/{} fps",
                        if dmabuf {
                            "linear DMA-BUF"
                        } else {
                            "shared memory"
                        },
                        rate.num,
                        rate.denom,
                        max.num,
                        max.denom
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
                let memory_types = if dmabuf {
                    1 << spa::sys::SPA_DATA_DmaBuf
                } else {
                    (1 << spa::sys::SPA_DATA_MemPtr) | (1 << spa::sys::SPA_DATA_MemFd)
                };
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
        .remove_buffer(|_, reader, buffer| {
            // SAFETY: the callback receives a live PipeWire buffer being removed.
            let spa_buffer = unsafe { (*buffer).buffer };
            reader.mappings.remove(&spa_buffer.cast_const());
        })
        .process(move |stream, reader| {
            if process_error.borrow().is_some() {
                return;
            }
            // SAFETY: this buffer belongs to this stream, and is returned to
            // the same stream exactly once, after copying the borrowed pixels.
            while !frame_source.is_closed() {
                unsafe {
                    let raw = stream.dequeue_raw_buffer();
                    if raw.is_null() {
                        return;
                    }
                    let at = Instant::now();
                    let clock = clock_gettime(ClockId::Monotonic);
                    let dequeue_monotonic_ns = clock.tv_sec * 1_000_000_000 + clock.tv_nsec;
                    let roi = frame_source.roi();
                    let result = (*raw)
                        .buffer
                        .as_ref()
                        .context("missing SPA video buffer")
                        .and_then(|buffer| {
                            read_frame(buffer, reader, roi, (at, dequeue_monotonic_ns), |size| {
                                frame_source.pixel_buffer(roi, size)
                            })
                        });
                    stream.queue_raw_buffer(raw);
                    match result {
                        Ok(Some((frame, info))) => {
                            if !published.replace(true) {
                                frame_source.set_buffer_info(info);
                            }
                            frame_source.publish(roi, frame);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            *process_error.borrow_mut() = Some(error);
                            return;
                        }
                    }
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
    let mut formats = Vec::new();
    if prefer_dmabuf {
        let mut format = format.clone();
        format.properties.push(spa::pod::Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: spa::pod::PropertyFlags::from_bits_retain(
                spa::sys::SPA_POD_PROP_FLAG_MANDATORY | spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE,
            ),
            value: Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Enum {
                    default: 0,
                    alternatives: vec![0],
                },
            ))),
        });
        push_format_options(&mut formats, format)?;
    }
    if mode != Mode::DmaBuf {
        push_format_options(&mut formats, format)?;
    }
    let mut formats = formats
        .iter()
        .map(|bytes| pod(bytes))
        .collect::<Result<Vec<_>>>()?;
    stream.connect(
        spa::utils::Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut formats,
    )?;
    let started = Instant::now();
    while !source.is_closed() {
        main_loop.loop_().iterate(Duration::from_millis(50));
        if let Some(error) = failure.borrow_mut().take() {
            return Err(error);
        }
        if prefer_dmabuf && !has_frame.get() && started.elapsed() >= Duration::from_secs(2) {
            anyhow::bail!("timed out waiting for the first PipeWire frame");
        }
    }
    Ok(())
}

fn push_format_options(formats: &mut Vec<Vec<u8>>, format: spa::pod::Object) -> Result<()> {
    // SPA picks the first compatible enum value when a compositor offers a range.
    // Keep the compositor's defaults available when no high-refresh value matches.
    let rates = [
        1000, 960, 750, 600, 540, 500, 480, 400, 360, 300, 280, 270, 260, 240, 200, 180, 165, 160,
        144, 120,
    ];
    let mut fast = format.clone();
    fast.properties.push(Property {
        key: FormatProperties::VideoMaxFramerate.as_raw(),
        flags: PropertyFlags::from_bits_retain(spa::sys::SPA_POD_PROP_FLAG_DROP),
        value: Value::Choice(ChoiceValue::Fraction(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Enum {
                default: Fraction {
                    num: rates[0],
                    denom: 1,
                },
                alternatives: rates
                    .into_iter()
                    .flat_map(|num| {
                        [
                            Fraction { num, denom: 1 },
                            Fraction {
                                num: num * 1000,
                                denom: 1001,
                            },
                        ]
                    })
                    .collect(),
            },
        ))),
    });
    formats.push(serialize(fast)?);
    formats.push(serialize(format)?);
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

struct DmaBufMapping {
    address: NonNull<c_void>,
    length: usize,
}

impl DmaBufMapping {
    fn new(fd: BorrowedFd<'_>, length: usize) -> Result<Self> {
        ensure!(
            length <= isize::MAX as usize,
            "DMA-BUF mapping is too large"
        );
        ensure!(
            seek(fd, SeekFrom::End(0)).context("get DMA-BUF size")? >= length as u64,
            "DMA-BUF is smaller than the PipeWire plane"
        );
        // SAFETY: request a read-only shared mapping of the validated DMA-BUF range.
        let mapping = unsafe {
            mmap(
                std::ptr::null_mut(),
                length,
                ProtFlags::READ,
                MapFlags::SHARED,
                fd,
                0,
            )
        }
        .context("map linear DMA-BUF")?;
        let Some(mapping) = NonNull::new(mapping) else {
            // SAFETY: mmap returned this mapping and its length is still valid.
            let _ = unsafe { munmap(mapping, length) };
            anyhow::bail!("DMA-BUF mapped to a null address");
        };
        Ok(Self {
            address: mapping,
            length,
        })
    }
}

impl Drop for DmaBufMapping {
    fn drop(&mut self) {
        // SAFETY: this object owns the address range returned by mmap.
        let _ = unsafe { munmap(self.address.as_ptr(), self.length) };
    }
}

struct DmaBufRead<'a> {
    fd: BorrowedFd<'a>,
    mapping: &'a DmaBufMapping,
    reading: bool,
}

impl<'a> DmaBufRead<'a> {
    // linux/dma-buf.h uses an _IOW ioctl carrying a single u64 of access flags.
    const READ: u64 = 1;
    const END: u64 = 1 << 2;

    fn new(fd: BorrowedFd<'a>, mapping: &'a DmaBufMapping) -> Result<Self> {
        // With no explicit synchronization metadata negotiated, wait for the implicit write fence.
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        poll(
            &mut fds,
            Some(&Timespec {
                tv_sec: 0,
                tv_nsec: 100_000_000,
            }),
        )
        .context("wait for DMA-BUF readiness")?;
        let ready = fds[0].revents();
        ensure!(
            ready.contains(PollFlags::IN) && !ready.intersects(PollFlags::ERR | PollFlags::HUP),
            "DMA-BUF was not ready to read"
        );
        let mut access = Self {
            fd,
            mapping,
            reading: false,
        };
        access.sync(Self::READ).context("begin DMA-BUF CPU read")?;
        access.reading = true;
        Ok(access)
    }

    fn sync(&self, flags: u64) -> rustix::io::Result<()> {
        let deadline = Instant::now() + Duration::from_millis(100);
        loop {
            // SAFETY: the descriptor is a live DMA-BUF and this ioctl takes a u64 flags value.
            match unsafe {
                ioctl(
                    self.fd,
                    Setter::<{ opcode::write::<u64>(b'b', 0) }, u64>::new(flags),
                )
            } {
                Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN)
                    if Instant::now() < deadline =>
                {
                    std::thread::yield_now();
                }
                result => return result,
            }
        }
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping stays live and CPU read access has started.
        unsafe {
            std::slice::from_raw_parts(self.mapping.address.as_ptr().cast(), self.mapping.length)
        }
    }

    fn finish(mut self) -> Result<()> {
        self.sync(Self::READ | Self::END)
            .context("end DMA-BUF CPU read")?;
        self.reading = false;
        Ok(())
    }
}

impl Drop for DmaBufRead<'_> {
    fn drop(&mut self) {
        if self.reading {
            let _ = self.sync(Self::READ | Self::END);
        }
    }
}

/// The dequeued PipeWire buffer and all its metadata must remain valid.
unsafe fn read_frame(
    buffer: &spa::sys::spa_buffer,
    reader: &mut Reader,
    roi: Option<Roi>,
    (dequeued_at, dequeue_monotonic_ns): (Instant, i64),
    pixel_buffer: impl FnOnce(usize) -> Vec<u8>,
) -> Result<Option<(Frame, BufferInfo)>> {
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

    let mut source_timing = None;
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
                reader.last_source_pts_ns = None;
                return Ok(None);
            }
            if let Some(previous) = reader.last_source_sequence {
                reader.dropped += header.seq.saturating_sub(previous).saturating_sub(1);
            }
            reader.last_source_sequence = Some(header.seq);
            if header.flags & spa::sys::SPA_META_HEADER_FLAG_DISCONT != 0 {
                reader.last_source_pts_ns = None;
            }
            source_timing = reader.source_timing(header.pts, dequeue_monotonic_ns);
        } else {
            reader.last_source_pts_ns = None;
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
    let is_dmabuf = data.type_ == spa::sys::SPA_DATA_DmaBuf;
    ensure!(
        *reader.dmabuf.get_or_insert(is_dmabuf) == is_dmabuf,
        "PipeWire changed buffer type during capture"
    );
    let mut dma = None;
    let raw = if is_dmabuf {
        ensure!(
            format.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER != 0
                && format.modifier() == 0,
            "DMA-BUF video plane is not linear"
        );
        let fd = i32::try_from(data.fd)?;
        ensure!(fd >= 0, "missing DMA-BUF descriptor");
        // SAFETY: PipeWire retains the plane descriptor until it gets the dequeued buffer back.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let offset = data.mapoffset as usize;
        let length = offset
            .checked_add(max_size)
            .context("DMA-BUF plane size overflow")?;
        use std::collections::hash_map::Entry;
        let mapping = match reader.mappings.entry(std::ptr::from_ref(buffer)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(DmaBufMapping::new(fd, length)?),
        };
        ensure!(mapping.length == length, "DMA-BUF plane size changed");
        let access = DmaBufRead::new(fd, mapping)?;
        let read = dma.insert(access);
        &read.bytes()[offset + start..offset + start + size]
    } else {
        ensure!(
            !data.data.is_null(),
            "PipeWire video plane is not CPU-mapped"
        );
        // SAFETY: the shared-memory plane is mapped for maxsize bytes and validated above.
        unsafe { std::slice::from_raw_parts(data.data.cast::<u8>().add(start), size) }
    };
    // In DMA-BUF mode the compositor can queue a frame before its write fence signals.
    let (at, info) = if is_dmabuf {
        (
            Instant::now(),
            BufferInfo {
                memory_type: "dmabuf-linear",
                time_basis: "monotonic/pipewire-cpu-ready",
            },
        )
    } else {
        (
            dequeued_at,
            BufferInfo {
                memory_type: "shared-memory",
                time_basis: "monotonic/pipewire-dequeue",
            },
        )
    };
    let bgr = matches!(format.format(), VideoFormat::BGRx | VideoFormat::BGRA);
    let x = crop.x + roi.x;
    let y = crop.y + roi.y;
    let mut pixels = pixel_buffer(roi.width * roi.height);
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
    if let Some(dma) = dma {
        dma.finish()?;
    }
    let gap_ns = reader
        .last_at
        .replace(at)
        .map(|last| ns(at.duration_since(last)));
    Ok(Some((
        Frame {
            width: roi.width,
            height: roi.height,
            pixels,
            at,
            gap_ns,
            read_ns: ns(dequeued_at.elapsed()),
            dropped: reader.dropped,
            source_timing,
            screen_refresh_hz: {
                let rate = format.framerate();
                (rate.num > 0 && rate.denom > 0).then_some(rate.num as f64 / rate.denom as f64)
            },
        },
        info,
    )))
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
    fn reports_source_pts_and_gaps_only_for_valid_progressing_timestamps() {
        let mut reader = Reader::default();
        let first = reader.source_timing(10_000_000, 12_000_000).unwrap();
        assert_eq!(first.dequeue_monotonic_ns, 12_000_000);
        assert_eq!(first.pts_ns, 10_000_000);
        assert_eq!(first.gap_ns, None);
        let next = reader.source_timing(26_000_000, 30_000_000).unwrap();
        assert_eq!(next.gap_ns, Some(16_000_000));
        assert_eq!(
            reader.source_timing(26_000_000, 32_000_000).unwrap().gap_ns,
            None
        );
        assert!(reader.source_timing(i64::MIN, 33_000_000).is_none());
        assert_eq!(
            reader.source_timing(40_000_000, 41_000_000).unwrap().gap_ns,
            None
        );
    }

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
        let (frame, info) = unsafe {
            read_frame(
                &buffer,
                &mut reader,
                None,
                (Instant::now(), 0),
                Vec::with_capacity,
            )
        }
        .unwrap()
        .unwrap();
        assert_eq!(info.memory_type, "shared-memory");
        assert_eq!(info.time_basis, "monotonic/pipewire-dequeue");
        assert_eq!((frame.width, frame.height), (1, 1));
        assert_eq!(frame.pixels, [76]);
        // SAFETY: the chunk remains owned by this test; its resized view
        // still points to live buffer storage.
        unsafe {
            (*data.chunk).size = 16;
            assert!(
                read_frame(
                    &buffer,
                    &mut reader,
                    None,
                    (Instant::now(), 0),
                    Vec::with_capacity
                )
                .is_err()
            );
        }
    }
}
