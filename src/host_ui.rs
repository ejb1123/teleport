//! Native local host settings. Passwords never enter process arguments or logs.
use crate::host_admin::{self, Request, Response};
use anyhow::{Context, Result};
use sdl2::{event::Event, keyboard::Keycode, rect::Rect};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use zeroize::{Zeroize, Zeroizing};

enum Action {
    Admin(Request),
    Service(&'static str),
}

/// What the sessions column has selected.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Chosen {
    Approval(u64),
    Session(u64),
}

const SUPPORT_LIFETIME: Duration = Duration::from_secs(300);

/// The settings window itself may be in the stream. Hide links and codes
/// before approving a guest, and fail closed when status is unavailable.
fn private_screen(status: Option<&Response>, age: Duration) -> bool {
    age < Duration::from_secs(2)
        && status.is_some_and(|s| {
            s.approvals.is_empty()
                && !s
                    .sessions
                    .iter()
                    .any(|session| session.role == crate::protocol::Role::Guest)
        })
}

fn support_request(open: bool) -> Request {
    if open {
        Request::OpenSupport
    } else {
        Request::ClosePairing
    }
}

fn answer_guest(status: Option<&Response>, chosen: Option<Chosen>, allow: bool) -> Option<Request> {
    let Some(Chosen::Approval(id)) = chosen else {
        return None;
    };
    status?
        .approvals
        .iter()
        .any(|a| a.id == id && a.remaining_s > 0)
        .then_some(Request::AnswerGuest { id, allow })
}

/// Rows of the sessions column: guests waiting for approval first.
fn session_rows(status: &Response) -> Vec<(Chosen, String)> {
    let mut rows: Vec<(Chosen, String)> = status
        .approvals
        .iter()
        .map(|request| {
            (
                Chosen::Approval(request.id),
                format!("WAITING {} s  {}", request.remaining_s, request.name),
            )
        })
        .collect();
    rows.extend(status.sessions.iter().map(|session| {
        (
            Chosen::Session(session.id),
            format!(
                "{}{} {}  {}",
                if session.control { "⌨ " } else { "" },
                session.role.label(),
                session.name,
                session.transport
            ),
        )
    }));
    rows
}

/// A guest's permissions toggled in the sessions column.
fn toggled(
    status: &Response,
    chosen: Option<Chosen>,
    change: impl FnOnce(&mut crate::protocol::Permissions, &mut bool),
) -> Option<Request> {
    let Some(Chosen::Session(id)) = chosen else {
        return None;
    };
    let session = status.sessions.iter().find(|s| s.id == id)?;
    let device = session.device.clone()?;
    let grant = status
        .devices
        .iter()
        .find(|d| d.id == device)
        .and_then(|d| d.guest)?;
    let (mut permissions, mut trusted) = (grant.permissions, grant.trusted);
    change(&mut permissions, &mut trusted);
    Some(Request::SetGuest {
        id: device,
        permissions: Some(permissions),
        trusted: Some(trusted),
    })
}
pub fn run() -> Result<()> {
    let directory = host_admin::default_directory()?;
    let (sdl, video) = crate::windowing::init()?;
    let ttf = sdl2::ttf::init().map_err(anyhow::Error::msg)?;
    let font = ttf
        .load_font(crate::launcher::font_path()?, 16)
        .map_err(anyhow::Error::msg)?;
    let window = video
        .window("Teleport Host Settings", 1260, 800)
        .position_centered()
        .allow_highdpi()
        .resizable()
        .build()?;
    let window = crate::windowing::with_icon(window);
    let mut canvas = crate::windowing::software(window)?;
    canvas.set_logical_size(1260, 800)?;
    let mut theme = crate::appearance::Theme::system();
    let textures = canvas.texture_creator();
    let mut events = sdl.event_pump().map_err(anyhow::Error::msg)?;
    video.text_input().start();
    let fields = [
        Rect::new(28, 274, 260, 42),
        Rect::new(302, 274, 278, 42),
        Rect::new(594, 274, 298, 42),
    ];
    let buttons = [
        (Rect::new(28, 118, 164, 38), "Start service"),
        (Rect::new(204, 118, 164, 38), "Stop service"),
        (Rect::new(28, 330, 206, 40), "Save password"),
        (Rect::new(246, 330, 206, 40), "Disable login"),
        (Rect::new(28, 422, 206, 40), "Quick Support"),
        (Rect::new(246, 422, 206, 40), "Close code"),
        (Rect::new(28, 690, 206, 40), "Revoke selected"),
        (Rect::new(246, 690, 206, 40), "Revoke all managed"),
        // Sessions and guests (docs/guests.md), right column.
        (Rect::new(940, 392, 146, 36), "Allow"),
        (Rect::new(1098, 392, 146, 36), "Deny"),
        (Rect::new(940, 436, 146, 36), "Kick"),
        (Rect::new(1098, 436, 146, 36), "Take control"),
        (Rect::new(940, 480, 146, 36), "Release control"),
        (Rect::new(1098, 480, 146, 36), "Invite guest"),
        (Rect::new(940, 524, 146, 36), "Gamepad on/off"),
        (Rect::new(1098, 524, 146, 36), "Keys+mouse"),
        (Rect::new(940, 568, 146, 36), "Clipboard"),
        (Rect::new(1098, 568, 146, 36), "Trusted"),
        (Rect::new(940, 612, 146, 34), "Microphone"),
    ];
    let mut values = [String::new(), String::new(), String::new()];
    let mut focused = 0;
    let mut status: Option<Response> = None;
    let mut status_checked = Instant::now();
    let mut message = String::from("Checking the local host service…");
    let mut service_state = String::from("unknown");
    let mut pairing_code: Option<(Zeroizing<String>, Instant)> = None;
    let mut relay_pairing: Option<Zeroizing<String>> = None;
    let mut selected: Option<String> = None;
    let mut confirm_action: Option<(usize, Instant)> = None;
    let mut device_offset = 0usize;
    // A guest waiting for approval or a connected session (right column).
    let mut chosen: Option<Chosen> = None;
    let mut invite_link: Option<(Zeroizing<String>, Instant)> = None;
    let mut last_service_check = Instant::now() - Duration::from_secs(10);
    let mut pending = None;
    let mut last_refresh = Instant::now() - Duration::from_secs(5);
    'running: loop {
        if confirm_action.is_some_and(|(_, when)| when.elapsed() > Duration::from_secs(10)) {
            confirm_action = None;
            message = "Confirmation expired; no change made.".into();
        }
        device_offset = device_offset.min(
            status
                .as_ref()
                .map_or(0, |s| s.devices.len().saturating_sub(6)),
        );
        if let Some(receiver) = &pending {
            let receiver: &mpsc::Receiver<(Result<Response>, Option<String>, bool)> = receiver;
            if let Ok((result, state, background)) = receiver.try_recv() {
                pending = None;
                if let Some(state) = state {
                    service_state = state;
                }
                match result {
                    Ok(mut response) => {
                        let opened = response.code.is_some();
                        if let Some(code) = response.code.take() {
                            pairing_code = Some((Zeroizing::new(code), last_refresh));
                            relay_pairing = response.relay_pairing.take().map(Zeroizing::new);
                        }
                        if !response.pairing_open {
                            pairing_code = None;
                            relay_pairing = None;
                        }
                        if let Some(link) = response.invite.take() {
                            invite_link = Some((Zeroizing::new(link), Instant::now()));
                        }
                        if !background {
                            message = "Host settings updated. Existing trusted devices stay connected unless revoked.".into();
                            if opened {
                                message = "Share the code privately. Select the waiting guest, then choose Allow or Deny.".into();
                            }
                            if invite_link
                                .as_ref()
                                .is_some_and(|(_, when)| when.elapsed() < Duration::from_secs(1))
                                && response
                                    .sessions
                                    .iter()
                                    .any(|s| s.role == crate::protocol::Role::Guest)
                            {
                                message = "Invite created; its link stays hidden while a guest is connected (or run host-admin create-invite privately).".into();
                            }
                        }
                        // Keep a selection by ID, never by list position. A stale
                        // click must not approve the next person in line.
                        if chosen.is_some_and(|row| {
                            !session_rows(&response)
                                .iter()
                                .any(|(candidate, _)| *candidate == row)
                        }) {
                            chosen = None;
                            confirm_action = None;
                        }
                        status_checked = last_refresh;
                        status = Some(response);
                    }
                    Err(error) => {
                        message = error.to_string();
                        status = None;
                        pairing_code = None;
                        relay_pairing = None;
                        invite_link = None;
                    }
                }
            }
        }
        let mut action = None;
        for event in events.poll_iter() {
            match event {
                Event::Window {
                    win_event: sdl2::event::WindowEvent::FocusGained,
                    ..
                } => theme = crate::appearance::Theme::system(),
                Event::Quit { .. }
                | Event::KeyDown {
                    keycode: Some(Keycode::Escape),
                    ..
                } => break 'running,
                Event::TextInput { text, .. }
                    if pending.is_none()
                        && values[focused].len() + text.len() <= 256
                        && !text.chars().any(char::is_control) =>
                {
                    values[focused].push_str(&text);
                    confirm_action = None;
                }
                Event::MouseWheel { y, .. } => {
                    device_offset = device_offset.saturating_add_signed(-(y as isize)).min(
                        status
                            .as_ref()
                            .map_or(0, |s| s.devices.len().saturating_sub(6)),
                    );
                    confirm_action = None;
                }
                Event::KeyDown {
                    keycode: Some(Keycode::PageDown),
                    ..
                } => {
                    device_offset = device_offset.saturating_add(6).min(
                        status
                            .as_ref()
                            .map_or(0, |s| s.devices.len().saturating_sub(6)),
                    );
                }
                Event::KeyDown {
                    keycode: Some(Keycode::PageUp),
                    ..
                } => {
                    device_offset = device_offset.saturating_sub(6);
                }
                Event::KeyDown {
                    keycode: Some(Keycode::Backspace),
                    ..
                } => {
                    values[focused].pop();
                }
                Event::KeyDown {
                    keycode: Some(Keycode::Tab),
                    ..
                } => {
                    focused = (focused + 1) % 3;
                }
                Event::KeyDown {
                    keycode: Some(Keycode::V),
                    keymod,
                    ..
                } if keymod
                    .intersects(sdl2::keyboard::Mod::LCTRLMOD | sdl2::keyboard::Mod::RCTRLMOD) =>
                {
                    if let Ok(text) = video.clipboard().clipboard_text()
                        && text.len() <= 256
                        && !text.chars().any(char::is_control)
                    {
                        values[focused] = text;
                    }
                }
                Event::MouseButtonDown {
                    x,
                    y,
                    mouse_btn: sdl2::mouse::MouseButton::Left,
                    ..
                } if pending.is_none() => {
                    for (index, field) in fields.iter().enumerate() {
                        if field.contains_point((x, y)) {
                            focused = index;
                            confirm_action = None;
                        }
                    }
                    if let Some(status) = &status {
                        for (index, device) in status
                            .devices
                            .iter()
                            .skip(device_offset)
                            .take(6)
                            .enumerate()
                        {
                            if Rect::new(28, 510 + index as i32 * 28, 864, 26)
                                .contains_point((x, y))
                            {
                                selected = Some(device.id.clone());
                                confirm_action = None;
                            }
                        }
                        for (index, (row, _)) in
                            session_rows(status).into_iter().take(11).enumerate()
                        {
                            if Rect::new(940, 64 + index as i32 * 28, 304, 26)
                                .contains_point((x, y))
                            {
                                chosen = Some(row);
                                confirm_action = None;
                            }
                        }
                    }
                    for (index, (rect, _)) in buttons.iter().enumerate() {
                        if !rect.contains_point((x, y)) {
                            continue;
                        }
                        let needs_confirmation = [1, 3, 6, 7, 15, 18].contains(&index)
                            || (index == 2
                                && status.as_ref().is_some_and(|s| s.username.is_some()));
                        if needs_confirmation
                            && confirm_action.is_none_or(|(button, _)| button != index)
                        {
                            confirm_action = Some((index, Instant::now()));
                            message = if index == 15 {
                                "Keyboard and mouse let a guest act as you on this computer (run programs, open these settings). Click again to confirm."
                            } else if index == 18 {
                                "A guest's microphone plays as this computer's \"Teleport Microphone\": voice apps here hear the guest as you. Click again to confirm."
                            } else {
                                "Click that button again to confirm. Revocation disconnects affected devices."
                            }
                            .into();
                            continue;
                        }
                        confirm_action = None;
                        action = match index {
                            0 => Some(Action::Service("start")),
                            1 => Some(Action::Service("stop")),
                            2 => {
                                if values[1] != values[2] {
                                    message = "Passwords do not match.".into();
                                    None
                                } else {
                                    let password = std::mem::take(&mut values[1]);
                                    values[2].zeroize();
                                    Some(Action::Admin(Request::SetPassword {
                                        username: values[0].clone(),
                                        password,
                                    }))
                                }
                            }
                            3 => Some(Action::Admin(Request::DisablePassword)),
                            4 if private_screen(status.as_ref(), status_checked.elapsed()) => {
                                Some(Action::Admin(support_request(true)))
                            }
                            4 => {
                                message = "Quick Support needs a current host status and no connected or waiting guests.".into();
                                None
                            }
                            5 => {
                                pairing_code = None;
                                relay_pairing = None;
                                Some(Action::Admin(support_request(false)))
                            }
                            6 => selected
                                .clone()
                                .map(|id| Action::Admin(Request::RevokeDevice { id })),
                            7 => Some(Action::Admin(Request::RevokeAllDevices)),
                            8 | 9 => {
                                if let Some(request) =
                                    answer_guest(status.as_ref(), chosen, index == 8)
                                {
                                    if index == 8 {
                                        pairing_code = None;
                                        relay_pairing = None;
                                        invite_link = None;
                                    }
                                    Some(Action::Admin(request))
                                } else {
                                    message = "Select a waiting guest first.".into();
                                    None
                                }
                            }
                            10 => match chosen {
                                Some(Chosen::Session(id)) => {
                                    Some(Action::Admin(Request::Kick { id }))
                                }
                                _ => {
                                    message = "Select a connected session first.".into();
                                    None
                                }
                            },
                            11 => Some(Action::Admin(Request::TakeControl)),
                            12 => Some(Action::Admin(Request::ReleaseControl)),
                            13 => Some(Action::Admin(Request::CreateInvite {
                                name: "Guest".into(),
                                uses: 1,
                                seconds: 3600,
                                permissions: crate::protocol::Permissions::GUEST_DEFAULT,
                            })),
                            14..=18 => {
                                let request = status.as_ref().and_then(|status| {
                                    toggled(status, chosen, |permissions, trusted| match index {
                                        14 => permissions.gamepad = !permissions.gamepad,
                                        15 => {
                                            permissions.keyboard_mouse = !permissions.keyboard_mouse
                                        }
                                        16 => permissions.clipboard = !permissions.clipboard,
                                        17 => *trusted = !*trusted,
                                        _ => permissions.microphone = !permissions.microphone,
                                    })
                                });
                                if request.is_none() {
                                    message = "Select a connected guest first (owners always have full control).".into();
                                }
                                request.map(Action::Admin)
                            }
                            _ => None,
                        };
                    }
                }
                _ => (),
            }
        }
        if pending.is_none()
            && (action.is_some() || last_refresh.elapsed() >= Duration::from_secs(1))
        {
            // Background refreshes every second (guests waiting for
            // approval); the service state only every five.
            let background = action.is_none();
            let check_service =
                !background || last_service_check.elapsed() >= Duration::from_secs(5);
            if check_service {
                last_service_check = Instant::now();
            }
            let action = action.unwrap_or(Action::Admin(Request::Status));
            let directory = directory.clone();
            let (sender, receiver) = mpsc::channel();
            pending = Some(receiver);
            last_refresh = Instant::now();
            std::thread::spawn(move || {
                let result = (|| {
                    let mut request = match action {
                        Action::Admin(request) => request,
                        Action::Service(verb) => {
                            let output = std::process::Command::new("systemctl")
                                .args(["--user", verb, "teleport-desktop.service"])
                                .output()
                                .context("run user service control")?;
                            anyhow::ensure!(
                                output.status.success(),
                                "service operation failed: {}",
                                String::from_utf8_lossy(&output.stderr)
                            );
                            Request::Status
                        }
                    };
                    let result = host_admin::call(&directory, &request);
                    request.clear_password();
                    result
                })();
                let state = check_service.then(|| {
                    std::process::Command::new("systemctl")
                        .args(["--user", "is-active", "teleport-desktop.service"])
                        .output()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                        .unwrap_or_else(|_| "unavailable".into())
                });
                let _ = sender.send((result, state, background));
            });
        }
        canvas.set_draw_color(theme.background);
        canvas.clear();
        canvas.set_draw_color(theme.surface);
        canvas
            .fill_rect(Rect::new(920, 0, 340, 800))
            .map_err(anyhow::Error::msg)?;
        let mut text = |label: &str, x: i32, y: i32, width: u32| -> Result<()> {
            if label.is_empty() {
                return Ok(());
            }
            let surface = font
                .render(label)
                .blended(theme.ink)
                .map_err(anyhow::Error::msg)?;
            let texture = textures.create_texture_from_surface(&surface)?;
            let source = Rect::new(0, 0, surface.width().min(width), surface.height());
            canvas
                .copy(
                    &texture,
                    source,
                    Rect::new(x, y, source.width(), source.height()),
                )
                .map_err(anyhow::Error::msg)?;
            Ok(())
        };
        text("Teleport   /   Host settings", 28, 26, 864)?;
        text(
            &format!("User service: {service_state}    •    Local controls only"),
            28,
            65,
            864,
        )?;
        text(
            &status
                .as_ref()
                .map(|s| {
                    format!(
                        "Listen: {}   Teleport login: {}{}",
                        s.listen,
                        s.username.as_deref().unwrap_or("disabled"),
                        if s.u2f_required {
                            " + U2F touch (new devices)"
                        } else {
                            ""
                        }
                    )
                })
                .unwrap_or_else(|| {
                    "Host control unavailable. Start the updated persistent host service.".into()
                }),
            28,
            92,
            864,
        )?;
        text(
            "Host identity   ·   Verify this fingerprint on new clients",
            28,
            180,
            864,
        )?;
        text(
            if status.as_ref().is_some_and(|s| s.system_login) {
                "Linux account login: enabled (desktop owner, one session)"
            } else {
                "Linux login: disabled; install PAM helper and enable it in service configuration"
            },
            28,
            158,
            864,
        )?;
        text(
            &status
                .as_ref()
                .map(|s| s.fingerprint.clone())
                .unwrap_or_default(),
            28,
            208,
            864,
        )?;
        text("Teleport username", 28, 248, 260)?;
        text("Password (12+ characters)", 302, 248, 278)?;
        text("Confirm password", 594, 248, 298)?;
        text(
            "Teleport manages this login on this host only.",
            472,
            330,
            420,
        )?;
        text("teleport host-admin require-u2f FILE", 472, 352, 420)?;
        text(
            "Quick Support   ·   Single-use code valid for 5 minutes   ·   One guest session up to 1 hour",
            28,
            376,
            864,
        )?;
        text(
            "Approval required for screen, keyboard and mouse. Clipboard, microphone and gamepad are off.",
            28,
            398,
            864,
        )?;
        let private = private_screen(status.as_ref(), status_checked.elapsed());
        if let Some((code, when)) = &pairing_code
            && let Some(left) = SUPPORT_LIFETIME.checked_sub(when.elapsed())
            && !left.is_zero()
        {
            if private {
                let seconds = left.as_secs() + u64::from(left.subsec_nanos() != 0);
                text(
                    &format!(
                        "Support code  {}    {}:{:02} left",
                        code.as_str(),
                        seconds / 60,
                        seconds % 60
                    ),
                    472,
                    432,
                    420,
                )?;
                if let Some(link) = &relay_pairing {
                    text(&format!("Relay: {}", link.as_str()), 28, 462, 864)?;
                }
            } else {
                text("Code hidden for privacy", 472, 432, 420)?;
            }
        }
        text(
            &format!(
                "Managed devices ({})   ·   Legacy imported credentials are preserved",
                status.as_ref().map_or(0, |s| s.devices.len())
            ),
            28,
            482,
            864,
        )?;
        if let Some(status) = &status {
            for (index, device) in status
                .devices
                .iter()
                .skip(device_offset)
                .take(6)
                .enumerate()
            {
                text(
                    &format!(
                        "{} {}   {}",
                        if selected.as_ref() == Some(&device.id) {
                            "›"
                        } else {
                            " "
                        },
                        device.name,
                        device.id
                    ),
                    28,
                    512 + index as i32 * 28,
                    864,
                )?;
            }
        }
        text("Scroll / PgUp / PgDn", 684, 696, 208)?;
        // Sessions and guests (docs/guests.md).
        text("SESSIONS / GUEST APPROVAL", 940, 26, 304)?;
        match &status {
            Some(status) => {
                let rows = session_rows(status);
                if rows.is_empty() {
                    text("No session connected", 940, 64, 304)?;
                }
                for (index, (row, label)) in rows.iter().take(11).enumerate() {
                    text(
                        &format!("{} {label}", if chosen == Some(*row) { "›" } else { " " }),
                        940,
                        66 + index as i32 * 28,
                        304,
                    )?;
                }
                // What the selected guest may do.
                let detail = match chosen {
                    Some(Chosen::Session(id)) => {
                        status.sessions.iter().find(|s| s.id == id).map(|s| {
                            let trusted = s
                                .device
                                .as_ref()
                                .and_then(|device| status.devices.iter().find(|d| &d.id == device))
                                .and_then(|d| d.guest)
                                .is_some_and(|grant| grant.trusted);
                            format!(
                                "{}{}",
                                s.permissions.label(),
                                if trusted { ", trusted" } else { "" }
                            )
                        })
                    }
                    Some(Chosen::Approval(_)) => Some("Allow or deny this guest".into()),
                    None if !status.approvals.is_empty() => {
                        Some("Select a waiting guest above".into())
                    }
                    None => None,
                };
                text(detail.as_deref().unwrap_or(""), 940, 372, 304)?;
                text(
                    &format!("Open invites: {}", status.invites.len()),
                    1098,
                    616,
                    146,
                )?;
            }
            None => text("Host control unavailable", 940, 64, 304)?,
        }
        if let Some((link, _)) = invite_link
            .as_ref()
            .filter(|(_, when)| when.elapsed() < Duration::from_secs(120) && private)
        {
            // As secret as a pairing code: shown here only, never logged.
            text(
                "Invite link (one use, 1 hour; give it to the guest):",
                940,
                650,
                304,
            )?;
            for (index, chunk) in link.as_bytes().chunks(34).enumerate().take(4) {
                text(
                    &String::from_utf8_lossy(chunk),
                    940,
                    676 + index as i32 * 22,
                    304,
                )?;
            }
        }
        text(&message, 28, 752, 864)?;
        for (index, field) in fields.iter().enumerate() {
            canvas.set_draw_color(if index == focused {
                theme.accent
            } else {
                theme.border
            });
            canvas.draw_rect(*field).map_err(anyhow::Error::msg)?;
            let label = if index == 0 {
                values[index].clone()
            } else {
                "•".repeat(values[index].chars().count())
            };
            if !label.is_empty() {
                let surface = font
                    .render(&label)
                    .blended(theme.ink)
                    .map_err(anyhow::Error::msg)?;
                let texture = textures.create_texture_from_surface(&surface)?;
                let width = surface.width().min(field.width() - 16);
                canvas
                    .copy(
                        &texture,
                        Rect::new(0, 0, width, surface.height()),
                        Rect::new(field.x() + 8, field.y() + 10, width, surface.height()),
                    )
                    .map_err(anyhow::Error::msg)?;
            }
        }
        for (rect, label) in buttons {
            let fill = if pending.is_some() {
                theme.surface
            } else {
                theme.hover
            };
            crate::appearance::rounded(&mut canvas, rect, fill, 7)?;
            let surface = font
                .render(label)
                .blended(theme.ink)
                .map_err(anyhow::Error::msg)?;
            let texture = textures.create_texture_from_surface(&surface)?;
            canvas
                .copy(
                    &texture,
                    None,
                    Rect::new(
                        rect.x() + 12,
                        rect.y() + 10,
                        surface.width(),
                        surface.height(),
                    ),
                )
                .map_err(anyhow::Error::msg)?;
        }
        canvas.present();
        std::thread::sleep(Duration::from_millis(16));
    }
    values[1].zeroize();
    values[2].zeroize();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guests::{ApprovalSummary, SessionSummary};
    use crate::protocol::{Permissions, Role};

    fn waiting(id: u64) -> ApprovalSummary {
        ApprovalSummary {
            id,
            name: "Helper".into(),
            device: None,
            remaining_s: 30,
        }
    }

    #[test]
    fn quick_support_never_issues_an_owner_code() {
        assert!(matches!(support_request(true), Request::OpenSupport));
        assert!(matches!(support_request(false), Request::ClosePairing));
    }

    #[test]
    fn approval_requires_a_live_explicit_selection() {
        let mut status = Response {
            approvals: vec![waiting(42), waiting(17)],
            ..Response::default()
        };
        assert!(answer_guest(Some(&status), None, true).is_none());
        assert!(answer_guest(Some(&status), Some(Chosen::Session(42)), true).is_none());
        let selected = Some(Chosen::Approval(17));
        assert!(matches!(
            answer_guest(Some(&status), selected, true),
            Some(Request::AnswerGuest {
                id: 17,
                allow: true
            })
        ));
        assert!(matches!(
            answer_guest(Some(&status), selected, false),
            Some(Request::AnswerGuest {
                id: 17,
                allow: false
            })
        ));
        status.approvals[1].remaining_s = 0;
        assert!(answer_guest(Some(&status), selected, true).is_none());
        status.approvals.pop();
        assert!(answer_guest(Some(&status), selected, true).is_none());
        assert!(answer_guest(None, selected, true).is_none());
    }

    #[test]
    fn secrets_require_fresh_status_without_waiting_or_connected_guests() {
        let mut status = Response::default();
        assert!(!private_screen(None, Duration::ZERO));
        assert!(!private_screen(Some(&status), Duration::from_secs(2)));
        assert!(private_screen(Some(&status), Duration::ZERO));
        status.approvals.push(waiting(42));
        assert!(!private_screen(Some(&status), Duration::ZERO));
        status.approvals.clear();
        status.sessions.push(SessionSummary {
            id: 42,
            name: "Helper".into(),
            device: None,
            role: Role::Guest,
            permissions: Permissions::GUEST_DEFAULT,
            control: false,
            transport: "direct".into(),
            connected_s: 0,
            idle_s: 0,
        });
        assert!(!private_screen(Some(&status), Duration::ZERO));
    }
}
