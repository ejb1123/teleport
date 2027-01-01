//! Host settings inside the launcher's Settings window (Linux hosts): the
//! Teleport account, trusted devices, Quick Support, connected sessions and
//! security-key MFA. Requests go over the private same-user admin socket;
//! the rules for secrets and confirmations live in `crate::host_ui`.
use super::host_parts::{
    NoticeAction, caption, failure_notice, heading, input, mono, settings_rows,
};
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

/// A follower's report: something the settings show changed.
enum Follow {
    /// The host's status changed; `live`: its change stream is connected
    /// (off: the host stopped, is starting, or is older than the stream).
    Host { live: bool },
    /// The system service's state changed, or it came or went.
    Daemon,
}

/// Follow this user's host: its admin socket's change stream while it
/// runs, its identity directory (the socket appearing) while it does not.
/// Ends when the window is gone.
fn follow_host(directory: &std::path::Path, send: impl Fn(Follow) -> bool) {
    let mut generation = 0;
    loop {
        // Armed before the look, so a socket that appears after it wakes it.
        let watch = crate::path_watch::PathWatch::new(directory).ok();
        match crate::host_admin::wait_change(directory, generation) {
            Ok(response) => {
                generation = response.generation;
                if !send(Follow::Host { live: true }) {
                    return;
                }
            }
            Err(_) => {
                // Stopped, or an older host: it answers again (or is
                // replaced) when its socket is made again.
                generation = 0;
                if !send(Follow::Host { live: false })
                    || watch.is_none_or(|mut watch| watch.wait().is_err())
                {
                    return;
                }
            }
        }
    }
}

/// Follow the system service: its changes while it runs (`WaitChange`),
/// its runtime directory while it does not.
fn follow_daemon(send: impl Fn(Follow) -> bool) {
    let mut installed = None;
    loop {
        let watch = crate::path_watch::PathWatch::new(&crate::daemon::runtime_dir()).ok();
        let directory = crate::daemon::directory();
        if installed != Some(directory.is_some()) {
            installed = Some(directory.is_some());
            if !send(Follow::Daemon) {
                return;
            }
        }
        if let Some(directory) = directory {
            // From an impossible generation: the first answer is at once.
            let mut generation = u64::MAX;
            while let Some(state) = crate::daemon::wait_change(&directory, generation)
                .ok()
                .and_then(|reply| reply.state)
            {
                if generation != u64::MAX && !send(Follow::Daemon) {
                    return;
                }
                generation = state.generation;
            }
            installed = None;
            continue;
        }
        if watch.is_none_or(|mut watch| watch.wait().is_err()) {
            return;
        }
    }
}

pub(in crate::launcher) struct HostSettings {
    directory: Result<PathBuf, String>,
    support: SupportPermissions,
    /// Username, password, confirmation.
    values: Zeroizing<[String; 3]>,
    key_path: String,
    account_edited: bool,
    status: Option<Response>,
    /// When the status arrived: for the countdowns shown (approvals).
    received: Instant,
    message: String,
    service_state: String,
    pairing_code: Option<(Zeroizing<String>, Instant)>,
    relay_pairing: Option<Zeroizing<String>>,
    selected: Option<String>,
    /// The control waiting for its second click. No time limit: it ends
    /// with another click, a changed selection or leaving the page.
    confirm: Option<usize>,
    chosen: Option<Chosen>,
    invite_link: Option<(Zeroizing<String>, Instant)>,
    pending: Option<std::sync::mpsc::Receiver<Reply>>,
    /// Reports from the threads that follow the host and the system
    /// service (`follow_host`, `follow_daemon`); started once.
    follows: Option<std::sync::mpsc::Receiver<Follow>>,
    /// The window, to repaint when a reply or a report arrives.
    ctx: Option<egui::Context>,
    /// Off in tests: no threads, no sockets.
    probe: bool,
    /// The host's change stream is connected (`Request::WaitChange`).
    live: bool,
    /// Reports seen, and how many had been when the shown status was
    /// asked for: equal when it is current.
    seen: u64,
    asked: u64,
    shown: u64,
    /// The next refresh also checks the user unit (direct hosts).
    check_service: bool,
    /// The system service's state, when one serves this computer.
    daemon: Option<crate::daemon::State>,
    /// Setting values being typed, by key.
    edits: std::collections::BTreeMap<String, String>,
    /// How the host's Prometheus page last started (read when the host
    /// comes or goes).
    metrics: Option<crate::prometheus::Status>,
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
            received: Instant::now(),
            message: "Checking the local host service…".into(),
            service_state: "unknown".into(),
            pairing_code: None,
            relay_pairing: None,
            selected: None,
            confirm: None,
            chosen: None,
            invite_link: None,
            pending: None,
            follows: None,
            ctx: None,
            probe: !cfg!(test),
            live: false,
            seen: 0,
            asked: 0,
            shown: 0,
            check_service: true,
            daemon: None,
            edits: Default::default(),
            metrics: None,
        }
    }

    /// Forget typed passwords (leaving the page or the window).
    pub(in crate::launcher) fn clear_secrets(&mut self) {
        self.values[1].zeroize();
        self.values[2].zeroize();
        self.confirm = None;
    }

    /// Whether the status on screen is the host's current one: its change
    /// stream is connected and no change was reported since it was asked for.
    fn current(&self) -> bool {
        self.live && self.shown == self.seen
    }

    fn private(&self) -> bool {
        host_ui::private_screen(self.status.as_ref(), self.current())
    }

    /// Start following the host and the system service (once).
    fn follow(&mut self, ctx: &egui::Context) {
        self.ctx = Some(ctx.clone());
        if self.follows.is_some() || !self.probe {
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let send = |sender: std::sync::mpsc::Sender<Follow>, ctx: egui::Context| {
            move |follow| {
                let sent = sender.send(follow).is_ok();
                ctx.request_repaint();
                sent
            }
        };
        if let Ok(directory) = self.directory.clone() {
            let host = send(sender.clone(), ctx.clone());
            std::thread::spawn(move || follow_host(&directory, host));
        }
        let daemon = send(sender, ctx.clone());
        std::thread::spawn(move || follow_daemon(daemon));
        self.follows = Some(receiver);
    }

    /// Take the followers' reports.
    fn take_follows(&mut self) {
        let Some(receiver) = &self.follows else {
            return;
        };
        let follows: Vec<Follow> = receiver.try_iter().collect();
        for follow in follows {
            self.report(follow);
        }
    }

    /// Something changed: the status on screen is not current until the
    /// next refresh answers.
    fn report(&mut self, follow: Follow) {
        self.seen += 1;
        if self.probe
            && let Ok(directory) = &self.directory
        {
            self.metrics = crate::prometheus::read_status(directory);
        }
        if let Follow::Host { live } = follow
            && live != self.live
        {
            self.live = live;
            // The host came or went: the user unit's state too.
            self.check_service = true;
        }
    }

    /// Collect a finished request, and refresh after each reported change
    /// (no timer: `follow_host` and `follow_daemon` say when).
    pub(in crate::launcher) fn poll(&mut self) {
        self.take_follows();
        if let Some(receiver) = &self.pending
            && let Ok(reply) = receiver.try_recv()
        {
            self.pending = None;
            self.shown = self.asked;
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
        if self.pending.is_none() && (self.asked != self.seen || self.status_due()) {
            self.send(None);
        }
    }

    /// Nothing asked yet (the first look; tests set a status).
    fn status_due(&self) -> bool {
        self.status.is_none() && self.message.starts_with("Checking")
    }

    fn apply(&mut self, mut response: Response, background: bool) {
        let requested = Instant::now();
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
        let invited = response.invite.is_some();
        if let Some(link) = response.invite.take() {
            self.invite_link = Some((Zeroizing::new(link), Instant::now()));
        }
        if !background {
            self.message = if opened {
                "Share the code privately. Approve the helper under Sessions.".into()
            } else {
                "Host settings updated.".into()
            };
            if invited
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
        self.received = requested;
        self.status = Some(response);
    }

    fn send(&mut self, action: Option<Action>) {
        self.asked = self.seen;
        let directory = match &self.directory {
            Ok(directory) => directory.clone(),
            Err(error) => {
                self.message = error.clone();
                return;
            }
        };
        let check_service = action.is_some() || std::mem::take(&mut self.check_service);
        let ctx = self.ctx.clone();
        self.pending = Some(host_ui::spawn(
            directory,
            action,
            check_service,
            move || {
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            },
        ));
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
            && self.confirm != Some(index)
        {
            self.confirm = Some(index);
            self.message = warning.into();
            return;
        }
        self.confirm = None;
        let action = match index {
            // After a failed start: the same start again (no password for
            // the desktop's own user).
            control::START_SERVICE if self.failed() => Some(Action::Service("restart")),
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

    /// The system service accepts connections but the host failed to
    /// start (and does not just wait for part of the session).
    fn failed(&self) -> bool {
        self.daemon
            .as_ref()
            .is_some_and(|d| d.accepting && d.host_failed && d.host_missing.is_none())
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
    let confirming = host.confirm == Some(index);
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

impl Launcher {
    /// Draw one Host section in `ui` (the settings content column).
    pub(super) fn host_section(&mut self, ui: &mut Ui, section: HostSection) {
        let host = &mut self.host;
        host.follow(ui.ctx());
        host.poll();
        let width = ui.available_width();
        // Draw from the status, then apply the click: a click acts on the
        // status that was on screen.
        let status = host.status.take();
        let current = status.as_ref();
        let private = host_ui::private_screen(current, host.current());
        // Countdowns on screen (guests waiting, a Quick Support code) are
        // clocks: they tick once a second while shown. Nothing waits on it.
        if current.is_some_and(|s| !s.approvals.is_empty()) || host.pairing_code.is_some() {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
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
                Some(state) if !state.accepting => {
                    (grey, "Not accepting connections".to_owned(), false)
                }
                Some(_) if current.is_some() => (green, "Host running".to_owned(), true),
                // It waits for a change; Start tries again.
                // At login: it waits for this, then starts by itself.
                Some(state) if state.host_failed && state.host_missing.is_some() => (
                    amber,
                    format!(
                        "Host waiting for {}",
                        state.host_missing.map_or("", |missing| missing.label())
                    ),
                    true,
                ),
                Some(state) if state.host_failed => {
                    (amber, "The host could not start".to_owned(), false)
                }
                Some(state) if state.user.is_none() => (
                    amber,
                    "Waiting for someone to log in to the desktop".to_owned(),
                    true,
                ),
                Some(_) => (amber, "Host starting".to_owned(), true),
                None if current.is_some() => (green, "Host service running".to_owned(), true),
                None if host.service_state == "active" => {
                    (amber, "Host service starting".to_owned(), true)
                }
                None => (grey, "Host service stopped".to_owned(), false),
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
                } else {
                    let label = if host.failed() { "Try again" } else { "Start" };
                    if action(ui, host, control::START_SERVICE, label, true) {
                        pressed = Some(control::START_SERVICE);
                    }
                }
            });
        });
        // Why it could not start, and the fix when there is one.
        if host.failed()
            && let Some(state) = &daemon
        {
            let notice = failure_notice(state);
            ui.add_space(8.);
            egui::Frame::NONE
                .fill(ui.visuals().faint_bg_color)
                .corner_radius(8)
                .inner_margin(12)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(&notice.text);
                    for (label, fix) in &notice.actions {
                        // Only settings are changed from here.
                        if let NoticeAction::Setting(key, value) = fix
                            && ui
                                .add_enabled(host.pending.is_none(), Button::new(label))
                                .clicked()
                        {
                            setting = Some((key.clone(), Some(value.clone())));
                        }
                    }
                    if !notice.details.is_empty() {
                        egui::CollapsingHeader::new(RichText::new("Details").color(muted(ui)))
                            .id_salt("host-failure-details")
                            .show(ui, |ui| mono(ui, &notice.details));
                    }
                });
        }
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
                            format!(
                                "Waiting for approval · {} s",
                                a.remaining_s
                                    .saturating_sub(host.received.elapsed().as_secs())
                            ),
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
                        if let Some(change) = settings_rows(
                            ui,
                            state,
                            &mut host.edits,
                            editable,
                            &mut host.message,
                            host.metrics.as_ref(),
                        ) {
                            setting = Some(change);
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
        host.service_state = "active".into();
        host.daemon = Some(crate::daemon::State {
            accepting: true,
            user: Some("ej".into()),
            host_running: true,
            needs_setup: false,
            host_failed: false,
            host_missing: None,
            host_error: None,
            permissions: None,
            generation: 0,
            version: Some(env!("CARGO_PKG_VERSION").into()),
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
        host.live = true;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(status: Response) -> std::sync::mpsc::Receiver<Reply> {
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(Reply {
                status: Ok(status),
                service: None,
                background: true,
                daemon: None,
                denied: false,
            })
            .unwrap();
        receiver
    }

    /// Secrets show only while the status on screen is the host's current
    /// one: its change stream is connected and every change it reported
    /// has been asked for and answered. No age, no timer.
    #[test]
    fn the_status_is_current_until_the_host_reports_a_change() {
        let mut host = HostSettings::sample();
        let mut status = host.status.take().unwrap();
        status.approvals.clear();
        let fresh = serde_json::to_string(&status).unwrap();
        host.status = Some(status);
        assert!(host.private());
        // A change (a guest knocking, say) not yet on screen.
        host.report(Follow::Host { live: true });
        assert!(!host.private());
        // Its refresh answers: current again.
        host.asked = host.seen;
        host.pending = Some(reply(serde_json::from_str(&fresh).unwrap()));
        host.poll();
        assert!(host.pending.is_none() && host.private());
        // The host stopped: nothing is current, and the next refresh also
        // looks at the user unit.
        host.check_service = false;
        host.report(Follow::Host { live: false });
        assert!(!host.private() && host.check_service);
        // The service's changes count too.
        host.report(Follow::Host { live: true });
        host.asked = host.seen;
        host.pending = Some(reply(serde_json::from_str(&fresh).unwrap()));
        host.poll();
        assert!(host.private());
        host.report(Follow::Daemon);
        assert!(!host.private());
    }

    #[test]
    fn a_confirmation_waits_for_the_user_not_a_timer() {
        let mut host = HostSettings::sample();
        host.press(control::REVOKE_ALL);
        assert_eq!(host.confirm, Some(control::REVOKE_ALL));
        // Reports and refreshes do not end it.
        host.report(Follow::Daemon);
        host.poll();
        assert_eq!(host.confirm, Some(control::REVOKE_ALL));
        // Another risky control asks for its own second click.
        host.press(control::STOP_SERVICE);
        assert_eq!(host.confirm, Some(control::STOP_SERVICE));
        // Leaving the page ends it.
        host.clear_secrets();
        assert_eq!(host.confirm, None);
        // The second click runs it.
        host.press(control::REVOKE_ALL);
        host.press(control::REVOKE_ALL);
        assert_eq!(host.confirm, None);
    }
}
