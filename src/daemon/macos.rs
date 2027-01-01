//! macOS: Authorization Services decide (the system's administrator
//! password dialog), launchd runs the daemon and the agent, and the host is
//! the direct host (`teleport host`), which has no admin socket of its own.
use super::{Action, Key, Kind};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CString, OsString, c_char, c_void},
    path::{Path, PathBuf},
    process::Command,
};

const BASE: &str = "/Library/Application Support/Teleport";
pub const RUNTIME_DIR: &str = "/Library/Application Support/Teleport/run";
pub const STATE_DIR: &str = "/Library/Application Support/Teleport/state";
pub const CONFIG: &str = "/Library/Application Support/Teleport/host.json";
const LOGS: &str = "/Library/Logs/Teleport";
const DAEMON_LABEL: &str = "dev.teleport.daemon";
const AGENT_LABEL: &str = "dev.teleport.agent";
const DAEMON_PLIST: &str = "/Library/LaunchDaemons/dev.teleport.daemon.plist";
const AGENT_PLIST: &str = "/Library/LaunchAgents/dev.teleport.agent.plist";
/// The daemon's own account, and the group whose members' desktop sessions
/// may run the host.
const ACCOUNT: &str = "_teleport";
const GROUP: &str = "teleport";
/// Admin requests carry the caller's authorization, which the daemon asks
/// Authorization Services to extend (the password dialog).
pub const SENDS_TOKEN: bool = true;

/// The direct host's options a local administrator may change.
pub const KEYS: &[Key] = &[
    Key {
        name: "listen",
        flag: "--listen",
        label: "Listen address",
        kind: Kind::Address,
    },
    Key {
        name: "input",
        flag: "--input",
        label: "Allow keyboard and mouse control",
        kind: Kind::Flag,
    },
    Key {
        name: "clipboard",
        flag: "--clipboard",
        label: "Allow clipboard sharing",
        kind: Kind::Flag,
    },
    Key {
        name: "audio",
        flag: "--audio",
        label: "Share system audio",
        kind: Kind::Flag,
    },
    Key {
        name: "fps",
        flag: "--fps",
        label: "Frames per second",
        kind: Kind::Number { min: 1, max: 60 },
    },
    Key {
        name: "bitrate",
        flag: "--bitrate",
        label: "Video bitrate (kbit/s)",
        kind: Kind::Number {
            min: 1000,
            max: 100_000,
        },
    },
    Key {
        name: "privacy_mode",
        flag: "--privacy-mode",
        label: "Privacy mode (black screen while connected)",
        kind: Kind::Choice(&["off", "request", "always"]),
    },
    Key {
        name: "prometheus",
        flag: "--prometheus",
        label: "Prometheus metrics (this computer only)",
        kind: Kind::Metrics,
    },
];

/// The direct host takes no requests while it runs: nothing to pass on.
#[derive(Serialize, Deserialize)]
pub enum Request {}

pub fn host_action(request: &Request, _owner: bool) -> Action {
    match *request {}
}

pub fn clear_password(request: &mut Request) {
    match *request {}
}

pub fn host_call(_identity: &Path, request: &Request) -> Result<serde_json::Value> {
    match *request {}
}

pub fn default_identity() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join("Library/Application Support/Teleport/host"),
    )
}

/// Why the host cannot start yet: `--password-login` needs this Mac's
/// Teleport account, which the user sets in the app (or with
/// `teleport host --identity-dir … --set-password NAME`). An unreadable
/// database is left for the host to report.
pub fn needs_setup(identity: &Path) -> Option<&'static str> {
    matches!(crate::portable_identity::stored_account(identity), Ok(None)).then_some(
        "this Mac has no Teleport account yet. Set one up in Teleport → Settings → This Mac → Account; the host starts once it exists",
    )
}

/// `teleport` arguments that start the host with the daemon's options. It
/// admits the devices of this host's Teleport account (`needs_setup`).
pub fn host_arguments(args: &[String], identity: &Path) -> Vec<OsString> {
    let mut command: Vec<OsString> = vec!["host".into()];
    command.extend(args.iter().map(OsString::from));
    command.extend([
        "--identity-dir".into(),
        identity.into(),
        "--password-login".into(),
    ]);
    command
}

// ------------------------------------------------------------ authorization

#[repr(C)]
struct ExternalForm {
    bytes: [u8; 32],
}
#[repr(C)]
struct Item {
    name: *const c_char,
    value_length: usize,
    value: *mut c_void,
    flags: u32,
}
#[repr(C)]
struct Rights {
    count: u32,
    items: *mut Item,
}
type Authorization = *const c_void;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn AuthorizationCreate(
        rights: *const Rights,
        environment: *const Rights,
        flags: u32,
        authorization: *mut Authorization,
    ) -> i32;
    fn AuthorizationMakeExternalForm(
        authorization: Authorization,
        external: *mut ExternalForm,
    ) -> i32;
    fn AuthorizationCreateFromExternalForm(
        external: *const ExternalForm,
        authorization: *mut Authorization,
    ) -> i32;
    fn AuthorizationCopyRights(
        authorization: Authorization,
        rights: *const Rights,
        environment: *const Rights,
        flags: u32,
        authorized: *mut *mut Rights,
    ) -> i32;
    fn AuthorizationFree(authorization: Authorization, flags: u32) -> i32;
}

const INTERACTION_ALLOWED: u32 = 1 << 0;
const EXTEND_RIGHTS: u32 = 1 << 1;
const DENIED: i32 = -60005;
const CANCELED: i32 = -60006;
const INTERACTION_NOT_ALLOWED: i32 = -60007;

/// This process's authorization in external form, for the daemon to extend.
/// Empty when the system gives none; the daemon then refuses changes. That
/// happens when authd cannot read this program, as in ~/Documents,
/// ~/Downloads or ~/Desktop (privacy protection): run it from elsewhere.
pub fn client_token() -> Vec<u8> {
    // One authorization per process: the rights the daemon obtains with it
    // (after the dialog) stay in it for the rule's timeout, so the
    // launcher's next change does not ask again at once.
    static TOKEN: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    TOKEN.get_or_init(new_token).clone()
}

fn new_token() -> Vec<u8> {
    let mut authorization: Authorization = std::ptr::null();
    let mut external = ExternalForm { bytes: [0; 32] };
    // The reference must outlive the daemon's use of its external form, so
    // it is not freed: it ends with this process, after the reply.
    let created =
        unsafe { AuthorizationCreate(std::ptr::null(), std::ptr::null(), 0, &mut authorization) };
    if created != 0 || authorization.is_null() {
        return Vec::new();
    }
    if unsafe { AuthorizationMakeExternalForm(authorization, &mut external) } != 0 {
        return Vec::new();
    }
    external.bytes.to_vec()
}

/// Ask Authorization Services for `right` on the caller's authorization.
/// It shows the administrator password dialog in the caller's session when
/// one is needed. An action without a rule of its own falls under the
/// system's default rule: an administrator's password, remembered briefly.
fn check(bytes: [u8; 32], right: &str) -> Result<bool> {
    let external = ExternalForm { bytes };
    let mut authorization: Authorization = std::ptr::null();
    let status = unsafe { AuthorizationCreateFromExternalForm(&external, &mut authorization) };
    ensure!(
        status == 0 && !authorization.is_null(),
        "invalid authorization ({status})"
    );
    let name = CString::new(right)?;
    let mut item = Item {
        name: name.as_ptr(),
        value_length: 0,
        value: std::ptr::null_mut(),
        flags: 0,
    };
    let rights = Rights {
        count: 1,
        items: &mut item,
    };
    // `name`, `item` and `rights` live until after the call.
    let status = unsafe {
        AuthorizationCopyRights(
            authorization,
            &rights,
            std::ptr::null(),
            INTERACTION_ALLOWED | EXTEND_RIGHTS,
            std::ptr::null_mut(),
        )
    };
    unsafe { AuthorizationFree(authorization, 0) };
    match status {
        0 => Ok(true),
        DENIED | CANCELED | INTERACTION_NOT_ALLOWED => Ok(false),
        other => bail!("Authorization Services error {other}"),
    }
}

/// Whether the caller behind an admin connection may do `action`.
pub async fn authorize(
    _pid: Option<i32>,
    _uid: u32,
    token: Vec<u8>,
    action: Action,
) -> Result<bool> {
    let Ok(bytes) = <[u8; 32]>::try_from(token) else {
        // Nobody to ask (no authorization came with the request).
        return Ok(false);
    };
    tokio::task::spawn_blocking(move || check(bytes, action.id())).await?
}

// ---------------------------------------------------------------- commands

/// `teleport host-admin` on macOS: the system service's own requests.
#[derive(Args)]
pub struct AdminOptions {
    #[command(subcommand)]
    pub command: AdminCommand,
}
#[derive(Subcommand)]
pub enum AdminCommand {
    /// Start or stop accepting connections, or show the state.
    Service {
        #[arg(value_parser = ["start", "stop", "status"])]
        action: String,
    },
    /// Show host settings, or change one: `config KEY VALUE`,
    /// `config KEY --reset`.
    Config {
        key: Option<String>,
        value: Option<String>,
        /// Return the setting to the system's value.
        #[arg(long, requires = "key", conflicts_with = "value")]
        reset: bool,
    },
}

/// What a user who has not set up sharing yet does next.
pub const SETUP_ADVICE: &str =
    "Set up an account to share this Mac: open Teleport → Settings → This Mac → Account.";

/// The command as this user typed it: `teleport-desktop` when Homebrew
/// linked it so, `teleport` from a Nix profile, the full path when run
/// from inside the app.
pub fn command_name() -> String {
    command_name_from(std::env::args_os().next().as_deref().map(Path::new))
}

fn command_name_from(argv0: Option<&Path>) -> String {
    let Some(path) = argv0 else {
        return "teleport".into();
    };
    // Inside the app bundle the short name is not on PATH.
    if path.to_string_lossy().contains(".app/Contents/MacOS/") {
        return path.display().to_string();
    }
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "teleport".into())
}

/// What to say when the service refused a change from this user: it
/// needs an administrator, and where to get one.
fn not_authorized(command: &str, changes: bool) -> String {
    let again = if changes {
        format!(" or run the same command with sudo (sudo {command} host-admin …)")
    } else {
        String::new()
    };
    format!(
        "Not authorized: this change needs an administrator, and macOS did not accept one. \
         No change was made. Open Teleport → Settings → This Mac and change it there (it asks \
         for an administrator's password),{again}."
    )
}

pub fn admin_command(options: AdminOptions) -> Result<()> {
    let call = match &options.command {
        AdminCommand::Service { action } => super::service_call(action),
        AdminCommand::Config { key, value, reset } => {
            super::config_call(key.as_deref(), value.as_deref(), *reset)?
        }
    };
    let command = command_name();
    let daemon = super::directory().with_context(|| {
        format!(
            "The Teleport sharing service is not installed. Open Teleport → Settings → \
             This Mac, or run: sudo {command} daemon install"
        )
    })?;
    let changes = !matches!(call, super::Call::State);
    let reply = super::call(&daemon, &call).map_err(|error| {
        if error.to_string().starts_with("Not authorized") {
            anyhow::anyhow!("{}", not_authorized(&command, changes))
        } else {
            error
        }
    })?;
    println!("{}", serde_json::to_string_pretty(&reply.state)?);
    if reply.state.as_ref().is_some_and(|state| state.needs_setup) {
        eprintln!("{SETUP_ADVICE}");
    }
    Ok(())
}

/// `teleport daemon install|uninstall`: set the service up with launchd.
#[derive(Subcommand)]
pub enum ServiceCommand {
    /// Install and start the host service: the daemon at boot, and the
    /// agent in the desktop sessions of the `teleport` group. Run with sudo.
    Install {
        /// The user whose desktop may be shared (added to the `teleport`
        /// group). Defaults to the user who ran sudo.
        #[arg(long)]
        user: Option<String>,
        /// Print what would be done and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop the host service and remove its launchd jobs. Settings, the
    /// group and the service account stay.
    Uninstall {
        /// Print what would be done and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

/// Runs the changing steps, or prints them.
struct Steps {
    dry_run: bool,
}
impl Steps {
    fn show(program: &str, arguments: &[&str]) -> String {
        std::iter::once(program)
            .chain(arguments.iter().copied())
            .map(|word| {
                if word.is_empty() || word.contains([' ', '*', '"', '$']) {
                    format!("'{word}'")
                } else {
                    word.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
    fn run(&self, program: &str, arguments: &[&str]) -> Result<()> {
        if self.dry_run {
            println!("{}", Self::show(program, arguments));
            return Ok(());
        }
        let output = Command::new(program)
            .args(arguments)
            .output()
            .with_context(|| format!("run {program}"))?;
        ensure!(
            output.status.success(),
            "{} failed: {}",
            Self::show(program, arguments),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }
    /// A step whose failure means "nothing to do" (a job that is not loaded).
    fn attempt(&self, program: &str, arguments: &[&str]) -> bool {
        if self.dry_run {
            println!(
                "{}    # may fail: nothing to do",
                Self::show(program, arguments)
            );
            return true;
        }
        Command::new(program)
            .args(arguments)
            .output()
            .is_ok_and(|output| output.status.success())
    }
    /// Load `plist` as `label` in `domain` (`system` or `gui/UID`), or
    /// restart the loaded copy (`job_plan`). `unchanged`: the file held
    /// the same job before this install wrote it.
    fn load(&self, domain: &str, label: &str, plist: &str, unchanged: bool) -> Result<()> {
        let target = format!("{domain}/{label}");
        let loaded = succeeds("launchctl", &["print", &target]);
        match job_plan(loaded, unchanged) {
            JobPlan::Restart => self.run("launchctl", &["kickstart", "-k", &target]),
            JobPlan::Load => self.run("launchctl", &["bootstrap", domain, plist]),
            JobPlan::Replace => {
                // launchd lets the old job go when its process has exited;
                // a bootstrap before that fails ("5: Input/output error").
                // So wait for that exit itself, not for a while.
                let pid = output("launchctl", &["print", &target])
                    .ok()
                    .and_then(|text| job_pid(&text));
                self.attempt("launchctl", &["bootout", &target]);
                if let Some(pid) = pid {
                    if self.dry_run {
                        println!("# wait for process {pid} to exit");
                    } else {
                        wait_exit(pid)?;
                    }
                }
                self.run("launchctl", &["bootstrap", domain, plist])
            }
        }
    }
    fn write(&self, path: &str, content: &str) -> Result<()> {
        if self.dry_run {
            println!("write {path}:\n{content}");
            return Ok(());
        }
        std::fs::write(path, content).with_context(|| format!("write {path}"))?;
        self.run("chown", &["root:wheel", path])?;
        self.run("chmod", &["644", path])
    }
}

/// What installing does with one launchd job.
#[derive(Debug, PartialEq, Eq)]
enum JobPlan {
    /// Not loaded: load it.
    Load,
    /// Loaded from the same file: restart its process (a new app at the
    /// same path), without unloading it.
    Restart,
    /// Loaded from a different file: unload it, wait for its process to
    /// exit, load the new one.
    Replace,
}

fn job_plan(loaded: bool, unchanged: bool) -> JobPlan {
    match (loaded, unchanged) {
        (false, _) => JobPlan::Load,
        (true, true) => JobPlan::Restart,
        (true, false) => JobPlan::Replace,
    }
}

/// The running process of a job, from `launchctl print`.
fn job_pid(print: &str) -> Option<i32> {
    print.lines().find_map(|line| {
        let value = line.trim().strip_prefix("pid = ")?;
        value.trim().parse().ok().filter(|pid| *pid > 0)
    })
}

fn kqueue() -> Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::kqueue() };
    ensure!(fd >= 0, "kqueue: {}", std::io::Error::last_os_error());
    // A new descriptor that nothing else owns.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

fn event(ident: usize, filter: i16, flags: u16, fflags: u32) -> libc::kevent {
    // A plain C struct; all zero is a valid value.
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    event.ident = ident;
    event.filter = filter;
    event.flags = flags;
    event.fflags = fflags;
    event
}

/// Block until process `pid` has exited (kqueue `NOTE_EXIT`); at once when
/// there is no such process. No time limit: launchd ends the job it was
/// told to unload (SIGTERM, then SIGKILL after its exit timeout).
fn wait_exit(pid: i32) -> Result<()> {
    use std::os::fd::AsRawFd;
    let queue = kqueue()?;
    let change = event(
        pid as usize,
        libc::EVFILT_PROC,
        libc::EV_ADD | libc::EV_ONESHOT,
        libc::NOTE_EXIT,
    );
    loop {
        let mut happened = event(0, 0, 0, 0);
        // `change` and `happened` outlive the call.
        let count = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &change,
                1,
                &mut happened,
                1,
                std::ptr::null(),
            )
        };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ESRCH) => return Ok(()),
                _ => bail!("wait for process {pid}: {error}"),
            }
        }
        if happened.flags & libc::EV_ERROR != 0 && happened.data != 0 {
            ensure!(
                happened.data == libc::ESRCH as isize,
                "wait for process {pid}: {}",
                std::io::Error::from_raw_os_error(happened.data as i32)
            );
        }
        return Ok(());
    }
}

/// After a failed start: when another process (a host started by hand,
/// such as `teleport host --set-password`) holds the identity's account
/// database, the end of its hold, so the host can start then.
pub fn released(
    identity: &Path,
    _missing: Option<super::Missing>,
    _arguments: &[String],
    _environment: &[(String, String)],
) -> Option<tokio::task::JoinHandle<()>> {
    if !crate::portable_identity::database_busy(identity) {
        return None;
    }
    let identity = identity.to_owned();
    Some(tokio::task::spawn_blocking(move || {
        if let Err(error) = crate::portable_identity::wait_database_free(&identity) {
            tracing::warn!("cannot wait for the account database: {error:#}");
        }
    }))
}

/// The desktop session's environment: on macOS the agent's own, which
/// launchd gives it with the session, and never changes.
pub struct SessionEnvironment;
impl SessionEnvironment {
    pub async fn new() -> Self {
        Self
    }
    /// Nothing over the agent's own.
    pub async fn current(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Never returns.
    pub async fn changed(&mut self, _since: &[(String, String)]) {
        std::future::pending().await
    }
}

/// The agent's wake-up for `needs_setup`: the identity directory changed.
pub struct SetupWatch(Option<crate::path_watch::PathWatch>);
impl SetupWatch {
    pub fn new(identity: &Path) -> Self {
        Self(
            crate::path_watch::PathWatch::new(identity)
                .inspect_err(|error| {
                    tracing::warn!("cannot watch {}: {error:#}", identity.display())
                })
                .ok(),
        )
    }
    /// Never returns when nothing can be watched.
    pub async fn changed(&mut self) {
        if let Some(watch) = &mut self.0 {
            match watch.changed().await {
                Ok(()) => return,
                Err(error) => {
                    tracing::warn!("stopped watching for setup: {error:#}");
                    self.0 = None;
                }
            }
        }
        std::future::pending().await
    }
}

/// A read-only question to the system; runs in a dry run too.
fn succeeds(program: &str, arguments: &[&str]) -> bool {
    Command::new(program)
        .args(arguments)
        .output()
        .is_ok_and(|output| output.status.success())
}

fn output(program: &str, arguments: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .with_context(|| format!("run {program}"))?;
    ensure!(output.status.success(), "{program} failed");
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// An ID free among both users and groups, in the range of local role
/// accounts.
fn free_id() -> Result<u32> {
    let used = |listing: String| -> Vec<u32> {
        listing
            .lines()
            .filter_map(|line| line.split_whitespace().last()?.parse().ok())
            .collect()
    };
    let users = used(output("dscl", &[".", "-list", "/Users", "UniqueID"])?);
    let groups = used(output(
        "dscl",
        &[".", "-list", "/Groups", "PrimaryGroupID"],
    )?);
    (300..500)
        .find(|id| !users.contains(id) && !groups.contains(id))
        .context("no free user ID between 300 and 499")
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn daemon_plist(executable: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{DAEMON_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{executable}</string><string>daemon</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict>
</plist>
"#,
        executable = xml(executable)
    )
}

fn agent_plist(executable: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{AGENT_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{executable}</string><string>agent</string><string>--user-log</string></array>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
</dict>
</plist>
"#,
        executable = xml(executable)
    )
}

const DEFAULT_CONFIG: &str = r#"{
  "groups": ["teleport"],
  "settings": {
    "listen": "127.0.0.1:4443"
  }
}
"#;

pub fn service_command(command: ServiceCommand) -> Result<()> {
    match command {
        ServiceCommand::Install { user, dry_run } => install(user, dry_run),
        ServiceCommand::Uninstall { dry_run } => uninstall(dry_run),
    }
}

fn require_root(dry_run: bool) -> Result<()> {
    ensure!(
        dry_run || unsafe { libc::geteuid() } == 0,
        "this changes the system: run it with sudo (or --dry-run to see the steps)"
    );
    Ok(())
}

/// Where a program may be installed from: somewhere that is still there
/// after a restart. Not a disk image (`/Volumes/…`), not a copy macOS runs
/// from a random folder (App Translocation: a downloaded app opened where
/// it lies), not a temporary folder, not a home folder (the daemon's own
/// account cannot read it). `None`: fine; otherwise what to tell the user.
pub fn unstable_location(executable: &str) -> Option<&'static str> {
    if executable.contains("/AppTranslocation/") {
        Some(
            "macOS runs this copy of Teleport from a temporary place, because it was opened where it was downloaded.",
        )
    } else if executable.starts_with("/Volumes/") {
        Some("This copy of Teleport runs from a disk image or another disk, which goes away.")
    } else if [
        "/private/var/folders/",
        "/var/folders/",
        "/tmp/",
        "/private/tmp/",
    ]
    .iter()
    .any(|prefix| executable.starts_with(prefix))
    {
        Some("This copy of Teleport runs from a temporary folder.")
    } else if executable.starts_with("/Users/") {
        Some(
            "This copy of Teleport is inside a home folder, where the sharing service cannot run it.",
        )
    } else {
        None
    }
}

/// Whether the app may install the service from `executable`: Teleport.app
/// in /Applications (where Homebrew's cask puts it too).
pub fn installable_app(executable: &str) -> bool {
    executable.starts_with("/Applications/")
        && executable.contains(".app/Contents/MacOS/")
        && unstable_location(executable).is_none()
}

/// Installs and uninstalls, one at a time: the Homebrew cask's and the
/// app's may run together (an upgrade in Terminal while the app offers
/// Update). Held until the process exits.
const INSTALL_LOCK: &str = "/Library/Application Support/Teleport/install.lock";

/// Take the install lock, waiting while another installer holds it (its
/// release, at its exit, is the signal). Whether it had to wait.
fn install_lock() -> Result<(std::fs::File, bool)> {
    std::fs::create_dir_all(BASE).with_context(|| format!("create {BASE}"))?;
    lock_file(Path::new(INSTALL_LOCK))
}

/// [`install_lock`] on `path`.
fn lock_file(path: &Path) -> Result<(std::fs::File, bool)> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    // A descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok((file, false));
    }
    println!("Another Teleport installer is running; waiting for it to finish…");
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok((file, true));
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error).context("wait for the other installer");
        }
    }
}

fn install(user: Option<String>, dry_run: bool) -> Result<()> {
    require_root(dry_run)?;
    // Held to the end: another installer waits, then finds this one's work.
    let (_lock, waited) = if dry_run {
        (None, false)
    } else {
        let (lock, waited) = install_lock()?;
        (Some(lock), waited)
    };
    let steps = Steps { dry_run };
    let user = user
        .or_else(|| std::env::var("SUDO_USER").ok())
        .or_else(|| dry_run.then(|| std::env::var("USER").ok()).flatten())
        .filter(|name| name != "root")
        .context("whose desktop may be shared? give --user NAME")?;
    let uid = output("id", &["-u", &user])
        .with_context(|| format!("unknown user {user}"))?
        .trim()
        .to_owned();
    // launchd runs this very file: the daemon as its own unprivileged
    // account, the agent as the desktop's user.
    let executable = std::fs::canonicalize(crate::self_exe()?)?;
    let executable = executable
        .to_str()
        .context("the program's path is not UTF-8")?;
    // The daemon runs as its own account and macOS keeps other accounts and
    // system services out of home folders; a disk image or a translocated
    // copy goes away: the jobs would name a program that is not there.
    if let Some(why) = unstable_location(executable) {
        let message = format!(
            "{why} Move Teleport.app to /Applications, open it from there, and install again ({executable})."
        );
        ensure!(dry_run, "{message}");
        println!("# WARNING: {message}");
    }

    if !succeeds("dseditgroup", &["-o", "read", GROUP]) {
        steps.run(
            "dseditgroup",
            &["-o", "create", "-r", "Teleport host users", GROUP],
        )?;
    }
    steps.run(
        "dseditgroup",
        &["-o", "edit", "-a", &user, "-t", "user", GROUP],
    )?;
    let account = format!("/Users/{ACCOUNT}");
    if !succeeds("dscl", &[".", "-read", &account]) {
        let id = free_id()?.to_string();
        let id = id.as_str();
        let group = format!("/Groups/{ACCOUNT}");
        let (group, account) = (group.as_str(), account.as_str());
        for (record, key, value) in [
            (group, "", ""),
            (group, "PrimaryGroupID", id),
            (group, "RealName", "Teleport host daemon"),
            (group, "Password", "*"),
            (account, "", ""),
            (account, "UniqueID", id),
            (account, "PrimaryGroupID", id),
            (account, "UserShell", "/usr/bin/false"),
            (account, "NFSHomeDirectory", "/var/empty"),
            (account, "RealName", "Teleport host daemon"),
            (account, "Password", "*"),
            (account, "IsHidden", "1"),
        ] {
            if key.is_empty() {
                steps.run("dscl", &[".", "-create", record])?;
            } else {
                steps.run("dscl", &[".", "-create", record, key, value])?;
            }
        }
    }
    let owner = format!("{ACCOUNT}:{ACCOUNT}");
    steps.run("mkdir", &["-p", BASE, RUNTIME_DIR, STATE_DIR, LOGS])?;
    steps.run("chown", &["root:wheel", BASE])?;
    steps.run("chmod", &["755", BASE])?;
    steps.run("chown", &[&owner, RUNTIME_DIR, STATE_DIR, LOGS])?;
    steps.run("chmod", &["755", RUNTIME_DIR, LOGS])?;
    steps.run("chmod", &["700", STATE_DIR])?;
    if !Path::new(CONFIG).exists() {
        steps.write(CONFIG, DEFAULT_CONFIG)?;
    }
    let (daemon_job, agent_job) = (daemon_plist(executable), agent_plist(executable));
    let same = |path: &str, job: &str| std::fs::read_to_string(path).is_ok_and(|old| old == job);
    let (daemon_same, agent_same) = (
        same(DAEMON_PLIST, &daemon_job),
        same(AGENT_PLIST, &agent_job),
    );
    if !daemon_same {
        steps.write(DAEMON_PLIST, &daemon_job)?;
    }
    if !agent_same {
        steps.write(AGENT_PLIST, &agent_job)?;
    }
    let session = format!("gui/{uid}");
    // After waiting for another installer: what it left is current when
    // it wrote these very jobs and they run. Nothing to restart then.
    let current = |domain: &str, label: &str, same: bool| {
        waited
            && same
            && output("launchctl", &["print", &format!("{domain}/{label}")])
                .ok()
                .and_then(|text| job_pid(&text))
                .is_some()
    };
    if current("system", DAEMON_LABEL, daemon_same) {
        println!("The sharing service was just installed by the other installer.");
    } else {
        steps.load("system", DAEMON_LABEL, DAEMON_PLIST, daemon_same)?;
    }
    // Without a desktop session (not logged in) the agent starts at login.
    let agent = (dry_run || succeeds("launchctl", &["print", &session]))
        && (current(&session, AGENT_LABEL, agent_same)
            || steps
                .load(&session, AGENT_LABEL, AGENT_PLIST, agent_same)
                .is_ok());
    if dry_run {
        return Ok(());
    }
    println!("Teleport's host service is installed. {user} may share this Mac's desktop.");
    if !agent {
        println!("The agent starts when {user} next logs in to the desktop.");
    }
    println!("{}", next_steps(&user, &command_name()));
    Ok(())
}

/// After an install: the app first, the same with commands after.
fn next_steps(user: &str, command: &str) -> String {
    format!(
        "Next, as {user}: open Teleport → Settings → This Mac. Create this Mac's Teleport \
         account, choose who may connect (it starts with this Mac only), and allow keyboard \
         and mouse.\n\
         macOS asks once to let Teleport record the screen (System Settings → Privacy & Security).\n\
         Or with commands, as {user}:\n  \
         {command} host --identity-dir \"$HOME/Library/Application Support/Teleport/host\" --set-password NAME\n    \
         (once: this Mac's Teleport account; stop it with Ctrl-C afterwards)\n  \
         sudo {command} host-admin config listen 0.0.0.0:4443    (it starts at 127.0.0.1:4443)\n  \
         {command} host-admin service status"
    )
}

/// The launchd jobs as installed (`None`: not there or unreadable), for
/// the app to compare with itself. Both files are world-readable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchdJobs {
    pub daemon: Option<String>,
    pub agent: Option<String>,
    /// How launchd has the daemon's job, asked when the daemon does not
    /// answer ([`daemon_job`]).
    pub daemon_job: Option<JobStatus>,
}

pub fn launchd_jobs() -> LaunchdJobs {
    LaunchdJobs {
        daemon: std::fs::read_to_string(DAEMON_PLIST).ok(),
        agent: std::fs::read_to_string(AGENT_PLIST).ok(),
        daemon_job: None,
    }
}

impl LaunchdJobs {
    /// The jobs this program would install from `executable`.
    #[cfg(test)]
    pub fn for_executable(executable: &str) -> Self {
        Self {
            daemon: Some(daemon_plist(executable)),
            agent: Some(agent_plist(executable)),
            daemon_job: None,
        }
    }
}

/// The program a job runs: the first of its `ProgramArguments`, as the
/// installer writes them.
pub fn job_program(plist: &str) -> Option<String> {
    let after = &plist[plist.find("<key>ProgramArguments</key>")?..];
    let start = after.find("<string>")? + "<string>".len();
    let end = start + after[start..].find("</string>")?;
    Some(
        after[start..end]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

/// The command that installs the service for `user` with `executable`, run
/// as root (the launcher has macOS ask for an administrator's password).
/// Both go in as arguments: nothing is parsed by a shell.
fn install_script(executable: &str, user: &str) -> Vec<String> {
    [
        "-e",
        "on run argv",
        "-e",
        "do shell script (quoted form of item 1 of argv) & \" daemon install --user \" & (quoted form of item 2 of argv) with prompt \"Teleport wants to install its sharing service.\" with administrator privileges",
        "-e",
        "end run",
        executable,
        user,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Install the service from the app: `teleport daemon install --user ME`
/// as root, after macOS's administrator dialog. Blocks until it is done.
/// Why the app's install did not happen, in plain words.
#[derive(Debug, PartialEq, Eq)]
pub enum InstallError {
    /// This copy is not in /Applications: move it there first.
    MoveToApplications { executable: String },
    /// Cancel in macOS's dialog.
    Cancelled,
    /// The password was not accepted.
    Denied,
    /// This account may not give an administrator's password here.
    NotAdministrator,
    /// The installer itself failed: what it said, and the raw text.
    Failed { summary: String, detail: String },
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MoveToApplications { .. } => formatter.write_str(
                "Move Teleport to Applications first: this copy runs from a place that goes away, so the sharing service cannot use it.",
            ),
            Self::Cancelled => formatter.write_str("Cancelled. Nothing was changed."),
            Self::Denied => formatter
                .write_str("macOS did not accept the password. Nothing was changed; try again."),
            Self::NotAdministrator => formatter.write_str(
                "Installing needs an administrator of this Mac. Ask one to enter their name and password in the dialog.",
            ),
            Self::Failed { summary, .. } => write!(formatter, "The install failed: {summary}"),
        }
    }
}
impl std::error::Error for InstallError {}

/// osascript's error as plain words: its code (`(-128)` at the end) says
/// whether the dialog was cancelled or refused; otherwise the installer's
/// own message, without osascript's `0:123: execution error:` around it.
pub fn install_error(stderr: &str) -> InstallError {
    let text = stderr.trim();
    let code = text
        .rsplit_once('(')
        .and_then(|(_, code)| code.strip_suffix(')'))
        .and_then(|code| code.parse::<i32>().ok());
    match code {
        Some(-128) | Some(CANCELED) => InstallError::Cancelled,
        Some(DENIED) => InstallError::Denied,
        Some(INTERACTION_NOT_ALLOWED) => InstallError::NotAdministrator,
        _ => {
            let mut summary = text;
            if let Some((_, rest)) = summary.split_once("execution error:") {
                summary = rest.trim();
            }
            if let Some((message, code)) = summary.rsplit_once(" (")
                && code
                    .strip_suffix(')')
                    .is_some_and(|c| c.parse::<i32>().is_ok())
            {
                summary = message.trim();
            }
            // The installer's last line says why ("Error: …").
            let summary = summary
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("no reason given")
                .trim_start_matches("Error: ")
                .to_owned();
            InstallError::Failed {
                summary,
                detail: text.to_owned(),
            }
        }
    }
}

/// Install the service from the app: `teleport daemon install --user ME`
/// as root, after macOS's administrator dialog. Blocks until it is done.
/// Errors are [`InstallError`]s.
pub fn install_from_app() -> Result<String> {
    let executable = std::fs::canonicalize(crate::self_exe()?)?;
    let executable = executable
        .to_str()
        .context("the program's path is not UTF-8")?
        .to_owned();
    if !installable_app(&executable) {
        return Err(InstallError::MoveToApplications { executable }.into());
    }
    let user = super::username(unsafe { libc::getuid() }).context("who is this?")?;
    let output = Command::new("/usr/bin/osascript")
        .args(install_script(&executable, &user))
        .output()
        .context("run osascript")?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    Err(install_error(&String::from_utf8_lossy(&output.stderr)).into())
}

/// Whether this user's agent job is loaded in their desktop session, and
/// running (`None`: launchd cannot be asked). The launcher runs in that
/// session, so no agent there means it was removed (an upgrade's
/// `uninstall launchctl:`) or stopped.
pub fn agent_job() -> Option<(bool, bool)> {
    let uid = unsafe { libc::getuid() };
    let target = format!("gui/{uid}/{AGENT_LABEL}");
    let output = Command::new("launchctl")
        .args(["print", &target])
        .output()
        .ok()?;
    if !output.status.success() {
        return Some((false, false));
    }
    let running = job_pid(&String::from_utf8_lossy(&output.stdout)).is_some();
    Some((true, running))
}

fn uninstall(dry_run: bool) -> Result<()> {
    require_root(dry_run)?;
    let _lock = if dry_run {
        None
    } else {
        Some(install_lock()?.0)
    };
    let steps = Steps { dry_run };
    // Every logged-in desktop's agent, then the daemon.
    for uid in output("ps", &["-axo", "uid=,comm="])
        .unwrap_or_default()
        .lines()
        .filter(|line| line.trim_end().ends_with("/loginwindow"))
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
    {
        steps.attempt(
            "launchctl",
            &["bootout", &format!("gui/{uid}/{AGENT_LABEL}")],
        );
    }
    steps.attempt("launchctl", &["bootout", &format!("system/{DAEMON_LABEL}")]);
    steps.run("rm", &["-f", DAEMON_PLIST, AGENT_PLIST])?;
    if !dry_run {
        println!(
            "Teleport's host service is removed. Kept: {BASE} (settings), the {GROUP} group and the {ACCOUNT} account."
        );
    }
    Ok(())
}

/// A log this large at start is moved to `NAME.1` (replacing the one
/// before), so logs do not grow without end.
const LOG_LIMIT: u64 = 10 * 1024 * 1024;

/// Open `directory/name` for appending, making the directory when it is
/// missing (it may have been deleted since the install), and moving a
/// log past [`LOG_LIMIT`] aside first.
fn open_log(directory: &Path, name: &str) -> Result<std::fs::File> {
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let path = directory.join(name);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let _ = std::fs::rename(&path, directory.join(format!("{name}.1")));
    }
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // Not through a link: root opens the daemon's log in a folder the
    // service account owns.
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "{} is not a plain file",
        path.display()
    );
    Ok(file)
}

/// Standard output and error append to `file` from now on (the host the
/// agent starts inherits them). `file` itself may close; the copies stay.
fn redirect(file: &std::fs::File) -> Result<()> {
    use std::os::fd::AsRawFd;
    for descriptor in [1, 2] {
        ensure!(
            unsafe { libc::dup2(file.as_raw_fd(), descriptor) } >= 0,
            "redirect the log"
        );
    }
    Ok(())
}

/// The agent logs to the user's ~/Library/Logs/Teleport/agent.log, which
/// it makes when missing. Its launchd job names no log file, so a missing
/// folder cannot stop launchd from starting it; without a log it still
/// runs (and says why on its old standard error).
pub fn user_log() {
    let log = std::env::var_os("HOME")
        .context("HOME is not set")
        .and_then(|home| {
            open_log(
                &PathBuf::from(home).join("Library/Logs/Teleport"),
                "agent.log",
            )
        })
        .and_then(|file| redirect(&file));
    if let Err(error) = log {
        tracing::warn!("cannot log to ~/Library/Logs/Teleport: {error:#}");
    }
}

/// The service account's user and group IDs.
fn account_ids() -> Option<(libc::uid_t, libc::gid_t)> {
    let name = CString::new(ACCOUNT).ok()?;
    let mut buffer = vec![0u8; 16384];
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result = std::ptr::null_mut();
    // getpwnam_r fills `entry` with pointers into `buffer`, both alive here.
    let status = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    (status == 0 && !result.is_null()).then_some((entry.pw_uid, entry.pw_gid))
}

/// Make `path` a directory owned by `owner` with `mode`, whether it was
/// there or not.
fn own_directory(path: &Path, owner: (libc::uid_t, libc::gid_t), mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))?;
    std::os::unix::fs::chown(path, Some(owner.0), Some(owner.1))
        .with_context(|| format!("give {} to {ACCOUNT}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Before the daemon serves: its folders and its log, whatever is left of
/// them. launchd starts it as root (its job names no user and no log
/// file, so nothing missing can stop the start): it makes the runtime,
/// state and log folders with their owners and modes, opens
/// /Library/Logs/Teleport/daemon.log, then becomes the `_teleport`
/// account for good. A daemon started as `_teleport` (the jobs of 0.13.0
/// and earlier) makes what it can and logs where it can.
pub fn prepare_daemon(runtime: &Path, state: &Path) -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        match open_log(Path::new(LOGS), "daemon.log") {
            Ok(file) => redirect(&file)?,
            Err(error) => tracing::warn!("cannot log to {LOGS}: {error:#}"),
        }
        return Ok(());
    }
    let owner = account_ids().with_context(|| {
        format!("the service account {ACCOUNT} is missing: reinstall the sharing service")
    })?;
    own_directory(runtime, owner, 0o755)?;
    own_directory(state, owner, 0o700)?;
    own_directory(Path::new(LOGS), owner, 0o755)?;
    let log = open_log(Path::new(LOGS), "daemon.log")?;
    // The open file itself (no path to swap meanwhile).
    std::os::unix::fs::fchown(&log, Some(owner.0), Some(owner.1))?;
    redirect(&log)?;
    drop_privileges(owner)
}

/// Become `owner` for good: its groups, group and user.
fn drop_privileges((uid, gid): (libc::uid_t, libc::gid_t)) -> Result<()> {
    let name = CString::new(ACCOUNT)?;
    // macOS changes the credentials of the whole process.
    ensure!(
        unsafe { libc::initgroups(name.as_ptr(), gid as libc::c_int) } == 0,
        "set {ACCOUNT}'s groups: {}",
        std::io::Error::last_os_error()
    );
    ensure!(
        unsafe { libc::setgid(gid) } == 0,
        "become group {ACCOUNT}: {}",
        std::io::Error::last_os_error()
    );
    ensure!(
        unsafe { libc::setuid(uid) } == 0,
        "become {ACCOUNT}: {}",
        std::io::Error::last_os_error()
    );
    ensure!(
        unsafe { libc::setuid(0) } != 0 && unsafe { libc::geteuid() } == uid,
        "could not give up root"
    );
    tracing::info!("running as {ACCOUNT}");
    Ok(())
}

/// What `launchctl print` says about a job: its state, how often it was
/// started, how its last run ended, and where launchd sends its output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobStatus {
    /// `running`, `spawn scheduled`, `not running`, …
    pub state: String,
    pub pid: Option<i32>,
    pub runs: Option<u64>,
    /// `last exit code = 78: EX_CONFIG`: 78.
    pub last_exit: Option<i32>,
    /// `stdout path` and `stderr path`.
    pub output: Vec<String>,
    /// A folder the job's output goes to is not there: launchd cannot
    /// start it (it exits 78, EX_CONFIG, before the program runs).
    pub missing_folder: bool,
}

/// [`JobStatus`] from `launchctl print` output.
pub fn job_status(print: &str) -> JobStatus {
    let mut status = JobStatus {
        pid: job_pid(print),
        ..JobStatus::default()
    };
    // Only the job's own lines (one tab in), not its nested sections.
    for line in print
        .lines()
        .filter(|line| line.starts_with('\t') && !line.starts_with("\t\t"))
    {
        let Some((key, value)) = line.trim().split_once(" = ") else {
            continue;
        };
        match key {
            "state" => status.state = value.to_owned(),
            "runs" => status.runs = value.parse().ok(),
            "last exit code" => {
                status.last_exit = value
                    .split(':')
                    .next()
                    .and_then(|code| code.trim().parse().ok());
            }
            "stdout path" | "stderr path" => status.output.push(value.to_owned()),
            _ => {}
        }
    }
    status
}

/// The state of a job launchd does not have loaded.
pub const NOT_LOADED: &str = "not loaded";

/// How the daemon's job is, when it does not answer (state
/// [`NOT_LOADED`] when launchd has no such job). Any user may ask.
pub fn daemon_job() -> JobStatus {
    let Ok(print) = output("launchctl", &["print", &format!("system/{DAEMON_LABEL}")]) else {
        return JobStatus {
            state: NOT_LOADED.into(),
            ..JobStatus::default()
        };
    };
    let mut status = job_status(&print);
    status.missing_folder = status.last_exit == Some(EX_CONFIG)
        || status.output.iter().any(|path| {
            Path::new(path)
                .parent()
                .is_some_and(|folder| !folder.exists())
        });
    status
}

/// sysexits' EX_CONFIG: what launchd reports when it cannot set a job up
/// (such as opening its log file in a missing folder).
pub const EX_CONFIG: i32 = 78;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_gets_the_settings_and_the_account_gate() {
        let arguments = host_arguments(
            &["--listen".into(), "0.0.0.0:4443".into(), "--input".into()],
            Path::new("/Users/a/Library/Application Support/Teleport/host"),
        );
        assert_eq!(
            arguments,
            [
                "host",
                "--listen",
                "0.0.0.0:4443",
                "--input",
                "--identity-dir",
                "/Users/a/Library/Application Support/Teleport/host",
                "--password-login"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn launchd_jobs_name_the_program_and_escape_it() {
        let daemon = daemon_plist("/Applications/A & B/teleport");
        assert!(
            daemon.contains(
                "<string>/Applications/A &amp; B/teleport</string><string>daemon</string>"
            )
        );
        // launchd starts it as root and it becomes _teleport itself; no log
        // file for launchd to open (a missing folder would stop the start).
        assert!(!daemon.contains("UserName") && !daemon.contains("StandardOutPath"));
        assert!(!daemon.contains("StandardErrorPath"));
        let agent = agent_plist("/Applications/Teleport.app/Contents/MacOS/teleport");
        assert!(agent.contains("<string>agent</string><string>--user-log</string>"));
        assert!(agent.contains("<key>LimitLoadToSessionType</key><string>Aqua</string>"));
        assert!(!agent.contains("StandardOutPath") && !agent.contains("StandardErrorPath"));
    }

    #[test]
    fn the_app_installs_with_arguments_not_a_shell_line() {
        let script = install_script("/Applications/Tele'port.app/Contents/MacOS/teleport", "e j");
        // The paths stay separate arguments; the script quotes them itself.
        assert_eq!(
            script[6],
            "/Applications/Tele'port.app/Contents/MacOS/teleport"
        );
        assert_eq!(script[7], "e j");
        assert!(script[3].contains("quoted form of item 1 of argv"));
        assert!(script[3].contains("quoted form of item 2 of argv"));
        assert!(script[3].ends_with("with administrator privileges"));
    }

    /// The daemon that launchd could not start: spawn scheduled again and
    /// again, last exit EX_CONFIG (its log folder was gone).
    #[test]
    fn a_job_launchd_cannot_start_is_recognised() {
        let print = "system/dev.teleport.daemon = {\n\tactive count = 0\n\tpath = /Library/LaunchDaemons/dev.teleport.daemon.plist\n\ttype = LaunchDaemon\n\tstate = spawn scheduled\n\n\tprogram = /Applications/Teleport.app/Contents/MacOS/teleport\n\tstdout path = /Library/Logs/Teleport/daemon.log\n\tstderr path = /Library/Logs/Teleport/daemon.log\n\tenvironment = {\n\t\tstate = nested\n\t}\n\truns = 719\n\tlast exit code = 78: EX_CONFIG\n\tspawn type = daemon (3)\n}\n";
        let status = job_status(print);
        assert_eq!(status.state, "spawn scheduled");
        assert_eq!(status.runs, Some(719));
        assert_eq!(status.last_exit, Some(EX_CONFIG));
        assert_eq!(status.pid, None);
        assert_eq!(status.output.len(), 2);
        let running = job_status(
            "x = {\n\tstate = running\n\tpid = 86115\n\tlast exit code = (never exited)\n}",
        );
        assert_eq!((running.pid, running.last_exit), (Some(86115), None));
    }

    /// Logs are opened whether or not their folder is still there.
    #[test]
    fn a_missing_log_folder_is_made_again() {
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Logs/Teleport");
        let mut log = open_log(&folder, "agent.log").unwrap();
        log.write_all(b"one\n").unwrap();
        std::fs::remove_dir_all(root.path().join("Logs")).unwrap();
        let mut log = open_log(&folder, "agent.log").unwrap();
        log.write_all(b"two\n").unwrap();
        assert_eq!(std::fs::read(folder.join("agent.log")).unwrap(), b"two\n");
        // A log past the limit is moved aside at the next start.
        std::fs::File::options()
            .write(true)
            .open(folder.join("agent.log"))
            .unwrap()
            .set_len(LOG_LIMIT + 1)
            .unwrap();
        open_log(&folder, "agent.log").unwrap();
        assert!(folder.join("agent.log.1").exists());
        assert_eq!(
            std::fs::metadata(folder.join("agent.log")).unwrap().len(),
            0
        );
        // Never through a link, nor into a file linked elsewhere.
        let elsewhere = root.path().join("elsewhere");
        std::fs::write(&elsewhere, b"keep").unwrap();
        std::os::unix::fs::symlink(&elsewhere, folder.join("link.log")).unwrap();
        assert!(open_log(&folder, "link.log").is_err());
        std::fs::hard_link(&elsewhere, folder.join("hard.log")).unwrap();
        assert!(open_log(&folder, "hard.log").is_err());
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"keep");
    }

    /// Hints name the command the user has: Homebrew links it as
    /// teleport-desktop.
    #[test]
    fn hints_name_the_command_as_typed() {
        let name = |path: &str| command_name_from(Some(Path::new(path)));
        assert_eq!(name("teleport-desktop"), "teleport-desktop");
        assert_eq!(
            name("/opt/homebrew/bin/teleport-desktop"),
            "teleport-desktop"
        );
        assert_eq!(name("/run/current-system/sw/bin/teleport"), "teleport");
        assert_eq!(
            name("/Applications/Teleport.app/Contents/MacOS/teleport"),
            "/Applications/Teleport.app/Contents/MacOS/teleport"
        );
        assert_eq!(command_name_from(None), "teleport");
        let steps = next_steps("ej", "teleport-desktop");
        assert!(steps.starts_with("Next, as ej: open Teleport → Settings → This Mac."));
        assert!(steps.contains("  teleport-desktop host --identity-dir"));
        assert!(steps.contains("sudo teleport-desktop host-admin config listen"));
        assert!(!steps.contains(" teleport host"));
        let denied = not_authorized("teleport-desktop", true);
        assert!(denied.starts_with("Not authorized"), "the app matches this");
        assert!(denied.contains("administrator") && denied.contains("Settings → This Mac"));
        assert!(denied.contains("sudo teleport-desktop host-admin"));
        assert!(!not_authorized("teleport", false).contains("sudo"));
    }

    #[test]
    fn only_a_copy_that_stays_is_installed() {
        let app = "/Applications/Teleport.app/Contents/MacOS/teleport";
        assert!(installable_app(app) && unstable_location(app).is_none());
        for volatile in [
            "/Volumes/Teleport/Teleport.app/Contents/MacOS/teleport",
            "/private/var/folders/xy/T/AppTranslocation/1234/d/Teleport.app/Contents/MacOS/teleport",
            "/Users/ej/Downloads/Teleport.app/Contents/MacOS/teleport",
            "/private/tmp/Teleport.app/Contents/MacOS/teleport",
        ] {
            assert!(unstable_location(volatile).is_some(), "{volatile}");
            assert!(!installable_app(volatile), "{volatile}");
        }
        // The command line may install from elsewhere (a Nix profile); the
        // app only from /Applications.
        let nix = "/nix/store/abc-teleport/bin/teleport";
        assert!(unstable_location(nix).is_none() && !installable_app(nix));
    }

    #[test]
    fn osascript_errors_read_as_plain_words() {
        assert_eq!(
            install_error("0:301: execution error: User canceled. (-128)\n"),
            InstallError::Cancelled
        );
        assert_eq!(
            install_error(
                "0:301: execution error: The administrator user name or password was incorrect. (-60005)"
            ),
            InstallError::Denied
        );
        assert_eq!(install_error("x (-60006)"), InstallError::Cancelled);
        assert_eq!(install_error("x (-60007)"), InstallError::NotAdministrator);
        let failed = install_error(
            "0:301: execution error: Error: this changes the system: run it with sudo (1)",
        );
        let InstallError::Failed { summary, detail } = &failed else {
            panic!("{failed:?}");
        };
        assert_eq!(summary, "this changes the system: run it with sudo");
        assert!(detail.contains("0:301"));
        assert!(!failed.to_string().contains("execution error"));
        assert!(
            InstallError::MoveToApplications {
                executable: "/Volumes/T/Teleport.app/Contents/MacOS/teleport".into()
            }
            .to_string()
            .starts_with("Move Teleport to Applications first")
        );
    }

    /// A second installer waits for the first one's lock to be released,
    /// not for a while: the release is what wakes it.
    #[test]
    fn a_second_installer_waits_for_the_first() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("install.lock");
        let (first, waited) = lock_file(&path).unwrap();
        assert!(!waited);
        let (sender, receiver) = std::sync::mpsc::channel();
        let second = path.clone();
        let waiter = std::thread::spawn(move || {
            let (lock, waited) = lock_file(&second).unwrap();
            sender.send(waited).unwrap();
            drop(lock);
        });
        // Whether or not the second has reached the lock yet, it cannot
        // have it while the first holds it.
        assert!(receiver.try_recv().is_err());
        drop(first);
        // The release let it through (whether it had started waiting yet
        // depends on the scheduler, so `waited` is not checked).
        receiver.recv().unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn launchd_jobs_are_restarted_or_replaced_not_polled() {
        assert_eq!(job_plan(false, true), JobPlan::Load);
        assert_eq!(job_plan(false, false), JobPlan::Load);
        assert_eq!(job_plan(true, true), JobPlan::Restart);
        assert_eq!(job_plan(true, false), JobPlan::Replace);
        let print = "system/dev.teleport.daemon = {\n\tactive count = 1\n\tstate = running\n\tpid = 4242\n\tlast exit code = 0\n}";
        assert_eq!(job_pid(print), Some(4242));
        assert_eq!(job_pid("\tstate = not running\n"), None);
        assert_eq!(job_pid("\tpid = 0\n"), None);
    }

    /// The installer waits for the old job's process to exit: the exit
    /// itself wakes it, and a process that is gone already does not wait.
    #[test]
    fn waiting_for_a_process_ends_with_its_exit() {
        use std::io::Write;
        let mut child = Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mut input = child.stdin.take().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = wait_exit(pid);
            sender.send(()).unwrap();
            result
        });
        // cat is still running: the waiter has not returned.
        input.write_all(b"x").unwrap();
        assert!(receiver.try_recv().is_err());
        drop(input);
        // EOF ends cat; its exit (not a reap) wakes the waiter.
        receiver.recv().unwrap();
        waiter.join().unwrap().unwrap();
        child.wait().unwrap();
        // Reaped: no such process any more.
        wait_exit(pid).unwrap();
        // Exited but not reaped yet (a zombie): no wait either.
        let child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // Waits for the exit and leaves the process to be reaped below.
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(status, 0);
        wait_exit(pid).unwrap();
        let mut child = child;
        child.wait().unwrap();
    }

    #[test]
    fn a_job_names_the_program_it_runs() {
        let jobs = LaunchdJobs::for_executable("/Applications/A & B.app/Contents/MacOS/teleport");
        for plist in [jobs.daemon.unwrap(), jobs.agent.unwrap()] {
            assert_eq!(
                job_program(&plist).as_deref(),
                Some("/Applications/A & B.app/Contents/MacOS/teleport")
            );
        }
        assert_eq!(job_program("<plist></plist>"), None);
    }

    #[test]
    fn a_host_without_an_account_waits_for_setup() {
        let root = tempfile::tempdir().unwrap();
        let identity = root.path().join("host");
        assert!(needs_setup(&identity).is_some());
        crate::portable_identity::save_account(&identity, "studio", "a strong passphrase here")
            .unwrap();
        assert!(needs_setup(&identity).is_none());
        // A database the host cannot read is the host's to report.
        std::fs::write(identity.join("access.json"), b"not json").unwrap();
        assert!(needs_setup(&identity).is_none());
    }

    #[test]
    fn a_request_without_authorization_is_refused() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert!(
            !runtime
                .block_on(authorize(None, 501, Vec::new(), Action::Configure))
                .unwrap()
        );
        // The system gives this process an authorization, unless it cannot
        // read the program: authd is refused in ~/Documents, ~/Downloads
        // and ~/Desktop (privacy protection), where a build tree may live.
        let token = client_token();
        assert!(token.is_empty() || token.len() == 32);
    }
}
