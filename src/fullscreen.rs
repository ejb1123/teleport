//! Fullscreen geometry and local-only, auto-hiding session chrome.
use anyhow::{Context, Result, ensure};
use sdl2::{
    VideoSubsystem,
    rect::Rect,
    video::{FullscreenType, Window, WindowPos},
};
use std::time::{Duration, Instant};

pub const HEIGHT: u32 = 66;
pub const WIDTH: u32 = 640;

pub fn toolbar(width: u32) -> Rect {
    Rect::new(
        width.saturating_sub(WIDTH) as i32 / 2,
        14,
        WIDTH.min(width),
        HEIGHT - 14,
    )
}

pub fn reveal_rect(width: u32) -> Rect {
    Rect::new(
        width.saturating_sub(120) as i32 / 2,
        0,
        width.clamp(1, 120),
        REVEAL_HEIGHT,
    )
}
pub const REVEAL_HEIGHT: u32 = 4;
const HIDE_AFTER: Duration = Duration::from_millis(1200);

/// Convert captured logical window coordinates across local monitor windows.
pub fn route_pointer(
    windows: &[(u32, Rect)],
    source: u32,
    point: (i32, i32),
) -> Option<(u32, (i32, i32))> {
    let (_, origin) = windows.iter().find(|(id, _)| *id == source)?;
    let global = (
        origin.x().checked_add(point.0)?,
        origin.y().checked_add(point.1)?,
    );
    if origin.contains_point(global) {
        return Some((source, point));
    }
    windows.iter().find_map(|(id, rect)| {
        rect.contains_point(global)
            .then(|| (*id, (global.0 - rect.x(), global.1 - rect.y())))
    })
}

pub struct Chrome {
    fullscreen: bool,
    /// Last drawable for this window, in physical pixels. Each monitor may
    /// have a different backing scale, including fractional desktop scales.
    output: Option<(u32, u32)>,
    pub pixel_perfect: bool,
    visible: bool,
    revealing: bool,
    last_interaction: Instant,
}

impl Chrome {
    pub fn new() -> Self {
        Self {
            fullscreen: false,
            output: None,
            pixel_perfect: false,
            visible: true,
            revealing: false,
            last_interaction: Instant::now(),
        }
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        self.fullscreen = fullscreen;
        self.revealing = false;
        self.visible = true;
        self.last_interaction = Instant::now();
    }

    pub fn fullscreen(&self) -> bool {
        self.fullscreen
    }
    pub fn visible(&self) -> bool {
        self.visible
    }
    pub fn hide(&mut self) {
        self.visible = false;
    }

    /// Only the centered handle reveals the bar, leaving remote window
    /// controls at both top corners usable. Do not intercept a remote drag.
    pub fn update(&mut self, width: u32, pointer: Option<(i32, i32)>, buttons_down: bool) -> bool {
        self.update_at(width, pointer, buttons_down, Instant::now())
    }

    fn update_at(
        &mut self,
        width: u32,
        pointer: Option<(i32, i32)>,
        buttons_down: bool,
        now: Instant,
    ) -> bool {
        let was_visible = self.visible;
        let reveal = pointer.is_some_and(|point| reveal_rect(width).contains_point(point));
        // Motion and a click may be queued together. Keep that gesture local
        // until the pointer moves off the handle that revealed the toolbar.
        self.revealing = reveal && (self.revealing || !self.visible);
        if (!buttons_down && reveal)
            || (self.visible
                && (buttons_down
                    || pointer.is_some_and(|point| toolbar(width).contains_point(point))))
        {
            self.visible = true;
            self.last_interaction = now;
        } else if self.fullscreen
            && now.saturating_duration_since(self.last_interaction) >= HIDE_AFTER
        {
            self.visible = false;
        }
        self.visible != was_visible
    }

    pub fn blocks_pointer(&self, x: i32, y: i32, width: u32) -> bool {
        (self.visible && toolbar(width).contains_point((x, y)))
            || ((!self.visible || self.revealing) && reveal_rect(width).contains_point((x, y)))
    }

    /// Calculate the destination once in drawable pixels, before any
    /// rounding to logical window coordinates. Never crop an oversized frame.
    pub fn video_rect(&mut self, output: (u32, u32), image: (u32, u32)) -> Rect {
        self.output = Some(output);
        self.destination(output, image)
    }

    fn destination(&self, output: (u32, u32), image: (u32, u32)) -> Rect {
        let available = (output.0.max(1), output.1.max(1));
        let mut scale = (available.0 as f64 / image.0.max(1) as f64)
            .min(available.1 as f64 / image.1.max(1) as f64);
        if self.pixel_perfect {
            scale = scale.min(1.0);
        }
        let width = (image.0.max(1) as f64 * scale).round().max(1.0) as u32;
        let height = (image.1.max(1) as f64 * scale).round().max(1.0) as u32;
        Rect::new(
            (available.0.saturating_sub(width) / 2) as i32,
            (available.1.saturating_sub(height) / 2) as i32,
            width,
            height,
        )
    }

    /// The logical rectangle is only for UI layout and cursor warping.
    pub fn rect(&self, window: (u32, u32), image: (u32, u32)) -> Rect {
        let output = self.output.unwrap_or(window);
        let dest = self.destination(output, image);
        let x = f64::from(window.0) / f64::from(output.0.max(1));
        let y = f64::from(window.1) / f64::from(output.1.max(1));
        Rect::new(
            (f64::from(dest.x()) * x).round() as i32,
            (f64::from(dest.y()) * y).round() as i32,
            (f64::from(dest.width()) * x).round() as u32,
            (f64::from(dest.height()) * y).round() as u32,
        )
    }

    pub fn pointer(
        &self,
        x: i32,
        y: i32,
        window: (u32, u32),
        image: (u32, u32),
    ) -> Option<(f64, f64)> {
        if self.blocks_pointer(x, y, window.0) || image.0 == 0 || image.1 == 0 {
            return None;
        }
        let output = self.output.unwrap_or(window);
        let rect = self.destination(output, image);
        let pixel_x = f64::from(x) * f64::from(output.0) / f64::from(window.0.max(1));
        let pixel_y = f64::from(y) * f64::from(output.1) / f64::from(window.1.max(1));
        let u = (pixel_x - f64::from(rect.x())) / f64::from(rect.width());
        let v = (pixel_y - f64::from(rect.y())) / f64::from(rect.height());
        ((0.0..1.0).contains(&u) && (0.0..1.0).contains(&v)).then_some((u, v))
    }
}

/// Preserve actual windowed placement, including negative monitor coordinates.
pub struct Placement {
    position: (i32, i32),
    size: (u32, u32),
    maximized: bool,
}

impl Placement {
    pub fn capture(window: &Window) -> Self {
        Self {
            position: window.position(),
            size: window.size(),
            maximized: window.is_maximized(),
        }
    }

    pub fn restore(&self, window: &mut Window) -> Result<()> {
        window
            .set_fullscreen(FullscreenType::Off)
            .map_err(anyhow::Error::msg)?;
        window.restore();
        window.set_position(
            WindowPos::Positioned(self.position.0),
            WindowPos::Positioned(self.position.1),
        );
        window.set_size(self.size.0, self.size.1)?;
        if self.maximized {
            window.maximize();
        }
        Ok(())
    }
}

/// Use each display's current native mode. No resolution/refresh-rate mutation,
/// exclusive display capture, global pointer grab, or authentication changes.
pub fn enter(window: &mut Window, video: &VideoSubsystem, display: i32) -> Result<()> {
    let count = video.num_video_displays().map_err(anyhow::Error::msg)?;
    ensure!(
        (0..count).contains(&display),
        "local display is no longer connected"
    );
    let bounds = video.display_bounds(display).map_err(anyhow::Error::msg)?;
    window
        .set_fullscreen(FullscreenType::Off)
        .map_err(anyhow::Error::msg)?;
    window.set_position(
        WindowPos::Positioned(bounds.x()),
        WindowPos::Positioned(bounds.y()),
    );
    window.set_size(bounds.width(), bounds.height())?;
    window
        .set_fullscreen(FullscreenType::Desktop)
        .map_err(anyhow::Error::msg)
        .context("could not enter fullscreen on the selected local display")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_drag_routes_both_directions_and_negative_monitor_origins() {
        let windows = [
            (1, Rect::new(0, 0, 1920, 1080)),
            (2, Rect::new(-1440, 0, 1440, 900)),
        ];
        assert_eq!(
            route_pointer(&windows, 1, (-20, 300)),
            Some((2, (1420, 300)))
        );
        assert_eq!(
            route_pointer(&windows, 2, (1450, 300)),
            Some((1, (10, 300)))
        );
        assert_eq!(
            route_pointer(&windows, 1, (100, 300)),
            Some((1, (100, 300)))
        );
        assert_eq!(route_pointer(&windows, 1, (-20, 1000)), None);
        assert_eq!(route_pointer(&windows, 2, (1440, 300)), Some((1, (0, 300))));
        assert_eq!(route_pointer(&windows, 3, (10, 10)), None);
    }

    #[test]
    fn toolbar_hides_reveals_and_stays_local() {
        let mut chrome = Chrome::new();
        chrome.set_fullscreen(true);
        let now = chrome.last_interaction;
        assert!(!chrome.update_at(1000, Some((500, 500)), false, now + Duration::from_secs(1)));
        assert!(chrome.update_at(1000, Some((500, 500)), false, now + HIDE_AFTER));
        assert!(!chrome.visible());
        assert!(!chrome.blocks_pointer(500, 50, 1000));
        assert!(chrome.blocks_pointer(500, 0, 1000));
        assert!(chrome.update_at(1000, Some((500, 0)), false, now + Duration::from_secs(2)));
        assert!(chrome.blocks_pointer(500, 50, 1000));
        assert!(!chrome.update_at(1000, Some((500, 20)), false, now + Duration::from_secs(10)));
        assert!(!chrome.update_at(1000, None, true, now + Duration::from_secs(20)));
        assert!(chrome.update_at(1000, None, false, now + Duration::from_secs(22)));
        chrome.set_fullscreen(false);
        assert!(chrome.visible());
        assert!(!chrome.update_at(1000, None, false, now + Duration::from_secs(100)));
    }

    #[test]
    fn windowed_hide_preserves_video_and_only_center_handle_reveals() {
        let mut chrome = Chrome::new();
        let window = (1280, 720);
        let video = chrome.rect(window, window);
        assert!(chrome.pointer(640, 40, window, window).is_none());
        assert!(chrome.pointer(50, 40, window, window).is_some());
        assert!(chrome.pointer(640, 8, window, window).is_some());
        chrome.hide();
        assert_eq!(video, chrome.rect(window, window));
        assert!(chrome.pointer(640, 40, window, window).is_some());
        assert!(!chrome.update(1280, Some((20, 1)), false));
        assert!(!chrome.update(1280, Some((640, 1)), true));
        assert!(chrome.update(1280, Some((640, 1)), false));
        assert!(chrome.pointer(640, 1, window, window).is_none());
        chrome.update(1280, Some((640, 40)), false);
        assert!(chrome.pointer(640, 1, window, window).is_some());
        assert_eq!(video, chrome.rect(window, window));
    }

    #[test]
    fn fullscreen_geometry_does_not_shift_when_chrome_reveals() {
        let mut chrome = Chrome::new();
        let window = (1920, 1080);
        assert_eq!(chrome.rect(window, window), Rect::new(0, 0, 1920, 1080));
        assert!(chrome.pointer(960, 50, window, window).is_none());
        chrome.set_fullscreen(true);
        assert_eq!(chrome.rect(window, window), Rect::new(0, 0, 1920, 1080));
        let center = chrome.pointer(960, 540, window, window);
        chrome.update_at(1000, None, false, chrome.last_interaction + HIDE_AFTER);
        assert_eq!(center, Some((0.5, 0.5)));
        assert_eq!(chrome.pointer(960, 540, window, window), center);
        assert!(chrome.pointer(960, 50, window, window).is_some());
        assert!(chrome.pointer(-1, 500, window, window).is_none());
        assert!(chrome.pointer(1920, 500, window, window).is_none());
        assert!(chrome.pointer(960, 1080, window, window).is_none());
    }

    #[test]
    fn actual_pixels_center_on_hidpi_and_keep_the_pointer_in_the_image() {
        let mut chrome = Chrome::new();
        chrome.hide();
        chrome.pixel_perfect = true;
        let window = (960, 540);
        let frame = (1918, 1078);
        assert_eq!(
            chrome.video_rect((1920, 1080), frame),
            Rect::new(1, 1, 1918, 1078)
        );
        assert_eq!(chrome.pointer(480, 270, window, frame), Some((0.5, 0.5)));
        assert_eq!(chrome.pointer(0, 270, window, frame), None);
        assert_eq!(
            chrome.pointer(1, 270, window, frame),
            Some((1.0 / 1918.0, 0.5))
        );
        let frame = (800, 600);
        assert_eq!(
            chrome.video_rect((1920, 1080), frame),
            Rect::new(560, 240, 800, 600)
        );
        assert_eq!(chrome.pointer(280, 120, window, frame), Some((0., 0.)));
        assert_eq!(chrome.pointer(680, 420, window, frame), None);
        assert_eq!(chrome.rect(window, frame), Rect::new(280, 120, 400, 300));
    }

    #[test]
    fn actual_pixels_fit_oversized_frames_and_do_not_crop_at_fractional_scales() {
        let mut chrome = Chrome::new();
        chrome.hide();
        chrome.pixel_perfect = true;
        let output = (1500, 1000);
        let frame = (3840, 2160);
        assert_eq!(
            chrome.video_rect(output, frame),
            Rect::new(0, 78, 1500, 844)
        );
        assert_eq!(
            chrome.pointer(600, 400, (1200, 800), frame),
            Some((0.5, 0.5))
        );
        assert!(chrome.pointer(600, 63, (1200, 800), frame).is_some());
        assert!(chrome.pointer(600, 62, (1200, 800), frame).is_none());
        let frame = (960, 640);
        assert_eq!(
            chrome.video_rect(output, frame),
            Rect::new(270, 180, 960, 640)
        );
        chrome.pixel_perfect = false;
        assert_eq!(
            chrome.video_rect(output, frame),
            Rect::new(0, 0, 1500, 1000)
        );
    }

    #[test]
    fn letterboxing_portrait_and_hidpi_use_logical_coordinates() {
        let mut chrome = Chrome::new();
        chrome.set_fullscreen(true);
        chrome.update_at(1000, None, false, chrome.last_interaction + HIDE_AFTER);
        let rect = chrome.rect((1920, 1080), (720, 1280));
        assert_eq!(rect.height(), 1080);
        assert!(rect.x() > 0);
        assert!(chrome.pointer(0, 500, (1920, 1080), (720, 1280)).is_none());
        assert!(
            chrome
                .pointer(rect.x(), 500, (1920, 1080), (720, 1280))
                .is_some()
        );
        assert_eq!(
            chrome.pointer(720, 450, (1440, 900), (2880, 1800)),
            Some((0.5, 0.5))
        );
        assert!(chrome.pointer(20, 20, (100, 100), (0, 0)).is_none());
    }
}
