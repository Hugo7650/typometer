use crate::input::Key;
use anyhow::{Context, Result, bail, ensure};
use futures_util::{FutureExt, StreamExt};
use reis::{
    PendingRequestResult, ei,
    event::{Device, DeviceCapability, EiEvent, EiEventConverter, KeyboardModifiers},
    tokio::EiEventStream,
};
use std::{
    fs::File,
    io::Read,
    os::{fd::OwnedFd, unix::net::UnixStream},
    ptr::NonNull,
    time::Instant,
};
use xkbcommon_dl as xkb;

pub struct Keyboard {
    events: EiEventStream,
    converter: EiEventConverter,
    device: Option<Device>,
    keymap: Option<Keymap>,
    modifiers: Option<KeyboardModifiers>,
}

impl Keyboard {
    pub async fn connect(fd: OwnedFd) -> Result<Self> {
        let context = ei::Context::new(UnixStream::from(fd))?;
        let mut events = EiEventStream::new(context.clone())?;
        let handshake =
            reis::tokio::ei_handshake(&mut events, "typometer", ei::handshake::ContextType::Sender)
                .await?;
        let mut input = Self {
            events,
            converter: EiEventConverter::new(&context, handshake),
            device: None,
            keymap: None,
            modifiers: None,
        };
        while input.device.is_none() {
            let message = input
                .events
                .next()
                .await
                .context("EIS connection closed")??;
            input.handle(message)?;
        }
        Ok(input)
    }

    fn handle(&mut self, message: PendingRequestResult<ei::Event>) -> Result<()> {
        match message {
            PendingRequestResult::Request(event) => self.converter.handle_event(event)?,
            _ => bail!("invalid EIS event"),
        }
        while let Some(event) = self.converter.next_event() {
            match event {
                EiEvent::SeatAdded(event) => {
                    event.seat.bind_capabilities(&[DeviceCapability::Keyboard])
                }
                EiEvent::DeviceResumed(event)
                    if self.device.is_none()
                        && event.device.has_capability(DeviceCapability::Keyboard) =>
                {
                    let keymap = event
                        .device
                        .keymap()
                        .context("EIS did not supply a keyboard map")?;
                    self.keymap = Some(Keymap::new(keymap)?);
                    event.device.device().start_emulating(event.serial, 1);
                    self.device = Some(event.device);
                }
                EiEvent::DevicePaused(event) if self.device.as_ref() == Some(&event.device) => {
                    self.device = None;
                    bail!("EIS keyboard was paused");
                }
                EiEvent::DeviceRemoved(event) if self.device.as_ref() == Some(&event.device) => {
                    self.device = None;
                    bail!("EIS keyboard was removed");
                }
                EiEvent::KeyboardModifiers(event)
                    if event.device.has_capability(DeviceCapability::Keyboard) =>
                {
                    self.modifiers = Some(event);
                }
                EiEvent::Disconnected(event) => {
                    self.device = None;
                    bail!("EIS disconnected: {}", event.explanation);
                }
                _ => {}
            }
        }
        self.converter.connection().flush()?;
        Ok(())
    }

    pub fn press(&mut self, key: Key) -> Result<Instant> {
        while let Some(message) = self.events.next().now_or_never() {
            self.handle(message.context("EIS connection closed")??)?;
        }
        let device = self
            .device
            .as_ref()
            .context("EIS keyboard is unavailable")?;
        let keyboard = device
            .interface::<ei::Keyboard>()
            .context("missing EIS keyboard interface")?;
        let key = self
            .keymap
            .as_ref()
            .context("missing EIS keymap")?
            .keycode(
                key,
                self.modifiers
                    .as_ref()
                    .filter(|event| &event.device == device),
            )?;
        let serial = self.converter.connection().serial();
        let sent = Instant::now();
        keyboard.key(key, ei::keyboard::KeyState::Press);
        device.device().frame(serial, monotonic_us());
        keyboard.key(key, ei::keyboard::KeyState::Released);
        device.device().frame(serial, monotonic_us());
        self.converter.connection().flush()?;
        Ok(sent)
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        if let Some(device) = &self.device {
            device
                .device()
                .stop_emulating(self.converter.connection().serial());
            let _ = self.converter.connection().flush();
        }
    }
}

fn monotonic_us() -> u64 {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (time.tv_sec as u64) * 1_000_000 + (time.tv_nsec as u64) / 1000
}

struct Keymap {
    api: &'static xkb::XkbCommon,
    map: NonNull<xkb::xkb_keymap>,
}

impl Keymap {
    fn new(keymap: &reis::event::Keymap) -> Result<Self> {
        ensure!(
            keymap.type_ == ei::keyboard::KeymapType::Xkb,
            "unsupported EIS keymap type"
        );
        ensure!(
            (1..=1_048_576).contains(&keymap.size),
            "invalid EIS keymap size"
        );
        let mut buffer = vec![0; keymap.size as usize];
        File::from(keymap.fd.try_clone()?).read_exact(&mut buffer)?;
        let api = xkb::xkbcommon_option()
            .context("libxkbcommon.so.0 is needed for EIS keyboard layouts")?;
        // SAFETY: the FFI receives a bounded byte slice and its length. The
        // context owns no keys and can be released after keymap construction.
        let map = unsafe {
            let context = NonNull::new((api.xkb_context_new)(
                xkb::xkb_context_flags::XKB_CONTEXT_NO_FLAGS,
            ))
            .context("could not create XKB context")?;
            let length = buffer.strip_suffix(&[0]).map_or(buffer.len(), <[u8]>::len);
            let map = (api.xkb_keymap_new_from_buffer)(
                context.as_ptr(),
                buffer.as_ptr().cast(),
                length,
                xkb::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkb::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            (api.xkb_context_unref)(context.as_ptr());
            NonNull::new(map).context("invalid EIS XKB keymap")?
        };
        Ok(Self { api, map })
    }

    fn keycode(&self, key: Key, modifiers: Option<&KeyboardModifiers>) -> Result<u32> {
        let api = self.api;
        if let Some(event) = modifiers {
            ensure!(
                event.depressed == 0 && event.latched == 0,
                "release modifier keys before measuring"
            );
        }
        // SAFETY: the live keymap stays valid throughout the temporary state.
        unsafe {
            let state = NonNull::new((api.xkb_state_new)(self.map.as_ptr()))
                .context("could not create XKB state")?;
            if let Some(event) = modifiers {
                (api.xkb_state_update_mask)(state.as_ptr(), 0, 0, event.locked, 0, 0, event.group);
            }
            let first = (api.xkb_keymap_min_keycode)(self.map.as_ptr()).max(8);
            let last = (api.xkb_keymap_max_keycode)(self.map.as_ptr());
            let key = (first..=last).find(|&code| {
                (api.xkb_state_key_get_one_sym)(state.as_ptr(), code) == key.keysym() as u32
            });
            (api.xkb_state_unref)(state.as_ptr());
            Ok(key.context(
                "current EIS keyboard layout cannot send the requested key without modifiers",
            )? - 8)
        }
    }
}

impl Drop for Keymap {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the reference from construction.
        unsafe { (self.api.xkb_keymap_unref)(self.map.as_ptr()) };
    }
}
