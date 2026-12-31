//! Session toolbar. The same logical rectangles drive drawing and input.
use crate::{
    appearance::{Theme, rounded},
    fullscreen::toolbar,
};
use anyhow::Result;
use sdl2::{
    pixels::Color,
    rect::{Point, Rect},
    render::WindowCanvas,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Control {
    Monitor,
    ActualSize,
    Audio,
    Stats,
    Settings,
    Keyboard,
    Mouse,
    Gamepad,
    Displays,
    Send,
    Get,
    Fullscreen,
    Reconnect,
    Disconnect,
    Hide,
}
use Control::*;

const BUTTONS: [(Control, i32, u32); 15] = [
    (Monitor, 202, 92),
    (ActualSize, 155, 38),
    (Audio, 296, 22),
    (Stats, 318, 22),
    (Settings, 340, 21),
    (Keyboard, 362, 24),
    (Mouse, 386, 24),
    (Gamepad, 410, 24),
    (Displays, 434, 24),
    (Send, 458, 24),
    (Get, 482, 24),
    (Fullscreen, 506, 24),
    (Reconnect, 532, 32),
    (Disconnect, 564, 32),
    (Hide, 596, 32),
];

fn buttons(width: u32, can_forward: bool) -> impl Iterator<Item = (Control, Rect)> {
    let bar = toolbar(width);
    let count = BUTTONS.len() - usize::from(!can_forward);
    BUTTONS
        .into_iter()
        .filter(move |(action, ..)| can_forward || *action != Gamepad)
        .enumerate()
        .map(move |(index, (action, x, w))| {
            // Normal windows have a 700 px minimum. A small fullscreen output
            // can be narrower, so drop metadata before dropping any control.
            let (x, w) = if width < crate::fullscreen::WIDTH {
                let available = bar.width().saturating_sub(36);
                let edge = |i: usize| available * i as u32 / count as u32;
                let left = edge(index) + if index == 0 { 0 } else { 20 };
                let right = edge(index + 1) + 20;
                (8 + left as i32, right - left)
            } else if !can_forward && (5..11).contains(&index) {
                // Reclaim the controller slot for the six middle controls.
                (362 + (index as i32 - 5) * 28, 28)
            } else {
                (x, w)
            };
            (action, Rect::new(bar.x() + x, bar.y() + 9, w, 34))
        })
}

pub(super) fn hit(x: i32, y: i32, width: u32, can_forward: bool) -> Option<Control> {
    buttons(width, can_forward)
        .find(|(_, rect)| rect.contains_point((x, y)))
        .map(|(action, _)| action)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct State {
    pub hover: Option<Control>,
    pub monitor: usize,
    pub pixel_perfect: bool,
    pub can_switch: bool,
    pub audio: bool,
    pub muted: bool,
    pub stats: bool,
    /// The Stream settings panel is open.
    pub settings: bool,
    pub keyboard: bool,
    pub mouse_locked: bool,
    pub can_lock: bool,
    pub gamepad: bool,
    pub can_forward: bool,
    pub displays: bool,
    pub clipboard: bool,
    pub fullscreen: bool,
}

impl State {
    pub fn hint(&self) -> Option<&'static str> {
        Some(match self.hover? {
            ActualSize if self.pixel_perfect => "Fit video to the window",
            ActualSize => "Show original pixels, fitting only when the stream is larger",
            Monitor => "Switch to the next remote monitor",
            Audio if self.muted => "Unmute audio",
            Audio => "Mute audio",
            Stats => "Cycle streaming statistics (F8)",
            Settings if self.settings => super::shortcut!("Close stream settings", "O"),
            Settings => super::shortcut!("Stream settings: change the running session", "O"),
            Gamepad => return None, // Dynamic controller name and status.
            Mouse if !self.can_lock => "Host does not support mouse lock",
            Mouse if self.mouse_locked => super::shortcut!("Release mouse", "M"),
            Mouse => super::shortcut!("Lock mouse for games", "M"),
            Keyboard if self.keyboard => super::shortcut!("Release keyboard", "K"),
            Keyboard => super::shortcut!("Bind keyboard to this session", "K"),
            Displays if self.displays => "Use one local display",
            Displays => "Use all local displays",
            Send => "Send local clipboard text to the remote desktop",
            Get => "Copy remote clipboard text to this computer",
            Fullscreen if self.fullscreen => "Leave fullscreen",
            Fullscreen => "Enter fullscreen",
            Reconnect => "Reconnect to this desktop",
            Disconnect => super::shortcut!("Disconnect", "Q"),
            Hide => "Hide controls. Move to the top center to show them again.",
        })
    }

    pub fn draw(
        &self,
        canvas: &mut WindowCanvas,
        width: u32,
        theme: Theme,
        mut label: impl FnMut(&mut WindowCanvas, &str, Rect, Color) -> Result<()>,
        title: &str,
        latency: &str,
    ) -> Result<()> {
        let bar = toolbar(width);
        let x = bar.x();
        let y = bar.y();
        let dark = theme.background.r < 128;
        let muted = if dark {
            Color::RGB(171, 178, 195)
        } else {
            Color::RGB(95, 102, 120)
        };
        let active = if dark {
            Color::RGB(132, 176, 255)
        } else {
            theme.accent
        };
        let danger = if dark {
            Color::RGB(255, 135, 143)
        } else {
            Color::RGB(204, 43, 61)
        };
        rounded(canvas, bar, theme.border, 14)?;
        rounded(
            canvas,
            Rect::new(
                x + 1,
                y + 1,
                bar.width().saturating_sub(2),
                bar.height() - 2,
            ),
            theme.background,
            13,
        )?;
        let compact = width < crate::fullscreen::WIDTH;
        if !compact {
            rounded(
                canvas,
                Rect::new(x + 14, y + 22, 8, 8),
                if dark {
                    Color::RGB(71, 211, 162)
                } else {
                    Color::RGB(0, 126, 87)
                },
                4,
            )?;
            label(canvas, title, Rect::new(x + 30, y + 17, 74, 20), theme.ink)?;
            label(canvas, latency, Rect::new(x + 107, y + 17, 48, 20), muted)?;
            canvas.set_draw_color(theme.border);
            for dx in [195, 361, 531] {
                canvas
                    .fill_rect(Rect::new(x + dx, y + 12, 1, 28))
                    .map_err(anyhow::Error::msg)?;
            }
        }
        for (control, rect) in buttons(width, self.can_forward) {
            let enabled = match control {
                Monitor => self.can_switch,
                Audio => self.audio,
                Mouse => self.can_lock,
                Send | Get => self.clipboard,
                _ => true,
            };
            let selected = match control {
                ActualSize => self.pixel_perfect,
                Keyboard => self.keyboard,
                Mouse => self.mouse_locked,
                Gamepad => self.gamepad,
                Displays => self.displays,
                Stats => self.stats,
                Settings => self.settings,
                Fullscreen => self.fullscreen,
                _ => false,
            };
            if selected || (self.hover == Some(control) && enabled) {
                rounded(
                    canvas,
                    rect,
                    if selected { theme.surface } else { theme.hover },
                    8,
                )?;
            }
            let color = match control {
                Disconnect => danger,
                _ if selected => active,
                _ if !enabled && control != Monitor => muted,
                _ => theme.ink,
            };
            if control == ActualSize {
                label(
                    canvas,
                    "1:1",
                    Rect::new(rect.center().x() - 9, y + 17, 22, 20),
                    color,
                )?;
                continue;
            }
            if control == Monitor {
                let display = if compact {
                    self.monitor.to_string()
                } else {
                    format!("Display {}", self.monitor)
                };
                label(
                    canvas,
                    &display,
                    Rect::new(rect.x() + 26, y + 17, rect.width().saturating_sub(26), 20),
                    color,
                )?;
            }
            let center = if control == Monitor {
                Point::new(rect.x() + 12, rect.center().y())
            } else {
                rect.center()
            };
            icon(
                canvas,
                center,
                control,
                color,
                self.muted || !self.audio,
                self.fullscreen,
            )?;
        }
        Ok(())
    }
}

// Stroke paths in a 16-by-16 logical grid. SDL scales to the drawable DPI.
fn icon(
    canvas: &mut WindowCanvas,
    center: Point,
    control: Control,
    color: Color,
    silent: bool,
    full: bool,
) -> Result<()> {
    canvas.set_draw_color(color);
    let mut line = |path: &[(i32, i32)]| -> Result<()> {
        let mut points = [Point::new(0, 0); 12];
        for (point, &(x, y)) in points.iter_mut().zip(path) {
            *point = Point::new(center.x() + x - 8, center.y() + y - 8);
        }
        canvas
            .draw_lines(&points[..path.len()])
            .map_err(anyhow::Error::msg)
    };
    match control {
        ActualSize => unreachable!("rendered as a text button"),
        Monitor => {
            line(&[(1, 2), (15, 2), (15, 12), (1, 12), (1, 2)])?;
            line(&[(8, 12), (8, 15)])?;
            line(&[(5, 15), (11, 15)])?;
        }
        Audio => {
            line(&[(1, 6), (4, 6), (8, 2), (8, 14), (4, 10), (1, 10), (1, 6)])?;
            if silent {
                line(&[(11, 6), (15, 10)])?;
                line(&[(15, 6), (11, 10)])?;
            } else {
                line(&[(11, 5), (12, 7), (12, 9), (11, 11)])?;
                line(&[(13, 3), (15, 6), (15, 10), (13, 13)])?;
            }
        }
        Stats => line(&[(0, 8), (4, 8), (6, 1), (10, 15), (12, 8), (16, 8)])?,
        // Three sliders.
        Settings => {
            for (y, knob) in [(3, 5), (8, 11), (13, 7)] {
                line(&[(1, y), (15, y)])?;
                line(&[
                    (knob - 1, y - 2),
                    (knob + 1, y - 2),
                    (knob + 1, y + 2),
                    (knob - 1, y + 2),
                    (knob - 1, y - 2),
                ])?;
            }
        }
        Gamepad => {
            line(&[
                (0, 12),
                (2, 5),
                (4, 3),
                (12, 3),
                (14, 5),
                (16, 12),
                (15, 14),
                (11, 10),
                (5, 10),
                (1, 14),
                (0, 12),
            ])?;
            line(&[(3, 7), (7, 7)])?;
            line(&[(5, 5), (5, 9)])?;
            line(&[(10, 8), (11, 8)])?;
            line(&[(12, 6), (13, 6)])?;
        }
        Mouse => {
            line(&[
                (8, 0),
                (12, 1),
                (14, 5),
                (14, 11),
                (12, 15),
                (8, 16),
                (4, 15),
                (2, 11),
                (2, 5),
                (4, 1),
                (8, 0),
            ])?;
            line(&[(8, 3), (8, 6)])?;
        }
        Keyboard => {
            line(&[(0, 3), (16, 3), (16, 13), (0, 13), (0, 3)])?;
            for y in [6, 8] {
                for x in [3, 6, 9, 12] {
                    line(&[(x, y), (x + 1, y)])?;
                }
            }
            line(&[(5, 11), (11, 11)])?;
        }
        Displays => {
            line(&[(1, 2), (11, 2), (11, 10), (1, 10), (1, 2)])?;
            line(&[(5, 12), (5, 14), (15, 14), (15, 6), (13, 6)])?;
        }
        Send | Get => {
            line(&[(3, 4), (1, 4), (1, 15), (12, 15), (12, 13)])?;
            line(&[(4, 2), (9, 2), (9, 5), (4, 5), (4, 2)])?;
            let (a, b) = if control == Send { (2, 5) } else { (12, 9) };
            line(&[(13, 2), (13, 12)])?;
            line(&[(10, b), (13, a), (16, b)])?;
        }
        Fullscreen => {
            for (x, y) in [(1, 1), (1, -1), (-1, 1), (-1, -1)] {
                let edge = if full { 3 } else { 7 };
                let tip = 10 - edge;
                line(&[
                    (8 + tip * x, 8 + edge * y),
                    (8 + edge * x, 8 + edge * y),
                    (8 + edge * x, 8 + tip * y),
                ])?;
            }
        }
        Reconnect => {
            line(&[
                (2, 7),
                (3, 4),
                (6, 2),
                (10, 2),
                (13, 4),
                (15, 8),
                (13, 12),
                (10, 14),
                (6, 14),
                (3, 12),
            ])?;
            line(&[(2, 2), (2, 7), (7, 7)])?;
        }
        Disconnect => {
            line(&[(8, 2), (2, 2), (2, 14), (8, 14)])?;
            line(&[(6, 8), (16, 8)])?;
            line(&[(12, 4), (16, 8), (12, 12)])?;
        }
        Hide => line(&[(3, 10), (8, 5), (13, 10)])?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_are_centered_and_hit_only_their_own_rectangles() {
        for can_forward in [false, true] {
            for width in [320, 480, 639, 640, 700, 1024, 1280, 2560] {
                let bar = toolbar(width);
                assert_eq!(
                    buttons(width, can_forward).any(|(control, _)| control == Gamepad),
                    can_forward
                );
                assert_eq!(bar.center().x(), width as i32 / 2);
                for (control, rect) in buttons(width, can_forward) {
                    assert!(bar.contains_rect(rect));
                    assert_eq!(
                        hit(rect.center().x(), rect.center().y(), width, can_forward),
                        Some(control)
                    );
                    assert!(
                        buttons(width, can_forward)
                            .all(|(other, r)| other == control || !rect.has_intersection(r))
                    );
                }
                assert_eq!(hit(bar.x() + 3, 40, width, can_forward), None);
            }
        }
    }
}
