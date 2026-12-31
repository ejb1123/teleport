//! "This Mac" in the launcher's Settings window: set this Mac up to be
//! shared without Terminal. The Teleport account is written straight to the
//! user's own identity directory, as `teleport host --set-password` does;
//! the sharing service's state and settings go through the system daemon,
//! where macOS asks for an administrator's password.
use super::host_parts::{caption, heading, input, mono, settings_rows};
use super::*;
use crate::daemon::{Call, State};
use crate::portable_identity::{self, Saved};
use anyhow::{Context, ensure};
use std::{path::Path, sync::mpsc};

const DANGER: Color32 = Color32::from_rgb(200, 48, 48);
const GREEN: Color32 = Color32::from_rgb(32, 177, 112);
const AMBER: Color32 = Color32::from_rgb(222, 160, 40);
/// The port the host listens on unless told otherwise.
const PORT: u16 = 4443;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::launcher) enum MacSection {
    Sharing,
    Account,
    /// The service's other settings.
    Options,
}

/// Who may connect, from the listen address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::launcher) enum Reach {
    /// The loopback address: only this Mac (the service's first setting).
    ThisMac,
    /// Every address: other computers on the network.
    Network,
    /// One particular address, set by hand.
    Other,
}

/// Who may connect with `listen` (a setting's value; null: the host's
/// default, 127.0.0.1:4443), and its port.
pub(in crate::launcher) fn reach(listen: &serde_json::Value) -> (Reach, u16) {
    let Some(text) = listen.as_str() else {
        return (Reach::ThisMac, PORT);
    };
    match text.parse::<std::net::SocketAddr>() {
        Ok(address) if address.ip().is_loopback() => (Reach::ThisMac, address.port()),
        Ok(address) if address.ip().is_unspecified() => (Reach::Network, address.port()),
        Ok(address) => (Reach::Other, address.port()),
        Err(_) => (Reach::Other, PORT),
    }
}

/// The listen address for a choice, keeping the port.
pub(in crate::launcher) fn listen_for(choice: Reach, port: u16) -> Option<String> {
    match choice {
        Reach::ThisMac => Some(format!("127.0.0.1:{port}")),
        Reach::Network => Some(format!("0.0.0.0:{port}")),
        Reach::Other => None,
    }
}

/// Check the account form (the rules `--set-password` applies) and take
/// the passphrase out of it. The confirmation is wiped either way it goes
/// through; on an error the fields stay for correcting.
pub(in crate::launcher) fn account_values(
    values: &mut [String; 3],
) -> anyhow::Result<(String, Zeroizing<String>)> {
    crate::access::validate_username(&values[0])?;
    crate::access::validate_password(&values[1])?;
    ensure!(values[1] == values[2], "The passphrases do not match.");
    values[2].zeroize();
    Ok((
        values[0].clone(),
        Zeroizing::new(std::mem::take(&mut values[1])),
    ))
}

/// This copy of Teleport, which the service should run.
#[derive(Clone, Debug)]
pub(in crate::launcher) struct App {
    /// Its program, as the installer would write it into the jobs.
    pub executable: String,
    /// Its version: this launcher's, or the newer one that replaced it on
    /// disk while it runs (`follow_app`).
    pub version: String,
}

impl App {
    fn this() -> Self {
        Self {
            executable: crate::self_exe()
                .ok()
                .and_then(|path| std::fs::canonicalize(path).ok())
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

/// The sharing service compared with this app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::launcher) enum Health {
    /// Its launchd jobs are not there: Install.
    NotInstalled,
    /// It runs this app's program and version.
    Current,
    /// `daemon install` again fixes it; why.
    Update(String),
}

/// Compare the service (its launchd jobs, and its state when it answers)
/// with this app.
pub(in crate::launcher) fn health(
    jobs: &crate::daemon::LaunchdJobs,
    state: Option<&State>,
    app: &App,
) -> Health {
    let Some(daemon) = &jobs.daemon else {
        return Health::NotInstalled;
    };
    // A copy in a home folder cannot be the service's (the installer
    // refuses it): no point asking to switch to it.
    if !app.executable.is_empty() && !app.executable.starts_with("/Users/") {
        for plist in [Some(daemon), jobs.agent.as_ref()] {
            let program = plist.and_then(|plist| crate::daemon::job_program(plist));
            if program.as_deref() != Some(app.executable.as_str()) {
                return Health::Update(match program {
                    Some(program) => {
                        format!("The sharing service runs another copy of Teleport ({program}).")
                    }
                    None => "Part of the sharing service is missing.".into(),
                });
            }
        }
    }
    let Some(state) = state else {
        return Health::Update("The sharing service is installed but not running.".into());
    };
    match &state.version {
        None => Health::Update(format!(
            "The sharing service is from Teleport 0.12 or earlier; this is {}.",
            app.version
        )),
        Some(version) if *version != app.version => Health::Update(format!(
            "The sharing service is Teleport {version}; this is {}.",
            app.version
        )),
        Some(_) => Health::Current,
    }
}

/// The version `teleport --version` prints ("teleport 0.13.0").
fn version_of(executable: &Path) -> Option<String> {
    let output = std::process::Command::new(executable)
        .arg("--version")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.split_whitespace().last()?;
    (output.status.success() && version.starts_with(|c: char| c.is_ascii_digit()))
        .then(|| version.to_owned())
}

/// Which file a path is now (replaced: another).
fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Follow this app's program on disk: an upgrade (Homebrew moves the old
/// bundle out of its folder and the new one in) replaces it while the
/// launcher runs. Watches the folder holding the bundle and the bundle's
/// `Contents/MacOS`; on a change to another file, asks it its version.
fn follow_app(executable: PathBuf, send: impl Fn(Event) -> bool + Send + Sync + 'static) {
    let (Some(programs), Some(folder)) = (
        executable.parent().map(Path::to_owned),
        executable.ancestors().nth(4).map(Path::to_owned),
    ) else {
        return;
    };
    let seen = std::sync::Arc::new(std::sync::Mutex::new(file_id(&executable)));
    let send = std::sync::Arc::new(send);
    for directory in [programs, folder] {
        // Armed here, before this returns: no change after it is missed.
        let Ok(mut watch) = crate::path_watch::PathWatch::new(&directory) else {
            continue;
        };
        let (seen, send, executable) = (seen.clone(), send.clone(), executable.clone());
        std::thread::spawn(move || {
            while watch.wait().is_ok() {
                let now = file_id(&executable);
                let changed = {
                    let mut seen = seen.lock().unwrap_or_else(|p| p.into_inner());
                    let changed = now.is_some() && now != *seen;
                    if now.is_some() {
                        *seen = now;
                    }
                    changed
                };
                if changed
                    && let Some(version) = version_of(&executable)
                    && !send(Event::App { version })
                {
                    return;
                }
            }
        });
    }
}

enum Job {
    Account {
        username: String,
        password: Zeroizing<String>,
    },
    Setting {
        key: String,
        value: Option<serde_json::Value>,
    },
    Service(bool),
    /// `daemon install`; `update`: it was there, older or elsewhere.
    Install {
        update: bool,
    },
}

/// What the launcher learns, from a finished job or a watch.
enum Event {
    /// The sharing service: installed, and its state when it answers.
    Daemon {
        installed: bool,
        state: Option<State>,
        jobs: crate::daemon::LaunchdJobs,
    },
    /// This app's program was replaced on disk by this version.
    App { version: String },
    /// This Mac's account and fingerprint, and how the host's Prometheus
    /// page last started (all in the identity directory).
    Account {
        account: Result<Option<String>, String>,
        fingerprint: Option<String>,
        metrics: Option<crate::prometheus::Status>,
    },
    /// A job finished: what to say, and whether it saved the account.
    Done {
        result: Result<String, String>,
        saved_account: bool,
    },
}

fn account_event(identity: &Path) -> Event {
    Event::Account {
        account: portable_identity::stored_account(identity).map_err(|e| format!("{e:#}")),
        fingerprint: portable_identity::fingerprint(identity).ok().flatten(),
        metrics: crate::prometheus::read_status(identity),
    }
}

/// Follow the sharing service: its state as it changes (the daemon answers
/// `wait_change` when it does), or, while it is not there, its directory
/// (installed, restarted). Runs for the launcher's life.
fn follow_daemon(send: impl Fn(Event) -> bool) {
    loop {
        // Armed before the look, so nothing after it is missed.
        let watch = crate::path_watch::PathWatch::new(&crate::daemon::runtime_dir()).ok();
        let directory = crate::daemon::directory();
        let mut state = directory
            .as_deref()
            .and_then(|directory| crate::daemon::call(directory, &Call::State).ok())
            .and_then(|reply| reply.state);
        loop {
            if !send(Event::Daemon {
                installed: directory.is_some(),
                state: state.clone(),
                jobs: crate::daemon::launchd_jobs(),
            }) {
                return;
            }
            let (Some(directory), Some(now)) = (&directory, &state) else {
                break;
            };
            state = crate::daemon::wait_change(directory, now.generation)
                .ok()
                .and_then(|reply| reply.state);
            if state.is_none() {
                break;
            }
        }
        if watch.is_none_or(|mut watch| watch.wait().is_err()) {
            return;
        }
    }
}

/// Follow this Mac's account: the identity directory's changes (the app,
/// or `teleport host --set-password` in Terminal).
fn follow_account(identity: &Path, send: impl Fn(Event) -> bool) {
    loop {
        let watch = crate::path_watch::PathWatch::new(identity).ok();
        if !send(account_event(identity)) {
            return;
        }
        if watch.is_none_or(|mut watch| watch.wait().is_err()) {
            return;
        }
    }
}

const BUSY: &str = "Another Teleport host is using this Mac's account. Quit it, then try again.";

/// Save the account. The running host holds its database, so sharing is
/// stopped through the daemon for the change, and started again after it.
/// The daemon's state says when the host has exited (and so let go of the
/// database): the agent reports it after the exit.
fn save_account(identity: &Path, username: &str, password: &str) -> anyhow::Result<String> {
    let directory = crate::daemon::directory();
    if portable_identity::save_account(identity, username, password)? == Saved::Saved {
        // Tell the agent at once (it also sees the directory change).
        if let Some(directory) = &directory {
            let _ = crate::daemon::call(directory, &Call::AccountReady);
        }
        return Ok("Account saved.".into());
    }
    let directory = directory.context(BUSY)?;
    let state = crate::daemon::call(&directory, &Call::State)?
        .state
        .context("no answer from the sharing service")?;
    ensure!(state.accepting && state.host_running, BUSY);
    let stopped = (|| {
        // Sessions are told the account changed, so their clients ask to
        // sign in again rather than reconnect.
        let reply = match crate::daemon::call(&directory, &Call::StopForAccount) {
            Ok(reply) => reply,
            // A sharing service from before it closes the connection
            // unanswered (its own errors and refusals are answers).
            Err(error) if older_service(&error) => {
                crate::daemon::call(&directory, &Call::SetAccepting(false))?
            }
            Err(error) => return Err(error),
        };
        let mut state = reply.state.context("no answer from the sharing service")?;
        while state.host_running {
            state = crate::daemon::wait_change(&directory, state.generation)?
                .state
                .context("no answer from the sharing service")?;
        }
        anyhow::Ok(())
    })();
    let saved =
        stopped.and_then(|()| portable_identity::save_account(identity, username, password));
    let restarted = crate::daemon::call(&directory, &Call::SetAccepting(true));
    ensure!(saved? == Saved::Saved, "{BUSY} Nothing was changed.");
    restarted.context("Account saved, but sharing did not start again. Click Start.")?;
    Ok("Account saved. Sharing restarted with it.".into())
}

/// The sharing service closed the connection without an answer: one that
/// predates the call it was sent.
fn older_service(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::UnexpectedEof)
}

fn run(identity: &Path, job: Job) -> Event {
    let mut saved_account = false;
    let result = match job {
        Job::Account { username, password } => {
            let result = save_account(identity, &username, &password);
            saved_account = result.is_ok();
            result
        }
        Job::Setting { key, value } => crate::daemon::directory()
            .context("The sharing service is not installed.")
            .and_then(|directory| crate::daemon::call(&directory, &Call::SetConfig { key, value }))
            .map(|_| "Saved. Sharing restarts with the new setting.".into()),
        Job::Service(on) => crate::daemon::directory()
            .context("The sharing service is not installed.")
            .and_then(|directory| crate::daemon::call(&directory, &Call::SetAccepting(on)))
            .map(|_| {
                if on {
                    "Sharing is on.".into()
                } else {
                    "Sharing is off.".into()
                }
            }),
        Job::Install { update } => crate::daemon::install_from_app().map(|_| {
            if update {
                "Updated. Waiting for the sharing service to start…".into()
            } else {
                "The sharing service is installed.".into()
            }
        }),
    };
    Event::Done {
        result: result.map_err(|e| format!("{e:#}")),
        saved_account,
    }
}

pub(in crate::launcher) struct MacHost {
    /// This user's host identity directory.
    identity: Result<PathBuf, String>,
    /// Look at the system at all (off in tests).
    probe: bool,
    /// The sharing service is installed (its admin socket exists).
    installed: bool,
    state: Option<State>,
    account: Result<Option<String>, String>,
    fingerprint: Option<String>,
    /// How the host's Prometheus page last started.
    metrics: Option<crate::prometheus::Status>,
    /// Username, passphrase, confirmation.
    values: Zeroizing<[String; 3]>,
    account_edited: bool,
    /// The button waiting for a second click. It waits until that click,
    /// another button, or leaving the section.
    confirm: Option<&'static str>,
    message: String,
    /// What the watches and jobs report.
    events: Option<(mpsc::Sender<Event>, mpsc::Receiver<Event>)>,
    /// A job runs.
    pending: bool,
    /// The section to show next (after saving the account).
    go_to: Option<MacSection>,
    edits: std::collections::BTreeMap<String, String>,
    /// The home screen's reminder was put away.
    dismissed: bool,
    /// The service's launchd jobs as installed.
    jobs: crate::daemon::LaunchdJobs,
    /// This app, which the service should run.
    app: App,
    /// An update ran: say so when the service answers as this app.
    updating: bool,
}

impl MacHost {
    pub(in crate::launcher) fn new() -> Self {
        let probe = !cfg!(test);
        let identity = if probe {
            crate::daemon::default_identity().map_err(|e| format!("{e:#}"))
        } else {
            Err("test".into())
        };
        let mut host = Self {
            dismissed: false,
            identity,
            probe,
            installed: false,
            state: None,
            account: Ok(None),
            fingerprint: None,
            metrics: None,
            values: Zeroizing::new(std::array::from_fn(|_| String::new())),
            account_edited: false,
            confirm: None,
            message: String::new(),
            events: None,
            pending: false,
            go_to: None,
            edits: Default::default(),
            jobs: Default::default(),
            app: App::this(),
            updating: false,
        };
        host.dismissed = host.dismissed_file().is_some_and(|file| file.exists());
        host
    }

    /// Where putting the home reminder away is remembered.
    fn dismissed_file(&self) -> Option<PathBuf> {
        let identity = self.identity.as_ref().ok()?;
        Some(identity.parent()?.join("setup-reminder-dismissed"))
    }

    /// Forget typed passphrases and a pending confirmation (leaving the
    /// page or the window).
    pub(in crate::launcher) fn clear_secrets(&mut self) {
        self.values[1].zeroize();
        self.values[2].zeroize();
        self.confirm = None;
    }

    /// Whether the home screen asks to finish setting up: the service is
    /// installed, but this Mac has no account yet.
    pub(in crate::launcher) fn reminder(&self) -> bool {
        !self.dismissed && self.installed && matches!(self.account, Ok(None))
    }

    pub(in crate::launcher) fn dismiss(&mut self) {
        self.dismissed = true;
        if self.probe
            && let Some(file) = self.dismissed_file()
        {
            if let Some(parent) = file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(file, b"");
        }
    }

    /// Start following the service and the account (once), and take what
    /// they and finished jobs reported. Each report repaints the window.
    pub(in crate::launcher) fn update(&mut self, ctx: &egui::Context) {
        if self.events.is_none()
            && self.probe
            && let Ok(identity) = self.identity.clone()
        {
            let (sender, receiver) = mpsc::channel();
            let send = |sender: mpsc::Sender<Event>, ctx: egui::Context| {
                move |event| {
                    let sent = sender.send(event).is_ok();
                    ctx.request_repaint();
                    sent
                }
            };
            let daemon = send(sender.clone(), ctx.clone());
            std::thread::spawn(move || follow_daemon(daemon));
            let account = send(sender.clone(), ctx.clone());
            std::thread::spawn(move || follow_account(&identity, account));
            let app = send(sender.clone(), ctx.clone());
            let executable = PathBuf::from(&self.app.executable);
            follow_app(executable, app);
            self.events = Some((sender, receiver));
        }
        let mut events = Vec::new();
        if let Some((_, receiver)) = &self.events {
            events.extend(receiver.try_iter());
        }
        for event in events {
            self.apply(event);
        }
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Daemon {
                installed,
                state,
                jobs,
            } => {
                self.installed = installed;
                self.state = state;
                self.jobs = jobs;
                if self.updating && self.health() == Health::Current {
                    self.updating = false;
                    self.message = format!(
                        "The sharing service is updated to Teleport {}.",
                        self.app.version
                    );
                }
            }
            Event::App { version } => self.app.version = version,
            Event::Account {
                account,
                fingerprint,
                metrics,
            } => {
                self.account = account;
                self.fingerprint = fingerprint;
                self.metrics = metrics;
            }
            Event::Done {
                result,
                saved_account,
            } => {
                self.pending = false;
                if result.is_err() {
                    self.updating = false;
                }
                self.message = result.unwrap_or_else(|error| error);
                if saved_account {
                    self.account_edited = false;
                    self.go_to = Some(MacSection::Sharing);
                    if self.state.as_ref().is_some_and(|s| s.accepting) {
                        self.message.push_str(" Next, choose who can connect.");
                    }
                }
            }
        }
    }

    fn start(&mut self, job: Job, ctx: &egui::Context) {
        let (Ok(identity), Some((sender, _))) = (self.identity.clone(), &self.events) else {
            return;
        };
        let sender = sender.clone();
        let ctx = ctx.clone();
        self.pending = true;
        std::thread::spawn(move || {
            let _ = sender.send(run(&identity, job));
            ctx.request_repaint();
        });
    }

    /// A risky button needs a second click.
    fn confirmed(&mut self, button: &'static str, warning: &str) -> bool {
        if self.confirm == Some(button) {
            self.confirm = None;
            return true;
        }
        self.confirm = Some(button);
        self.message = warning.into();
        false
    }

    fn save_account(&mut self, ctx: &egui::Context) {
        if self.pending {
            return;
        }
        let existing = matches!(&self.account, Ok(Some(_)));
        if existing
            && !self.confirmed(
                "account",
                "Changing the account signs out devices that signed in with the old one. Click again to confirm.",
            )
        {
            return;
        }
        self.confirm = None;
        match account_values(&mut self.values) {
            Ok((username, password)) => {
                self.message = "Saving…".into();
                self.start(Job::Account { username, password }, ctx);
            }
            Err(error) => self.message = format!("{error:#}"),
        }
    }

    fn service(&mut self, on: bool, ctx: &egui::Context) {
        if self.pending {
            return;
        }
        if !on
            && !self.confirmed(
                "stop",
                "Stop sharing and end connected sessions? Click again to confirm.",
            )
        {
            return;
        }
        self.confirm = None;
        self.message = "Waiting for macOS…".into();
        self.start(Job::Service(on), ctx);
    }

    fn setting(&mut self, key: String, value: Option<serde_json::Value>, ctx: &egui::Context) {
        if self.pending {
            return;
        }
        self.confirm = None;
        self.edits.remove(&key);
        self.message = "Waiting for macOS…".into();
        self.start(Job::Setting { key, value }, ctx);
    }

    pub(in crate::launcher) fn install(&mut self, ctx: &egui::Context) {
        if self.pending {
            return;
        }
        let update = matches!(self.health(), Health::Update(_));
        self.confirm = None;
        self.updating = update;
        self.message = "Waiting for macOS…".into();
        self.start(Job::Install { update }, ctx);
    }

    pub(in crate::launcher) fn health(&self) -> Health {
        health(&self.jobs, self.state.as_ref(), &self.app)
    }

    /// Why the home screen asks to update the service, if it does: not
    /// while an install runs.
    pub(in crate::launcher) fn update_needed(&self) -> Option<String> {
        match self.health() {
            Health::Update(reason) if !self.pending => Some(reason),
            _ => None,
        }
    }

    /// The status line: a dot, what is going on, and whether Stop (true)
    /// or Start (false) applies, if either.
    fn status(&self) -> (Color32, String, Option<bool>) {
        let grey = Color32::from_gray(141);
        let account = matches!(&self.account, Ok(Some(_)));
        match &self.state {
            _ if !self.installed => (grey, "The sharing service is not installed".into(), None),
            None => (grey, "The sharing service is not answering".into(), None),
            Some(state) if !state.accepting => (grey, "Sharing is off".into(), Some(false)),
            Some(state) if state.needs_setup || !account => (
                AMBER,
                "Set up an account to share this Mac".into(),
                Some(true),
            ),
            Some(state) if state.host_failed => (
                AMBER,
                "Sharing could not start (see ~/Library/Logs/Teleport/agent.log)".into(),
                Some(false),
            ),
            Some(state) if state.user.is_none() => (
                AMBER,
                "Waiting for you to log in to the desktop".into(),
                Some(true),
            ),
            Some(state) if state.host_running => {
                let listen = state
                    .settings
                    .iter()
                    .find(|s| s.key == "listen")
                    .map(|s| s.value.clone())
                    .unwrap_or_default();
                let to = match reach(&listen).0 {
                    Reach::ThisMac => "this Mac only",
                    Reach::Network => "other computers",
                    Reach::Other => "one address",
                };
                (GREEN, format!("Sharing is on · open to {to}"), Some(true))
            }
            Some(_) => (AMBER, "Sharing is starting".into(), Some(true)),
        }
    }
}

/// A button; red with "Click again to confirm" while it waits for that.
fn action(ui: &mut Ui, host: &MacHost, id: &'static str, label: &str, primary: bool) -> bool {
    let confirming = host.confirm == Some(id);
    let button = if confirming {
        Button::new(RichText::new("Click again to confirm").color(Color32::WHITE)).fill(DANGER)
    } else if primary {
        Button::new(RichText::new(label).color(Color32::WHITE)).fill(BLUE)
    } else {
        Button::new(label)
    };
    ui.add_enabled(
        !host.pending,
        button.min_size(vec2(0., 34.)).corner_radius(6),
    )
    .clicked()
}

fn fingerprint(ui: &mut Ui, host: &MacHost) {
    caption(ui, "HOST FINGERPRINT");
    ui.label(
        RichText::new("Devices show it the first time they connect: check that it matches.")
            .color(muted(ui)),
    );
    ui.add_space(4.);
    mono(
        ui,
        host.fingerprint
            .as_deref()
            .unwrap_or("Created with the account."),
    );
}

/// What a click in a section asks for.
enum Click {
    Account,
    Service(bool),
    Setting(String, Option<serde_json::Value>),
    Install,
    Section(MacSection),
}

impl Launcher {
    /// Draw one This Mac section in `ui` (the settings content column).
    pub(super) fn mac_section(&mut self, ui: &mut Ui, section: MacSection) {
        let host = &mut self.mac;
        host.update(ui.ctx());
        let width = ui.available_width();
        let mut click = None;
        let (dot, label, toggle) = host.status();
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(10., 20.), Sense::hover());
            ui.painter().circle_filled(r.center(), 4.5, dot);
            ui.label(RichText::new(label).strong());
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| match toggle {
                    Some(true) if action(ui, host, "stop", "Stop", false) => {
                        click = Some(Click::Service(false));
                    }
                    Some(false) if action(ui, host, "start", "Start", true) => {
                        click = Some(Click::Service(true));
                    }
                    _ => {}
                },
            );
        });
        ui.add_space(10.);
        ui.separator();
        ui.add_space(12.);
        let account = host.account.clone();
        match section {
            MacSection::Sharing => {
                heading(
                    ui,
                    "Share this Mac",
                    "Let your other devices connect to this Mac's screen.",
                );
                if let Health::Update(reason) = host.health() {
                    caption(ui, "TELEPORT WAS UPDATED");
                    ui.label(format!(
                        "{reason} Update the sharing service to match this app. \
                         macOS asks for an administrator's password."
                    ));
                    ui.add_space(10.);
                    if action(ui, host, "install", "Update sharing service", true) {
                        click = Some(Click::Install);
                    }
                    ui.add_space(10.);
                    ui.label(RichText::new("Or in Terminal:").color(muted(ui)));
                    mono(
                        ui,
                        &format!("sudo '{}' daemon install", host.app.executable),
                    );
                    ui.add_space(16.);
                }
                if !host.installed && host.health() == Health::NotInstalled {
                    ui.label(
                        "Sharing needs Teleport's service, which runs in the background. \
                         Installing it changes the system, so macOS asks for an administrator's password.",
                    );
                    ui.add_space(10.);
                    if action(ui, host, "install", "Install sharing service", true) {
                        click = Some(Click::Install);
                    }
                    ui.add_space(10.);
                    ui.label(RichText::new("Or in Terminal:").color(muted(ui)));
                    let program = crate::self_exe()
                        .ok()
                        .and_then(|p| std::fs::canonicalize(p).ok())
                        .map_or_else(
                            || "/Applications/Teleport.app/Contents/MacOS/teleport".to_owned(),
                            |p| p.display().to_string(),
                        );
                    mono(ui, &format!("sudo '{program}' daemon install"));
                } else {
                    // 1. The account.
                    caption(ui, "1  ACCOUNT");
                    ui.label(match &account {
                        Ok(Some(name)) => format!("✔  Devices sign in as {name}."),
                        Ok(None) => {
                            "Devices sign in with this Mac's Teleport account. It has none yet."
                                .into()
                        }
                        Err(error) => format!("The account cannot be read: {error}"),
                    });
                    ui.add_space(6.);
                    let (label, primary) = match &account {
                        Ok(Some(_)) => ("Change account", false),
                        _ => ("Create account", true),
                    };
                    if action(ui, host, "to-account", label, primary) {
                        click = Some(Click::Section(MacSection::Account));
                    }
                    ui.add_space(16.);
                    // 2. Who may connect.
                    caption(ui, "2  WHO CAN CONNECT");
                    let state = host.state.clone();
                    match &state {
                        None => {
                            ui.label(
                                RichText::new("Shown when the sharing service answers.")
                                    .color(muted(ui)),
                            );
                        }
                        Some(state) => {
                            let listen = state
                                .settings
                                .iter()
                                .find(|s| s.key == "listen")
                                .map(|s| s.value.clone())
                                .unwrap_or_default();
                            let (now, port) = reach(&listen);
                            let editable = state.local_overrides && !host.pending;
                            ui.add_enabled_ui(editable, |ui| {
                                for (choice, title, detail) in [
                                    (
                                        Reach::ThisMac,
                                        "Only this Mac",
                                        format!("127.0.0.1:{port}. For trying it out."),
                                    ),
                                    (
                                        Reach::Network,
                                        "Other computers on my network",
                                        format!("0.0.0.0:{port}. They still need the account to sign in."),
                                    ),
                                ] {
                                    if ui.radio(now == choice, title).clicked()
                                        && now != choice
                                        && let Some(address) = listen_for(choice, port)
                                    {
                                        click = Some(Click::Setting(
                                            "listen".into(),
                                            Some(address.into()),
                                        ));
                                    }
                                    ui.label(RichText::new(detail).size(13.).color(muted(ui)));
                                    ui.add_space(4.);
                                }
                            });
                            if now == Reach::Other {
                                ui.label(
                                    RichText::new(format!(
                                        "Now: {} (set under Options).",
                                        listen.as_str().unwrap_or_default()
                                    ))
                                    .color(muted(ui)),
                                );
                            }
                            if !state.local_overrides {
                                ui.label(
                                    RichText::new(
                                        "Managed by this Mac's system configuration; shown for reference.",
                                    )
                                    .color(muted(ui)),
                                );
                            }
                            ui.add_space(16.);
                            fingerprint(ui, host);
                        }
                    }
                }
            }
            MacSection::Options => {
                heading(
                    ui,
                    "Sharing options",
                    "Changes ask for an administrator's password and restart sharing, which ends connected sessions.",
                );
                match host.state.clone() {
                    None => {
                        ui.label(
                            RichText::new(if host.installed {
                                "Shown when the sharing service answers."
                            } else {
                                "Install the sharing service first (under Sharing)."
                            })
                            .color(muted(ui)),
                        );
                    }
                    Some(state) => {
                        if !state.local_overrides {
                            ui.label(
                                RichText::new(
                                    "Managed by this Mac's system configuration; shown for reference.",
                                )
                                .color(muted(ui)),
                            );
                            ui.add_space(8.);
                        }
                        let editable = state.local_overrides && !host.pending;
                        if let Some((key, value)) = settings_rows(
                            ui,
                            &state,
                            &mut host.edits,
                            editable,
                            &mut host.message,
                            host.metrics.as_ref(),
                        ) {
                            click = Some(Click::Setting(key, value));
                        }
                    }
                }
            }
            MacSection::Account => {
                heading(
                    ui,
                    "Teleport account",
                    "One account for this Mac. Your devices sign in with it the first time they connect.",
                );
                ui.label(match &account {
                    Ok(Some(name)) => format!("Current account: {name}"),
                    Ok(None) => "No account yet.".into(),
                    Err(error) => format!("The account cannot be read: {error}"),
                });
                ui.add_space(12.);
                if !host.account_edited
                    && host.values[0].is_empty()
                    && let Ok(Some(name)) = &account
                {
                    host.values[0] = name.clone();
                }
                caption(ui, "USERNAME");
                if input(
                    ui,
                    "mac-username",
                    &mut host.values[0],
                    "Letters, numbers, dots, dashes",
                    false,
                    width,
                ) {
                    host.account_edited = true;
                }
                ui.add_space(10.);
                let half = (width - 12.) / 2.;
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        caption(ui, "PASSPHRASE");
                        let _ = input(
                            ui,
                            "mac-password",
                            &mut host.values[1],
                            "12+ characters",
                            true,
                            half,
                        );
                    });
                    ui.add_space(4.);
                    ui.vertical(|ui| {
                        caption(ui, "CONFIRM PASSPHRASE");
                        let _ = input(
                            ui,
                            "mac-confirm",
                            &mut host.values[2],
                            "Repeat it",
                            true,
                            half,
                        );
                    });
                });
                ui.add_space(14.);
                let save = if matches!(&account, Ok(Some(_))) {
                    "Change account"
                } else {
                    "Create account"
                };
                if action(ui, host, "account", save, true) {
                    click = Some(Click::Account);
                }
                ui.add_space(8.);
                let note = if host.state.as_ref().is_some_and(|s| s.host_running) {
                    "Changing it signs out devices that used the old one, and restarts sharing (macOS asks for an administrator's password)."
                } else {
                    "Not your Mac login: choose a separate passphrase. Changing it later signs out devices that used the old one."
                };
                ui.label(RichText::new(note).color(muted(ui)));
                ui.add_space(18.);
                fingerprint(ui, host);
            }
        }
        match click {
            Some(Click::Account) => host.save_account(ui.ctx()),
            Some(Click::Service(on)) => host.service(on, ui.ctx()),
            Some(Click::Setting(key, value)) => host.setting(key, value, ui.ctx()),
            Some(Click::Install) => host.install(ui.ctx()),
            Some(Click::Section(section)) => host.go_to = Some(section),
            None => {}
        }
        if !host.message.is_empty() {
            ui.add_space(14.);
            ui.label(RichText::new(&host.message).color(muted(ui)));
        }
        if let Some(next) = host.go_to.take() {
            host.clear_secrets();
            self.settings_tab = tab_of(Section::Mac(next));
        }
    }
}

#[cfg(test)]
impl MacHost {
    /// A Mac with the service installed and sharing on, without an account,
    /// and no background work.
    pub(in crate::launcher) fn sample() -> Self {
        let mut host = Self::new();
        host.installed = true;
        host.state = Some(State {
            accepting: true,
            user: Some("ej".into()),
            host_running: false,
            needs_setup: true,
            host_failed: false,
            host_missing: None,
            generation: 0,
            version: Some(env!("CARGO_PKG_VERSION").into()),
            local_overrides: true,
            settings: serde_json::from_value(serde_json::json!([
                {"key": "listen", "label": "Listen address", "kind": "address", "value": "127.0.0.1:4443", "changed": false},
                {"key": "input", "label": "Allow keyboard and mouse control", "kind": "flag", "value": null, "changed": false},
                {"key": "fps", "label": "Frames per second", "kind": "number", "value": 60, "changed": true},
            ]))
            .unwrap(),
        });
        host
    }
    pub(in crate::launcher) fn set_account(&mut self, name: Option<&str>) {
        self.account = Ok(name.map(str::to_owned));
        if let Some(state) = &mut self.state {
            state.needs_setup = name.is_none();
            state.host_running = name.is_some();
        }
    }
    /// The service installed from `executable`, its daemon at `version`
    /// (`None`: a 0.12 daemon, which does not say), and this app.
    pub(in crate::launcher) fn set_service(&mut self, executable: &str, version: Option<&str>) {
        self.app = App {
            executable: APP.into(),
            version: "0.13.0".into(),
        };
        self.jobs = crate::daemon::LaunchdJobs::for_executable(executable);
        if let Some(state) = &mut self.state {
            state.version = version.map(str::to_owned);
        }
    }
    pub(in crate::launcher) fn message(&self) -> &str {
        &self.message
    }
    pub(in crate::launcher) fn confirming(&self) -> bool {
        self.confirm.is_some()
    }
}

#[cfg(test)]
pub(in crate::launcher) const APP: &str = "/Applications/Teleport.app/Contents/MacOS/teleport";

#[cfg(test)]
mod tests {
    use super::*;

    /// The service matches this app only when its jobs run this app's
    /// program and the daemon says it is this app's version. A 0.12
    /// daemon says nothing, so it is older.
    #[test]
    fn the_service_is_compared_with_this_app() {
        use crate::daemon::LaunchdJobs;
        let app = App {
            executable: APP.into(),
            version: "0.13.0".into(),
        };
        let mut state = MacHost::sample().state.unwrap();
        state.version = Some("0.13.0".into());
        let jobs = LaunchdJobs::for_executable(APP);
        assert_eq!(
            health(&LaunchdJobs::default(), None, &app),
            Health::NotInstalled
        );
        assert_eq!(health(&jobs, Some(&state), &app), Health::Current);
        // Installed but not loaded: no daemon answers.
        assert!(
            matches!(health(&jobs, None, &app), Health::Update(r) if r.contains("not running"))
        );
        // A daemon of 0.12, whose state has no version at all.
        let mut old = serde_json::to_value(&state).unwrap();
        old.as_object_mut().unwrap().remove("version");
        let old: State = serde_json::from_value(old).unwrap();
        assert!(matches!(health(&jobs, Some(&old), &app), Health::Update(r) if r.contains("0.12")));
        // Another version.
        state.version = Some("0.12.5".into());
        assert!(
            matches!(health(&jobs, Some(&state), &app), Health::Update(r) if r.contains("0.12.5"))
        );
        state.version = Some("0.13.0".into());
        // Jobs that run another copy (an old Teleport.app moved elsewhere).
        let elsewhere =
            LaunchdJobs::for_executable("/Applications/Old/Teleport.app/Contents/MacOS/teleport");
        assert!(
            matches!(health(&elsewhere, Some(&state), &app), Health::Update(r) if r.contains("/Applications/Old/"))
        );
        // Only the agent's job runs another copy.
        let mixed = LaunchdJobs {
            agent: elsewhere.agent.clone(),
            ..jobs.clone()
        };
        assert!(matches!(
            health(&mixed, Some(&state), &app),
            Health::Update(_)
        ));
        let no_agent = LaunchdJobs {
            agent: None,
            ..jobs.clone()
        };
        assert!(
            matches!(health(&no_agent, Some(&state), &app), Health::Update(r) if r.contains("missing"))
        );
        // A copy in a home folder (a build) cannot be the service's: only
        // the version counts.
        let build = App {
            executable: "/Users/ej/teleport/target/debug/teleport".into(),
            ..app.clone()
        };
        assert_eq!(health(&elsewhere, Some(&state), &build), Health::Current);
    }

    /// The program was replaced on disk by a newer version: the service is
    /// now older than the app. After Update, the service answering as this
    /// version says it is done.
    #[test]
    fn an_upgrade_on_disk_asks_for_an_update_until_the_service_matches() {
        let mut host = MacHost::sample();
        host.set_service(APP, Some("0.13.0"));
        assert_eq!(host.update_needed(), None);
        host.apply(Event::App {
            version: "0.13.1".into(),
        });
        assert!(host.update_needed().unwrap().contains("0.13.1"));
        let ctx = egui::Context::default();
        host.install(&ctx);
        assert!(host.updating);
        host.apply(Event::Done {
            result: Ok("Updated. Waiting for the sharing service to start…".into()),
            saved_account: false,
        });
        assert!(host.updating);
        let mut state = host.state.clone().unwrap();
        state.version = Some("0.13.1".into());
        host.apply(Event::Daemon {
            installed: true,
            state: Some(state),
            jobs: crate::daemon::LaunchdJobs::for_executable(APP),
        });
        assert!(!host.updating && host.update_needed().is_none());
        assert!(host.message.contains("updated to Teleport 0.13.1"));
        // A failed or cancelled dialog says why and stops waiting.
        host.apply(Event::App {
            version: "0.13.2".into(),
        });
        host.install(&ctx);
        host.apply(Event::Done {
            result: Err("Cancelled. Nothing was installed.".into()),
            saved_account: false,
        });
        assert!(!host.updating && host.message.starts_with("Cancelled"));
        assert!(host.update_needed().is_some());
    }

    /// Homebrew's upgrade: the old bundle moves out of the folder and the
    /// new one in. The launcher hears of it and asks the new program.
    #[test]
    fn a_replaced_bundle_reports_its_version() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let bundle = |name: &str, version: &str| {
            let programs = root.path().join(name).join("Contents/MacOS");
            std::fs::create_dir_all(&programs).unwrap();
            let program = programs.join("teleport");
            std::fs::write(&program, format!("#!/bin/sh\necho teleport {version}\n")).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let folder = root.path().join("Applications");
        std::fs::create_dir(&folder).unwrap();
        bundle("Applications/Teleport.app", "0.13.0");
        let executable =
            std::fs::canonicalize(folder.join("Teleport.app/Contents/MacOS/teleport")).unwrap();
        let (sender, receiver) = mpsc::channel();
        follow_app(executable, move |event| sender.send(event).is_ok());
        bundle("staged.app", "0.13.1");
        std::fs::rename(folder.join("Teleport.app"), root.path().join("old.app")).unwrap();
        std::fs::rename(root.path().join("staged.app"), folder.join("Teleport.app")).unwrap();
        // Waits for the report (the watch's event), not for a time.
        let version = loop {
            if let Event::App { version } = receiver.recv().unwrap() {
                break version;
            }
        };
        assert_eq!(version, "0.13.1");
    }

    #[test]
    fn the_version_is_read_from_the_program() {
        // This test binary is no teleport: no version.
        let this = std::env::current_exe().unwrap();
        assert!(file_id(&this).is_some());
        assert_eq!(file_id(Path::new("/nonexistent/teleport")), None);
        let script = tempfile::tempdir().unwrap();
        let program = script.path().join("teleport");
        std::fs::write(&program, "#!/bin/sh\necho \"teleport 0.13.0\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(version_of(&program).as_deref(), Some("0.13.0"));
    }

    #[test]
    fn listen_addresses_say_who_can_connect() {
        use serde_json::json;
        assert_eq!(reach(&json!(null)), (Reach::ThisMac, 4443));
        assert_eq!(reach(&json!("127.0.0.1:4443")), (Reach::ThisMac, 4443));
        assert_eq!(reach(&json!("[::1]:5000")), (Reach::ThisMac, 5000));
        assert_eq!(reach(&json!("0.0.0.0:4443")), (Reach::Network, 4443));
        assert_eq!(reach(&json!("[::]:4443")), (Reach::Network, 4443));
        assert_eq!(reach(&json!("192.168.1.5:4443")), (Reach::Other, 4443));
        assert_eq!(
            listen_for(Reach::Network, 5000).as_deref(),
            Some("0.0.0.0:5000")
        );
        assert_eq!(
            listen_for(Reach::ThisMac, 4443).as_deref(),
            Some("127.0.0.1:4443")
        );
        assert_eq!(listen_for(Reach::Other, 4443), None);
    }

    #[test]
    fn the_account_form_follows_the_set_password_rules() {
        let form = |a: &str, b: &str, c: &str| [a.to_owned(), b.to_owned(), c.to_owned()];
        let mut values = form("studio", "short", "short");
        assert!(account_values(&mut values).is_err());
        let mut values = form("bad name", "a strong passphrase", "a strong passphrase");
        assert!(account_values(&mut values).is_err());
        let mut values = form("studio", "a strong passphrase", "a different one!!");
        assert!(account_values(&mut values).is_err());
        // A mistake keeps what was typed, for correcting.
        assert_eq!(values[1], "a strong passphrase");
        let mut values = form("studio", "a strong passphrase", "a strong passphrase");
        let (username, password) = account_values(&mut values).unwrap();
        assert_eq!(username, "studio");
        assert_eq!(password.as_str(), "a strong passphrase");
        // Neither copy stays in the form.
        assert!(values[1].is_empty() && values[2].is_empty());
    }

    #[test]
    fn replacing_the_account_needs_a_second_click() {
        let ctx = egui::Context::default();
        let mut host = MacHost::sample();
        host.set_account(Some("ej"));
        host.values[0] = "ej".into();
        host.values[1] = "a strong passphrase".into();
        host.values[2] = "a strong passphrase".into();
        host.save_account(&ctx);
        assert!(host.confirming());
        assert!(host.message().contains("Click again"));
        // Nothing taken yet.
        assert_eq!(host.values[1], "a strong passphrase");
        host.save_account(&ctx);
        assert!(!host.confirming());
        assert!(host.values[1].is_empty() && host.values[2].is_empty());
        assert_eq!(host.message(), "Saving…");
        // A first account needs no confirmation; a mismatch says so.
        let mut host = MacHost::sample();
        host.values[0] = "ej".into();
        host.values[1] = "a strong passphrase".into();
        host.values[2] = "another passphrase".into();
        host.save_account(&ctx);
        assert!(!host.confirming());
        assert_eq!(host.message(), "The passphrases do not match.");
        // Leaving the page forgets both.
        host.clear_secrets();
        assert!(host.values[1].is_empty() && host.values[2].is_empty());
    }

    /// A confirmation waits for the user, however long: it ends with the
    /// second click, another button, or leaving the section.
    #[test]
    fn a_confirmation_waits_for_the_user_not_a_timer() {
        let ctx = egui::Context::default();
        let mut host = MacHost::sample();
        host.service(false, &ctx);
        assert_eq!(host.confirm, Some("stop"));
        host.setting("fps".into(), None, &ctx);
        assert_eq!(host.confirm, None, "another button");
        host.service(false, &ctx);
        host.clear_secrets();
        assert_eq!(host.confirm, None, "left the section");
        host.service(false, &ctx);
        host.service(false, &ctx);
        assert_eq!(host.confirm, None, "confirmed");
        assert_eq!(host.message(), "Waiting for macOS…");
    }

    /// What the watches and jobs report replaces what is shown.
    #[test]
    fn reports_update_the_view() {
        let mut host = MacHost::sample();
        assert!(host.reminder());
        host.apply(Event::Account {
            account: Ok(Some("ej".into())),
            fingerprint: Some("ab".repeat(32)),
            metrics: None,
        });
        assert!(!host.reminder());
        host.pending = true;
        host.apply(Event::Done {
            result: Ok("Account saved.".into()),
            saved_account: true,
        });
        assert!(!host.pending);
        assert_eq!(host.go_to, Some(MacSection::Sharing));
        assert_eq!(
            host.message(),
            "Account saved. Next, choose who can connect."
        );
        host.apply(Event::Daemon {
            installed: false,
            state: None,
            jobs: Default::default(),
        });
        assert_eq!(host.status().1, "The sharing service is not installed");
        let mut state = MacHost::sample().state.unwrap();
        state.host_failed = true;
        state.needs_setup = false;
        host.apply(Event::Daemon {
            installed: true,
            state: Some(state),
            jobs: Default::default(),
        });
        assert_eq!(host.status().2, Some(false), "Start tries again");
    }

    #[test]
    fn the_status_says_what_to_do_next() {
        let mut host = MacHost::sample();
        assert_eq!(
            host.status().1,
            "Set up an account to share this Mac",
            "installed, no account"
        );
        assert!(host.reminder());
        host.set_account(Some("ej"));
        assert!(
            host.status()
                .1
                .starts_with("Sharing is on · open to this Mac only")
        );
        assert!(!host.reminder());
        host.state.as_mut().unwrap().accepting = false;
        assert_eq!(
            host.status(),
            (
                Color32::from_gray(141),
                "Sharing is off".into(),
                Some(false)
            )
        );
        host.installed = false;
        assert_eq!(host.status().2, None);
        assert!(!host.reminder());
        let mut host = MacHost::sample();
        host.dismiss();
        assert!(!host.reminder());
    }

    #[test]
    fn only_an_unanswered_call_falls_back_to_a_plain_stop() {
        let unanswered =
            anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        assert!(older_service(&unanswered));
        // A refusal or cancelled password prompt is an answer: not asked twice.
        assert!(!older_service(&anyhow::anyhow!(
            "Not authorized. No change was made."
        )));
    }
}
