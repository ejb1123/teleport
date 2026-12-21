//! Wire codes are physical evdev keys. Quartz uses Carbon virtual key codes,
//! independent of the active keyboard layout. Unknown codes stay unmapped.
use crate::protocol::{self, Event};
use anyhow::{Context, Result, ensure};

fn key(code: u16) -> Option<u16> {
    Some(match code {
        1 => 53, // Escape
        2..=13 => [18, 19, 20, 21, 23, 22, 26, 28, 25, 29, 27, 24][usize::from(code - 2)],
        14 => 51,
        15 => 48,
        16..=27 => [12, 13, 14, 15, 17, 16, 32, 34, 31, 35, 33, 30][usize::from(code - 16)],
        28 => 36,
        29 => 59, // Control
        30..=41 => [0, 1, 2, 3, 5, 4, 38, 40, 37, 41, 39, 50][usize::from(code - 30)],
        42 => 56,
        43 => 42,
        44..=53 => [6, 7, 8, 9, 11, 45, 46, 43, 47, 44][usize::from(code - 44)],
        54 => 60,
        55 => 67,
        56 => 58, // Option
        57 => 49,
        58 => 57,
        59..=68 => [122, 120, 99, 118, 96, 97, 98, 100, 101, 109][usize::from(code - 59)],
        69 => 71,
        70 => 107, // Scroll Lock -> F14
        71..=83 => [89, 91, 92, 78, 86, 87, 88, 69, 83, 84, 85, 82, 65][usize::from(code - 71)],
        86 => 10,
        87 => 103,
        88 => 111,
        96 => 76,
        97 => 62,
        98 => 75,
        99 => 105, // Print Screen -> F13
        100 => 61,
        102..=111 => [115, 126, 116, 123, 124, 119, 125, 121, 114, 117][usize::from(code - 102)],
        117 => 81,
        119 => 113, // Pause -> F15
        125 => 55,  // Command
        126 => 54,
        183..=190 => [105, 107, 113, 106, 64, 79, 80, 90][usize::from(code - 183)],
        _ => return None,
    })
}

fn mouse_button(wire: u8) -> Option<u32> {
    match wire {
        1 => Some(0),
        2 => Some(2),
        3 => Some(1),
        protocol::BUTTON_BACK => Some(3),
        protocol::BUTTON_FORWARD => Some(4),
        _ => None,
    }
}

// Quartz axis 1 is positive up and axis 2 positive left. Carry fractional
// pixels across updates, but never across gestures.
#[derive(Default)]
struct Pixels {
    x: f64,
    y: f64,
}
impl Pixels {
    fn take(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        self.x -= dx;
        self.y += dy;
        let (vertical, horizontal) = (self.y as i32, self.x as i32);
        self.y -= f64::from(vertical);
        self.x -= f64::from(horizontal);
        (vertical, horizontal)
    }
}

fn check_text(text: &str) -> Result<()> {
    ensure!(
        text.len() <= protocol::MAX_TEXT && !text.contains('\0'),
        "invalid clipboard text"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
pub use native::{Controls, clipboard_read, clipboard_write};

#[cfg(all(test, target_os = "linux"))]
mod synthetic {
    use super::*;
    static TEXT: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    pub fn clipboard_read() -> Result<String> {
        Ok(TEXT.lock().ok().context("test clipboard poisoned")?.clone())
    }
    pub fn clipboard_write(text: &str) -> Result<()> {
        check_text(text)?;
        *TEXT.lock().ok().context("test clipboard poisoned")? = text.to_owned();
        Ok(())
    }
    pub struct Controls;
    impl Controls {
        pub fn new() -> Result<Self> {
            anyhow::bail!("no macOS input on synthetic host")
        }
        pub fn input(&mut self, _: &Event) -> Result<()> {
            anyhow::bail!("no macOS input on synthetic host")
        }
        pub fn release_all(&mut self) {}
    }
}
#[cfg(all(test, target_os = "linux"))]
pub use synthetic::{Controls, clipboard_read, clipboard_write};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mac_keys_and_buttons_are_physical() {
        use sdl2::keyboard::Scancode::*;
        for (scan, expected) in [
            (A, 0),
            (Z, 6),
            (Escape, 53),
            (Num6, 22),
            (Return, 36),
            (KpEnter, 76),
            (F12, 111),
            (F13, 105),
            (F20, 90),
            (Left, 123),
            (LGui, 55),
            (RAlt, 61),
            (RCtrl, 62),
            (NonUsBackslash, 10),
        ] {
            assert_eq!(protocol::evdev(scan).and_then(key), Some(expected));
        }
        assert_eq!(key(0), None);
        assert_eq!(key(127), None);
        assert_eq!(
            [1, 2, 3, 8, 9].map(mouse_button),
            [Some(0), Some(2), Some(1), Some(3), Some(4)]
        );
        assert_eq!(mouse_button(4), None);
    }
    #[test]
    fn mac_scroll_preserves_subpixels_and_quartz_directions() {
        let mut pixels = Pixels::default();
        assert_eq!(pixels.take(0.2, -0.4), (0, 0));
        assert_eq!(pixels.take(0.8, -0.6), (-1, -1));
        assert_eq!(pixels.take(-3.0, 4.0), (4, 3));
        assert_eq!(pixels.take(0.5, -0.5), (0, 0));
        assert_eq!(pixels.take(0.0, 0.0), (0, 0));
        assert_eq!(pixels.take(0.5, -0.5), (-1, -1));
    }
    #[test]
    fn mac_clipboard_bounds_are_utf8_bytes() {
        assert!(check_text("abc\0").is_err());
        assert!(check_text(&"é".repeat(protocol::MAX_TEXT / 2)).is_ok());
        assert!(check_text(&"é".repeat(protocol::MAX_TEXT / 2 + 1)).is_err());
    }
}
