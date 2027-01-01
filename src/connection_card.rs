//! Draws the session window's connection card (`crate::connection::View`)
//! in the launcher's look: one RGBA image of the whole window (a scrim over
//! the last frame, and the card), rasterised in CPU memory at the drawable's
//! pixel density. The SDL canvas copies it over the last frame; the Metal
//! presenter shows it as a UI layer over the retained video surface, the way
//! the stats and settings panels reach it.
use crate::appearance::Theme;
use crate::connection::{Action, Stage, Tone, View};
use anyhow::{Result, anyhow};
use sdl2::{pixels::Color, rect::Rect, surface::Surface};
use std::collections::HashMap;

/// Card width in points, before narrow windows shrink it.
const WIDTH: u32 = 500;
const PADDING: u32 = 24;
const RADIUS: u32 = 12;
const BUTTON_HEIGHT: u32 = 32;
const BUTTON_RADIUS: u32 = 7;
const BUTTON_GAP: u32 = 8;
const TITLE: u16 = 20;
const BODY: u16 = 15;
const SMALL: u16 = 13;

/// The launcher's colours for the card, from the shared theme.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Palette {
    pub dark: bool,
    pub scrim: Color,
    pub panel: Color,
    pub border: Color,
    pub ink: Color,
    pub muted: Color,
    pub accent: Color,
    pub accent_hover: Color,
    pub accent_pressed: Color,
    pub button: Color,
    pub button_hover: Color,
    pub button_pressed: Color,
    pub focus: Color,
    pub track: Color,
    pub attention: Color,
    pub well: Color,
}

impl Palette {
    pub fn of(theme: Theme) -> Self {
        // The launcher's own values (src/launcher/view.rs `configure`).
        let dark = u32::from(theme.background.r)
            + u32::from(theme.background.g)
            + u32::from(theme.background.b)
            < 384;
        let accent = theme.accent;
        if dark {
            Self {
                dark,
                scrim: Color::RGBA(10, 11, 13, 170),
                panel: theme.background,
                border: Color::RGB(64, 64, 64),
                ink: Color::RGB(242, 242, 242),
                muted: Color::RGB(184, 184, 184),
                accent,
                accent_hover: Color::RGB(66, 124, 240),
                accent_pressed: Color::RGB(30, 82, 196),
                button: Color::RGB(53, 53, 53),
                button_hover: Color::RGB(64, 64, 66),
                button_pressed: Color::RGB(44, 44, 46),
                focus: Color::RGB(164, 194, 255),
                track: Color::RGB(58, 59, 64),
                attention: Color::RGB(232, 176, 60),
                well: Color::RGB(22, 23, 27),
            }
        } else {
            Self {
                dark,
                scrim: Color::RGBA(246, 247, 249, 175),
                panel: theme.background,
                border: Color::RGB(222, 222, 222),
                ink: Color::RGB(33, 35, 42),
                muted: Color::RGB(96, 101, 113),
                accent,
                accent_hover: Color::RGB(58, 116, 240),
                accent_pressed: Color::RGB(22, 76, 196),
                button: Color::RGB(242, 244, 248),
                button_hover: Color::RGB(232, 236, 243),
                button_pressed: Color::RGB(220, 225, 234),
                focus: Color::RGB(22, 64, 170),
                track: Color::RGB(230, 232, 237),
                attention: Color::RGB(196, 128, 12),
                well: Color::RGB(244, 246, 250),
            }
        }
    }
}

/// Pointer and keyboard state of the card's controls.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Hash)]
pub struct Interaction {
    pub hover: Option<Action>,
    pub pressed: Option<Action>,
    /// Shown with a focus ring once Tab moved it.
    pub focus: Option<Action>,
}

/// Where the controls ended up, in drawable pixels.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Layout {
    pub card: Option<Rect>,
    pub targets: Vec<(Action, Rect)>,
}

impl Layout {
    /// The control at a drawable-pixel position.
    pub fn hit(&self, x: i32, y: i32) -> Option<Action> {
        self.targets
            .iter()
            .find(|(_, rect)| rect.contains_point((x, y)))
            .map(|(action, _)| *action)
    }
    /// Keyboard order: as drawn, left to right, top to bottom.
    pub fn order(&self) -> Vec<Action> {
        let mut targets = self.targets.clone();
        targets.sort_by_key(|(_, rect)| (rect.y(), rect.x()));
        targets.into_iter().map(|(action, _)| action).collect()
    }
}

/// The rendered window image (RGBA, `pitch` bytes per row).
pub struct Image {
    pub surface: Surface<'static>,
}

impl Image {
    pub fn size(&self) -> (u32, u32) {
        self.surface.size()
    }
}

/// Fonts by pixel size; the card's text is rasterised at drawable density.
pub struct Card<'ttf> {
    ttf: &'ttf sdl2::ttf::Sdl2TtfContext,
    fonts: HashMap<(u16, bool), sdl2::ttf::Font<'ttf, 'static>>,
}

impl<'ttf> Card<'ttf> {
    pub fn new(ttf: &'ttf sdl2::ttf::Sdl2TtfContext) -> Self {
        Self {
            ttf,
            fonts: HashMap::new(),
        }
    }

    fn font(&mut self, pixels: u16, bold: bool) -> Result<&sdl2::ttf::Font<'ttf, 'static>> {
        if !self.fonts.contains_key(&(pixels, bold)) {
            let mut font = self
                .ttf
                .load_font(crate::launcher::font_path()?, pixels.max(1))
                .map_err(anyhow::Error::msg)?;
            if bold {
                font.set_style(sdl2::ttf::FontStyle::BOLD);
            }
            self.fonts.insert((pixels, bold), font);
        }
        Ok(&self.fonts[&(pixels, bold)])
    }

    /// Words of `text` in lines no wider than `width` pixels.
    fn wrap(&mut self, text: &str, size: u16, bold: bool, width: u32) -> Result<Vec<String>> {
        let font = self.font(size, bold)?;
        let fits = |line: &str| font.size_of(line).map_or(true, |(w, _)| w <= width);
        let mut lines = Vec::new();
        let mut line = String::new();
        for word in text.split_whitespace() {
            let candidate = if line.is_empty() {
                word.to_owned()
            } else {
                format!("{line} {word}")
            };
            if fits(&candidate) || line.is_empty() {
                line = candidate;
            } else {
                lines.push(std::mem::replace(&mut line, word.to_owned()));
            }
            // A single word wider than the line (an address, a path) is
            // broken by characters.
            while !fits(&line) && line.chars().count() > 1 {
                let mut cut = line.chars().count() - 1;
                while cut > 1 && !fits(&line.chars().take(cut).collect::<String>()) {
                    cut -= 1;
                }
                let head: String = line.chars().take(cut).collect();
                let tail: String = line.chars().skip(cut).collect();
                lines.push(head);
                line = tail;
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
        Ok(lines)
    }

    fn width_of(&mut self, text: &str, size: u16, bold: bool) -> Result<u32> {
        Ok(self
            .font(size, bold)?
            .size_of(text)
            .map_err(|error| anyhow!("{error}"))?
            .0)
    }

    /// Draw `view` for a window of `pixels` drawable pixels at `scale`
    /// pixels per point.
    pub fn render(
        &mut self,
        view: &View,
        interaction: Interaction,
        palette: Palette,
        pixels: (u32, u32),
        scale: f32,
    ) -> Result<(Image, Layout)> {
        let (width, height) = (pixels.0.max(1), pixels.1.max(1));
        let px = |points: u32| (points as f32 * scale).round() as u32;
        let font_px = |points: u16| (f32::from(points) * scale).round().clamp(1.0, 400.0) as u16;
        let mut surface = Surface::new(width, height, sdl2::pixels::PixelFormatEnum::RGBA32)
            .map_err(anyhow::Error::msg)?;
        surface
            .fill_rect(None, palette.scrim)
            .map_err(anyhow::Error::msg)?;
        let card_width = px(WIDTH).min(width.saturating_sub(px(32))).max(px(200));
        let padding = px(PADDING);
        let inner = card_width.saturating_sub(2 * padding).max(1);
        // Lay out top to bottom first (wrapped text decides the height).
        enum Item {
            Text {
                lines: Vec<String>,
                size: u16,
                bold: bool,
                color: Color,
                line_height: u32,
                indent: u32,
            },
            Gap(u32),
            Track,
            Detail(Vec<String>),
        }
        let mut items = vec![Item::Track, Item::Gap(px(18))];
        items.push(Item::Text {
            lines: self.wrap(&view.title, font_px(TITLE), true, inner)?,
            size: font_px(TITLE),
            bold: true,
            color: palette.ink,
            line_height: px(26),
            indent: 0,
        });
        for paragraph in &view.body {
            items.push(Item::Gap(px(8)));
            items.push(Item::Text {
                lines: self.wrap(paragraph, font_px(BODY), false, inner)?,
                size: font_px(BODY),
                bold: false,
                color: palette.ink,
                line_height: px(21),
                indent: 0,
            });
        }
        if !view.tips.is_empty() {
            items.push(Item::Gap(px(10)));
            for tip in &view.tips {
                let lines = self.wrap(tip, font_px(14), false, inner.saturating_sub(px(16)))?;
                items.push(Item::Text {
                    lines,
                    size: font_px(14),
                    bold: false,
                    color: palette.muted,
                    line_height: px(20),
                    // A hanging indent after the bullet.
                    indent: px(16),
                });
            }
        }
        if let Some(status) = &view.status {
            items.push(Item::Gap(px(12)));
            items.push(Item::Text {
                lines: self.wrap(status, font_px(SMALL), false, inner)?,
                size: font_px(SMALL),
                bold: false,
                color: palette.muted,
                line_height: px(18),
                indent: 0,
            });
        }
        if let Some((detail, true)) = &view.detail {
            items.push(Item::Gap(px(12)));
            let mut lines = Vec::new();
            for paragraph in detail.lines() {
                lines.extend(self.wrap(
                    paragraph,
                    font_px(SMALL),
                    false,
                    inner.saturating_sub(px(20)),
                )?);
            }
            lines.truncate(12);
            items.push(Item::Detail(lines));
        }
        // Buttons: primary rightmost; a row too narrow stacks them.
        let labels: Vec<(Action, &str, bool, u32)> = {
            let mut row = Vec::new();
            for button in view.buttons.iter().rev() {
                let text = self.width_of(&button.label, font_px(BODY), false)?;
                row.push((
                    button.action,
                    button.label.as_str(),
                    button.primary,
                    (text + px(28)).max(px(88)),
                ));
            }
            row
        };
        let disclosure = match &view.detail {
            Some((_, shown)) => Some(if *shown { "Hide details" } else { "Details" }),
            None => None,
        };
        let disclosure_width = match disclosure {
            Some(text) => self.width_of(text, font_px(SMALL), false)? + px(8),
            None => 0,
        };
        let row_width: u32 =
            labels.iter().map(|(.., w)| w + px(BUTTON_GAP)).sum::<u32>() + disclosure_width;
        let stacked = row_width > inner;
        let button_height = px(BUTTON_HEIGHT);
        let buttons_height = if stacked {
            labels.len() as u32 * (button_height + px(BUTTON_GAP))
                + if disclosure.is_some() {
                    button_height
                } else {
                    0
                }
        } else {
            button_height
        };
        let mut content = 0;
        for item in &items {
            content += match item {
                Item::Text {
                    lines, line_height, ..
                } => lines.len() as u32 * line_height,
                Item::Gap(gap) => *gap,
                Item::Track => px(4) + if view.progress.is_some() { px(22) } else { 0 },
                Item::Detail(lines) => lines.len() as u32 * px(18) + px(16) + button_height + px(8),
            };
        }
        let card_height = padding * 2 + content + px(22) + buttons_height;
        let card = Rect::new(
            (width.saturating_sub(card_width) / 2) as i32,
            (height.saturating_sub(card_height) / 2).max(px(16).min(height / 8)) as i32,
            card_width,
            card_height,
        );
        let mut layout = Layout {
            card: Some(card),
            targets: Vec::new(),
        };
        // Card: a hairline border and the panel colour.
        fill_round(&mut surface, card, px(RADIUS), palette.border)?;
        fill_round(
            &mut surface,
            Rect::new(
                card.x() + px(1).max(1) as i32,
                card.y() + px(1).max(1) as i32,
                card.width() - 2 * px(1).max(1),
                card.height() - 2 * px(1).max(1),
            ),
            px(RADIUS).saturating_sub(1),
            palette.panel,
        )?;
        let left = card.x() + padding as i32;
        let mut y = card.y() + padding as i32;
        for item in &items {
            match item {
                Item::Track => {
                    self.track(&mut surface, view, palette, left, y, inner, scale)?;
                    y += (px(4) + if view.progress.is_some() { px(22) } else { 0 }) as i32;
                }
                Item::Gap(gap) => y += *gap as i32,
                Item::Text {
                    lines,
                    size,
                    bold,
                    color,
                    line_height,
                    indent,
                } => {
                    if *indent > 0 {
                        self.text(
                            &mut surface,
                            "•",
                            *size,
                            false,
                            *color,
                            left,
                            y,
                            *line_height,
                        )?;
                    }
                    for line in lines {
                        self.text(
                            &mut surface,
                            line,
                            *size,
                            *bold,
                            *color,
                            left + *indent as i32,
                            y,
                            *line_height,
                        )?;
                        y += *line_height as i32;
                    }
                }
                Item::Detail(lines) => {
                    let well = Rect::new(left, y, inner, lines.len() as u32 * px(18) + px(16));
                    fill_round(&mut surface, well, px(6), palette.border)?;
                    fill_round(
                        &mut surface,
                        Rect::new(
                            well.x() + 1,
                            well.y() + 1,
                            well.width() - 2,
                            well.height() - 2,
                        ),
                        px(6).saturating_sub(1),
                        palette.well,
                    )?;
                    let mut line_y = y + px(8) as i32;
                    for line in lines {
                        self.text(
                            &mut surface,
                            line,
                            font_px(SMALL),
                            false,
                            palette.muted,
                            left + px(10) as i32,
                            line_y,
                            px(18),
                        )?;
                        line_y += px(18) as i32;
                    }
                    y += well.height() as i32 + px(8) as i32;
                    let copy_width = self.width_of("Copy details", font_px(BODY), false)? + px(28);
                    let copy = Rect::new(left, y, copy_width, button_height);
                    self.button(
                        &mut surface,
                        copy,
                        "Copy details",
                        false,
                        Action::Copy,
                        interaction,
                        palette,
                        scale,
                    )?;
                    layout.targets.push((Action::Copy, copy));
                    y += button_height as i32;
                }
            }
        }
        y += px(22) as i32;
        let mut place = |action: Action, rect: Rect| layout.targets.push((action, rect));
        if stacked {
            // Primary on top, full width.
            for (action, label, primary, _) in labels.iter().rev() {
                let rect = Rect::new(left, y, inner, button_height);
                self.button(
                    &mut surface,
                    rect,
                    label,
                    *primary,
                    *action,
                    interaction,
                    palette,
                    scale,
                )?;
                place(*action, rect);
                y += (button_height + px(BUTTON_GAP)) as i32;
            }
            if let Some(text) = disclosure {
                let rect = Rect::new(left, y, disclosure_width, button_height);
                self.link(
                    &mut surface,
                    rect,
                    text,
                    interaction,
                    palette,
                    font_px(SMALL),
                )?;
                place(Action::Details, rect);
            }
        } else {
            let mut x = card.right() - padding as i32;
            for (action, label, primary, w) in &labels {
                x -= *w as i32;
                let rect = Rect::new(x, y, *w, button_height);
                self.button(
                    &mut surface,
                    rect,
                    label,
                    *primary,
                    *action,
                    interaction,
                    palette,
                    scale,
                )?;
                place(*action, rect);
                x -= px(BUTTON_GAP) as i32;
            }
            if let Some(text) = disclosure {
                let rect = Rect::new(left, y, disclosure_width, button_height);
                self.link(
                    &mut surface,
                    rect,
                    text,
                    interaction,
                    palette,
                    font_px(SMALL),
                )?;
                place(Action::Details, rect);
            }
        }
        Ok((Image { surface }, layout))
    }

    /// The card's one coloured element: the attempt's three steps while it
    /// runs, an empty track while waiting, amber when the user is needed,
    /// grey when the session is over.
    #[allow(clippy::too_many_arguments)]
    fn track(
        &mut self,
        surface: &mut Surface<'static>,
        view: &View,
        palette: Palette,
        left: i32,
        y: i32,
        width: u32,
        scale: f32,
    ) -> Result<()> {
        let px = |points: u32| (points as f32 * scale).round() as u32;
        let thickness = px(4).max(2);
        match (view.tone, view.progress) {
            (_, Some(stage)) => {
                let steps = [
                    (Stage::Reaching, "Finding the host"),
                    (Stage::SigningIn, "Signing in"),
                    (Stage::Starting, "Starting video"),
                ];
                let gap = px(6);
                let segment = (width.saturating_sub(2 * gap)) / 3;
                for (index, (step, label)) in steps.iter().enumerate() {
                    let x = left + (index as u32 * (segment + gap)) as i32;
                    let color = match step.cmp(&stage) {
                        std::cmp::Ordering::Less => palette.accent,
                        // The step under way: the accent at half strength.
                        std::cmp::Ordering::Equal => mix(palette.accent, palette.track, 0.45),
                        std::cmp::Ordering::Greater => palette.track,
                    };
                    fill_round(
                        surface,
                        Rect::new(x, y, segment, thickness),
                        thickness / 2,
                        color,
                    )?;
                    let ink = if *step == stage {
                        palette.ink
                    } else {
                        palette.muted
                    };
                    let size = (12.0 * scale).round() as u16;
                    self.text(
                        surface,
                        label,
                        size,
                        false,
                        ink,
                        x,
                        y + px(8) as i32,
                        px(16),
                    )?;
                }
            }
            (Tone::Working, None) => {
                fill_round(
                    surface,
                    Rect::new(left, y, width, thickness),
                    thickness / 2,
                    palette.track,
                )?;
            }
            (Tone::Attention, None) => {
                fill_round(
                    surface,
                    Rect::new(left, y, width, thickness),
                    thickness / 2,
                    palette.attention,
                )?;
            }
            (Tone::Ended, None) => {
                fill_round(
                    surface,
                    Rect::new(left, y, width, thickness),
                    thickness / 2,
                    mix(palette.muted, palette.track, 0.5),
                )?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn button(
        &mut self,
        surface: &mut Surface<'static>,
        rect: Rect,
        label: &str,
        primary: bool,
        action: Action,
        interaction: Interaction,
        palette: Palette,
        scale: f32,
    ) -> Result<()> {
        let radius = (BUTTON_RADIUS as f32 * scale).round() as u32;
        let pressed = interaction.pressed == Some(action) && interaction.hover == Some(action);
        let hover = interaction.hover == Some(action);
        if interaction.focus == Some(action) {
            let ring = (2.0 * scale).round().max(2.0) as i32;
            let outer = Rect::new(
                rect.x() - ring - 1,
                rect.y() - ring - 1,
                rect.width() + 2 * (ring as u32 + 1),
                rect.height() + 2 * (ring as u32 + 1),
            );
            fill_round(surface, outer, radius + ring as u32 + 1, palette.focus)?;
            fill_round(
                surface,
                Rect::new(
                    outer.x() + ring,
                    outer.y() + ring,
                    outer.width() - 2 * ring as u32,
                    outer.height() - 2 * ring as u32,
                ),
                radius + 1,
                palette.panel,
            )?;
        }
        let (fill, ink) = match (primary, pressed, hover) {
            (true, true, _) => (palette.accent_pressed, Color::WHITE),
            (true, false, true) => (palette.accent_hover, Color::WHITE),
            (true, false, false) => (palette.accent, Color::WHITE),
            (false, true, _) => (palette.button_pressed, palette.ink),
            (false, false, true) => (palette.button_hover, palette.ink),
            (false, false, false) => (palette.button, palette.ink),
        };
        fill_round(surface, rect, radius, fill)?;
        let size = (f32::from(BODY) * scale).round() as u16;
        let text_width = self.width_of(label, size, false)?;
        let x = rect.x() + (rect.width().saturating_sub(text_width) / 2) as i32;
        self.text(surface, label, size, false, ink, x, rect.y(), rect.height())
    }

    fn link(
        &mut self,
        surface: &mut Surface<'static>,
        rect: Rect,
        label: &str,
        interaction: Interaction,
        palette: Palette,
        size: u16,
    ) -> Result<()> {
        let color = if interaction.hover == Some(Action::Details) {
            palette.ink
        } else {
            palette.muted
        };
        if interaction.focus == Some(Action::Details) {
            let ring = Rect::new(
                rect.x() - 2,
                rect.y() + 2,
                rect.width() + 4,
                rect.height() - 4,
            );
            fill_round(surface, ring, 4, palette.focus)?;
            fill_round(
                surface,
                Rect::new(
                    ring.x() + 2,
                    ring.y() + 2,
                    ring.width() - 4,
                    ring.height() - 4,
                ),
                3,
                palette.panel,
            )?;
        }
        self.text(
            surface,
            label,
            size,
            false,
            color,
            rect.x(),
            rect.y(),
            rect.height(),
        )?;
        // An underline marks it as a link.
        let width = self.width_of(label, size, false)?;
        let (_, text_height) = self.font(size, false)?.size_of(label).unwrap_or((0, 0));
        let base = rect.y() + (rect.height() as i32 + text_height as i32) / 2 - 1;
        surface
            .fill_rect(Rect::new(rect.x(), base, width, 1), color)
            .map_err(anyhow::Error::msg)
    }

    /// One line of text, vertically centred in a `line_height` row.
    #[allow(clippy::too_many_arguments)]
    fn text(
        &mut self,
        surface: &mut Surface<'static>,
        text: &str,
        size: u16,
        bold: bool,
        color: Color,
        x: i32,
        y: i32,
        line_height: u32,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let rendered = self
            .font(size, bold)?
            .render(text)
            .blended(color)
            .map_err(|error| anyhow!("{error}"))?;
        let top = y + (line_height as i32 - rendered.height() as i32) / 2;
        rendered
            .blit(
                None,
                surface,
                Rect::new(x, top, rendered.width(), rendered.height()),
            )
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }
}

fn mix(a: Color, b: Color, amount: f32) -> Color {
    let channel =
        |x: u8, y: u8| (f32::from(x) * amount + f32::from(y) * (1.0 - amount)).round() as u8;
    Color::RGB(channel(a.r, b.r), channel(a.g, b.g), channel(a.b, b.b))
}

/// Fill a rounded rectangle, anti-aliased at the corners, composited over
/// what is there (RGBA32 surface).
pub fn fill_round(
    surface: &mut Surface<'static>,
    rect: Rect,
    radius: u32,
    color: Color,
) -> Result<()> {
    let (width, height) = surface.size();
    let pitch = surface.pitch() as usize;
    let radius = radius.min(rect.width() / 2).min(rect.height() / 2) as f32;
    let x0 = rect.x().max(0);
    let y0 = rect.y().max(0);
    let x1 = rect.right().min(width as i32);
    let y1 = rect.bottom().min(height as i32);
    if x0 >= x1 || y0 >= y1 {
        return Ok(());
    }
    let (left, top) = (rect.x() as f32, rect.y() as f32);
    let (right, bottom) = (rect.right() as f32, rect.bottom() as f32);
    surface.with_lock_mut(|pixels| {
        for py in y0..y1 {
            let cy = py as f32 + 0.5;
            for px in x0..x1 {
                let cx = px as f32 + 0.5;
                // Distance outside the rounded corner, if in a corner box.
                let dx = if cx < left + radius {
                    left + radius - cx
                } else if cx > right - radius {
                    cx - (right - radius)
                } else {
                    0.0
                };
                let dy = if cy < top + radius {
                    top + radius - cy
                } else if cy > bottom - radius {
                    cy - (bottom - radius)
                } else {
                    0.0
                };
                let coverage = if dx > 0.0 && dy > 0.0 {
                    (radius - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if coverage <= 0.0 {
                    continue;
                }
                let alpha = coverage * f32::from(color.a) / 255.0;
                let at = py as usize * pitch + px as usize * 4;
                let pixel = &mut pixels[at..at + 4];
                let below = f32::from(pixel[3]) / 255.0;
                let out = alpha + below * (1.0 - alpha);
                for (index, channel) in [color.r, color.g, color.b].into_iter().enumerate() {
                    let mixed = (f32::from(channel) * alpha
                        + f32::from(pixel[index]) * below * (1.0 - alpha))
                        / out.max(f32::EPSILON);
                    pixel[index] = mixed.round().clamp(0.0, 255.0) as u8;
                }
                pixel[3] = (out * 255.0).round() as u8;
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::{Context, Ended, Failure, Kind, Machine, Signal};
    use crate::protocol::{EndReason, Refusal};
    use std::time::Instant;

    fn theme(dark: bool) -> Theme {
        // SAFETY-free: the values Theme::system picks, without asking the OS.
        if dark {
            Theme {
                background: Color::RGB(31, 32, 36),
                surface: Color::RGB(43, 44, 49),
                hover: Color::RGB(55, 57, 65),
                border: Color::RGB(74, 76, 84),
                ink: Color::RGB(244, 245, 248),
                accent: Color::RGB(45, 105, 224),
            }
        } else {
            Theme {
                background: Color::RGB(255, 255, 255),
                surface: Color::RGB(246, 247, 249),
                hover: Color::RGB(235, 238, 244),
                border: Color::RGB(218, 221, 228),
                ink: Color::RGB(33, 35, 42),
                accent: Color::RGB(36, 99, 232),
            }
        }
    }

    /// Every state the window can show, as the machine produces it.
    pub(crate) fn states() -> Vec<(&'static str, Machine)> {
        let now = Instant::now();
        let auto = Kind {
            auto: true,
            single_use: false,
            agent: false,
        };
        let connected = |kind| {
            let (mut machine, _) = Machine::start(kind);
            machine.connected();
            machine
        };
        let mut states = vec![("connecting", Machine::start(auto).0)];
        let mut signing_in = Machine::start(auto).0;
        signing_in.stage(Stage::SigningIn);
        states.push(("connecting-signing-in", signing_in));
        let mut reconnecting = connected(auto);
        reconnecting.ended(
            Ended::Dropped,
            Some("connection closed: transport: connection lost".into()),
        );
        states.push(("reconnecting", reconnecting.clone()));
        let mut waiting = reconnecting.clone();
        waiting.failed(
            Some(Failure::Unreachable),
            "connection timed out after 15 s; direct path unavailable and relay failed".into(),
            now,
        );
        states.push(("unreachable", waiting.clone()));
        let mut details = waiting.clone();
        details.act(crate::connection::Action::Details);
        states.push(("unreachable-details", details));
        let mut confirm = reconnecting.clone();
        confirm.escape();
        states.push(("confirm-disconnect", confirm));
        let mut lost = connected(Kind {
            auto: false,
            ..auto
        });
        lost.ended(Ended::Dropped, Some("connection closed".into()));
        states.push(("lost", lost));
        let mut ended = connected(auto);
        ended.ended(
            Ended::ByHost {
                reason: EndReason::Idle,
                text: Some("Disconnected after 30 minutes without input".into()),
            },
            None,
        );
        states.push(("host-ended-idle", ended));
        let mut by_host = connected(auto);
        by_host.ended(
            Ended::ByHost {
                reason: EndReason::ByHost,
                text: Some("The host disconnected this session".into()),
            },
            None,
        );
        states.push(("host-ended", by_host));
        let mut sign_in = Machine::start(auto).0;
        sign_in.failed(
            Some(Failure::Refused(Refusal::AuthRejected)),
            "the host did not accept the sign-in".into(),
            now,
        );
        states.push(("sign-in", sign_in));
        let mut declined = Machine::start(auto).0;
        declined.failed(
            Some(Failure::Refused(Refusal::NotApproved)),
            "the host did not approve this device".into(),
            now,
        );
        states.push(("declined", declined));
        for (name, reason) in [
            ("host-stopping", EndReason::HostStopping),
            ("account-changed", EndReason::AccountChanged),
        ] {
            let mut ended = connected(auto);
            ended.ended(Ended::ByHost { reason, text: None }, None);
            states.push((name, ended));
        }
        let mut ticket = connected(Kind {
            single_use: true,
            ..auto
        });
        ticket.ended(Ended::Dropped, None);
        states.push(("single-use-ended", ticket));
        let mut agent = connected(Kind {
            agent: true,
            ..auto
        });
        agent.ended(Ended::Dropped, None);
        states.push(("agent-paused", agent));
        let mut version = Machine::start(auto).0;
        version.failed(
            Some(Failure::Version),
            "incompatible Teleport version".into(),
            now,
        );
        states.push(("incompatible-version", version));
        let mut settings = Machine::start(auto).0;
        settings.failed(
            Some(Failure::Unsupported),
            "host cannot stream AV1; update the host or choose another --codec".into(),
            now,
        );
        states.push(("incompatible-settings", settings));
        let mut failed = connected(auto);
        failed.ended(
            Ended::Failed,
            Some("no initial decoded video for 15 seconds".into()),
        );
        states.push(("failed", failed));
        let mut settings_restart = connected(auto);
        settings_restart.ended(
            Ended::Settings("Applying new stream settings: H.265, 60 fps".into()),
            None,
        );
        states.push(("applying-settings", settings_restart));
        let _ = Signal::Fallback;
        states
    }

    /// SDL_ttf with the UI font, holding the process-wide SDL test lock
    /// (SDL and SDL_ttf are not safe to set up from parallel tests).
    fn ttf(
        test: &str,
    ) -> Option<(
        std::sync::MutexGuard<'static, ()>,
        sdl2::ttf::Sdl2TtfContext,
    )> {
        let guard = crate::test_env::lock_sdl();
        if crate::test_env::skip_unless(test, crate::launcher::font_path().is_ok(), "a UI font") {
            return None;
        }
        Some((guard, sdl2::ttf::init().unwrap()))
    }

    #[test]
    fn every_state_renders_with_one_primary_inside_the_card() {
        let Some((_guard, ttf)) = ttf("connection card") else {
            return;
        };
        let mut card = Card::new(&ttf);
        let context = Context {
            name: "Studio Mac".into(),
            wake: true,
            relay: true,
        };
        let out = std::env::var_os("TELEPORT_CARD_RENDERS").map(std::path::PathBuf::from);
        for (name, machine) in states() {
            let view = machine.view(&context);
            for (dark, (size, scale)) in [
                (false, ((1280, 720), 1.0)),
                (true, ((2560, 1440), 2.0)),
                (false, ((700, 400), 1.0)),
            ] {
                let (image, layout) = card
                    .render(
                        &view,
                        Interaction::default(),
                        Palette::of(theme(dark)),
                        size,
                        scale,
                    )
                    .unwrap();
                assert_eq!(image.size(), size);
                let bounds = layout.card.unwrap();
                for (action, rect) in &layout.targets {
                    assert!(
                        bounds.contains_rect(*rect),
                        "{name}: {action:?} at {rect:?} outside the card {bounds:?}"
                    );
                }
                let order = layout.order();
                for button in &view.buttons {
                    assert!(
                        order.contains(&button.action),
                        "{name}: {:?} not placed",
                        button.action
                    );
                }
                let centre = rect_centre(layout.targets[0].1);
                assert_eq!(layout.hit(centre.0, centre.1), Some(layout.targets[0].0));
                if let Some(directory) = &out
                    && size.0 == 1280
                {
                    let path = directory.join(format!(
                        "{name}-{}.bmp",
                        if dark { "dark" } else { "light" }
                    ));
                    image.surface.save_bmp(path).unwrap();
                }
                if let Some(directory) = &out
                    && size.0 == 2560
                {
                    let path = directory.join(format!("{name}-dark@2x.bmp"));
                    image.surface.save_bmp(path).unwrap();
                    let light = card
                        .render(
                            &view,
                            Interaction::default(),
                            Palette::of(theme(false)),
                            size,
                            scale,
                        )
                        .unwrap()
                        .0;
                    light
                        .surface
                        .save_bmp(directory.join(format!("{name}-light@2x.bmp")))
                        .unwrap();
                }
            }
        }
    }

    #[test]
    fn hover_press_and_focus_change_the_pixels() {
        let Some((_guard, ttf)) = ttf("connection card") else {
            return;
        };
        let mut card = Card::new(&ttf);
        let (machine, view) = {
            let (_, machine) = states()
                .into_iter()
                .find(|(name, _)| *name == "unreachable")
                .unwrap();
            let view = machine.view(&Context {
                name: "Studio".into(),
                wake: false,
                relay: false,
            });
            (machine, view)
        };
        let _ = machine;
        let palette = Palette::of(theme(false));
        let (plain, layout) = card
            .render(&view, Interaction::default(), palette, (1280, 720), 1.0)
            .unwrap();
        let primary = layout
            .targets
            .iter()
            .find(|(action, _)| Some(*action) == view.primary())
            .unwrap()
            .1;
        let pixel = |image: &Image, (x, y): (i32, i32)| {
            let pitch = image.surface.pitch() as usize;
            image
                .surface
                .with_lock(|p| p[y as usize * pitch + x as usize * 4..][..4].to_vec())
        };
        let probe = (primary.x() + 3, primary.y() + primary.height() as i32 / 2);
        assert_eq!(
            pixel(&plain, probe)[..3],
            [palette.accent.r, palette.accent.g, palette.accent.b]
        );
        let hover = Interaction {
            hover: view.primary(),
            ..Default::default()
        };
        let hovered = card
            .render(&view, hover, palette, (1280, 720), 1.0)
            .unwrap()
            .0;
        assert_eq!(
            pixel(&hovered, probe)[..3],
            [
                palette.accent_hover.r,
                palette.accent_hover.g,
                palette.accent_hover.b
            ]
        );
        let pressed = Interaction {
            pressed: view.primary(),
            ..hover
        };
        let down = card
            .render(&view, pressed, palette, (1280, 720), 1.0)
            .unwrap()
            .0;
        assert_eq!(
            pixel(&down, probe)[..3],
            [
                palette.accent_pressed.r,
                palette.accent_pressed.g,
                palette.accent_pressed.b
            ]
        );
        let focus = Interaction {
            focus: view.primary(),
            ..Default::default()
        };
        let focused = card
            .render(&view, focus, palette, (1280, 720), 1.0)
            .unwrap()
            .0;
        let ring = (primary.x() - 2, primary.y() + primary.height() as i32 / 2);
        assert_eq!(
            pixel(&focused, ring)[..3],
            [palette.focus.r, palette.focus.g, palette.focus.b]
        );
        assert_ne!(pixel(&plain, ring), pixel(&focused, ring));
    }

    fn rect_centre(rect: Rect) -> (i32, i32) {
        (
            rect.x() + rect.width() as i32 / 2,
            rect.y() + rect.height() as i32 / 2,
        )
    }

    #[test]
    fn rounded_fill_is_opaque_inside_and_clear_outside_the_corner() {
        let _guard = crate::test_env::lock_sdl();
        let mut surface = Surface::new(40, 40, sdl2::pixels::PixelFormatEnum::RGBA32).unwrap();
        fill_round(
            &mut surface,
            Rect::new(0, 0, 40, 40),
            10,
            Color::RGB(10, 20, 30),
        )
        .unwrap();
        let pitch = surface.pitch() as usize;
        surface.with_lock(|p| {
            assert_eq!(p[20 * pitch + 20 * 4..][..4], [10, 20, 30, 255]);
            assert_eq!(p[3], 0, "corner pixel stays transparent");
        });
    }
}
