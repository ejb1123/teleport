//! Host settings inside the launcher's Settings window (Linux hosts): the
//! Teleport account, trusted devices, Quick Support, connected sessions and
//! security-key MFA. Requests go over the private same-user admin socket;
//! the rules for secrets and confirmations live in `crate::host_ui`.
use super::*;
use crate::access::SupportPermissions;
use crate::host_admin::{Request, Response};
use crate::host_ui::{self, Action, Chosen, Reply, control};
use std::time::Instant;

const DANGER: Color32 = Color32::from_rgb(200, 48, 48);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::launcher) enum HostSection {
    Account,
    Devices,
    Support,
    Sessions,
    Advanced,
    Configuration,
}

pub(in crate::launcher) struct HostSettings {
    directory: Result<PathBuf, String>,
    support: SupportPermissions,
    /// Username, password, confirmation.
    values: Zeroizing<[String; 3]>,
    key_path: String,
    account_edited: bool,
    status: Option<Response>,
    status_checked: Instant,
    message: String,
    service_state: String,
    pairing_code: Option<(Zeroizing<String>, Instant)>,
    relay_pairing: Option<Zeroizing<String>>,
    selected: Option<String>,
    confirm: Option<(usize, Instant)>,
    chosen: Option<Chosen>,
    invite_link: Option<(Zeroizing<String>, Instant)>,
    last_service_check: Option<Instant>,
    last_refresh: Option<Instant>,
    pending: Option<std::sync::mpsc::Receiver<Reply>>,
    /// The system service's state, when one serves this computer.
    daemon: Option<crate::daemon::State>,
    /// Setting values being typed, by key.
    edits: std::collections::BTreeMap<String, String>,
}

impl HostSettings {
    pub(in crate::launcher) fn new() -> Self {
        Self {
            directory: crate::host_admin::default_directory().map_err(|e| e.to_string()),
            support: SupportPermissions::default(),
            values: Zeroizing::new(std::array::from_fn(|_| String::new())),
            key_path: String::new(),
            account_edited: false,
            status: None,
            status_checked: Instant::now(),
            message: "Checking the local host service…".into(),
            service_state: "unknown".into(),
            pairing_code: None,
            relay_pairing: None,
            selected: None,
            confirm: None,
            chosen: None,
            invite_link: None,
            last_service_check: None,
            last_refresh: None,
            pending: None,
            daemon: None,
            edits: Default::default(),
        }
    }

    /// Forget typed passwords (leaving the page or the window).
    pub(in crate::launcher) fn clear_secrets(&mut self) {
        self.values[1].zeroize();
        self.values[2].zeroize();
        self.confirm = None;
    }

    fn private(&self) -> bool {
        host_ui::private_screen(self.status.as_ref(), self.status_checked.elapsed())
    }

    /// Collect a finished request and keep the status fresh: every second
    /// while the page is shown (guests waiting for approval), the service
    /// state every five.
    pub(in crate::launcher) fn poll(&mut self) {
        if self
            .confirm
            .is_some_and(|(_, when)| when.elapsed() > Duration::from_secs(10))
        {
            self.confirm = None;
            self.message = "Confirmation expired; no change made.".into();
        }
        if let Some(receiver) = &self.pending
            && let Ok(reply) = receiver.try_recv()
        {
            self.pending = None;
            if let Some(state) = reply.service {
                self.service_state = state;
            }
            if reply.daemon.is_some() {
                self.daemon = reply.daemon;
            }
            match reply.status {
                Ok(response) => self.apply(response, reply.background),
                // A refused password changes nothing: keep what is shown.
                Err(error) if reply.denied => self.message = format!("{error:#}"),
                Err(error) => {
                    // With a system service, a stopped host is a normal state
                    // that the header explains.
                    if !(reply.background && self.daemon.is_some()) {
                        self.message = format!("{error:#}");
                    } else if self.message.starts_with("Checking") {
                        self.message.clear();
                    }
                    self.status = None;
                    self.pairing_code = None;
                    self.relay_pairing = None;
                    self.invite_link = None;
                }
            }
        }
        if self.pending.is_none()
            && self
                .last_refresh
                .is_none_or(|when| when.elapsed() >= Duration::from_secs(1))
        {
            self.send(None);
        }
    }

    fn apply(&mut self, mut response: Response, background: bool) {
        let requested = self.last_refresh.unwrap_or_else(Instant::now);
        if !self.account_edited {
            self.values[0] = response.username.clone().unwrap_or_default();
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|id| !response.devices.iter().any(|d| &d.id == id))
        {
            self.selected = None;
            self.confirm = None;
        }
        if !response.clipboard_available {
            self.support.clipboard = false;
        }
        if !response.audio_available {
            self.support.audio = false;
        }
        let opened = response.code.is_some();
        if let Some(code) = response.code.take() {
            self.pairing_code = Some((Zeroizing::new(code), requested));
            self.relay_pairing = response.relay_pairing.take().map(Zeroizing::new);
        }
        if !response.pairing_open {
            self.pairing_code = None;
            self.relay_pairing = None;
        }
        if let Some(link) = response.invite.take() {
            self.invite_link = Some((Zeroizing::new(link), Instant::now()));
        }
        if !background {
            self.message = if opened {
                "Share the code privately. Approve the helper under Sessions.".into()
            } else {
                "Host settings updated.".into()
            };
            if self
                .invite_link
                .as_ref()
                .is_some_and(|(_, when)| when.elapsed() < Duration::from_secs(1))
                && response
                    .sessions
                    .iter()
                    .any(|s| s.role == crate::protocol::Role::Guest)
            {
                self.message = "Invite created; its link stays hidden while a guest is connected (or run host-admin create-invite privately).".into();
            }
        } else if self.status.is_none() && self.message.starts_with("Checking") {
            self.message.clear();
        }
        // Keep a selection by ID, never by list position. A stale click
        // must not approve the next person in line.
        if self.chosen.is_some_and(|row| {
            !host_ui::session_rows(&response)
                .iter()
                .any(|(candidate, _)| *candidate == row)
        }) {
            self.chosen = None;
            self.confirm = None;
        }
        self.status_checked = requested;
        self.status = Some(response);
    }

    fn send(&mut self, action: Option<Action>) {
        let directory = match &self.directory {
            Ok(directory) => directory.clone(),
            Err(error) => {
                self.message = error.clone();
                self.last_refresh = Some(Instant::now());
                return;
            }
        };
        let check_service = action.is_some()
            || self
                .last_service_check
                .is_none_or(|when| when.elapsed() >= Duration::from_secs(5));
        if check_service {
            self.last_service_check = Some(Instant::now());
        }
        self.last_refresh = Some(Instant::now());
        self.pending = Some(host_ui::spawn(directory, action, check_service));
    }

    /// A control was clicked: check it, ask for confirmation where it is
    /// risky, then run it.
    fn press(&mut self, index: usize) {
        if self.pending.is_some() {
            return;
        }
        let current = self.status.as_ref();
        if matches!(
            index,
            control::SAVE_ACCOUNT
                | control::DISABLE_LOGIN
                | control::REQUIRE_KEY
                | control::REMOVE_KEY
        ) && !self.private()
        {
            self.message =
                "Account changes need a current host status and no waiting or connected guests."
                    .into();
            return;
        }
        if index == control::REVOKE && self.selected.is_none() {
            self.message = "Select a device to revoke.".into();
            return;
        }
        if matches!(index, control::DISABLE_LOGIN | control::REQUIRE_KEY)
            && current.is_none_or(|s| s.username.is_none())
        {
            self.message = "Set up the Teleport account first.".into();
            return;
        }
        if index == control::REQUIRE_KEY && self.key_path.trim().is_empty() {
            self.message = "Enter the path to the enrolled U2F credential file.".into();
            return;
        }
        if index == control::REMOVE_KEY && current.is_none_or(|s| !s.u2f_required) {
            self.message = "No security key is required.".into();
            return;
        }
        if let Some(warning) = host_ui::confirmation(index, current)
            && self.confirm.is_none_or(|(button, _)| button != index)
        {
            self.confirm = Some((index, Instant::now()));
            self.message = warning.into();
            return;
        }
        self.confirm = None;
        let action = match index {
            control::START_SERVICE => Some(Action::Service("start")),
            control::STOP_SERVICE => Some(Action::Service("stop")),
            control::SAVE_ACCOUNT => match host_ui::account_request(&mut self.values) {
                Ok(request) => {
                    self.account_edited = false;
                    Some(Action::Admin(request))
                }
                Err(error) => {
                    self.message = error.to_string();
                    None
                }
            },
            control::DISABLE_LOGIN => {
                self.clear_secrets();
                self.account_edited = false;
                Some(Action::Admin(Request::DisablePassword))
            }
            control::CREATE_CODE if self.private() => {
                current.map(|s| Action::Admin(host_ui::support_request(self.support, s)))
            }
            control::CREATE_CODE => {
                self.message =
                    "Quick Support needs a current host status and no connected or waiting guests."
                        .into();
                None
            }
            control::CLOSE_CODE => {
                self.pairing_code = None;
                self.relay_pairing = None;
                Some(Action::Admin(Request::ClosePairing))
            }
            control::REVOKE => self
                .selected
                .clone()
                .map(|id| Action::Admin(Request::RevokeDevice { id })),
            control::REVOKE_ALL => Some(Action::Admin(Request::RevokeAllDevices)),
            control::ALLOW | control::DENY => {
                let allow = index == control::ALLOW;
                match host_ui::answer_guest(current, self.chosen, allow) {
                    Some(request) => {
                        if allow {
                            self.pairing_code = None;
                            self.relay_pairing = None;
                            self.invite_link = None;
                        }
                        Some(Action::Admin(request))
                    }
                    None => {
                        self.message = "Select a waiting guest first.".into();
                        None
                    }
                }
            }
            control::KICK => match self.chosen {
                Some(Chosen::Session(id)) => Some(Action::Admin(Request::Kick { id })),
                _ => {
                    self.message = "Select a connected session first.".into();
                    None
                }
            },
            control::TAKE_CONTROL => Some(Action::Admin(Request::TakeControl)),
            control::RELEASE_CONTROL => Some(Action::Admin(Request::ReleaseControl)),
            control::INVITE => Some(Action::Admin(Request::CreateInvite {
                name: "Guest".into(),
                uses: 1,
                seconds: 3600,
                permissions: crate::protocol::Permissions::GUEST_DEFAULT,
            })),
            control::GAMEPAD..=control::MICROPHONE => {
                let request = current.and_then(|status| {
                    host_ui::toggled(status, self.chosen, |permissions, trusted| match index {
                        control::GAMEPAD => permissions.gamepad = !permissions.gamepad,
                        control::KEYBOARD_MOUSE => {
                            permissions.keyboard_mouse = !permissions.keyboard_mouse
                        }
                        control::CLIPBOARD => permissions.clipboard = !permissions.clipboard,
                        control::TRUSTED => *trusted = !*trusted,
                        _ => permissions.microphone = !permissions.microphone,
                    })
                });
                if request.is_none() {
                    self.message =
                        "Select a connected guest first (owners always have full control).".into();
                }
                request.map(Action::Admin)
            }
            control::REQUIRE_KEY => current.map(|s| Action::ImportKey {
                path: self.key_path.trim().to_owned(),
                fingerprint: s.fingerprint.clone(),
            }),
            control::REMOVE_KEY => Some(Action::Admin(Request::DisableU2f)),
            _ => None,
        };
        if action.is_some() {
            self.send(action);
        }
    }

    /// Quick Support permission toggles (before a code is created).
    fn toggle_support(&mut self, which: usize) {
        let current = self.status.as_ref();
        if current.is_some_and(|s| s.pairing_open) {
            self.message = "Close the current code before changing permissions.".into();
            return;
        }
        let (on, available) = match which {
            0 => (
                &mut self.support.keyboard_mouse,
                current.is_some_and(|s| s.input_available),
            ),
            1 => (
                &mut self.support.clipboard,
                current.is_some_and(|s| s.clipboard_available),
            ),
            _ => (
                &mut self.support.audio,
                current.is_some_and(|s| s.audio_available),
            ),
        };
        if available {
            *on = !*on;
            self.message.clear();
        } else {
            self.message = "Turn this on in the host service first.".into();
        }
    }
}

/// One action button. Shows "Confirm" while it waits for a second click.
fn action(ui: &mut Ui, host: &HostSettings, index: usize, label: &str, primary: bool) -> bool {
    let confirming = host.confirm.is_some_and(|(i, _)| i == index);
    let label = if confirming {
        "Click again to confirm"
    } else {
        label
    };
    let enabled = host.pending.is_none();
    let button = if confirming {
        Button::new(RichText::new(label).color(Color32::WHITE)).fill(DANGER)
    } else if primary {
        Button::new(RichText::new(label).color(Color32::WHITE)).fill(BLUE)
    } else {
        Button::new(label)
    };
    ui.add_enabled(enabled, button.min_size(vec2(0., 34.)).corner_radius(6))
        .clicked()
}

fn heading(ui: &mut Ui, title: &str, detail: &str) {
    ui.label(RichText::new(title).size(17.).strong());
    if !detail.is_empty() {
        ui.add_space(2.);
        ui.label(RichText::new(detail).color(muted(ui)));
    }
    ui.add_space(12.);
}

fn caption(ui: &mut Ui, label: &str) {
    ui.label(RichText::new(label).size(12.5).strong().color(muted(ui)));
    ui.add_space(4.);
}

/// A text field; true when its text changed.
fn input(ui: &mut Ui, id: &str, value: &mut String, hint: &str, secret: bool, width: f32) -> bool {
    let response = ui.add(
        TextEdit::singleline(value)
            .id_salt(id)
            .hint_text(hint)
            .password(secret)
            .margin(vec2(10., 8.))
            .desired_width(width),
    );
    if secret && let Some(mut state) = TextEdit::load_state(ui.ctx(), response.id) {
        // Never make an earlier password available via Undo.
        state.clear_undoer();
        state.store(ui.ctx(), response.id);
    }
    response.changed()
}

/// A rounded row in a list, highlighted when selected.
fn list_row(ui: &mut Ui, selected: bool, left: &str, right: &str) -> bool {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 40.), Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    let fill = if selected {
        ui.visuals().selection.bg_fill
    } else if response.hovered() {
        ui.visuals().widgets.hovered.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 6, fill);
    let ink = if selected {
        ui.visuals().selection.stroke.color
    } else {
        ui.visuals().text_color()
    };
    let galley = |text: &str, max: f32, color: Color32| {
        let mut job = egui::text::LayoutJob::simple_singleline(
            text.to_owned(),
            FontId::proportional(14.5),
            color,
        );
        job.wrap.max_width = max;
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        ui.painter().layout_job(job)
    };
    let left = galley(left, width * 0.55, ink);
    ui.painter().galley(
        pos2(rect.left() + 12., rect.center().y - left.size().y / 2.),
        left,
        ink,
    );
    let dim = if selected { ink } else { muted(ui) };
    let right = galley(right, width * 0.4, dim);
    ui.painter().galley(
        pos2(
            rect.right() - 12. - right.size().x,
            rect.center().y - right.size().y / 2.,
        ),
        right,
        dim,
    );
    response.clicked()
}

fn capitalized(text: &str) -> String {
    let mut characters = text.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default()
}

fn mono(ui: &mut Ui, text: &str) {
    ui.add(
        egui::Label::new(RichText::new(text).monospace().size(13.5))
            .wrap_mode(egui::TextWrapMode::Wrap),
    );
}

impl Launcher {
    /// Draw one Host section in `ui` (the settings content column).
    pub(super) fn host_section(&mut self, ui: &mut Ui, section: HostSection) {
        let host = &mut self.host;
        host.poll();
        let width = ui.available_width();
        // Draw from the status, then apply the click: a click acts on the
        // status that was on screen.
        let status = host.status.take();
        let current = status.as_ref();
        let private = host_ui::private_screen(current, host.status_checked.elapsed());
        let mut pressed = None;
        let mut support_toggle = None;
        // Service state, always visible at the top of Host sections.
        let daemon = host.daemon.clone();
        let mut setting = None;
        ui.horizontal(|ui| {
            let green = Color32::from_rgb(32, 177, 112);
            let amber = Color32::from_rgb(222, 160, 40);
            let grey = Color32::from_gray(141);
            let (dot, label, stop) = match &daemon {
                // System service: it is always there; this is about the host.
                Some(state) if !state.accepting => (grey, "Not accepting connections", false),
                Some(_) if current.is_some() => (green, "Host running", true),
                Some(state) if state.user.is_none() => {
                    (amber, "Waiting for someone to log in to the desktop", true)
                }
                Some(_) => (amber, "Host starting", true),
                None if current.is_some() => (green, "Host service running", true),
                None if host.service_state == "active" => (amber, "Host service starting", true),
                None => (grey, "Host service stopped", false),
            };
            let (r, _) = ui.allocate_exact_size(vec2(10., 20.), Sense::hover());
            ui.painter().circle_filled(r.center(), 4.5, dot);
            ui.label(RichText::new(label).strong());
            if let Some(s) = current {
                ui.label(RichText::new(format!("·  {}", s.listen)).color(muted(ui)));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if stop {
                    if action(ui, host, control::STOP_SERVICE, "Stop", false) {
                        pressed = Some(control::STOP_SERVICE);
                    }
                } else if action(ui, host, control::START_SERVICE, "Start", true) {
                    pressed = Some(control::START_SERVICE);
                }
            });
        });
        if daemon.is_some() {
            ui.label(
                RichText::new("Changes here ask for an administrator's password.")
                    .size(13.)
                    .color(muted(ui)),
            );
        }
        ui.add_space(10.);
        ui.separator();
        ui.add_space(12.);
        match section {
            HostSection::Account => {
                let username = current.and_then(|s| s.username.clone());
                heading(
                    ui,
                    "Teleport account",
                    "One account per computer. New devices sign in with this username and password.",
                );
                caption(ui, "USERNAME");
                if input(
                    ui,
                    "host-username",
                    &mut host.values[0],
                    "Username",
                    false,
                    width,
                ) {
                    host.account_edited = true;
                }
                ui.add_space(10.);
                let half = (width - 12.) / 2.;
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        caption(ui, "PASSWORD");
                        let _ = input(
                            ui,
                            "host-password",
                            &mut host.values[1],
                            "12+ characters",
                            true,
                            half,
                        );
                    });
                    ui.add_space(4.);
                    ui.vertical(|ui| {
                        caption(ui, "CONFIRM PASSWORD");
                        let _ = input(
                            ui,
                            "host-confirm",
                            &mut host.values[2],
                            "Repeat password",
                            true,
                            half,
                        );
                    });
                });
                ui.add_space(14.);
                ui.horizontal(|ui| {
                    let save = if username.is_some() {
                        "Update account"
                    } else {
                        "Create account"
                    };
                    if action(ui, host, control::SAVE_ACCOUNT, save, true) {
                        pressed = Some(control::SAVE_ACCOUNT);
                    }
                    if username.is_some()
                        && action(ui, host, control::DISABLE_LOGIN, "Disable login", false)
                    {
                        pressed = Some(control::DISABLE_LOGIN);
                    }
                });
                ui.add_space(8.);
                ui.label(
                    RichText::new(
                        "Changing or disabling the account revokes devices that signed in with its password.",
                    )
                    .color(muted(ui)),
                );
                ui.add_space(18.);
                caption(ui, "HOST FINGERPRINT");
                ui.label(
                    RichText::new("Compare it on a new device before approving the connection.")
                        .color(muted(ui)),
                );
                ui.add_space(4.);
                mono(
                    ui,
                    current.map_or("Unavailable", |s| s.fingerprint.as_str()),
                );
            }
            HostSection::Devices => {
                let count = current.map_or(0, |s| s.devices.len());
                heading(
                    ui,
                    "Trusted devices",
                    "Devices that can connect without signing in. Revoking one ends its sessions.",
                );
                egui::Frame::NONE
                    .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                    .corner_radius(8)
                    .inner_margin(4)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("devices")
                            .max_height(230.)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 2.;
                                match current {
                                    Some(s) if !s.devices.is_empty() => {
                                        for device in &s.devices {
                                            let kind = if device.guest.is_some() {
                                                "Guest"
                                            } else if device.source == "password" {
                                                "Account"
                                            } else {
                                                "Owner"
                                            };
                                            let selected =
                                                host.selected.as_ref() == Some(&device.id);
                                            if list_row(ui, selected, &device.name, kind) {
                                                host.selected = Some(device.id.clone());
                                                host.confirm = None;
                                            }
                                        }
                                    }
                                    _ => {
                                        ui.add_space(8.);
                                        ui.label(
                                            RichText::new("No trusted devices yet.")
                                                .color(muted(ui)),
                                        );
                                        ui.add_space(8.);
                                    }
                                }
                            });
                    });
                ui.add_space(12.);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled_ui(host.selected.is_some(), |ui| {
                            action(ui, host, control::REVOKE, "Revoke selected", false)
                        })
                        .inner
                    {
                        pressed = Some(control::REVOKE);
                    }
                    if count > 0 && action(ui, host, control::REVOKE_ALL, "Revoke all", false) {
                        pressed = Some(control::REVOKE_ALL);
                    }
                });
                ui.add_space(6.);
                ui.label(RichText::new("Revoke all also cancels open invites.").color(muted(ui)));
            }
            HostSection::Support => {
                heading(
                    ui,
                    "Quick Support",
                    "A one-time code for someone helping you: valid 5 minutes, sessions up to 1 hour. You approve them under Sessions.",
                );
                caption(ui, "THE HELPER CAN USE");
                let toggles = [
                    (
                        "Keyboard and mouse",
                        host.support.keyboard_mouse,
                        current.is_some_and(|s| s.input_available),
                    ),
                    (
                        "Clipboard",
                        host.support.clipboard,
                        current.is_some_and(|s| s.clipboard_available),
                    ),
                    (
                        "Desktop audio",
                        host.support.audio,
                        current.is_some_and(|s| s.audio_available),
                    ),
                ];
                for (i, (label, on, available)) in toggles.into_iter().enumerate() {
                    let mut value = on && available;
                    let response = ui.add_enabled(
                        available && host.pending.is_none(),
                        egui::Checkbox::new(&mut value, label),
                    );
                    if response.clicked() {
                        support_toggle = Some(i);
                    }
                }
                ui.label(
                    RichText::new("Screen viewing is always included. Greyed-out options need the matching host capability.")
                        .color(muted(ui)),
                );
                ui.add_space(14.);
                let open = current.is_some_and(|s| s.pairing_open);
                ui.horizontal(|ui| {
                    if !open && action(ui, host, control::CREATE_CODE, "Create support code", true)
                    {
                        pressed = Some(control::CREATE_CODE);
                    }
                    if open && action(ui, host, control::CLOSE_CODE, "Close code", false) {
                        pressed = Some(control::CLOSE_CODE);
                    }
                });
                ui.add_space(12.);
                if let Some((code, when)) = &host.pairing_code
                    && let Some(left) = host_ui::SUPPORT_LIFETIME.checked_sub(when.elapsed())
                    && !left.is_zero()
                {
                    if private {
                        let seconds = left.as_secs() + u64::from(left.subsec_nanos() != 0);
                        egui::Frame::NONE
                            .fill(ui.visuals().faint_bg_color)
                            .corner_radius(8)
                            .inner_margin(14)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                caption(ui, "SUPPORT CODE");
                                ui.label(
                                    RichText::new(code.as_str()).monospace().size(26.).strong(),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "{}:{:02} left to connect",
                                        seconds / 60,
                                        seconds % 60
                                    ))
                                    .color(muted(ui)),
                                );
                                if let Some(link) = &host.relay_pairing {
                                    ui.add_space(6.);
                                    caption(ui, "RELAY");
                                    mono(ui, link.as_str());
                                }
                            });
                    } else {
                        ui.label(
                            RichText::new("Code hidden while a guest is connected or waiting.")
                                .color(muted(ui)),
                        );
                    }
                } else if open {
                    ui.label(
                        RichText::new("Another code is open. Close it to start again.")
                            .color(muted(ui)),
                    );
                }
                ui.add_space(8.);
                ui.label(
                    RichText::new("A helper with keyboard and mouse access can run programs on this computer.")
                        .color(muted(ui)),
                );
            }
            HostSection::Sessions => {
                heading(
                    ui,
                    "Sessions",
                    "Who is connected now, and guests waiting for your approval.",
                );
                // Waiting guests first, then connected sessions.
                let rows: Vec<(Chosen, String, String)> = current.map_or_else(Vec::new, |status| {
                    let waiting = status.approvals.iter().map(|a| {
                        (
                            Chosen::Approval(a.id),
                            a.name.clone(),
                            format!("Waiting for approval · {} s", a.remaining_s),
                        )
                    });
                    let sessions = status.sessions.iter().map(|s| {
                        let mut detail = format!("{} · {}", s.role.label(), s.transport);
                        if s.control {
                            detail.push_str(" · in control");
                        }
                        (Chosen::Session(s.id), s.name.clone(), detail)
                    });
                    waiting.chain(sessions).collect()
                });
                egui::Frame::NONE
                    .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                    .corner_radius(8)
                    .inner_margin(4)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("sessions")
                            .max_height(170.)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 2.;
                                if rows.is_empty() {
                                    ui.add_space(8.);
                                    ui.label(
                                        RichText::new(if current.is_some() {
                                            "No one is connected."
                                        } else {
                                            "Host control unavailable."
                                        })
                                        .color(muted(ui)),
                                    );
                                    ui.add_space(8.);
                                }
                                for (row, name, detail) in &rows {
                                    if list_row(ui, host.chosen == Some(*row), name, detail) {
                                        host.chosen = Some(*row);
                                        host.confirm = None;
                                    }
                                }
                            });
                    });
                ui.add_space(8.);
                let detail = current.and_then(|status| match host.chosen {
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
                        Some("Select a waiting guest above.".into())
                    }
                    None => None,
                });
                if let Some(detail) = detail {
                    ui.label(RichText::new(detail).color(muted(ui)));
                    ui.add_space(6.);
                }
                match host.chosen {
                    Some(Chosen::Approval(_)) => {
                        ui.horizontal(|ui| {
                            if action(ui, host, control::ALLOW, "Allow", true) {
                                pressed = Some(control::ALLOW);
                            }
                            if action(ui, host, control::DENY, "Deny", false) {
                                pressed = Some(control::DENY);
                            }
                        });
                    }
                    Some(Chosen::Session(_)) => {
                        ui.horizontal_wrapped(|ui| {
                            for (index, label) in [
                                (control::KICK, "Disconnect"),
                                (control::KEYBOARD_MOUSE, "Keyboard & mouse"),
                                (control::CLIPBOARD, "Clipboard"),
                                (control::GAMEPAD, "Gamepad"),
                                (control::MICROPHONE, "Microphone"),
                                (control::TRUSTED, "Trusted"),
                            ] {
                                if action(ui, host, index, label, false) {
                                    pressed = Some(index);
                                }
                            }
                        });
                    }
                    None => {}
                }
                ui.add_space(14.);
                caption(ui, "THIS COMPUTER");
                ui.horizontal_wrapped(|ui| {
                    for (index, label) in [
                        (control::TAKE_CONTROL, "Take control"),
                        (control::RELEASE_CONTROL, "Release control"),
                        (control::INVITE, "Invite guest"),
                    ] {
                        if action(ui, host, index, label, false) {
                            pressed = Some(index);
                        }
                    }
                    if let Some(s) = current {
                        ui.label(
                            RichText::new(format!("Open invites: {}", s.invites.len()))
                                .color(muted(ui)),
                        );
                    }
                });
                if let Some((link, _)) = host
                    .invite_link
                    .as_ref()
                    .filter(|(_, when)| when.elapsed() < Duration::from_secs(120) && private)
                {
                    // As secret as a pairing code: shown here only, never logged.
                    ui.add_space(8.);
                    caption(ui, "INVITE LINK  ·  ONE USE, 1 HOUR");
                    mono(ui, link.as_str());
                }
            }
            HostSection::Advanced => {
                heading(ui, "Sign-in security", "");
                caption(ui, "SYSTEM LOGIN");
                ui.label(if current.is_some_and(|s| s.system_login) {
                    "On. The Linux desktop owner can sign in for one session."
                } else {
                    "Off. Install the Teleport PAM helper and start the host with --system-auth-helper."
                });
                ui.add_space(16.);
                caption(ui, "SECURITY KEY");
                let required = current.is_some_and(|s| s.u2f_required);
                ui.label(if required {
                    "Required for new devices."
                } else {
                    "Not required. New devices need only the account password."
                });
                ui.add_space(4.);
                ui.label(
                    RichText::new("Enroll a key on a trusted client with this host's fingerprint:")
                        .color(muted(ui)),
                );
                mono(
                    ui,
                    "teleport security-key enroll --u2f --fingerprint HOST_FINGERPRINT --output key.json",
                );
                ui.add_space(8.);
                caption(ui, "ENROLLED CREDENTIAL FILE");
                let _ = input(
                    ui,
                    "host-key-path",
                    &mut host.key_path,
                    "/path/to/key.json",
                    false,
                    width,
                );
                ui.add_space(10.);
                ui.horizontal(|ui| {
                    let label = if required {
                        "Replace security key"
                    } else {
                        "Require security key"
                    };
                    if action(ui, host, control::REQUIRE_KEY, label, false) {
                        pressed = Some(control::REQUIRE_KEY);
                    }
                    if required
                        && action(ui, host, control::REMOVE_KEY, "Remove requirement", false)
                    {
                        pressed = Some(control::REMOVE_KEY);
                    }
                });
                ui.add_space(6.);
                ui.label(
                    RichText::new("To recover locally, run teleport host-admin disable-u2f.")
                        .color(muted(ui)),
                );
            }
            HostSection::Configuration => {
                heading(
                    ui,
                    "Host configuration",
                    "How this computer shares its desktop. Changing a setting restarts the host and ends its sessions.",
                );
                match &daemon {
                    None => {
                        ui.label(
                            RichText::new(
                                "Available when the Teleport system service runs on this computer. Without it, the host's options come from its service file.",
                            )
                            .color(muted(ui)),
                        );
                    }
                    Some(state) => {
                        if !state.local_overrides {
                            ui.label(
                                RichText::new("Managed by this computer's system configuration; shown for reference.")
                                    .color(muted(ui)),
                            );
                            ui.add_space(8.);
                        }
                        let editable = state.local_overrides && host.pending.is_none();
                        let rule = ui.visuals().widgets.noninteractive.bg_stroke;
                        for (slot, entry) in state.settings.iter().enumerate() {
                            let (row, _) = ui.allocate_exact_size(
                                vec2(ui.available_width(), 52.),
                                Sense::hover(),
                            );
                            if slot > 0 {
                                ui.painter().hline(row.x_range(), row.top(), rule);
                            }
                            let cy = row.center().y;
                            text(
                                ui,
                                row.left(),
                                cy - if entry.changed { 8. } else { 0. },
                                &entry.label,
                                15.,
                                ui.visuals().text_color(),
                            );
                            if entry.changed {
                                text(
                                    ui,
                                    row.left(),
                                    cy + 11.,
                                    "Changed on this computer",
                                    12.,
                                    muted(ui),
                                );
                            }
                            let mut right = row.right();
                            let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(row));
                            if !editable {
                                ui.disable();
                            }
                            if entry.changed {
                                let r = Rect::from_min_size(
                                    pos2(right - 70., cy - 16.),
                                    vec2(70., 32.),
                                );
                                if ui.place(r, Button::new("Reset").corner_radius(6)).clicked() {
                                    host.edits.remove(&entry.key);
                                    setting = Some((entry.key.clone(), None));
                                }
                                right -= 78.;
                            }
                            match entry.kind.as_str() {
                                "flag" => {
                                    let mut on = entry.value.as_bool().unwrap_or(false);
                                    let r = Rect::from_min_size(
                                        pos2(right - 30., cy - 16.),
                                        vec2(30., 32.),
                                    );
                                    if ui.place(r, egui::Checkbox::without_text(&mut on)).changed()
                                    {
                                        setting = Some((entry.key.clone(), Some(on.into())));
                                    }
                                }
                                "choice" => {
                                    let now = entry.value.as_str().unwrap_or("").to_owned();
                                    let mut chosen = now.clone();
                                    let r = Rect::from_min_size(
                                        pos2(right - 200., cy - 17.),
                                        vec2(200., 34.),
                                    );
                                    let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(r));
                                    egui::ComboBox::from_id_salt(("host-setting", &entry.key))
                                        .width(200.)
                                        .selected_text(if now.is_empty() {
                                            "Default".to_owned()
                                        } else {
                                            capitalized(&now)
                                        })
                                        .show_ui(ui, |ui| {
                                            for choice in &entry.choices {
                                                ui.selectable_value(
                                                    &mut chosen,
                                                    choice.clone(),
                                                    capitalized(choice),
                                                );
                                            }
                                        });
                                    if chosen != now {
                                        setting = Some((entry.key.clone(), Some(chosen.into())));
                                    }
                                }
                                kind => {
                                    let shown = match &entry.value {
                                        serde_json::Value::String(text) => text.clone(),
                                        serde_json::Value::Number(number) => number.to_string(),
                                        _ => String::new(),
                                    };
                                    let edit = host
                                        .edits
                                        .entry(entry.key.clone())
                                        .or_insert_with(|| shown.clone());
                                    let dirty = *edit != shown;
                                    if dirty {
                                        let r = Rect::from_min_size(
                                            pos2(right - 70., cy - 16.),
                                            vec2(70., 32.),
                                        );
                                        let apply = ui.place(
                                            r,
                                            Button::new(
                                                RichText::new("Apply").color(Color32::WHITE),
                                            )
                                            .fill(BLUE)
                                            .corner_radius(6),
                                        );
                                        if apply.clicked() {
                                            let value = if kind == "number" {
                                                edit.trim()
                                                    .parse::<u64>()
                                                    .ok()
                                                    .map(serde_json::Value::from)
                                            } else {
                                                Some(edit.trim().to_owned().into())
                                            };
                                            match value {
                                                Some(value) => {
                                                    setting = Some((entry.key.clone(), Some(value)))
                                                }
                                                None => {
                                                    host.message = "Enter a whole number.".into()
                                                }
                                            }
                                        }
                                        right -= 78.;
                                    }
                                    let r = Rect::from_min_size(
                                        pos2(right - 250., cy - 17.),
                                        vec2(250., 34.),
                                    );
                                    ui.place(
                                        r,
                                        TextEdit::singleline(edit)
                                            .id_salt(("host-setting", &entry.key))
                                            .hint_text("Default")
                                            .margin(vec2(10., 8.))
                                            .desired_width(230.),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        if host.status.is_none() {
            host.status = status;
        }
        if let Some(index) = pressed {
            host.press(index);
        }
        if let Some(which) = support_toggle {
            host.toggle_support(which);
        }
        if let Some((key, value)) = setting
            && host.pending.is_none()
        {
            host.edits.remove(&key);
            host.send(Some(Action::Setting { key, value }));
        }
        if !host.message.is_empty() {
            ui.add_space(14.);
            ui.label(RichText::new(&host.message).color(muted(ui)));
        }
    }
}

#[cfg(test)]
impl HostSettings {
    pub(in crate::launcher) fn selected_device(&self) -> Option<&str> {
        self.selected.as_deref()
    }
    /// A host with an account, devices, one session and one waiting guest,
    /// and no background refresh.
    pub(in crate::launcher) fn sample() -> Self {
        use crate::guests::{ApprovalSummary, SessionSummary};
        use crate::protocol::{Permissions, Role};
        let mut host = Self::new();
        host.directory = Err("test".into());
        host.last_refresh = Some(Instant::now() + Duration::from_secs(3600));
        host.service_state = "active".into();
        host.daemon = Some(crate::daemon::State {
            accepting: true,
            user: Some("ej".into()),
            host_running: true,
            local_overrides: true,
            settings: serde_json::from_value(serde_json::json!([
                {"key": "listen", "label": "Listen address", "kind": "address", "value": "0.0.0.0:4443", "changed": false},
                {"key": "audio_source", "label": "Desktop audio source", "kind": "text", "value": "alsa_output.usb-PreSonus.monitor", "changed": true},
                {"key": "clipboard", "label": "Allow clipboard sharing", "kind": "flag", "value": true, "changed": false},
                {"key": "max_sessions", "label": "Sessions at once", "kind": "number", "value": 8, "changed": false},
                {"key": "virtual_display", "label": "Virtual display", "kind": "choice", "choices": ["never", "fallback", "always"], "value": "never", "changed": false},
            ]))
            .unwrap(),
        });
        host.message.clear();
        host.values[0] = "ej".into();
        host.status = Some(Response {
            listen: "0.0.0.0:4443".into(),
            fingerprint: "3f9a".repeat(16),
            username: Some("ej".into()),
            input_available: true,
            clipboard_available: true,
            audio_available: true,
            devices: ["Laptop", "Studio PC", "Phone"]
                .iter()
                .enumerate()
                .map(|(i, name)| crate::host_admin::Device {
                    id: format!("dev-{i}"),
                    name: (*name).into(),
                    source: if i == 0 {
                        "password".into()
                    } else {
                        String::new()
                    },
                    guest: None,
                })
                .collect(),
            sessions: vec![SessionSummary {
                support: None,
                id: 7,
                name: "Laptop".into(),
                device: Some("dev-0".into()),
                role: Role::Owner,
                permissions: Permissions::GUEST_DEFAULT,
                control: true,
                transport: "direct".into(),
                connected_s: 120,
                idle_s: 0,
            }],
            approvals: vec![ApprovalSummary {
                support: Some(SupportPermissions::default()),
                id: 9,
                name: "Helper".into(),
                device: None,
                remaining_s: 25,
            }],
            ..Default::default()
        });
        host
    }
}
