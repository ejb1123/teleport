//! Native local host settings. Passwords never enter process arguments or logs.
use crate::access::SupportPermissions;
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
    ImportKey { path: String, fingerprint: String },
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Account,
    Devices,
    Support,
    Advanced,
}

const SECTIONS: [(Section, &str); 4] = [
    (Section::Account, "Teleport account"),
    (Section::Devices, "Trusted devices"),
    (Section::Support, "Quick Support"),
    (Section::Advanced, "Advanced"),
];

impl Section {
    fn field(self, index: usize) -> bool {
        match self {
            Self::Account => index < 3,
            Self::Advanced => index == 3,
            _ => false,
        }
    }

    fn button(self, index: usize) -> bool {
        match index {
            2 | 3 => self == Self::Account,
            4 | 5 | 19..=21 => self == Self::Support,
            6 | 7 => self == Self::Devices,
            22 | 23 => self == Self::Advanced,
            _ => true,
        }
    }
}

fn section_rect(index: usize) -> Rect {
    Rect::new(28 + index as i32 * 218, 112, 208, 42)
}

fn device_rect(index: usize) -> Rect {
    Rect::new(28, 252 + index as i32 * 52, 864, 48)
}

fn support_request(permissions: SupportPermissions, status: &Response) -> Request {
    Request::OpenSupportWith {
        keyboard_mouse: permissions.keyboard_mouse && status.input_available,
        clipboard: permissions.clipboard && status.clipboard_available,
        audio: permissions.audio && status.audio_available,
    }
}

fn account_request(values: &mut [String; 4]) -> Result<Request> {
    crate::access::validate_username(&values[0])?;
    crate::access::validate_password(&values[1])?;
    anyhow::ensure!(values[1] == values[2], "Passwords do not match.");
    values[2].zeroize();
    Ok(Request::SetPassword {
        username: values[0].clone(),
        password: std::mem::take(&mut values[1]),
    })
}

fn confirmation(index: usize, status: Option<&Response>) -> Option<&'static str> {
    Some(match index {
        1 => "Stop the host service and end sessions? Click again to confirm.",
        2 if status.is_some_and(|s| s.username.is_some()) => {
            "Changing the account revokes password-enrolled devices. Click again to confirm."
        }
        3 => "Disable login and revoke password-enrolled devices? Click again to confirm.",
        6 => "Revoke this device and disconnect its sessions? Click again to confirm.",
        7 => "Revoke all managed devices and guest invites? Click again to confirm.",
        15 => "Keyboard and mouse let this guest run programs as you. Click again to confirm.",
        17 => "Change whether this guest needs approval? Click again to confirm.",
        18 => "Voice apps on this computer may hear the guest as you. Click again to confirm.",
        22 => {
            "Keep local or SSH recovery access. Click again to require this key for new sign-ins."
        }
        23 => "New devices will need only the account password. Click again to remove MFA.",
        _ => return None,
    })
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
        Rect::new(28, 430, 864, 42),
    ];
    let buttons = [
        (Rect::new(550, 26, 164, 38), "Start service"),
        (Rect::new(728, 26, 164, 38), "Stop service"),
        (Rect::new(28, 330, 206, 40), "Save account"),
        (Rect::new(246, 330, 206, 40), "Disable login"),
        (Rect::new(28, 422, 206, 40), "Create support code"),
        (Rect::new(246, 422, 206, 40), "Close code"),
        (Rect::new(28, 582, 206, 40), "Revoke selected"),
        (Rect::new(246, 582, 206, 40), "Revoke all managed"),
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
        (Rect::new(28, 288, 278, 42), "Keyboard and mouse"),
        (Rect::new(320, 288, 278, 42), "Clipboard"),
        (Rect::new(612, 288, 280, 42), "Host audio"),
        (Rect::new(28, 490, 224, 40), "Require security key"),
        (Rect::new(266, 490, 224, 40), "Remove requirement"),
    ];
    let mut section = Section::Account;
    let mut support = SupportPermissions::default();
    let mut values: Zeroizing<[String; 4]> = Zeroizing::new(std::array::from_fn(|_| String::new()));
    let mut account_edited = false;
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
                        if !account_edited {
                            values[0] = response.username.clone().unwrap_or_default();
                        }
                        if selected
                            .as_ref()
                            .is_some_and(|id| !response.devices.iter().any(|d| &d.id == id))
                        {
                            selected = None;
                            confirm_action = None;
                        }
                        if !response.clipboard_available {
                            support.clipboard = false;
                        }
                        if !response.audio_available {
                            support.audio = false;
                        }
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
                            message = "Host settings updated.".into();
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
                    if section.field(focused)
                        && values[focused].len() + text.len() <= 1024
                        && !text.chars().any(char::is_control) =>
                {
                    account_edited |= focused == 0;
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
                } if section.field(focused) => {
                    account_edited |= focused == 0;
                    values[focused].pop();
                    confirm_action = None;
                }
                Event::KeyDown {
                    keycode: Some(Keycode::Tab),
                    ..
                } if section == Section::Account => {
                    focused = (focused + 1) % 3;
                }
                Event::KeyDown {
                    keycode: Some(Keycode::V),
                    keymod,
                    ..
                } if keymod
                    .intersects(sdl2::keyboard::Mod::LCTRLMOD | sdl2::keyboard::Mod::RCTRLMOD) =>
                {
                    if section.field(focused)
                        && let Ok(text) = video.clipboard().clipboard_text()
                        && text.len() <= 1024
                        && !text.chars().any(char::is_control)
                    {
                        values[focused].zeroize();
                        values[focused] = text;
                        account_edited |= focused == 0;
                        confirm_action = None;
                    }
                }
                Event::MouseButtonDown {
                    x,
                    y,
                    mouse_btn: sdl2::mouse::MouseButton::Left,
                    ..
                } if pending.is_none() && action.is_none() => {
                    if let Some((_, (target, _))) = SECTIONS
                        .iter()
                        .enumerate()
                        .find(|(i, _)| section_rect(*i).contains_point((x, y)))
                    {
                        if section != *target {
                            values[1].zeroize();
                            values[2].zeroize();
                            section = *target;
                            focused = if section == Section::Advanced { 3 } else { 0 };
                            confirm_action = None;
                            message.clear();
                        }
                        continue;
                    }
                    for (index, field) in fields.iter().enumerate() {
                        if section.field(index) && field.contains_point((x, y)) {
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
                            if section == Section::Devices
                                && device_rect(index).contains_point((x, y))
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
                        if !section.button(index) || !rect.contains_point((x, y)) {
                            continue;
                        }
                        let current = status.as_ref();
                        if matches!(index, 2 | 3 | 22 | 23)
                            && !private_screen(current, status_checked.elapsed())
                        {
                            message = "Account changes require a current host status and no waiting or connected guests.".into();
                            continue;
                        }
                        if index == 6 && selected.is_none() {
                            message = "Select a device to revoke.".into();
                            continue;
                        }
                        if matches!(index, 3 | 22) && current.is_none_or(|s| s.username.is_none()) {
                            message = "Configure the Teleport account first.".into();
                            continue;
                        }
                        if index == 22 && values[3].trim().is_empty() {
                            message = "Enter the path to the enrolled U2F credential file.".into();
                            continue;
                        }
                        if index == 23 && current.is_none_or(|s| !s.u2f_required) {
                            message = "No security key is required.".into();
                            continue;
                        }
                        if let Some(warning) = confirmation(index, current)
                            && confirm_action.is_none_or(|(button, _)| button != index)
                        {
                            confirm_action = Some((index, Instant::now()));
                            message = warning.into();
                            continue;
                        }
                        confirm_action = None;
                        action = match index {
                            0 => Some(Action::Service("start")),
                            1 => Some(Action::Service("stop")),
                            2 => match account_request(&mut values) {
                                Ok(request) => {
                                    account_edited = false;
                                    Some(Action::Admin(request))
                                }
                                Err(error) => {
                                    message = error.to_string();
                                    None
                                }
                            },
                            3 => {
                                values[1].zeroize();
                                values[2].zeroize();
                                account_edited = false;
                                Some(Action::Admin(Request::DisablePassword))
                            }
                            4 if private_screen(status.as_ref(), status_checked.elapsed()) => {
                                current.map(|s| Action::Admin(support_request(support, s)))
                            }
                            4 => {
                                message = "Quick Support needs a current host status and no connected or waiting guests.".into();
                                None
                            }
                            5 => {
                                pairing_code = None;
                                relay_pairing = None;
                                Some(Action::Admin(Request::ClosePairing))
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
                            19..=21 => {
                                if current.is_some_and(|s| s.pairing_open) {
                                    message = "Close the current code before changing permissions."
                                        .into();
                                } else {
                                    match index {
                                        19 if current.is_some_and(|s| s.input_available) => {
                                            support.keyboard_mouse = !support.keyboard_mouse
                                        }
                                        20 if current.is_some_and(|s| s.clipboard_available) => {
                                            support.clipboard = !support.clipboard
                                        }
                                        21 if current.is_some_and(|s| s.audio_available) => {
                                            support.audio = !support.audio
                                        }
                                        _ => {
                                            message =
                                                "Enable this capability in the host service first."
                                                    .into();
                                            continue;
                                        }
                                    }
                                    message.clear();
                                }
                                None
                            }
                            22 => current.map(|s| Action::ImportKey {
                                path: values[3].trim().to_owned(),
                                fingerprint: s.fingerprint.clone(),
                            }),
                            23 => Some(Action::Admin(Request::DisableU2f)),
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
                        Action::ImportKey { path, fingerprint } => Request::RequireU2f {
                            credential: crate::security_key::read_u2f_credential(
                                std::path::Path::new(&path),
                                &fingerprint,
                            )?,
                        },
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
        if section == Section::Devices
            && let Some(status) = &status
        {
            for (index, device) in status
                .devices
                .iter()
                .skip(device_offset)
                .take(6)
                .enumerate()
            {
                let fill = if selected.as_ref() == Some(&device.id) {
                    theme.hover
                } else {
                    theme.surface
                };
                crate::appearance::rounded(&mut canvas, device_rect(index), fill, 7)?;
            }
        }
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
        let current = status.as_ref();
        let private = private_screen(current, status_checked.elapsed());
        text("TELEPORT    /    ACCESS & SECURITY", 28, 32, 510)?;
        text(&current.map_or_else(
            || format!("Service {service_state}   ·   Host controls unavailable. Start the local service."),
            |s| format!("Service {service_state}   ·   {}   ·   Local host settings", s.listen)
        ), 28, 72, 864)?;
        let username = current.and_then(|s| s.username.as_deref());
        let fingerprint = current.map_or("", |s| s.fingerprint.as_str());
        match section {
            Section::Account => {
                text(
                    &username.map_or_else(
                        || "Create a Teleport account for this computer".to_string(),
                        |user| format!("Signed-in devices use the Teleport account “{user}”"),
                    ),
                    28,
                    184,
                    864,
                )?;
                text(
                    "One account per host. New devices sign in with this username and password.",
                    28,
                    212,
                    864,
                )?;
                text("Teleport username", 28, 248, 260)?;
                text("Password (12+ characters)", 302, 248, 278)?;
                text("Confirm password", 594, 248, 298)?;
                text(
                    "Changing or disabling this account revokes devices that signed in with its password.",
                    28,
                    396,
                    864,
                )?;
                text(
                    "Review other credentials under Trusted devices.",
                    28,
                    424,
                    864,
                )?;
                text(
                    if current.is_some_and(|s| s.u2f_required) {
                        "MFA is on. New devices also need a security key. A password change keeps that requirement."
                    } else {
                        "For an additional sign-in check, open Advanced and require a security key."
                    },
                    28,
                    478,
                    864,
                )?;
                text("HOST IDENTITY", 28, 570, 864)?;
                text(
                    "Verify this fingerprint on a new device before approving the connection.",
                    28,
                    600,
                    864,
                )?;
                text(fingerprint, 28, 632, 864)?;
            }
            Section::Devices => {
                text(
                    &format!(
                        "Trusted devices   ·   {} managed credentials",
                        current.map_or(0, |s| s.devices.len())
                    ),
                    28,
                    184,
                    864,
                )?;
                text(
                    "Select a device to remove its access. Revocation ends active sessions for that device.",
                    28,
                    212,
                    864,
                )?;
                if let Some(status) = current {
                    if status.devices.is_empty() {
                        text("No trusted devices yet.", 28, 268, 864)?;
                    }
                    for (index, device) in status
                        .devices
                        .iter()
                        .skip(device_offset)
                        .take(6)
                        .enumerate()
                    {
                        let row = device_rect(index);
                        let source = if device.guest.is_some() {
                            "Guest"
                        } else if device.source == "password" {
                            "Account"
                        } else {
                            "Owner"
                        };
                        text(
                            &format!(
                                "{} {}    ·    {source}",
                                if selected.as_ref() == Some(&device.id) {
                                    "›"
                                } else {
                                    " "
                                },
                                device.name
                            ),
                            40,
                            row.y() + 13,
                            404,
                        )?;
                        text(&device.id, 452, row.y() + 13, 426)?;
                    }
                }
                text("Scroll or use PgUp / PgDn", 652, 594, 240)?;
                text(
                    "Revoke all also cancels open invites. Legacy imported credentials stay valid.",
                    28,
                    654,
                    864,
                )?;
            }
            Section::Support => {
                text(
                    "Quick Support   ·   One use   ·   5 minutes to connect   ·   Up to 1 hour",
                    28,
                    184,
                    864,
                )?;
                text(
                    "Screen viewing is included. Choose what else the helper can use before creating the code.",
                    28,
                    218,
                    864,
                )?;
                text("SESSION PERMISSIONS", 28, 256, 864)?;
                text(
                    "Unavailable options require the matching host capability. Microphone and gamepad stay off.",
                    28,
                    350,
                    864,
                )?;
                text(
                    "You must approve the helper in the right panel before the session starts.",
                    28,
                    380,
                    864,
                )?;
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
                            text(&format!("Relay: {}", link.as_str()), 28, 485, 864)?;
                        }
                    } else {
                        text("Code hidden for privacy", 472, 432, 420)?;
                    }
                } else if current.is_some_and(|s| s.pairing_open) {
                    text(
                        "Another code is open. Close it to start again.",
                        472,
                        432,
                        420,
                    )?;
                }
                text(
                    "Share the code privately. Close code cancels unused access. To end a session, select it and click Kick.",
                    28,
                    542,
                    864,
                )?;
                text(
                    "A helper with keyboard and mouse access can run programs on this computer.",
                    28,
                    574,
                    864,
                )?;
            }
            Section::Advanced => {
                text("SYSTEM LOGIN", 28, 184, 864)?;
                text(
                    if current.is_some_and(|s| s.system_login) {
                        "System login is on. The Linux desktop owner can sign in for one session."
                    } else {
                        "System login is off. Install the Teleport PAM helper and configure the user service."
                    },
                    28,
                    215,
                    864,
                )?;
                text(
                    "Service option: --system-auth-helper /usr/lib/teleport/teleport-pam",
                    28,
                    245,
                    864,
                )?;
                text(
                    if current.is_some_and(|s| s.u2f_required) {
                        "SECURITY KEY MFA   ·   Required for new devices"
                    } else {
                        "SECURITY KEY MFA   ·   Off"
                    },
                    28,
                    304,
                    864,
                )?;
                text(
                    "Set up a Teleport password first. On a trusted client, enroll the key with this host’s fingerprint.",
                    28,
                    336,
                    864,
                )?;
                text(
                    "teleport security-key enroll --u2f --fingerprint HOST_FINGERPRINT --output key.json",
                    28,
                    364,
                    864,
                )?;
                text(
                    "Path to the enrolled U2F public credential file on this computer",
                    28,
                    402,
                    864,
                )?;
                text(
                    "Import replaces the previous key. Test the new key before giving up local or SSH recovery access.",
                    28,
                    554,
                    864,
                )?;
                text(
                    "To recover locally, run teleport host-admin disable-u2f. Already trusted devices keep access.",
                    28,
                    584,
                    864,
                )?;
                text("HOST FINGERPRINT", 28, 636, 864)?;
                text(fingerprint, 28, 668, 864)?;
            }
        }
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
                            if let Some(grant) = s.support {
                                return grant.label();
                            }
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
                    Some(Chosen::Approval(id)) => {
                        status.approvals.iter().find(|a| a.id == id).map(|a| {
                            a.support.map_or_else(
                                || "Allow or deny this guest".into(),
                                SupportPermissions::label,
                            )
                        })
                    }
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
            if !section.field(index) {
                continue;
            }
            canvas.set_draw_color(if index == focused {
                theme.accent
            } else {
                theme.border
            });
            canvas.draw_rect(*field).map_err(anyhow::Error::msg)?;
            let label = if matches!(index, 0 | 3) {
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
        for (index, (rect, label)) in buttons.into_iter().enumerate().chain(
            SECTIONS
                .into_iter()
                .enumerate()
                .map(|(i, (_, title))| (buttons.len() + i, (section_rect(i), title))),
        ) {
            if !section.button(index) {
                continue;
            }
            let toggle = match index {
                19 => Some((
                    support.keyboard_mouse,
                    current.is_some_and(|s| s.input_available),
                )),
                20 => Some((
                    support.clipboard,
                    current.is_some_and(|s| s.clipboard_available),
                )),
                21 => Some((support.audio, current.is_some_and(|s| s.audio_available))),
                _ => None,
            };
            let title = if let Some((on, available)) = toggle {
                format!(
                    "{label}    ·    {}",
                    if !available {
                        "Unavailable"
                    } else if on {
                        "On"
                    } else {
                        "Off"
                    }
                )
            } else if confirm_action.is_some_and(|(i, _)| i == index) {
                "Confirm".to_owned()
            } else if index == 2 && username.is_some() {
                "Update account".to_owned()
            } else if index == 22 && current.is_some_and(|s| s.u2f_required) {
                "Replace security key".to_owned()
            } else {
                label.to_owned()
            };
            let active = (index >= buttons.len() && SECTIONS[index - buttons.len()].0 == section)
                || toggle == Some((true, true))
                || matches!(index, 2 | 4);
            let fill = if pending.is_some() || toggle.is_some_and(|(_, available)| !available) {
                theme.surface
            } else if active {
                theme.accent
            } else {
                theme.hover
            };
            crate::appearance::rounded(&mut canvas, rect, fill, 7)?;
            let surface = font
                .render(&title)
                .blended(if fill == theme.accent {
                    sdl2::pixels::Color::WHITE
                } else {
                    theme.ink
                })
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
            support: Some(SupportPermissions::default()),
            id,
            name: "Helper".into(),
            device: None,
            remaining_s: 30,
        }
    }

    #[test]
    fn support_defaults_to_input_only_and_intersects_host_capabilities() {
        let all = Response {
            input_available: true,
            audio_available: true,
            clipboard_available: true,
            ..Default::default()
        };
        let defaults = SupportPermissions::default();
        assert!(matches!(
            support_request(defaults, &all),
            Request::OpenSupportWith {
                keyboard_mouse: true,
                clipboard: false,
                audio: false,
            }
        ));
        let custom = SupportPermissions {
            keyboard_mouse: false,
            audio: true,
            clipboard: true,
        };
        assert!(matches!(
            support_request(custom, &all),
            Request::OpenSupportWith {
                keyboard_mouse: false,
                clipboard: true,
                audio: true,
            }
        ));
        assert!(matches!(
            support_request(custom, &Response::default()),
            Request::OpenSupportWith {
                keyboard_mouse: false,
                clipboard: false,
                audio: false,
            }
        ));
        assert_eq!(defaults.label(), "Screen + input");
        assert_eq!(custom.label(), "Screen + clipboard + audio");
    }

    #[test]
    fn changing_account_and_mfa_requires_explicit_confirmation() {
        let status = Response {
            username: Some("owner".into()),
            ..Default::default()
        };
        for index in [2, 3, 6, 7, 22, 23] {
            assert!(confirmation(index, Some(&status)).is_some());
        }
        assert!(confirmation(2, Some(&Response::default())).is_none());
        let mut values = [
            "owner".into(),
            "publictestpassword".into(),
            "other".into(),
            String::new(),
        ];
        assert!(account_request(&mut values).is_err());
        values[2] = values[1].clone();
        let mut request = account_request(&mut values).unwrap();
        assert!(matches!(request, Request::SetPassword { .. }));
        assert!(values[1].is_empty() && values[2].is_empty());
        request.clear_password();
    }

    #[test]
    fn navigation_keeps_hidden_actions_and_inputs_inactive() {
        for (index, (section, _)) in SECTIONS.iter().enumerate() {
            for other in index + 1..SECTIONS.len() {
                assert!(!section_rect(index).has_intersection(section_rect(other)));
            }
            for field in 0..4 {
                assert_eq!(
                    section.field(field),
                    matches!(
                        (section, field),
                        (Section::Account, 0..=2) | (Section::Advanced, 3)
                    )
                );
            }
            assert_eq!(section.button(4), *section == Section::Support);
            assert_eq!(section.button(6), *section == Section::Devices);
            assert_eq!(section.button(22), *section == Section::Advanced);
        }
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
            support: None,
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
