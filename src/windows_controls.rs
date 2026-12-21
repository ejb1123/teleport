//! Per-session input state for a locally enabled Windows host. The clipboard
//! has a separate capability and is touched only by an explicit transfer.
use crate::protocol::{Event, MAX_TEXT};
use anyhow::{Context, Result, ensure};

unsafe extern "C" {
    fn tp_win_key(scan: u16, vk: u16, extended: i32, down: i32) -> i32;
    fn tp_win_button(button: i32, down: i32) -> i32;
    fn tp_win_move(x: i32, y: i32, absolute: i32) -> i32;
    fn tp_win_scroll(amount: i32, horizontal: i32) -> i32;
    fn tp_win_clipboard_read(dst: *mut u16, capacity: usize) -> i32;
    fn tp_win_clipboard_write(src: *const u16, units: usize) -> i32;
}

/// Linux evdev key numbers are Set 1 scan codes through the main keypad.
/// Navigation keys have the same base scan as keypad keys, with an E0 prefix.
/// Use virtual keys for Pause and Print Screen's multi-byte sequences.
fn windows_key(code: u16) -> Option<(u16, u16, bool)> {
    let scan = match code {
        1..=68 | 70..=83 | 86..=88 => return Some((code, 0, false)),
        69 => 0x45,                          // Num Lock
        96 => 0x1c,                          // keypad Enter
        97 => 0x1d,                          // right Control
        98 => 0x35,                          // keypad /
        99 => return Some((0, 0x2c, false)), // VK_SNAPSHOT
        100 => 0x38,                         // right Alt
        102..=111 => {
            [0x47, 0x48, 0x49, 0x4b, 0x4d, 0x4f, 0x50, 0x51, 0x52, 0x53][usize::from(code - 102)]
        }
        117 => return Some((0x59, 0, false)), // keypad =
        119 => return Some((0, 0x13, false)), // VK_PAUSE
        125..=127 => 0x5b + code - 125,       // Windows keys and Menu
        183..=194 => return Some((0, 0x7c + code - 183, false)), // VK_F13..VK_F24
        _ => return None,
    };
    Some((scan, 0, true))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    Key(u16),
    Button(u8),
}

fn sent(ok: i32) -> Result<()> {
    ensure!(ok != 0, "Windows blocked input on the current desktop");
    Ok(())
}

impl Held {
    fn send(self, down: bool) -> Result<()> {
        // SAFETY: the C helpers only accept scalar arguments and synchronously
        // submit one initialized INPUT. No memory is retained.
        match self {
            Self::Key(code) => {
                let (scan, vk, extended) = windows_key(code).context("unsupported Windows key")?;
                sent(unsafe { tp_win_key(scan, vk, extended.into(), down.into()) })
            }
            Self::Button(button) => sent(unsafe { tp_win_button(button.into(), down.into()) }),
        }
    }
}

#[derive(Default)]
pub struct Controls {
    held: Vec<Held>,
    /// Fractional WHEEL_DELTA units, one independent remainder per axis.
    remainder: [f64; 2],
}

impl Controls {
    pub fn new() -> Result<Self> {
        Ok(Self::default())
    }

    fn press(&mut self, action: Held, down: bool) -> Result<()> {
        let index = self.held.iter().position(|&item| item == action);
        match (down, index) {
            (true, None) => {
                action.send(true)?;
                self.held.push(action);
            }
            (false, Some(index)) => {
                action.send(false)?;
                self.held.remove(index);
            }
            // Ignore repeats and never synthesize a release we did not press.
            _ => {}
        }
        Ok(())
    }

    pub fn input(&mut self, event: &Event) -> Result<()> {
        event.validate()?;
        match *event {
            Event::Motion { x, y } | Event::MonitorMotion { index: 0, x, y } => {
                let absolute = |v: f64| (v * 65535.0).round() as i32;
                // SAFETY: finite normalized coordinates checked by validate.
                sent(unsafe { tp_win_move(absolute(x), absolute(y), 1) })?;
            }
            Event::RelativeMotion { dx, dy } => {
                // SAFETY: bounded signed deltas, no pointer arguments.
                sent(unsafe { tp_win_move(dx, dy, 0) })?;
            }
            Event::Button { button, down } => self.press(Held::Button(button), down)?,
            Event::Key { code, down } => self.press(Held::Key(code), down)?,
            Event::Scroll { x, y } => scroll([x * 120, y * 120])?,
            Event::ScrollSmooth { dx, dy, finish } => {
                scroll(self.wheel_units([dx, dy], finish))?;
            }
            Event::ReleaseAll => self.release_all(),
            _ => anyhow::bail!("unsupported Windows input event"),
        }
        Ok(())
    }

    fn wheel_units(&mut self, pixels: [f64; 2], finish: bool) -> [i32; 2] {
        std::array::from_fn(|axis| {
            let total =
                self.remainder[axis] + pixels[axis] * 120.0 / crate::scroll::PIXELS_PER_NOTCH;
            let units = total.round() as i32;
            self.remainder[axis] = if finish {
                0.0
            } else {
                total - f64::from(units)
            };
            units
        })
    }

    pub fn release_all(&mut self) {
        self.remainder = [0.0; 2];
        // Release the chord before its modifiers. Keep failed releases for
        // another attempt on focus loss or when dropping the session.
        for index in (0..self.held.len()).rev() {
            if let Err(error) = self.held[index].send(false) {
                tracing::warn!(%error, "could not release remote input");
            } else {
                self.held.remove(index);
            }
        }
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn scroll(deltas: [i32; 2]) -> Result<()> {
    for (axis, amount) in deltas.into_iter().enumerate() {
        if amount != 0 {
            // SAFETY: signed WHEEL_DELTA units with Windows' up/right signs.
            sent(unsafe { tp_win_scroll(amount, (axis == 0).into()) })?;
        }
    }
    Ok(())
}

pub fn clipboard_read() -> Result<String> {
    let mut buffer = vec![0u16; MAX_TEXT + 1];
    // SAFETY: capacity in UTF-16 units including the required terminator.
    let length = unsafe { tp_win_clipboard_read(buffer.as_mut_ptr(), buffer.len()) };
    ensure!(length != -2, "clipboard text is too long or unterminated");
    let length = usize::try_from(length).context("Windows text clipboard unavailable")?;
    let text = String::from_utf16(&buffer[..length])?;
    ensure!(text.len() <= MAX_TEXT, "clipboard exceeds 64 KiB");
    Ok(text)
}

pub fn clipboard_write(text: &str) -> Result<()> {
    ensure!(
        text.len() <= MAX_TEXT && !text.contains('\0'),
        "invalid clipboard text"
    );
    let buffer: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: the helper copies the entire NUL-terminated buffer while it is live.
    ensure!(
        unsafe { tp_win_clipboard_write(buffer.as_ptr(), buffer.len()) } != 0,
        "Windows clipboard write failed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_keypad_and_extended_keys_are_distinct() {
        assert_eq!(windows_key(28), Some((0x1c, 0, false)));
        assert_eq!(windows_key(96), Some((0x1c, 0, true)));
        assert_eq!(windows_key(97), Some((0x1d, 0, true)));
        assert_eq!(windows_key(105), Some((0x4b, 0, true)));
        assert_eq!(windows_key(75), Some((0x4b, 0, false)));
        assert_eq!(windows_key(119), Some((0, 0x13, false)));
        assert_eq!(windows_key(183), Some((0, 0x7c, false)));
        assert_eq!(windows_key(194), Some((0, 0x87, false)));
        assert!(windows_key(195).is_none());
        assert!(windows_key(0).is_none());
    }

    #[test]
    fn smooth_scroll_conserves_tiny_signed_deltas_on_both_axes() {
        let mut controls = Controls::default();
        let mut sum = [0; 2];
        for _ in 0..500 {
            let [x, y] = controls.wheel_units([0.1, -0.2], false);
            sum[0] += x;
            sum[1] += y;
        }
        assert_eq!(sum, [120, -240]);
        controls.wheel_units([0.17, 0.17], true);
        assert_eq!(controls.remainder, [0.0; 2]);
    }

    #[test]
    #[ignore = "injects input and replaces clipboard text; use an isolated test desktop"]
    fn windows_control_and_clipboard_session() -> Result<()> {
        unsafe extern "system" {
            fn GetAsyncKeyState(key: i32) -> i16;
        }
        // Check the OS state for our own synthetic Shift and middle-button
        // presses, independent of the Rust bookkeeping. Delivery is asynchronous.
        fn check_pressed(key: i32, expected: bool) {
            for _ in 0..100 {
                // SAFETY: this API accepts a scalar virtual-key code.
                if (unsafe { GetAsyncKeyState(key) } < 0) == expected {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("virtual key {key} did not reach pressed={expected}");
        }
        const SHIFT: i32 = 0x10;
        const MIDDLE: i32 = 0x04;
        let mut controls = Controls::new()?;
        controls.input(&Event::Motion { x: 0.4, y: 0.5 })?;
        controls.input(&Event::RelativeMotion { dx: -2, dy: 4 })?;
        controls.input(&Event::Scroll { x: 1, y: -2 })?;
        controls.input(&Event::ScrollSmooth {
            dx: 0.8,
            dy: 1.25,
            finish: true,
        })?;
        controls.input(&Event::Button {
            button: 2,
            down: true,
        })?;
        for _ in 0..2 {
            controls.input(&Event::Key {
                code: 42,
                down: true,
            })?;
        }
        assert_eq!(controls.held.len(), 2);
        check_pressed(SHIFT, true);
        check_pressed(MIDDLE, true);
        controls.input(&Event::ReleaseAll)?;
        check_pressed(SHIFT, false);
        check_pressed(MIDDLE, false);
        assert!(controls.held.is_empty());
        controls.input(&Event::Key {
            code: 42,
            down: true,
        })?;
        check_pressed(SHIFT, true);
        drop(controls);
        check_pressed(SHIFT, false);
        let text = "Teleport ✓\nline 2 🦀";
        clipboard_write(text)?;
        assert_eq!(clipboard_read()?, text);
        assert!(clipboard_write("no\0nul").is_err());
        assert!(clipboard_write(&"x".repeat(MAX_TEXT + 1)).is_err());
        assert_eq!(clipboard_read()?, text);
        Ok(())
    }
}
