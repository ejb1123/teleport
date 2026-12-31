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

pub fn admin_command(options: AdminOptions) -> Result<()> {
    let call = match &options.command {
        AdminCommand::Service { action } => super::service_call(action),
        AdminCommand::Config { key, value, reset } => {
            super::config_call(key.as_deref(), value.as_deref(), *reset)?
        }
    };
    let daemon = super::directory()
        .context("the Teleport host service is not installed (sudo teleport daemon install)")?;
    let reply = super::call(&daemon, &call)?;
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

/// Wakes when a directory's entries change: `target`, or while it does not
/// exist yet its nearest existing ancestor (kqueue `EVFILT_VNODE`). A
/// file written in place of another (rename), created or removed in it
/// counts. Callers look again after each wake: the watch is armed before
/// that, so no change after the look goes unnoticed.
pub struct PathWatch {
    target: PathBuf,
    queue: std::os::fd::OwnedFd,
    watched: Option<std::os::fd::OwnedFd>,
}

struct RawFd(std::os::fd::RawFd);
impl std::os::fd::AsRawFd for RawFd {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.0
    }
}

impl PathWatch {
    pub fn new(target: &Path) -> Result<Self> {
        let mut watch = Self {
            target: target.to_owned(),
            queue: kqueue()?,
            watched: None,
        };
        watch.arm()?;
        Ok(watch)
    }

    fn arm(&mut self) -> Result<()> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        // Closing the old directory removes its event.
        self.watched = None;
        for path in self.target.ancestors() {
            if path.as_os_str().is_empty() {
                continue;
            }
            let name = CString::new(path.as_os_str().as_bytes())?;
            let fd = unsafe { libc::open(name.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
            if fd < 0 {
                continue;
            }
            // A new descriptor that nothing else owns.
            let directory = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
            let change = event(
                fd as usize,
                libc::EVFILT_VNODE,
                libc::EV_ADD | libc::EV_CLEAR,
                libc::NOTE_WRITE | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE,
            );
            // `change` outlives the call.
            let status = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            ensure!(
                status == 0,
                "watch {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
            self.watched = Some(directory);
            return Ok(());
        }
        bail!("nothing to watch for {}", self.target.display())
    }

    /// Take every waiting event; block for the first when `block`.
    fn drain(&self, block: bool) -> Result<usize> {
        use std::os::fd::AsRawFd;
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut taken = 0;
        loop {
            let mut happened = [event(0, 0, 0, 0); 8];
            let timeout = if block && taken == 0 {
                std::ptr::null()
            } else {
                &zero
            };
            // The buffer and `zero` outlive the call.
            let count = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    happened.as_mut_ptr(),
                    happened.len() as i32,
                    timeout,
                )
            };
            if count < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(error.into());
            }
            if count == 0 {
                return Ok(taken);
            }
            taken += count as usize;
        }
    }

    /// Block until something changed (for threads without a runtime).
    pub fn wait(&mut self) -> Result<()> {
        self.drain(true)?;
        self.arm()
    }

    /// Wait until something changed.
    pub async fn changed(&mut self) -> Result<()> {
        use std::os::fd::AsRawFd;
        let queue = tokio::io::unix::AsyncFd::with_interest(
            RawFd(self.queue.as_raw_fd()),
            tokio::io::Interest::READABLE,
        )?;
        loop {
            let mut ready = queue.readable().await?;
            let taken = self.drain(false)?;
            ready.clear_ready();
            if taken > 0 {
                break;
            }
        }
        drop(queue);
        self.arm()
    }
}

/// After a failed start: when another process (a host started by hand,
/// such as `teleport host --set-password`) holds the identity's account
/// database, the end of its hold, so the host can start then.
pub fn released(identity: &Path) -> Option<tokio::task::JoinHandle<()>> {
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

/// The agent's wake-up for `needs_setup`: the identity directory changed.
pub struct SetupWatch(Option<PathWatch>);
impl SetupWatch {
    pub fn new(identity: &Path) -> Self {
        Self(
            PathWatch::new(identity)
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
  <key>UserName</key><string>{ACCOUNT}</string>
  <key>GroupName</key><string>{ACCOUNT}</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{LOGS}/daemon.log</string>
  <key>StandardErrorPath</key><string>{LOGS}/daemon.log</string>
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

fn install(user: Option<String>, dry_run: bool) -> Result<()> {
    require_root(dry_run)?;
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
    // system services out of home folders: a copy there cannot work.
    if executable.starts_with("/Users/") {
        let message = format!(
            "{executable} is inside a home folder, where the service cannot run it. Install Teleport.app in /Applications and run its teleport (Homebrew: teleport-desktop)."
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
    steps.load("system", DAEMON_LABEL, DAEMON_PLIST, daemon_same)?;
    // Without a desktop session (not logged in) the agent starts at login.
    let agent = (dry_run || succeeds("launchctl", &["print", &session]))
        && steps
            .load(&session, AGENT_LABEL, AGENT_PLIST, agent_same)
            .is_ok();
    if dry_run {
        return Ok(());
    }
    println!("Teleport's host service is installed. {user} may share this Mac's desktop.");
    if !agent {
        println!("The agent starts when {user} next logs in to the desktop.");
    }
    println!(
        "Next, as {user}: open Teleport → Settings → This Mac. Create this Mac's \
         Teleport account and choose who may connect (it starts with this Mac only).\n\
         macOS asks once to let Teleport record the screen (System Settings → Privacy & Security)."
    );
    Ok(())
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
pub fn install_from_app() -> Result<()> {
    let executable = std::fs::canonicalize(crate::self_exe()?)?;
    let executable = executable
        .to_str()
        .context("the program's path is not UTF-8")?
        .to_owned();
    ensure!(
        !executable.starts_with("/Users/"),
        "Teleport runs from {executable}, inside a home folder, where the service cannot run it. Move Teleport.app to /Applications and open it from there."
    );
    let user = super::username(unsafe { libc::getuid() }).context("who is this?")?;
    let output = Command::new("/usr/bin/osascript")
        .args(install_script(&executable, &user))
        .output()
        .context("run osascript")?;
    if output.status.success() {
        return Ok(());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    // -128: the user clicked Cancel.
    ensure!(!error.contains("-128"), "Cancelled. Nothing was installed.");
    bail!("The install failed: {}", error.trim())
}

fn uninstall(dry_run: bool) -> Result<()> {
    require_root(dry_run)?;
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

/// The agent under launchd has nowhere to log: append to the user's
/// ~/Library/Logs/Teleport/agent.log (the host it starts inherits it).
pub fn user_log() -> Result<()> {
    use std::os::fd::AsRawFd;
    let directory = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
        .join("Library/Logs/Teleport");
    std::fs::create_dir_all(&directory)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("agent.log"))?;
    // Standard output and error now both append to the file; `file` itself
    // closes at the end of this function, the duplicates stay.
    for descriptor in [1, 2] {
        ensure!(
            unsafe { libc::dup2(file.as_raw_fd(), descriptor) } >= 0,
            "redirect the log"
        );
    }
    Ok(())
}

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
        assert!(daemon.contains("<key>UserName</key><string>_teleport</string>"));
        let agent = agent_plist("/Applications/Teleport.app/Contents/MacOS/teleport");
        assert!(agent.contains("<string>agent</string><string>--user-log</string>"));
        assert!(agent.contains("<key>LimitLoadToSessionType</key><string>Aqua</string>"));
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

    #[tokio::test]
    async fn a_watch_wakes_when_the_directory_appears_and_changes() {
        let root = tempfile::tempdir().unwrap();
        let identity = root.path().join("Teleport/host");
        let mut watch = PathWatch::new(&identity).unwrap();
        // Not there yet: the nearest ancestor is watched.
        std::fs::create_dir(root.path().join("Teleport")).unwrap();
        watch.changed().await.unwrap();
        std::fs::create_dir(&identity).unwrap();
        watch.changed().await.unwrap();
        // Now the directory itself: a file renamed into it wakes it.
        std::fs::write(root.path().join("access.json.tmp"), b"{}").unwrap();
        std::fs::rename(
            root.path().join("access.json.tmp"),
            identity.join("access.json"),
        )
        .unwrap();
        watch.changed().await.unwrap();
        // The same for a thread without a runtime.
        std::fs::write(identity.join("other"), b"").unwrap();
        tokio::task::spawn_blocking(move || watch.wait())
            .await
            .unwrap()
            .unwrap();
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
