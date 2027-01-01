//! "This Mac" in the launcher's Settings window: set this Mac up to be
//! shared without Terminal. The Teleport account is written straight to the
//! user's own identity directory, as `teleport host --set-password` does;
//! the sharing service's state and settings go through the system daemon,
//! where macOS asks for an administrator's password.
use super::host_parts::{capitalized, caption, heading, input, mono, settings_rows};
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
    /// Whether the service may be installed from this copy: Teleport.app
    /// in /Applications, not a disk image or a translocated copy.
    pub(in crate::launcher) fn installable(&self) -> bool {
        crate::daemon::installable_app(&self.executable)
    }
}

/// What reinstalling the service fixes, by its cause: the words of the
/// banner and of Settings depend on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::launcher) enum Fix {
    /// The jobs are there but no daemon answers (an upgrade unloaded it
    /// and nothing loaded it again, or it keeps failing).
    NotRunning,
    /// The jobs run another copy of Teleport (this path).
    OtherCopy(String),
    /// One of the two jobs is missing.
    PartMissing,
    /// The daemon is another version (`None`: 0.12 or earlier).
    Version(Option<String>),
}

impl Fix {
    /// The banner's line.
    pub(in crate::launcher) fn title(&self) -> &'static str {
        match self {
            Self::Version(_) => "Teleport was updated — update the sharing service",
            Self::OtherCopy(_) => "Sharing uses another copy of Teleport — switch it to this one",
            Self::NotRunning => "Sharing is off — the sharing service is not running",
            Self::PartMissing => "Sharing is off — part of the sharing service is missing",
        }
    }
    /// The button that fixes it.
    pub(in crate::launcher) fn button(&self) -> &'static str {
        match self {
            Self::Version(_) | Self::OtherCopy(_) => "Update",
            Self::NotRunning | Self::PartMissing => "Reinstall",
        }
    }
    /// Why, in a sentence, for `app` (this app's version).
    pub(in crate::launcher) fn reason(&self, app: &str) -> String {
        match self {
            Self::NotRunning => "The sharing service is installed but not running.".into(),
            Self::OtherCopy(program) => {
                format!("The sharing service runs another copy of Teleport ({program}).")
            }
            Self::PartMissing => "Part of the sharing service is missing.".into(),
            Self::Version(None) => {
                format!("The sharing service is from Teleport 0.12 or earlier; this is {app}.")
            }
            Self::Version(Some(version)) => {
                format!("The sharing service is Teleport {version}; this is {app}.")
            }
        }
    }
}

/// The sharing service compared with this app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::launcher) enum Health {
    /// Its launchd jobs are not there: Install.
    NotInstalled,
    /// It runs this app's program and version, or this copy cannot be
    /// the service's (a disk image, a home folder: [`App::installable`])
    /// and so has nothing to offer.
    Current,
    /// `daemon install` again fixes it; why.
    Update(Fix),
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
    // A copy that cannot be the service's (the installer refuses it, as
    // from a disk image): no point asking to switch to it.
    if !app.installable() {
        return Health::Current;
    }
    for plist in [Some(daemon), jobs.agent.as_ref()] {
        let program = plist.and_then(|plist| crate::daemon::job_program(plist));
        if program.as_deref() != Some(app.executable.as_str()) {
            return Health::Update(match program {
                Some(program) => Fix::OtherCopy(program),
                None => Fix::PartMissing,
            });
        }
    }
    let Some(state) = state else {
        return Health::Update(Fix::NotRunning);
    };
    match &state.version {
        Some(version) if *version == app.version => Health::Current,
        version => Health::Update(Fix::Version(version.clone())),
    }
}

/// A failed job, in plain words: what to say, the raw text behind it (for
/// "Details"), and a copy of Teleport to show in Finder, when moving it is
/// the fix.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(in crate::launcher) struct Failure {
    pub text: String,
    pub details: String,
    pub reveal: Option<PathBuf>,
}

/// The Teleport.app holding `executable` (…/Teleport.app/Contents/MacOS/teleport).
fn bundle_of(executable: &str) -> PathBuf {
    let path = Path::new(executable);
    path.ancestors()
        .find(|a| a.extension().is_some_and(|e| e == "app"))
        .unwrap_or(path)
        .to_owned()
}

/// An error as the user should read it, with its raw text as details.
pub(in crate::launcher) fn plain(error: &anyhow::Error) -> Failure {
    let raw = format!("{error:#}");
    if let Some(install) = error.downcast_ref::<crate::daemon::InstallError>() {
        use crate::daemon::InstallError;
        return Failure {
            text: install.to_string(),
            details: match install {
                InstallError::Failed { detail, .. } => detail.clone(),
                _ => String::new(),
            },
            reveal: match install {
                InstallError::MoveToApplications { executable } => Some(bundle_of(executable)),
                _ => None,
            },
        };
    }
    let io = |kinds: &[std::io::ErrorKind]| {
        error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|cause| kinds.contains(&cause.kind()))
    };
    let text = if io(&[
        std::io::ErrorKind::ConnectionRefused,
        std::io::ErrorKind::NotFound,
    ]) {
        "The sharing service is not running. Reinstall it under Sharing.".to_owned()
    } else if older_service(error) {
        "The sharing service closed the connection. It may be restarting; try again.".to_owned()
    } else if raw.starts_with("Not authorized") {
        "macOS did not accept the password, or it was cancelled. Nothing was changed.".to_owned()
    } else {
        // The first part: the sharing service's and this app's own
        // messages are sentences; what follows a colon is detail.
        let first = error.to_string();
        if first.ends_with('.') {
            first
        } else {
            format!("{}.", capitalized(&first))
        }
    };
    let details = if raw == text || raw.trim_end_matches('.') == text.trim_end_matches('.') {
        String::new()
    } else {
        raw
    };
    Failure {
        text,
        details,
        reveal: None,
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
    /// Start the host again, same settings (Try again, Restart sharing).
    Restart,
    /// `daemon install`; `update`: it was there, older or elsewhere.
    Install {
        update: bool,
    },
    /// Set a damaged account database aside, so a new account can be made.
    RepairAccount,
}

/// What the launcher learns, from a finished job or a watch.
enum Event {
    /// The sharing service: installed, and its state when it answers.
    Daemon {
        installed: bool,
        state: Option<State>,
        jobs: crate::daemon::LaunchdJobs,
        /// This user's agent job: loaded, running (`None`: not asked).
        agent: Option<(bool, bool)>,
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
    /// A job finished: what to say, and what it was.
    Done {
        result: Result<String, Failure>,
        saved_account: bool,
        install: bool,
        /// Show this section next.
        go_to: Option<MacSection>,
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
            // Without this user's agent connected, whether launchd still
            // has its job (this launcher runs in the session it serves).
            let agent = state
                .as_ref()
                .is_some_and(|state| state.user.is_none())
                .then(crate::daemon::agent_job)
                .flatten();
            if !send(Event::Daemon {
                installed: directory.is_some(),
                state: state.clone(),
                jobs: crate::daemon::launchd_jobs(),
                agent,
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

/// Start the host again with its settings: no password for this desktop's
/// own user. A sharing service from before `Call::Restart` closes the
/// connection unanswered; a plain start then does it (with the password).
fn restart(directory: &Path) -> anyhow::Result<()> {
    match crate::daemon::call(directory, &Call::Restart) {
        Ok(_) => Ok(()),
        Err(error) if older_service(&error) => {
            crate::daemon::call(directory, &Call::SetAccepting(true)).map(|_| ())
        }
        Err(error) => Err(error),
    }
}

/// Move a damaged `access.json` aside (kept, numbered, for whoever wants
/// to look at it), so the account can be made again.
fn repair_account(identity: &Path) -> anyhow::Result<String> {
    let database = identity.join("access.json");
    let mut aside = identity.join("access.json.damaged");
    let mut number = 1;
    while aside.exists() {
        number += 1;
        aside = identity.join(format!("access.json.damaged-{number}"));
    }
    std::fs::rename(&database, &aside)
        .with_context(|| format!("move {} aside", database.display()))?;
    Ok(format!(
        "The damaged account was set aside ({}). Create the account again; devices sign in with the new one.",
        aside.file_name().unwrap_or_default().to_string_lossy()
    ))
}

fn run(identity: &Path, job: Job) -> Event {
    let mut saved_account = false;
    let mut go_to = None;
    let install = matches!(job, Job::Install { .. });
    let service = || crate::daemon::directory().context("The sharing service is not installed.");
    let result = match job {
        Job::Account { username, password } => {
            let result = save_account(identity, &username, &password);
            saved_account = result.is_ok();
            result
        }
        Job::Setting { key, value } => service()
            .and_then(|directory| crate::daemon::call(&directory, &Call::SetConfig { key, value }))
            .map(|_| "Saved. Sharing restarts with the new setting.".into()),
        Job::Service(on) => service()
            .and_then(|directory| crate::daemon::call(&directory, &Call::SetAccepting(on)))
            .map(|_| {
                if on {
                    "Sharing is on.".into()
                } else {
                    "Sharing is off.".into()
                }
            }),
        Job::Restart => service()
            .and_then(|directory| restart(&directory))
            .map(|()| "Starting sharing again…".into()),
        Job::Install { update } => crate::daemon::install_from_app().map(|_| {
            if update {
                "Updated. Waiting for the sharing service to start…".into()
            } else {
                "The sharing service is installed.".into()
            }
        }),
        Job::RepairAccount => {
            let result = repair_account(identity);
            if result.is_ok() {
                go_to = Some(MacSection::Account);
            }
            result
        }
    };
    Event::Done {
        result: result.map_err(|error| plain(&error)),
        saved_account,
        install,
        go_to,
    }
}

/// The home screen's banner: one line, and what its buttons do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::launcher) struct Banner {
    pub text: String,
    /// The main button, if any.
    pub button: Option<(&'static str, BannerAction)>,
    /// The small button at the end.
    pub end: BannerEnd,
    /// Shown when hovering the main button.
    pub hover: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::launcher) enum BannerAction {
    /// Install or update the service.
    Install,
    /// Open This Mac → Account.
    SetUp,
    /// Show this copy of Teleport in Finder (to move it).
    Reveal(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::launcher) enum BannerEnd {
    /// ⚙: details in Settings.
    Details,
    /// ✕: put the setup reminder away for good.
    Dismiss,
    /// ✕: put a finished install's result away.
    Clear,
}

/// The status line's button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::launcher) enum Toggle {
    Start,
    Stop,
    /// After a failed start: the same start again, no password.
    TryAgain,
}

/// A problem shown under the status line: plain words, the detail behind
/// them, and the buttons that fix it.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(in crate::launcher) struct Notice {
    pub text: String,
    pub details: String,
    pub actions: Vec<(String, NoticeAction)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::launcher) enum NoticeAction {
    /// Change a setting to this value (`Use port 4444`).
    Setting(String, serde_json::Value),
    /// Set the damaged account aside and make it again.
    RepairAccount,
    /// Open a System Settings pane (an `x-apple.systempreferences:` URL).
    Open(&'static str),
    /// Start the host again (after a permission was granted).
    Restart,
    /// Reinstall the service.
    Install,
}

/// System Settings → Privacy & Security → Screen & System Audio Recording.
pub(in crate::launcher) const SCREEN_RECORDING_PANE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
/// System Settings → Privacy & Security → Accessibility.
pub(in crate::launcher) const ACCESSIBILITY_PANE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// The listen address with the next port: what "Use port N" sets.
fn next_port(listen: &serde_json::Value, port: u16) -> Option<String> {
    let next = port.checked_add(1)?;
    let ip = listen
        .as_str()
        .and_then(|text| text.parse::<std::net::SocketAddr>().ok())
        .map_or_else(|| "127.0.0.1".parse().unwrap(), |address| address.ip());
    Some(std::net::SocketAddr::new(ip, next).to_string())
}

/// What to say about a failed start, and how to fix it.
pub(in crate::launcher) fn failure_notice(state: &State) -> Notice {
    use crate::daemon::Problem;
    let listen = setting(state, "listen");
    let error = state.host_error.clone().unwrap_or_default();
    let mut notice = Notice {
        details: error.detail.clone(),
        ..Notice::default()
    };
    match error.problem {
        Problem::PortInUse { port } => {
            let port = port.unwrap_or_else(|| reach(&listen).1);
            notice.text = format!(
                "Sharing could not start: port {port} is used by another program on this Mac."
            );
            if let Some(address) = next_port(&listen, port) {
                notice.actions.push((
                    format!("Use port {}", port.saturating_add(1)),
                    NoticeAction::Setting("listen".into(), address.into()),
                ));
            }
        }
        Problem::AccountDamaged => {
            notice.text =
                "Sharing could not start: this Mac's account file is damaged and cannot be read."
                    .into();
            notice
                .actions
                .push(("Repair account".into(), NoticeAction::RepairAccount));
        }
        Problem::AccountBusy => {
            notice.text = "Another Teleport host (started in Terminal) is using this Mac's account. Sharing starts by itself when it quits.".into();
        }
        Problem::ScreenRecording => {
            notice.text = "macOS does not let Teleport record the screen.".into();
            notice.actions.push((
                "Open Privacy & Security".into(),
                NoticeAction::Open(SCREEN_RECORDING_PANE),
            ));
        }
        Problem::ScreenSharingRefused => {
            notice.text = "The desktop refused to share the screen.".into();
        }
        Problem::CrashLoop => {
            notice.text = "Sharing stopped: it quit again and again right after it started.".into();
        }
        Problem::Other => {
            notice.text = if error.detail.is_empty() {
                "Sharing could not start.".into()
            } else {
                "Sharing could not start. The details say why.".into()
            };
        }
    }
    notice
}

/// A setting's value in `state` (null when it has none).
fn setting(state: &State, key: &str) -> serde_json::Value {
    state
        .settings
        .iter()
        .find(|s| s.key == key)
        .map(|s| s.value.clone())
        .unwrap_or_default()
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
    /// The raw text behind `message`, under "Details".
    details: String,
    /// What the watches and jobs report.
    events: Option<(mpsc::Sender<Event>, mpsc::Receiver<Event>)>,
    /// A job runs.
    pending: bool,
    /// The job that runs is an install (the banner shows it).
    installing: bool,
    /// How the last install went, for the banner until it is put away.
    install_result: Option<Result<String, Failure>>,
    /// The section to show next (after saving the account).
    go_to: Option<MacSection>,
    edits: std::collections::BTreeMap<String, String>,
    /// The home screen's reminder was put away.
    dismissed: bool,
    /// The service's launchd jobs as installed.
    jobs: crate::daemon::LaunchdJobs,
    /// This user's agent job, when no agent is connected: loaded, running.
    agent: Option<(bool, bool)>,
    /// This app, which the service should run.
    app: App,
    /// An update ran: say so when the service answers as this app.
    updating: bool,
    /// Who runs this launcher.
    me: String,
    /// What macOS lets this launcher do: the stand-in for the host's own
    /// report, from agents that do not send one. Checked again when the
    /// window comes back to the front (after System Settings).
    own_permissions: Option<crate::daemon::Permissions>,
}

impl MacHost {
    pub(in crate::launcher) fn new() -> Self {
        let probe = !cfg!(test);
        let identity = if probe {
            crate::daemon::default_identity().map_err(|e| format!("{e:#}"))
        } else {
            Err("test".into())
        };
        let me = if probe {
            crate::daemon::username(unsafe { libc::getuid() }).unwrap_or_default()
        } else {
            "ej".into()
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
            details: String::new(),
            events: None,
            pending: false,
            installing: false,
            install_result: None,
            go_to: None,
            edits: Default::default(),
            jobs: Default::default(),
            agent: None,
            app: App::this(),
            updating: false,
            me,
            own_permissions: None,
        };
        host.dismissed = host.dismissed_file().is_some_and(|file| file.exists());
        host.focused();
        host
    }

    /// The window came to the front: look again at what macOS allows
    /// (the user may be back from System Settings).
    pub(in crate::launcher) fn focused(&mut self) {
        if self.probe {
            self.own_permissions = Some(crate::mac_host::permissions());
        }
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

    /// Another user's desktop is the one shared (one desktop at a time):
    /// that user's, when it is not this launcher's.
    pub(in crate::launcher) fn other_user(&self) -> Option<&str> {
        self.state
            .as_ref()
            .and_then(|state| state.user.as_deref())
            .filter(|user| *user != self.me)
    }

    /// Whether the home screen asks to finish setting up: the service is
    /// installed, but this Mac has no account yet.
    pub(in crate::launcher) fn reminder(&self) -> bool {
        !self.dismissed
            && self.installed
            && matches!(self.account, Ok(None))
            && self.other_user().is_none()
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
                agent,
            } => {
                self.installed = installed;
                self.state = state;
                self.jobs = jobs;
                self.agent = agent;
                if self.updating && self.health() == Health::Current && self.state.is_some() {
                    self.updating = false;
                    self.message = format!(
                        "The sharing service is updated to Teleport {}.",
                        self.app.version
                    );
                    self.details.clear();
                    if self.install_result.as_ref().is_some_and(Result::is_ok) {
                        self.install_result = Some(Ok(self.message.clone()));
                    }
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
                install,
                go_to,
            } => {
                self.pending = false;
                self.installing = false;
                if result.is_err() {
                    self.updating = false;
                }
                if install {
                    self.install_result = Some(result.clone());
                }
                (self.message, self.details) = match result {
                    Ok(text) => (text, String::new()),
                    Err(failure) => (failure.text, failure.details),
                };
                if go_to.is_some() {
                    self.go_to = go_to;
                }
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
        self.installing = matches!(job, Job::Install { .. });
        std::thread::spawn(move || {
            let _ = sender.send(run(&identity, job));
            ctx.request_repaint();
        });
    }

    /// Say `message`, with no details.
    fn say(&mut self, message: impl Into<String>) {
        self.message = message.into();
        self.details.clear();
    }

    /// A risky button needs a second click.
    fn confirmed(&mut self, button: &'static str, warning: &str) -> bool {
        if self.confirm == Some(button) {
            self.confirm = None;
            return true;
        }
        self.confirm = Some(button);
        self.say(warning);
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
                self.say("Saving…");
                self.start(Job::Account { username, password }, ctx);
            }
            Err(error) => self.say(format!("{error:#}")),
        }
    }

    fn service(&mut self, toggle: Toggle, ctx: &egui::Context) {
        if self.pending {
            return;
        }
        if toggle == Toggle::Stop
            && !self.confirmed(
                "stop",
                "Stop sharing and end connected sessions? Click again to confirm.",
            )
        {
            return;
        }
        self.confirm = None;
        match toggle {
            Toggle::TryAgain => {
                self.say("Starting sharing again…");
                self.start(Job::Restart, ctx);
            }
            Toggle::Start | Toggle::Stop => {
                self.say("Waiting for macOS…");
                self.start(Job::Service(toggle == Toggle::Start), ctx);
            }
        }
    }

    fn setting(&mut self, key: String, value: Option<serde_json::Value>, ctx: &egui::Context) {
        if self.pending {
            return;
        }
        self.confirm = None;
        self.edits.remove(&key);
        self.say("Waiting for macOS…");
        self.start(Job::Setting { key, value }, ctx);
    }

    fn notice_action(&mut self, action: NoticeAction, ctx: &egui::Context) {
        match action {
            NoticeAction::Setting(key, value) => self.setting(key, Some(value), ctx),
            NoticeAction::RepairAccount => {
                if self.pending
                    || !self.confirmed(
                        "repair",
                        "Repairing sets the damaged account aside: every device signs in again with the new one. Click again to confirm.",
                    )
                {
                    return;
                }
                self.say("Repairing…");
                self.start(Job::RepairAccount, ctx);
            }
            NoticeAction::Open(url) => {
                self.confirm = None;
                if self.probe {
                    let _ = std::process::Command::new("/usr/bin/open").arg(url).spawn();
                }
                self.say(
                    "In System Settings, turn Teleport on. Then come back and click Restart sharing.",
                );
            }
            NoticeAction::Restart => self.service(Toggle::TryAgain, ctx),
            NoticeAction::Install => self.install(ctx),
        }
    }

    /// Show this copy of Teleport in Finder, to move it.
    pub(in crate::launcher) fn reveal(&mut self, path: &Path) {
        if self.probe {
            let _ = std::process::Command::new("/usr/bin/open")
                .arg("-R")
                .arg(path)
                .spawn();
        }
        self.say("Drag Teleport into the Applications folder, then open it from there.");
    }

    pub(in crate::launcher) fn install(&mut self, ctx: &egui::Context) {
        if self.pending {
            return;
        }
        self.confirm = None;
        if !self.app.installable() {
            let failure = plain(
                &crate::daemon::InstallError::MoveToApplications {
                    executable: self.app.executable.clone(),
                }
                .into(),
            );
            self.say(failure.text.clone());
            self.install_result = Some(Err(failure));
            return;
        }
        let update = matches!(self.health(), Health::Update(_));
        self.updating = update;
        self.install_result = None;
        self.say("Waiting for macOS…");
        self.start(Job::Install { update }, ctx);
    }

    pub(in crate::launcher) fn health(&self) -> Health {
        health(&self.jobs, self.state.as_ref(), &self.app)
    }

    /// Why the home screen asks to update the service, if it does: not
    /// while an install runs.
    pub(in crate::launcher) fn update_needed(&self) -> Option<Fix> {
        match self.health() {
            Health::Update(fix) if !self.pending => Some(fix),
            _ => None,
        }
    }

    /// Sharing was set up (this Mac has an account) but the service is not
    /// there any more (an upgrade removed it and could not put it back).
    fn lost(&self) -> bool {
        matches!(self.account, Ok(Some(_))) && self.health() == Health::NotInstalled
    }

    /// The service runs, this user's desktop has no agent connected, and
    /// launchd says its job is not loaded or not running here: removed by
    /// an upgrade, or stopped for good.
    fn agent_missing(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.user.is_none())
            && matches!(self.agent, Some((false, _)) | Some((true, false)))
    }

    /// What macOS lets the host do: its own report, or this launcher's
    /// (the same app) from agents that do not send one.
    fn permissions(&self) -> Option<crate::daemon::Permissions> {
        self.state
            .as_ref()
            .filter(|state| state.host_running)
            .and_then(|state| state.permissions.or(self.own_permissions))
    }

    /// Whether keyboard and mouse control is on.
    fn input_on(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| setting(state, "input").as_bool() == Some(true))
    }

    /// The home screen's banner, if it shows one.
    pub(in crate::launcher) fn banner(&self) -> Option<Banner> {
        let line = |text: &str, button: Option<(&'static str, BannerAction)>, end| Banner {
            text: text.to_owned(),
            button,
            end,
            hover: None,
        };
        // An install from here: its progress, then how it went.
        if self.installing {
            return Some(line(
                "Installing the sharing service… macOS asks for an administrator's password",
                None,
                BannerEnd::Details,
            ));
        }
        match &self.install_result {
            Some(Err(failure)) => {
                let button = match &failure.reveal {
                    Some(path) => ("Show in Finder", BannerAction::Reveal(path.clone())),
                    None => ("Try again", BannerAction::Install),
                };
                return Some(Banner {
                    hover: (!failure.details.is_empty()).then(|| failure.details.clone()),
                    ..line(&failure.text, Some(button), BannerEnd::Clear)
                });
            }
            Some(Ok(_)) if self.updating => {
                return Some(line(
                    "Updated. Waiting for the sharing service to start…",
                    None,
                    BannerEnd::Details,
                ));
            }
            Some(Ok(text)) => return Some(line(text, None, BannerEnd::Clear)),
            None => {}
        }
        // Another user's desktop is shared: nothing here is theirs to do.
        if self.other_user().is_some() {
            return None;
        }
        if let Some(fix) = self.update_needed() {
            return Some(Banner {
                hover: Some(fix.reason(&self.app.version)),
                ..line(
                    fix.title(),
                    Some((fix.button(), BannerAction::Install)),
                    BannerEnd::Details,
                )
            });
        }
        if self.lost() || self.agent_missing() {
            let button = if self.app.installable() {
                ("Reinstall", BannerAction::Install)
            } else {
                (
                    "Show in Finder",
                    BannerAction::Reveal(bundle_of(&self.app.executable)),
                )
            };
            return Some(line(
                "Sharing is off — reinstall the sharing service",
                Some(button),
                BannerEnd::Details,
            ));
        }
        if self.reminder() {
            return Some(line(
                "Finish setting up sharing for this Mac",
                Some(("Set up", BannerAction::SetUp)),
                BannerEnd::Dismiss,
            ));
        }
        None
    }

    /// Put a finished install's result away.
    pub(in crate::launcher) fn clear_result(&mut self) {
        self.install_result = None;
    }

    /// The status line: a dot, what is going on, and its button, if any.
    fn status(&self) -> (Color32, String, Option<Toggle>) {
        let grey = Color32::from_gray(141);
        let account = matches!(&self.account, Ok(Some(_)));
        let open_to = |state: &State| match reach(&setting(state, "listen")).0 {
            Reach::ThisMac => "this Mac only",
            Reach::Network => "other computers",
            Reach::Other => "one address",
        };
        let other = self.other_user();
        match &self.state {
            _ if self.health() == Health::NotInstalled && account => (
                AMBER,
                "Sharing is off: the sharing service is not installed".into(),
                None,
            ),
            _ if !self.installed => (grey, "The sharing service is not installed".into(), None),
            None if self.jobs.daemon.is_some() => (
                AMBER,
                "The sharing service is installed but not running".into(),
                None,
            ),
            None => (grey, "The sharing service is not answering".into(), None),
            // One desktop at a time: another user's is shared.
            Some(state) if other.is_some() => {
                let user = other.unwrap_or_default();
                let toggle = state.accepting.then_some(Toggle::Stop);
                if state.host_running {
                    (
                        GREEN,
                        format!("Sharing {user}'s desktop · open to {}", open_to(state)),
                        toggle,
                    )
                } else {
                    (grey, format!("Sharing {user}'s desktop (starting)"), toggle)
                }
            }
            Some(state) if !state.accepting => (grey, "Sharing is off".into(), Some(Toggle::Start)),
            Some(state) if state.needs_setup || !account => (
                AMBER,
                "Set up an account to share this Mac".into(),
                Some(Toggle::Stop),
            ),
            Some(state) if state.host_failed => (
                AMBER,
                "Sharing could not start".into(),
                Some(Toggle::TryAgain),
            ),
            Some(state) if state.user.is_none() && self.agent_missing() => (
                AMBER,
                "Sharing is off: its helper is not running in your session".into(),
                None,
            ),
            Some(state) if state.user.is_none() => (
                AMBER,
                "Starting sharing in your session…".into(),
                Some(Toggle::Stop),
            ),
            Some(state) if state.host_running => match self.permissions() {
                Some(permissions) if !permissions.screen_recording => (
                    AMBER,
                    "Sharing is on, but macOS blocks screen recording".into(),
                    Some(Toggle::Stop),
                ),
                _ => (
                    GREEN,
                    format!("Sharing is on · open to {}", open_to(state)),
                    Some(Toggle::Stop),
                ),
            },
            Some(_) => (AMBER, "Sharing is starting".into(), Some(Toggle::Stop)),
        }
    }

    /// The problem under the status line, if there is one to fix.
    pub(in crate::launcher) fn notice(&self) -> Option<Notice> {
        if self.lost() || self.agent_missing() {
            return Some(Notice {
                text: "Teleport's background service is not there any more, so nobody can connect. Reinstall it to turn sharing back on; macOS asks for an administrator's password.".into(),
                actions: vec![("Reinstall sharing service".into(), NoticeAction::Install)],
                ..Notice::default()
            });
        }
        if let Err(error) = &self.account {
            return Some(Notice {
                text: "This Mac's account file is damaged and cannot be read.".into(),
                details: error.clone(),
                actions: vec![("Repair account".into(), NoticeAction::RepairAccount)],
            });
        }
        let state = self.state.as_ref()?;
        if self.other_user().is_some() || !state.accepting {
            return None;
        }
        if state.host_failed && !state.needs_setup {
            return Some(failure_notice(state));
        }
        let permissions = self.permissions()?;
        let restart = ("Restart sharing".into(), NoticeAction::Restart);
        if !permissions.screen_recording {
            return Some(Notice {
                text: "macOS does not let Teleport record the screen, so devices that connect see nothing. Allow it in System Settings, then restart sharing.".into(),
                actions: vec![
                    (
                        "Allow screen recording".into(),
                        NoticeAction::Open(SCREEN_RECORDING_PANE),
                    ),
                    restart,
                ],
                ..Notice::default()
            });
        }
        if !permissions.control && self.input_on() {
            return Some(Notice {
                text: "macOS does not let Teleport control the keyboard and mouse. Allow it in System Settings, then restart sharing.".into(),
                actions: vec![
                    ("Allow control".into(), NoticeAction::Open(ACCESSIBILITY_PANE)),
                    restart,
                ],
                ..Notice::default()
            });
        }
        None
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
    Service(Toggle),
    Setting(String, Option<serde_json::Value>),
    Install,
    Section(MacSection),
    Notice(NoticeAction),
    Reveal(PathBuf),
}

/// Raw text behind a plain message, folded away until asked for.
pub(super) fn details(ui: &mut Ui, id: &str, text: &str) {
    if text.is_empty() {
        return;
    }
    egui::CollapsingHeader::new(RichText::new("Details").color(muted(ui)))
        .id_salt(id)
        .show(ui, |ui| mono(ui, text));
}

/// The problem panel under the status line: what is wrong, the details,
/// and the buttons that fix it. The first button is the main one.
fn notice_panel(ui: &mut Ui, host: &MacHost, notice: &Notice) -> Option<Click> {
    let mut click = None;
    egui::Frame::NONE
        .fill(ui.visuals().faint_bg_color)
        .corner_radius(8)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(&notice.text);
            if !notice.actions.is_empty() {
                ui.add_space(8.);
                ui.horizontal_wrapped(|ui| {
                    for (index, (label, action_)) in notice.actions.iter().enumerate() {
                        let id = match action_ {
                            NoticeAction::RepairAccount => "repair",
                            _ => "notice",
                        };
                        if action(ui, host, id, label, index == 0) {
                            click = Some(Click::Notice(action_.clone()));
                        }
                    }
                });
            }
            details(ui, "notice-details", &notice.details);
        });
    ui.add_space(12.);
    click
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
                    Some(Toggle::Stop) if action(ui, host, "stop", "Stop", false) => {
                        click = Some(Click::Service(Toggle::Stop));
                    }
                    Some(Toggle::Start) if action(ui, host, "start", "Start", true) => {
                        click = Some(Click::Service(Toggle::Start));
                    }
                    Some(Toggle::TryAgain) if action(ui, host, "retry", "Try again", true) => {
                        click = Some(Click::Service(Toggle::TryAgain));
                    }
                    _ => {}
                },
            );
        });
        ui.add_space(10.);
        ui.separator();
        ui.add_space(12.);
        if let Some(notice) = host.notice()
            && let Some(clicked) = notice_panel(ui, host, &notice)
        {
            click = Some(clicked);
        }
        let account = host.account.clone();
        match section {
            MacSection::Sharing => {
                heading(
                    ui,
                    "Share this Mac",
                    "Let your other devices connect to this Mac's screen.",
                );
                if let Some(user) = host.other_user() {
                    ui.label(format!(
                        "{user}'s desktop is shared now: one desktop at a time. Sharing yours starts when {user} logs out."
                    ));
                    ui.add_space(16.);
                }
                if let Health::Update(fix) = host.health() {
                    caption(ui, &fix.title().to_uppercase());
                    ui.label(format!(
                        "{} {} the sharing service to match this app. \
                         macOS asks for an administrator's password.",
                        fix.reason(&host.app.version),
                        fix.button()
                    ));
                    ui.add_space(10.);
                    let label = format!("{} sharing service", fix.button());
                    if action(ui, host, "install", &label, true) {
                        click = Some(Click::Install);
                    }
                    ui.add_space(16.);
                }
                if host.health() == Health::NotInstalled {
                    if host.app.installable() {
                        ui.label(
                            "Sharing needs Teleport's service, which runs in the background. \
                             Installing it changes the system, so macOS asks for an administrator's password.",
                        );
                        ui.add_space(10.);
                        if action(ui, host, "install", "Install sharing service", true) {
                            click = Some(Click::Install);
                        }
                    } else {
                        ui.label(
                            "Move Teleport to Applications first: this copy runs from a place that \
                             goes away (a disk image, or where it was downloaded), so the sharing \
                             service cannot use it. Then open Teleport from Applications.",
                        );
                        ui.add_space(10.);
                        if action(ui, host, "reveal", "Show in Finder", true) {
                            click = Some(Click::Reveal(bundle_of(&host.app.executable)));
                        }
                    }
                } else {
                    // 1. The account.
                    caption(ui, "1  ACCOUNT");
                    ui.label(match &account {
                        Ok(Some(name)) => format!("✔  Devices sign in as {name}."),
                        Ok(None) => {
                            "Devices sign in with this Mac's Teleport account. It has none yet."
                                .into()
                        }
                        Err(_) => "This Mac's account file is damaged (see above).".into(),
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
                            let listen = setting(state, "listen");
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
                    Err(_) => "The account file is damaged: repair it above, then create the account again.".into(),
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
            Some(Click::Service(toggle)) => host.service(toggle, ui.ctx()),
            Some(Click::Setting(key, value)) => host.setting(key, value, ui.ctx()),
            Some(Click::Install) => host.install(ui.ctx()),
            Some(Click::Section(section)) => host.go_to = Some(section),
            Some(Click::Notice(action)) => host.notice_action(action, ui.ctx()),
            Some(Click::Reveal(path)) => host.reveal(&path),
            None => {}
        }
        if !host.message.is_empty() {
            ui.add_space(14.);
            ui.label(RichText::new(&host.message).color(muted(ui)));
            details(ui, "message-details", &host.details);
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
            host_error: None,
            permissions: None,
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
        host.app = App {
            executable: APP.into(),
            version: env!("CARGO_PKG_VERSION").into(),
        };
        host.jobs = crate::daemon::LaunchdJobs::for_executable(APP);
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
    /// A sharing service that runs and reports `state` (and this user's
    /// agent job as `agent`).
    fn report(&mut self, state: State, agent: Option<(bool, bool)>) {
        let jobs = self.jobs.clone();
        self.apply(Event::Daemon {
            installed: true,
            state: Some(state),
            jobs,
            agent,
        });
    }
    fn done(&mut self, result: Result<&str, Failure>, install: bool) {
        self.apply(Event::Done {
            result: result.map(str::to_owned),
            saved_account: false,
            install,
            go_to: None,
        });
    }
}

#[cfg(test)]
pub(in crate::launcher) const APP: &str = "/Applications/Teleport.app/Contents/MacOS/teleport";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{HostError, Permissions, Problem};

    /// The service matches this app only when its jobs run this app's
    /// program and the daemon says it is this app's version. A 0.12
    /// daemon says nothing, so it is older. Each cause has its own words.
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
        // Installed but not loaded: no daemon answers. Not "was updated".
        let not_running = health(&jobs, None, &app);
        assert_eq!(not_running, Health::Update(Fix::NotRunning));
        let Health::Update(fix) = not_running else {
            unreachable!()
        };
        assert!(!fix.title().contains("updated") && fix.button() == "Reinstall");
        assert!(fix.reason("0.13.0").contains("not running"));
        // A daemon of 0.12, whose state has no version at all.
        let mut old = serde_json::to_value(&state).unwrap();
        old.as_object_mut().unwrap().remove("version");
        let old: State = serde_json::from_value(old).unwrap();
        assert_eq!(
            health(&jobs, Some(&old), &app),
            Health::Update(Fix::Version(None))
        );
        assert!(Fix::Version(None).reason("0.13.0").contains("0.12"));
        assert!(
            Fix::Version(None)
                .title()
                .starts_with("Teleport was updated")
        );
        // Another version.
        state.version = Some("0.12.5".into());
        assert_eq!(
            health(&jobs, Some(&state), &app),
            Health::Update(Fix::Version(Some("0.12.5".into())))
        );
        state.version = Some("0.13.0".into());
        // Jobs that run another copy (an old Teleport.app moved elsewhere).
        let other = "/Applications/Old/Teleport.app/Contents/MacOS/teleport";
        let elsewhere = LaunchdJobs::for_executable(other);
        assert_eq!(
            health(&elsewhere, Some(&state), &app),
            Health::Update(Fix::OtherCopy(other.into()))
        );
        // Only the agent's job runs another copy.
        let mixed = LaunchdJobs {
            agent: elsewhere.agent.clone(),
            ..jobs.clone()
        };
        assert!(matches!(
            health(&mixed, Some(&state), &app),
            Health::Update(Fix::OtherCopy(_))
        ));
        let no_agent = LaunchdJobs {
            agent: None,
            ..jobs.clone()
        };
        assert_eq!(
            health(&no_agent, Some(&state), &app),
            Health::Update(Fix::PartMissing)
        );
        // A copy that cannot be the service's (a disk image, a build in a
        // home folder): it offers no update, whatever the service is.
        for executable in [
            "/Volumes/Teleport/Teleport.app/Contents/MacOS/teleport",
            "/Users/ej/teleport/target/debug/teleport",
        ] {
            let copy = App {
                executable: executable.into(),
                version: "0.14.0".into(),
            };
            assert_eq!(health(&elsewhere, Some(&state), &copy), Health::Current);
            assert_eq!(health(&jobs, None, &copy), Health::Current);
        }
    }

    /// The program was replaced on disk by a newer version: the service is
    /// now older than the app. After Update, the service answering as this
    /// version says it is done; the banner shows the progress and result.
    #[test]
    fn an_upgrade_on_disk_asks_for_an_update_until_the_service_matches() {
        let mut host = MacHost::sample();
        host.set_service(APP, Some("0.13.0"));
        assert_eq!(host.update_needed(), None);
        host.apply(Event::App {
            version: "0.13.1".into(),
        });
        assert!(
            host.update_needed()
                .unwrap()
                .reason(&host.app.version)
                .contains("0.13.1")
        );
        let ctx = egui::Context::default();
        host.install(&ctx);
        assert!(host.updating);
        // The job runs (set here, as no thread runs in tests): the banner
        // says so instead of going away.
        host.pending = true;
        host.installing = true;
        assert!(host.banner().unwrap().text.starts_with("Installing"));
        assert!(host.banner().unwrap().button.is_none());
        host.done(
            Ok("Updated. Waiting for the sharing service to start…"),
            true,
        );
        assert!(host.updating);
        assert!(host.banner().unwrap().text.contains("Waiting"));
        let mut state = host.state.clone().unwrap();
        state.version = Some("0.13.1".into());
        host.report(state, None);
        assert!(!host.updating && host.update_needed().is_none());
        assert!(host.message.contains("updated to Teleport 0.13.1"));
        // The result stays in the banner until it is put away.
        let banner = host.banner().unwrap();
        assert!(banner.text.contains("updated to Teleport 0.13.1"));
        assert_eq!(banner.end, BannerEnd::Clear);
        host.clear_result();
        // A cancelled dialog says so, in the banner, with Try again.
        host.apply(Event::App {
            version: "0.13.2".into(),
        });
        host.install(&ctx);
        host.done(
            Err(plain(&crate::daemon::install_error("x (-128)").into())),
            true,
        );
        assert!(!host.updating && host.message.starts_with("Cancelled"));
        let banner = host.banner().unwrap();
        assert!(banner.text.starts_with("Cancelled"));
        assert_eq!(banner.button, Some(("Try again", BannerAction::Install)));
        host.clear_result();
        assert!(host.update_needed().is_some());
        assert!(
            host.banner()
                .unwrap()
                .text
                .starts_with("Teleport was updated")
        );
    }

    /// A copy run from a disk image or where it was downloaded is not
    /// installed from: the app says to move it, and shows it in Finder.
    #[test]
    fn a_copy_that_goes_away_is_not_installed() {
        let ctx = egui::Context::default();
        let mut host = MacHost::sample();
        host.app.executable = "/Volumes/Teleport/Teleport.app/Contents/MacOS/teleport".into();
        host.jobs = Default::default();
        host.install(&ctx);
        assert!(!host.pending);
        assert!(
            host.message
                .starts_with("Move Teleport to Applications first")
        );
        let banner = host.banner().unwrap();
        assert_eq!(
            banner.button,
            Some((
                "Show in Finder",
                BannerAction::Reveal("/Volumes/Teleport/Teleport.app".into())
            ))
        );
    }

    #[test]
    fn errors_read_as_plain_words_with_the_details_behind_them() {
        let refused =
            anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
                .context("the teleport daemon is not running");
        let failure = plain(&refused);
        assert!(
            failure
                .text
                .starts_with("The sharing service is not running")
        );
        assert!(
            failure
                .details
                .contains("the teleport daemon is not running")
        );
        let denied = plain(&anyhow::anyhow!("Not authorized. No change was made."));
        assert!(denied.text.starts_with("macOS did not accept the password"));
        let sentence = plain(&anyhow::anyhow!("Sharing is off. Start it first."));
        assert_eq!(sentence.text, "Sharing is off. Start it first.");
        assert!(sentence.details.is_empty());
        let install = plain(
            &crate::daemon::install_error(
                "0:301: execution error: Error: launchctl bootstrap failed: 5: Input/output error (1)",
            )
            .into(),
        );
        assert!(
            !install.text.contains("execution error"),
            "{}",
            install.text
        );
        assert!(install.details.contains("0:301"));
    }

    /// A failed start says why in plain words, with the fix: another port,
    /// repairing the account, System Settings; Try again needs no password.
    #[test]
    fn a_failed_start_says_why_and_offers_the_fix() {
        let ctx = egui::Context::default();
        let mut host = MacHost::sample();
        host.set_account(Some("ej"));
        let mut state = host.state.clone().unwrap();
        state.host_running = false;
        state.host_failed = true;
        state.host_error = Some(HostError {
            problem: Problem::PortInUse { port: Some(4443) },
            detail: "Address already in use (os error 48)".into(),
        });
        host.report(state.clone(), None);
        let (_, line, toggle) = host.status();
        assert_eq!(line, "Sharing could not start");
        assert_eq!(toggle, Some(Toggle::TryAgain));
        let notice = host.notice().unwrap();
        assert!(notice.text.contains("port 4443 is used by another program"));
        assert_eq!(
            notice.actions,
            [(
                "Use port 4444".to_owned(),
                NoticeAction::Setting("listen".into(), "127.0.0.1:4444".into())
            )]
        );
        assert!(notice.details.contains("os error 48"));
        host.service(Toggle::TryAgain, &ctx);
        assert_eq!(host.message, "Starting sharing again…");
        // Keeps the address, changes the port.
        assert_eq!(
            next_port(&serde_json::json!("0.0.0.0:5000"), 5000).as_deref(),
            Some("0.0.0.0:5001")
        );
        for (problem, first) in [
            (Problem::AccountDamaged, Some("Repair account")),
            (Problem::ScreenRecording, Some("Open Privacy & Security")),
            (Problem::AccountBusy, None),
            (Problem::CrashLoop, None),
            (Problem::Other, None),
        ] {
            state.host_error = Some(HostError {
                problem,
                detail: "why".into(),
            });
            host.report(state.clone(), None);
            let notice = host.notice().unwrap();
            assert_eq!(
                notice.actions.first().map(|(label, _)| label.as_str()),
                first
            );
            assert!(!notice.text.is_empty() && notice.details == "why");
        }
        // Repairing needs a second click.
        host.notice_action(NoticeAction::RepairAccount, &ctx);
        assert_eq!(host.confirm, Some("repair"));
    }

    #[test]
    fn repairing_sets_the_damaged_account_aside() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("access.json"), b"not json").unwrap();
        std::fs::write(root.path().join("access.json.damaged"), b"older").unwrap();
        let message = repair_account(root.path()).unwrap();
        assert!(message.contains("access.json.damaged-2"), "{message}");
        assert!(!root.path().join("access.json").exists());
        assert_eq!(
            std::fs::read(root.path().join("access.json.damaged-2")).unwrap(),
            b"not json"
        );
        // Without an account the host waits for a new one.
        assert!(crate::daemon::default_identity().is_ok());
        assert!(matches!(
            portable_identity::stored_account(root.path()),
            Ok(None)
        ));
    }

    /// While macOS blocks screen recording the status does not say
    /// sharing is on, and the buttons open System Settings and restart it.
    #[test]
    fn blocked_permissions_are_shown_with_the_setting_that_fixes_them() {
        let mut host = MacHost::sample();
        host.set_account(Some("ej"));
        let mut state = host.state.clone().unwrap();
        state.permissions = Some(Permissions {
            screen_recording: false,
            control: true,
        });
        host.report(state.clone(), None);
        let (dot, line, _) = host.status();
        assert_eq!(dot, AMBER);
        assert!(!line.starts_with("Sharing is on ·"), "{line}");
        let notice = host.notice().unwrap();
        assert_eq!(
            notice.actions,
            [
                (
                    "Allow screen recording".to_owned(),
                    NoticeAction::Open(SCREEN_RECORDING_PANE)
                ),
                ("Restart sharing".to_owned(), NoticeAction::Restart),
            ]
        );
        // Control matters only when keyboard and mouse control is on.
        state.permissions = Some(Permissions {
            screen_recording: true,
            control: false,
        });
        host.report(state.clone(), None);
        assert!(host.notice().is_none());
        assert!(host.status().1.starts_with("Sharing is on ·"));
        state.settings[1].value = true.into();
        host.report(state, None);
        assert_eq!(
            host.notice().unwrap().actions[0],
            (
                "Allow control".to_owned(),
                NoticeAction::Open(ACCESSIBILITY_PANE)
            )
        );
    }

    /// Another user's desktop is the one shared: the status says whose,
    /// and this user's setup prompts stay away.
    #[test]
    fn another_users_sharing_is_named_and_their_prompts_hidden() {
        let mut host = MacHost::sample();
        let mut state = host.state.clone().unwrap();
        state.user = Some("alex".into());
        state.host_running = true;
        state.needs_setup = false;
        host.report(state.clone(), None);
        assert_eq!(host.other_user(), Some("alex"));
        assert!(host.status().1.starts_with("Sharing alex's desktop"));
        assert!(!host.reminder() && host.banner().is_none() && host.notice().is_none());
        // Even with a service older than this app.
        state.version = Some("0.1.0".into());
        host.report(state, None);
        assert!(host.banner().is_none());
    }

    /// An upgrade that removed the service (Homebrew's `uninstall
    /// launchctl:`) and could not put it back, or removed this user's
    /// agent: sharing was set up, so the home screen offers the fix.
    #[test]
    fn a_removed_service_is_offered_back() {
        let mut host = MacHost::sample();
        host.set_account(Some("ej"));
        assert!(host.banner().is_none());
        host.apply(Event::Daemon {
            installed: false,
            state: None,
            jobs: Default::default(),
            agent: None,
        });
        let banner = host.banner().unwrap();
        assert!(banner.text.starts_with("Sharing is off"));
        assert_eq!(banner.button, Some(("Reinstall", BannerAction::Install)));
        assert!(host.status().1.contains("not installed"));
        assert_eq!(host.notice().unwrap().actions[0].1, NoticeAction::Install);
        // The daemon runs, but this session's agent job is gone.
        let mut host = MacHost::sample();
        host.set_account(Some("ej"));
        let mut state = host.state.clone().unwrap();
        state.user = None;
        state.host_running = false;
        host.report(state.clone(), Some((true, true)));
        assert!(host.banner().is_none(), "loaded and running: it connects");
        assert!(host.status().1.starts_with("Starting sharing"));
        host.report(state.clone(), Some((false, false)));
        assert!(host.banner().unwrap().text.starts_with("Sharing is off"));
        assert!(host.status().1.contains("helper is not running"));
        // Without an account it was never set up: the setup reminder.
        let mut host = MacHost::sample();
        host.apply(Event::Daemon {
            installed: false,
            state: None,
            jobs: Default::default(),
            agent: None,
        });
        assert!(host.banner().is_none());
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
            install: false,
            go_to: None,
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
            agent: None,
        });
        assert_eq!(
            host.status().1,
            "Sharing is off: the sharing service is not installed"
        );
        let mut state = MacHost::sample().state.unwrap();
        state.host_failed = true;
        state.needs_setup = false;
        host.apply(Event::Daemon {
            installed: true,
            state: Some(state),
            jobs: crate::daemon::LaunchdJobs::for_executable(APP),
            agent: None,
        });
        assert_eq!(host.status().2, Some(Toggle::TryAgain));
        // A damaged account file: plain words and Repair, details behind.
        host.apply(Event::Account {
            account: Err("invalid access database /x/access.json: expected value".into()),
            fingerprint: None,
            metrics: None,
        });
        let notice = host.notice().unwrap();
        assert!(notice.text.contains("damaged") && notice.details.contains("expected value"));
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
                Some(Toggle::Start)
            )
        );
        host.installed = false;
        assert_eq!(host.status().2, None);
        assert!(!host.reminder());
        let mut host = MacHost::sample();
        host.dismiss();
        assert!(!host.reminder());
        // Installed, the daemon not answering: said as it is.
        let mut host = MacHost::sample();
        host.state = None;
        assert_eq!(
            host.status().1,
            "The sharing service is installed but not running"
        );
    }

    /// A confirmation waits for the user, however long: it ends with the
    /// second click, another button, or leaving the section.
    #[test]
    fn a_confirmation_waits_for_the_user_not_a_timer() {
        let ctx = egui::Context::default();
        let mut host = MacHost::sample();
        host.service(Toggle::Stop, &ctx);
        assert_eq!(host.confirm, Some("stop"));
        host.setting("fps".into(), None, &ctx);
        assert_eq!(host.confirm, None, "another button");
        host.service(Toggle::Stop, &ctx);
        host.clear_secrets();
        assert_eq!(host.confirm, None, "left the section");
        host.service(Toggle::Stop, &ctx);
        host.service(Toggle::Stop, &ctx);
        assert_eq!(host.confirm, None, "confirmed");
        assert_eq!(host.message(), "Waiting for macOS…");
    }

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
