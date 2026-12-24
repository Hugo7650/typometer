use super::Monitor;
use crate::input::{Key, Keyboard};
use anyhow::{Context, Result, ensure};
use std::{io, ptr, time::Instant};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
            KEYEVENTF_KEYUP, SendInput, VK_BACK, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
            VkKeyScanExW,
        },
        WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
    },
};

pub(super) struct Input {
    window: HWND,
    thread: u32,
    monitor: Monitor,
}

impl Input {
    pub(super) fn new(console: HWND) -> Result<Self> {
        // SAFETY: the foreground window handle is borrowed from User32.
        let window = unsafe { GetForegroundWindow() };
        ensure!(
            !window.is_null() && window != console,
            "switch to a separate editor window before the countdown ends"
        );
        let thread = unsafe { GetWindowThreadProcessId(window, ptr::null_mut()) };
        ensure!(thread != 0, "the editor window no longer exists");
        Ok(Self {
            window,
            thread,
            monitor: Monitor::window(window)?,
        })
    }

    pub(super) fn monitor(&self) -> Monitor {
        self.monitor
    }

    fn verify_target(&self) -> Result<()> {
        // SAFETY: these functions query the recorded window without dereferencing its handle.
        let foreground = unsafe { GetForegroundWindow() };
        ensure!(
            foreground == self.window,
            "editor focus changed; stopped sending keys"
        );
        ensure!(
            unsafe { GetWindowThreadProcessId(self.window, ptr::null_mut()) } == self.thread
                && Monitor::window(self.window)? == self.monitor,
            "the editor window or its display geometry changed"
        );
        Ok(())
    }
}

impl Keyboard for Input {
    async fn press(&mut self, key: Key) -> Result<Instant> {
        self.verify_target()?;
        // SAFETY: querying async key state and the editor thread's layout
        // does not alter physical keyboard state.
        for modifier in [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN] {
            ensure!(
                unsafe { GetAsyncKeyState(i32::from(modifier)) } >= 0,
                "release modifier keys before measuring"
            );
        }
        let (vk, shifted) = match key {
            Key::Backspace => (VK_BACK, false),
            Key::Period => {
                let layout = unsafe { GetKeyboardLayout(self.thread) };
                ensure!(
                    !layout.is_null(),
                    "the editor keyboard layout is unavailable"
                );
                period_key(unsafe { VkKeyScanExW(u16::from(b'.'), layout) })?
            }
        };
        ensure!(
            unsafe { GetAsyncKeyState(i32::from(vk)) } >= 0,
            "release the test key before measuring"
        );
        let events = [
            keyboard_event(VK_SHIFT, false),
            keyboard_event(vk, false),
            keyboard_event(vk, true),
            keyboard_event(VK_SHIFT, true),
        ];
        let events = if shifted { &events[..] } else { &events[1..3] };
        self.verify_target()?;
        let sent = Instant::now();
        let inserted = submit(events);
        if inserted != events.len() {
            let error = io::Error::last_os_error();
            let (release_key, release_shift) = partial_releases(shifted, inserted);
            if release_key {
                submit(&[keyboard_event(vk, true)]);
            }
            if release_shift {
                submit(&[keyboard_event(VK_SHIFT, true)]);
            }
            return Err(error).context(format!(
                "Windows SendInput accepted {inserted}/{} events; verify that the editor runs at the same privilege level",
                events.len()
            ));
        }
        Ok(sent)
    }
}

fn period_key(mapping: i16) -> Result<(u16, bool)> {
    ensure!(
        mapping != -1,
        "the current Windows keyboard layout has no period key mapping"
    );
    let modifiers = (mapping as u16) >> 8;
    ensure!(
        modifiers <= 1,
        "the period key requires a modifier other than Shift in the current layout"
    );
    Ok(((mapping as u16) & 0xff, modifiers == 1))
}

fn partial_releases(shifted: bool, inserted: usize) -> (bool, bool) {
    if shifted {
        (inserted == 2, (1..4).contains(&inserted))
    } else {
        (inserted == 1, false)
    }
}

fn keyboard_event(key: u16, released: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                dwFlags: if released { KEYEVENTF_KEYUP } else { 0 },
                ..Default::default()
            },
        },
    }
}

fn submit(events: &[INPUT]) -> usize {
    // SAFETY: the input slice remains valid for the duration of the call.
    unsafe {
        SendInput(
            events.len() as u32,
            events.as_ptr(),
            size_of::<INPUT>() as i32,
        ) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_period_layout_and_pairs_partial_input() -> Result<()> {
        assert_eq!(period_key(0x00be)?, (0xbe, false));
        assert_eq!(period_key(0x01be)?, (0xbe, true));
        assert!(period_key(0x06be).is_err());
        assert!(period_key(-1).is_err());
        assert_eq!(partial_releases(true, 0), (false, false));
        assert_eq!(partial_releases(true, 1), (false, true));
        assert_eq!(partial_releases(true, 2), (true, true));
        assert_eq!(partial_releases(true, 3), (false, true));
        assert_eq!(partial_releases(false, 1), (true, false));
        Ok(())
    }
}
