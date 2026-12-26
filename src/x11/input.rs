use super::{Monitor, root_for_window};
use crate::{
    input::{Key, Keyboard},
    vision::Roi,
};
use anyhow::{Context, Result, ensure};
use std::{
    borrow::Cow,
    ptr::{self, NonNull},
    time::Instant,
};
use x11rb::{
    CURRENT_TIME,
    connection::{Connection, RequestConnection},
    properties::WmClass,
    protocol::{
        Event,
        randr::{self, ConnectionExt as _},
        xkb::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _},
        xtest::{self, ConnectionExt as _},
    },
    x11_utils::Serialize,
    xcb_ffi::XCBConnection,
};
use xkbcommon_dl::{
    XKB_MOD_NAME_SHIFT, XkbCommon,
    x11::{
        XkbCommonX11, xkb_x11_setup_xkb_extension_flags::XKB_X11_SETUP_XKB_EXTENSION_NO_FLAGS,
        xkbcommon_x11_option,
    },
    xkb_context_flags::XKB_CONTEXT_NO_FLAGS,
    xkb_keymap,
    xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
    xkb_state, xkb_state_component as Component, xkbcommon_option,
};

const PERIOD: u32 = 0x2e;
const BACKSPACE: u32 = 0xff08;
const SHIFT_LEFT: u32 = 0xffe1;
const SHIFT_RIGHT: u32 = 0xffe2;

pub(super) struct Input {
    connection: XCBConnection,
    focus: xproto::Window,
    window: xproto::Window,
    window_region: Roi,
    monitor: Monitor,
    layout: Layout,
}

impl Input {
    pub(super) fn new(
        connection: XCBConnection,
        previous_focus: xproto::Window,
    ) -> Result<(Self, Option<String>)> {
        let focus = connection.get_input_focus()?.reply()?.focus;
        ensure!(
            focus > u32::from(xproto::InputFocus::POINTER_ROOT) && focus != previous_focus,
            "switch to a separate editor window before the countdown ends"
        );
        ensure!(
            connection
                .extension_information(xtest::X11_EXTENSION_NAME)?
                .is_some(),
            "the X11 server must support the XTEST extension to send keys"
        );
        // The focus can belong to a small child window inside the editor.
        let mut window = focus;
        let mut ancestors = Vec::new();
        loop {
            ancestors.push(window);
            let tree = connection.query_tree(window)?.reply()?;
            ensure!(
                tree.parent != 0,
                "switch to a separate editor window before the countdown ends"
            );
            if tree.parent == tree.root {
                break;
            }
            window = tree.parent;
        }
        let (root, window_region) = root_for_window(&connection, window)?;
        if connection
            .extension_information(randr::X11_EXTENSION_NAME)?
            .is_some()
        {
            connection
                .randr_select_input(
                    root,
                    randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE,
                )?
                .check()?;
        }
        let monitor = Monitor::select(&connection, root, window_region)?;
        let layout = Layout::new(&connection)?;
        // The window manager's outer frame may wrap the client that owns WM_CLASS.
        let name = ancestors.into_iter().rev().find_map(|window| {
            let property = WmClass::get(&connection, window).ok()?.reply().ok()??;
            [property.class(), property.instance()]
                .into_iter()
                .find_map(|value| {
                    // ICCCM defines STRING as Latin-1, but some clients send UTF-8.
                    let text = match std::str::from_utf8(value) {
                        Ok(text) => Cow::Borrowed(text),
                        Err(_) => Cow::Owned(value.iter().copied().map(char::from).collect()),
                    };
                    let name = text.trim();
                    (!name.is_empty() && !name.chars().any(char::is_control))
                        .then(|| name.to_owned())
                })
        });
        Ok((
            Self {
                connection,
                focus,
                window,
                window_region,
                monitor,
                layout,
            },
            name,
        ))
    }

    pub(super) fn monitor(&self) -> Monitor {
        self.monitor
    }
}

impl Keyboard for Input {
    async fn press(&mut self, key: Key) -> Result<Instant> {
        let connection = &self.connection;
        let focus = connection.get_input_focus()?;
        let held = connection.query_keymap()?;
        ensure!(
            focus.reply()?.focus == self.focus,
            "editor focus changed; stopped sending keys"
        );
        let held = held.reply()?.keys;
        ensure!(
            root_for_window(connection, self.window)? == (self.monitor.root, self.window_region),
            "the X11 editor window geometry changed; stopped sending keys"
        );
        let (code, shift) = self.layout.key(connection, key)?;
        for key in [Some(code), shift].into_iter().flatten() {
            let index = usize::from(key);
            ensure!(
                held[index / 8] & (1 << (index % 8)) == 0,
                "release the test key before measuring"
            );
        }
        ensure!(
            connection.get_input_focus()?.reply()?.focus == self.focus,
            "editor focus changed; stopped sending keys"
        );
        while let Some(event) = connection.poll_for_event()? {
            match event {
                // The first XTEST key can trigger a new-keyboard notification
                // even when the core device and all key mappings are identical.
                Event::XkbNewKeyboardNotify(event)
                    if event.old_device_id == event.device_id
                        && u16::from(event.device_id) == self.layout.map_request.device_spec
                        && map_snapshot(connection, self.layout.map_request)?
                            == self.layout.initial_map => {}
                Event::XkbMapNotify(_) | Event::XkbNewKeyboardNotify(_) => {
                    anyhow::bail!("the X11 keyboard mapping changed; stopped sending keys")
                }
                Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_) => {
                    anyhow::bail!("the X11 display configuration changed; stopped sending keys")
                }
                _ => {}
            }
        }
        let events = [
            (xproto::KEY_PRESS_EVENT, shift),
            (xproto::KEY_PRESS_EVENT, Some(code)),
            (xproto::KEY_RELEASE_EVENT, Some(code)),
            (xproto::KEY_RELEASE_EVENT, shift),
        ];
        let sent = Instant::now();
        let mut pending = Vec::with_capacity(events.len());
        for (event, code) in events {
            if let Some(code) = code {
                pending.push(connection.xtest_fake_input(
                    event,
                    code,
                    CURRENT_TIME,
                    self.monitor.root,
                    0,
                    0,
                    0,
                )?);
            }
        }
        // Queue the entire sequence before checking it, including all releases.
        connection.flush()?;
        let mut result = Ok(());
        for request in pending {
            result = result.and(request.check());
        }
        result.context("send X11 XTEST keyboard input")?;
        Ok(sent)
    }
}

struct Layout {
    xkb: &'static XkbCommon,
    x11: &'static XkbCommonX11,
    keymap: NonNull<xkb_keymap>,
    map_request: xkb::GetMapRequest,
    initial_map: Vec<u8>,
}

fn map_snapshot(connection: &XCBConnection, request: xkb::GetMapRequest) -> Result<Vec<u8>> {
    let mut reply = connection.send_trait_request_with_reply(request)?.reply()?;
    // Only the request sequence should differ for equivalent maps.
    reply.sequence = 0;
    Ok(reply.serialize())
}

impl Layout {
    fn new(connection: &XCBConnection) -> Result<Self> {
        let xkb = xkbcommon_option().context("load libxkbcommon for X11 keyboard input")?;
        let x11 = xkbcommon_x11_option().context("load libxkbcommon-x11 for X11 keyboard input")?;
        let raw = connection.get_raw_xcb_connection();
        // SAFETY: the XCB connection is live and version/event outputs are optional.
        let device = unsafe {
            ensure!(
                (x11.xkb_x11_setup_xkb_extension)(
                    raw,
                    1,
                    0,
                    XKB_X11_SETUP_XKB_EXTENSION_NO_FLAGS,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut()
                ) != 0,
                "the X11 server must support the XKEYBOARD extension"
            );
            let device = (x11.xkb_x11_get_core_keyboard_device_id)(raw);
            ensure!(device >= 0, "could not find the X11 core keyboard");
            device
        };
        let parts = xkb::MapPart::KEY_TYPES
            | xkb::MapPart::KEY_SYMS
            | xkb::MapPart::MODIFIER_MAP
            | xkb::MapPart::KEY_ACTIONS
            | xkb::MapPart::VIRTUAL_MODS
            | xkb::MapPart::VIRTUAL_MOD_MAP;
        let map_request = xkb::GetMapRequest {
            device_spec: u16::try_from(device)?,
            full: parts | xkb::MapPart::EXPLICIT_COMPONENTS | xkb::MapPart::KEY_BEHAVIORS,
            ..Default::default()
        };
        connection
            .xkb_select_events(
                map_request.device_spec,
                xkb::EventType::default(),
                xkb::EventType::MAP_NOTIFY | xkb::EventType::NEW_KEYBOARD_NOTIFY,
                parts,
                parts,
                &xkb::SelectEventsAux::default(),
            )?
            .check()
            .context("watch for X11 keyboard mapping changes")?;
        let initial_map = map_snapshot(connection, map_request)?;
        // SAFETY: the connection is live, and a successful keymap keeps its own context reference.
        let keymap = unsafe {
            let context = NonNull::new((xkb.xkb_context_new)(XKB_CONTEXT_NO_FLAGS))
                .context("create XKB context")?;
            let keymap = (x11.xkb_x11_keymap_new_from_device)(
                context.as_ptr(),
                raw,
                device,
                XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            (xkb.xkb_context_unref)(context.as_ptr());
            NonNull::new(keymap).context("read the X11 keyboard layout")?
        };
        Ok(Self {
            xkb,
            x11,
            keymap,
            map_request,
            initial_map,
        })
    }

    fn key(&self, connection: &XCBConnection, key: Key) -> Result<(u8, Option<u8>)> {
        // SAFETY: the connection and keymap are live. State owns its reference to the keymap.
        let state = unsafe {
            (self.x11.xkb_x11_state_new_from_device)(
                self.keymap.as_ptr(),
                connection.get_raw_xcb_connection(),
                i32::from(self.map_request.device_spec),
            )
        };
        let state = State {
            xkb: self.xkb,
            state: NonNull::new(state).context("read X11 keyboard state")?,
        };
        let (wanted, name) = match key {
            Key::Period => (PERIOD, "period"),
            Key::Backspace => (BACKSPACE, "Backspace"),
        };
        let setup = connection.setup();
        let mut codes = setup.min_keycode..=setup.max_keycode;
        let xkb = self.xkb;
        let raw = state.state.as_ptr();
        // SAFETY: these calls access only the local state and its live keymap.
        unsafe {
            let active = Component::XKB_STATE_MODS_DEPRESSED | Component::XKB_STATE_MODS_LATCHED;
            ensure!(
                (xkb.xkb_state_serialize_mods)(raw, active) == 0,
                "release modifier keys before measuring"
            );
            let sym = |code| (xkb.xkb_state_key_get_one_sym)(raw, u32::from(code));
            if let Some(code) = codes.clone().find(|&code| sym(code) == wanted) {
                return Ok((code, None));
            }
            if wanted == PERIOD {
                let shift_index = (xkb.xkb_keymap_mod_get_index)(
                    self.keymap.as_ptr(),
                    XKB_MOD_NAME_SHIFT.as_ptr().cast(),
                );
                let modifiers = connection.get_modifier_mapping()?.reply()?.keycodes;
                // The first eighth of the core modifier map contains Shift keys.
                let shift = modifiers[..modifiers.len() / 8]
                    .iter()
                    .copied()
                    .find(|&code| matches!(sym(code), SHIFT_LEFT | SHIFT_RIGHT));
                if let Some(shift) = shift
                    && let Some(mask) = 1_u32.checked_shl(shift_index)
                {
                    let locked =
                        (xkb.xkb_state_serialize_mods)(raw, Component::XKB_STATE_MODS_LOCKED);
                    let group = (xkb.xkb_state_serialize_layout)(
                        raw,
                        Component::XKB_STATE_LAYOUT_EFFECTIVE,
                    );
                    (xkb.xkb_state_update_mask)(raw, mask, 0, locked, 0, 0, group);
                    if let Some(code) = codes.find(|&code| sym(code) == wanted) {
                        return Ok((code, Some(shift)));
                    }
                }
            }
        }
        anyhow::bail!("the active X11 keyboard layout has no {name} key with at most Shift")
    }
}

impl Drop for Layout {
    fn drop(&mut self) {
        // SAFETY: this is the owned reference obtained at construction.
        unsafe { (self.xkb.xkb_keymap_unref)(self.keymap.as_ptr()) };
    }
}

struct State {
    xkb: &'static XkbCommon,
    state: NonNull<xkb_state>,
}

impl Drop for State {
    fn drop(&mut self) {
        // SAFETY: this is the owned reference obtained from libxkbcommon-x11.
        unsafe { (self.xkb.xkb_state_unref)(self.state.as_ptr()) };
    }
}
