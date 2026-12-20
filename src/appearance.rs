//! Shared desktop colors. Respect explicit overrides for headless sessions
//! and desktops without a settings service.
use sdl2::pixels::Color;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub background: Color,
    pub surface: Color,
    pub hover: Color,
    pub border: Color,
    pub ink: Color,
    pub accent: Color,
}

pub fn dark_mode() -> bool {
    match std::env::var("TELEPORT_THEME").as_deref() {
        Ok("dark") => return true,
        Ok("light") => return false,
        _ => {}
    }
    #[cfg(target_os = "macos")]
    return Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleInterfaceStyle"])
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.starts_with(b"Dark"));
    #[cfg(target_os = "linux")]
    {
        if let Ok(theme) = std::env::var("GTK_THEME") {
            return theme.to_lowercase().contains("dark");
        }
        if let Ok(out) = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--timeout",
                "1",
                "--dest",
                "org.freedesktop.portal.Desktop",
                "--object-path",
                "/org/freedesktop/portal/desktop",
                "--method",
                "org.freedesktop.portal.Settings.Read",
                "org.freedesktop.appearance",
                "color-scheme",
            ])
            .output()
            && out.status.success()
        {
            return String::from_utf8_lossy(&out.stdout).contains("uint32 1");
        }
        Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "color-scheme"])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("prefer-dark"))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::ERROR_SUCCESS,
            System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        };
        // Follow the Windows app theme independently of the taskbar theme.
        let mut light = 1_u32;
        let mut size = std::mem::size_of_val(&light) as u32;
        // SAFETY: both names are NUL-terminated, and the output buffer has
        // exactly the size and alignment of the required DWORD.
        let result = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                windows_sys::w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
                windows_sys::w!("AppsUseLightTheme"),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                std::ptr::from_mut(&mut light).cast(),
                &mut size,
            )
        };
        result == ERROR_SUCCESS && light == 0
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    false
}

impl Theme {
    pub fn system() -> Self {
        if dark_mode() {
            Self {
                background: Color::RGB(31, 32, 36),
                surface: Color::RGB(43, 44, 49),
                hover: Color::RGB(55, 57, 65),
                border: Color::RGB(74, 76, 84),
                ink: Color::RGB(244, 245, 248),
                accent: Color::RGB(45, 105, 224),
            }
        } else {
            Self {
                background: Color::RGB(255, 255, 255),
                surface: Color::RGB(246, 247, 249),
                hover: Color::RGB(235, 238, 244),
                border: Color::RGB(218, 221, 228),
                ink: Color::RGB(33, 35, 42),
                accent: Color::RGB(36, 99, 232),
            }
        }
    }
}

pub fn rounded(
    canvas: &mut sdl2::render::WindowCanvas,
    rect: sdl2::rect::Rect,
    color: Color,
    radius: u32,
) -> anyhow::Result<()> {
    use sdl2::rect::Rect;
    canvas.set_draw_color(color);
    let radius = radius.min(rect.width() / 2).min(rect.height() / 2);
    if rect.height() > 2 * radius {
        canvas
            .fill_rect(Rect::new(
                rect.x(),
                rect.y() + radius as i32,
                rect.width(),
                rect.height() - 2 * radius,
            ))
            .map_err(anyhow::Error::msg)?;
    }
    for line in 0..radius {
        let r = radius as f32;
        let inset = (r - (r * r - (r - line as f32 - 0.5).powi(2)).sqrt()).round() as u32;
        for y in [rect.y() + line as i32, rect.bottom() - 1 - line as i32] {
            canvas
                .fill_rect(Rect::new(
                    rect.x() + inset as i32,
                    y,
                    rect.width() - 2 * inset,
                    1,
                ))
                .map_err(anyhow::Error::msg)?;
        }
    }
    Ok(())
}
