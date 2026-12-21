use super::*;
use objc2::{
    ClassType, msg_send,
    rc::{Retained, autoreleasepool},
};
use objc2_app_kit::{NSEvent, NSPasteboard, NSPasteboardTypeString};
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField as Field, CGEventFlags as Flags, CGEventTapLocation,
    CGEventType as Kind, CGMainDisplayID, CGMouseButton, CGPreflightPostEventAccess,
    CGRequestPostEventAccess, CGScrollEventUnit, CGScrollPhase,
};
use objc2_foundation::NSString;
use std::collections::BTreeSet;
use std::time::Instant;

// Handle a nil general pasteboard (e.g. no logged-in GUI session) without
// assuming the non-null result the AppKit headers declare.
fn clipboard() -> Result<Retained<NSPasteboard>> {
    // SAFETY: generalPasteboard is an AppKit class method returning a shared NSPasteboard.
    let board: Option<Retained<NSPasteboard>> =
        unsafe { msg_send![NSPasteboard::class(), generalPasteboard] };
    board.context("no general pasteboard in this login session")
}

pub fn clipboard_read() -> Result<String> {
    autoreleasepool(|_| {
        // SAFETY: AppKit exports this immutable, process-lifetime text type.
        let text = clipboard()?
            .stringForType(unsafe { NSPasteboardTypeString })
            .context("no plain text on the pasteboard")?;
        ensure!(text.len() <= protocol::MAX_TEXT, "clipboard text too long");
        let text = text.to_string();
        check_text(&text)?;
        Ok(text)
    })
}

pub fn clipboard_write(text: &str) -> Result<()> {
    check_text(text)?;
    autoreleasepool(|_| {
        let board = clipboard()?;
        let value = NSString::from_str(text);
        board.clearContents();
        // SAFETY: AppKit exports this immutable, process-lifetime text type.
        ensure!(
            board.setString_forType(&value, unsafe { NSPasteboardTypeString }),
            "cannot write pasteboard text"
        );
        Ok(())
    })
}

struct Click {
    time: Instant,
    button: u32,
    x: f64,
    y: f64,
    count: i64,
}

#[derive(Default)]
pub struct Controls {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u32>,
    position: Option<(f64, f64)>,
    pixels: Pixels,
    scrolling: bool,
    click: Option<Click>,
}

fn modifier(code: u16) -> Flags {
    match code {
        56 | 60 => Flags::MaskShift,
        59 | 62 => Flags::MaskControl,
        58 | 61 => Flags::MaskAlternate,
        54 | 55 => Flags::MaskCommand,
        _ => Flags::empty(),
    }
}

impl Controls {
    pub fn new() -> Result<Self> {
        ensure!(
            CGPreflightPostEventAccess() || CGRequestPostEventAccess(),
            "allow Accessibility for Teleport in macOS Privacy & Security, then restart the host"
        );
        Ok(Self::default())
    }

    fn post(&self, event: &CGEvent) {
        let mut flags = CGEvent::flags(Some(event)) & Flags::MaskAlphaShift;
        for &code in &self.keys {
            flags |= modifier(code);
        }
        CGEvent::set_flags(Some(event), flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event));
    }

    fn keyboard(&mut self, code: u16, down: bool) -> Result<()> {
        if self.keys.contains(&code) == down {
            return Ok(());
        }
        let event =
            CGEvent::new_keyboard_event(None, code, down).context("creating keyboard event")?;
        if down {
            self.keys.insert(code);
        } else {
            self.keys.remove(&code);
        }
        if !modifier(code).is_empty() {
            CGEvent::set_type(Some(&event), Kind::FlagsChanged);
        }
        self.post(&event);
        Ok(())
    }

    fn pointer(&mut self, button: u32, down: Option<bool>) -> Result<()> {
        if down == Some(self.buttons.contains(&button)) {
            return Ok(());
        }
        let bounds = CGDisplayBounds(CGMainDisplayID());
        ensure!(
            bounds.size.width >= 1.0 && bounds.size.height >= 1.0,
            "no primary display"
        );
        let mut point = bounds.origin;
        if let Some((x, y)) = self.position {
            point.x += x * (bounds.size.width - 1.0);
            point.y += y * (bounds.size.height - 1.0);
        } else {
            let snapshot = CGEvent::new(None).context("reading pointer location")?;
            point = CGEvent::location(Some(&snapshot));
            ensure!(
                point.x >= bounds.origin.x
                    && point.y >= bounds.origin.y
                    && point.x < bounds.origin.x + bounds.size.width
                    && point.y < bounds.origin.y + bounds.size.height,
                "pointer outside primary display"
            );
            self.position = Some((
                ((point.x - bounds.origin.x) / (bounds.size.width - 1.0).max(1.0)).min(1.0),
                ((point.y - bounds.origin.y) / (bounds.size.height - 1.0).max(1.0)).min(1.0),
            ));
        }
        let kind = match (button, down) {
            (0, Some(true)) => Kind::LeftMouseDown,
            (0, Some(false)) => Kind::LeftMouseUp,
            (1, Some(true)) => Kind::RightMouseDown,
            (1, Some(false)) => Kind::RightMouseUp,
            (_, Some(true)) => Kind::OtherMouseDown,
            (_, Some(false)) => Kind::OtherMouseUp,
            (_, None) if self.buttons.is_empty() => Kind::MouseMoved,
            (0, None) => Kind::LeftMouseDragged,
            (1, None) => Kind::RightMouseDragged,
            (_, None) => Kind::OtherMouseDragged,
        };
        let event = CGEvent::new_mouse_event(None, kind, point, CGMouseButton(button))
            .context("creating pointer event")?;
        if let Some(down) = down {
            if down {
                self.buttons.insert(button);
                let count = self
                    .click
                    .as_ref()
                    .filter(|last| {
                        last.button == button
                            && last.time.elapsed().as_secs_f64() <= NSEvent::doubleClickInterval()
                            && (last.x - point.x).abs() <= 4.0
                            && (last.y - point.y).abs() <= 4.0
                    })
                    .map_or(1, |last| last.count + 1);
                self.click = Some(Click {
                    time: Instant::now(),
                    button,
                    x: point.x,
                    y: point.y,
                    count,
                });
            } else {
                self.buttons.remove(&button);
            }
            let count = self
                .click
                .as_ref()
                .filter(|last| last.button == button)
                .map_or(1, |last| last.count);
            CGEvent::set_integer_value_field(Some(&event), Field::MouseEventClickState, count);
        }
        self.post(&event);
        Ok(())
    }

    fn wheel(&self, y: i32, x: i32, phase: Option<CGScrollPhase>) -> Result<()> {
        let units = if phase.is_some() {
            CGScrollEventUnit::Pixel
        } else {
            CGScrollEventUnit::Line
        };
        let event = CGEvent::new_scroll_wheel_event2(None, units, 2, y, x, 0)
            .context("creating scroll event")?;
        if let Some(phase) = phase {
            CGEvent::set_integer_value_field(Some(&event), Field::ScrollWheelEventIsContinuous, 1);
            CGEvent::set_integer_value_field(
                Some(&event),
                Field::ScrollWheelEventScrollPhase,
                i64::from(phase.0),
            );
        }
        self.post(&event);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.pixels = Pixels::default();
        if self.scrolling {
            self.wheel(0, 0, Some(CGScrollPhase::Ended))?;
            self.scrolling = false;
        }
        Ok(())
    }

    pub fn input(&mut self, event: &Event) -> Result<()> {
        event.validate()?;
        ensure!(
            CGPreflightPostEventAccess(),
            "macOS Accessibility permission was revoked"
        );
        match *event {
            Event::Key { code, down } => {
                if let Some(code) = key(code) {
                    self.keyboard(code, down)?;
                }
            }
            Event::Motion { x, y } => {
                self.position = Some((x, y));
                self.pointer(self.buttons.first().copied().unwrap_or(0), None)?;
            }
            Event::Button { button, down } => {
                self.pointer(mouse_button(button).context("unknown button")?, Some(down))?
            }
            Event::Scroll { x, y } => {
                self.finish()?;
                self.wheel(y, -x, None)?;
            }
            Event::ScrollSmooth { dx, dy, finish } => {
                let (y, x) = self.pixels.take(dx, dy);
                if (y, x) != (0, 0) {
                    let phase = if self.scrolling {
                        CGScrollPhase::Changed
                    } else {
                        CGScrollPhase::Began
                    };
                    self.wheel(y, x, Some(phase))?;
                    self.scrolling = true;
                }
                if finish {
                    self.finish()?;
                }
            }
            Event::ReleaseAll => self.release_all(),
            _ => anyhow::bail!("unsupported macOS input"),
        }
        Ok(())
    }

    pub fn release_all(&mut self) {
        // Always attempt every release, including after a failed injection.
        let _ = self.finish();
        for button in self.buttons.clone() {
            let _ = self.pointer(button, Some(false));
        }
        for code in self.keys.clone() {
            let _ = self.keyboard(code, false);
        }
        if self.buttons.is_empty() {
            self.position = None;
            self.click = None;
        }
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        self.release_all();
    }
}
