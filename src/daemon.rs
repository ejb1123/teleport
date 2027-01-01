//! `teleportd`: the always-on system service of a Linux or macOS host
//! (docs/design/system-daemon.md, phase 1).
//!
//! It owns what must outlive a desktop session: the admin socket, the
//! decision who may change what (an administrator's password: polkit on
//! Linux, Authorization Services on macOS), the
//! host's configuration, and whether the host accepts connections. The
//! desktop session runs `teleport agent`, which connects here and runs the
//! streaming host as the daemon tells it.
//!
//! Phase 1 limits: the host still runs as the desktop's user and keeps its
//! identity in that user's home, so that user can still reach it directly.
//! The daemon's checks protect it from every other local user, and from
//! changes made by accident.
mod dependency;
#[cfg_attr(target_os = "linux", path = "daemon/linux.rs")]
#[cfg_attr(target_os = "macos", path = "daemon/macos.rs")]
mod platform;
mod problem;
use anyhow::{Context, Result, ensure};
use clap::Args;
pub use dependency::Missing;
#[cfg(target_os = "linux")]
pub use dependency::missing as missing_dependency;
#[cfg(target_os = "macos")]
pub use platform::{
    AdminOptions, InstallError, JobStatus, LaunchdJobs, NOT_LOADED, ServiceCommand, admin_command,
    agent_job, daemon_job, default_identity, install_from_app, installable_app, job_program,
    launchd_jobs, service_command,
};
use platform::{KEYS, Request};
#[cfg(all(test, target_os = "macos"))]
pub use platform::{install_error, job_status};
pub use problem::{DEFAULT_PORT, HostError, Permissions, Problem};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Mutex, mpsc, oneshot},
};
use zeroize::Zeroizing;

pub use platform::RUNTIME_DIR;
const MAX_FRAME: usize = 65536;
/// A password prompt may stay open this long.
const PROMPT: Duration = Duration::from_secs(120);

#[derive(Args)]
pub struct Options {
    /// Where the admin and agent sockets live.
    #[arg(long, default_value = RUNTIME_DIR)]
    pub runtime_dir: PathBuf,
    /// Where local changes are kept.
    #[arg(long, default_value = platform::STATE_DIR)]
    pub state_dir: PathBuf,
    /// The system's host configuration (from the package or NixOS).
    #[arg(long, default_value = platform::CONFIG)]
    pub config: PathBuf,
    /// Serve only the user who runs the daemon, without asking for an
    /// administrator's password (development
    /// and tests). The sockets are private to that user.
    #[arg(long)]
    pub private: bool,
    /// Set the service up with launchd, or remove it.
    #[cfg(target_os = "macos")]
    #[command(subcommand)]
    pub command: Option<ServiceCommand>,
}

#[derive(Args)]
pub struct AgentOptions {
    #[arg(long, default_value = RUNTIME_DIR)]
    pub runtime_dir: PathBuf,
    /// The host's identity directory. Defaults to ~/.local/state/teleport/host
    /// (macOS: ~/Library/Application Support/Teleport/host).
    #[arg(long)]
    pub identity_dir: Option<PathBuf>,
    /// Log to ~/Library/Logs/Teleport/agent.log (the launchd job).
    #[cfg(target_os = "macos")]
    #[arg(long)]
    pub user_log: bool,
}

/// What a caller wants to do, as polkit knows it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Action {
    /// Read state. No secrets.
    Status,
    /// Answer and manage the guests of one's own desktop.
    Sessions,
    /// The same, for somebody else's desktop.
    SessionsOther,
    /// Start or stop accepting connections.
    Service,
    /// Change the host's configuration.
    Configure,
    /// The Teleport account, trusted devices and security keys.
    Accounts,
}
impl Action {
    pub fn id(self) -> &'static str {
        match self {
            Self::Status => "dev.teleport.status",
            Self::Sessions => "dev.teleport.sessions",
            Self::SessionsOther => "dev.teleport.sessions-other",
            Self::Service => "dev.teleport.service",
            Self::Configure => "dev.teleport.configure",
            Self::Accounts => "dev.teleport.accounts",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub enum Call {
    /// A host request, passed to the running host once authorized.
    Host(Request),
    State,
    SetAccepting(bool),
    /// `SetAccepting(false)` for a change of this computer's Teleport
    /// account (macOS): the host tells its sessions why they end, so their
    /// clients ask to sign in again. Daemons from before it close the
    /// connection unanswered; callers then send `SetAccepting(false)`.
    StopForAccount,
    /// Override one setting locally; `None` returns it to the system's value.
    SetConfig {
        key: String,
        value: Option<Value>,
    },
    /// Answer once the state's `generation` differs from this one: the
    /// launcher follows the state without asking again and again.
    WaitChange {
        generation: u64,
    },
    /// The desktop user set up this computer (macOS: saved the account):
    /// the agent looks again at once.
    AccountReady,
    /// Start the host again with the same settings: after a failed start
    /// ("Try again"), or so that it picks up a permission granted in System
    /// Settings. The desktop's own user needs no password for it (they can
    /// end their own host anyway); anybody else needs `Action::Service`.
    /// Daemons from before it close the connection unanswered; callers then
    /// send `SetAccepting(true)`.
    Restart,
}
impl Call {
    /// The authorization a call needs. `owner`: the caller is the user
    /// whose desktop the host shares.
    pub fn action(&self, owner: bool) -> Action {
        match self {
            Self::State | Self::WaitChange { .. } | Self::AccountReady => Action::Status,
            Self::Restart if owner => Action::Status,
            Self::Restart => Action::Service,
            Self::SetAccepting(_) | Self::StopForAccount => Action::Service,
            Self::SetConfig { .. } => Action::Configure,
            Self::Host(request) => platform::host_action(request, owner),
        }
    }
    fn clear_password(&mut self) {
        if let Self::Host(request) = self {
            platform::clear_password(request);
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
pub struct Reply {
    pub error: Option<String>,
    /// The caller was not authorized (cancelled or wrong password).
    #[serde(default)]
    pub denied: bool,
    /// The host's answer to `Call::Host`.
    #[serde(default)]
    pub host: Option<Value>,
    #[serde(default)]
    pub state: Option<State>,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct State {
    /// Whether the host may accept connections.
    pub accepting: bool,
    /// The desktop user whose session runs the host, if one is connected.
    pub user: Option<String>,
    /// Whether that session's host process is running.
    pub host_running: bool,
    /// The host waits for this computer to be set up (macOS: no Teleport
    /// account yet) and is not started until it is.
    #[serde(default)]
    pub needs_setup: bool,
    /// The host exited before it was ready (a failed start). It is started
    /// again when something changes, or on `service start`.
    #[serde(default)]
    pub host_failed: bool,
    /// A failed start because this part of the desktop session was not
    /// there yet (at login); the host starts when it appears.
    #[serde(default)]
    pub host_missing: Option<Missing>,
    /// Why the host last stopped or failed to start, when it said so: for
    /// plain words and the action that fixes it. Cleared by a start that
    /// gets ready.
    #[serde(default)]
    pub host_error: Option<HostError>,
    /// What macOS lets the running host do, as the host sees it (`None`:
    /// not reported, as by Linux hosts and agents before 0.13).
    #[serde(default)]
    pub permissions: Option<Permissions>,
    /// Changes with every change of this state (`Call::WaitChange`).
    #[serde(default)]
    pub generation: u64,
    /// The daemon's Teleport version. Daemons of 0.12 and earlier leave it
    /// out: the app then knows the service is older than itself.
    #[serde(default)]
    pub version: Option<String>,
    /// Whether local changes to settings are allowed at all.
    pub local_overrides: bool,
    pub settings: Vec<Setting>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Setting {
    pub key: String,
    pub label: String,
    /// "address", "text", "number", "flag", "choice" or "metrics" (on/off
    /// or a loopback address: `crate::prometheus::setting`).
    pub kind: String,
    #[serde(default)]
    pub choices: Vec<String>,
    /// The value in effect; null when the host's built-in default applies.
    pub value: Value,
    /// Whether a local change overrides the system's value.
    pub changed: bool,
}

// ---------------------------------------------------------------- settings

#[cfg_attr(target_os = "macos", allow(dead_code))]
enum Kind {
    Address,
    Text,
    Choice(&'static [&'static str]),
    Number {
        min: u64,
        max: u64,
    },
    Flag,
    /// Prometheus metrics: off, on, or a loopback address
    /// (`crate::prometheus::setting`).
    Metrics,
}
struct Key {
    name: &'static str,
    flag: &'static str,
    label: &'static str,
    kind: Kind,
}

fn validate(key: &str, value: &Value) -> Result<()> {
    let key = KEYS
        .iter()
        .find(|k| k.name == key)
        .with_context(|| format!("unknown setting: {key}"))?;
    let text = |value: &Value| -> Result<String> {
        let text = value.as_str().context("expected text")?;
        ensure!(
            text.len() <= 256 && !text.chars().any(char::is_control),
            "invalid text"
        );
        Ok(text.to_owned())
    };
    match &key.kind {
        Kind::Address => {
            text(value)?
                .parse::<std::net::SocketAddr>()
                .context("expected an address such as 0.0.0.0:4443")?;
        }
        Kind::Text => {
            // A value starting with "-" could be read as another option.
            ensure!(!text(value)?.starts_with('-'), "invalid text");
        }
        Kind::Choice(choices) => {
            let text = text(value)?;
            ensure!(
                choices.contains(&text.as_str()),
                "expected one of: {}",
                choices.join(", ")
            );
        }
        Kind::Number { min, max } => {
            let number = value.as_u64().context("expected a whole number")?;
            ensure!(
                (*min..=*max).contains(&number),
                "expected a number from {min} to {max}"
            );
        }
        Kind::Flag => ensure!(value.is_boolean(), "expected true or false"),
        Kind::Metrics => {
            crate::prometheus::setting(value)?;
        }
    }
    Ok(())
}

/// `/etc/teleport/host.json`.
#[derive(Deserialize, Default, Clone)]
#[serde(default, deny_unknown_fields)]
struct SystemConfig {
    /// Users whose desktop session may run the host, by name.
    users: Vec<String>,
    /// The same, by group: members of any of these groups.
    groups: Vec<String>,
    /// Whether settings may be changed locally (with authorization).
    local_overrides: Option<bool>,
    settings: BTreeMap<String, Value>,
    /// Host options without a setting, always passed.
    extra_args: Vec<String>,
}

/// `settings.json` in the state directory.
#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Local {
    accepting: bool,
    overrides: BTreeMap<String, Value>,
}
impl Default for Local {
    fn default() -> Self {
        Self {
            accepting: true,
            overrides: BTreeMap::new(),
        }
    }
}

struct Config {
    system: SystemConfig,
    local: Local,
}
impl Config {
    fn local_overrides(&self) -> bool {
        self.system.local_overrides.unwrap_or(true)
    }
    fn value(&self, key: &str) -> (Value, bool) {
        if self.local_overrides()
            && let Some(value) = self.local.overrides.get(key)
        {
            return (value.clone(), true);
        }
        (
            self.system
                .settings
                .get(key)
                .cloned()
                .unwrap_or(Value::Null),
            false,
        )
    }
    /// The host's command-line options.
    fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for key in KEYS {
            match (&key.kind, self.value(key.name).0) {
                (Kind::Flag, Value::Bool(true)) => args.push(key.flag.into()),
                (Kind::Flag, _) => {}
                (Kind::Metrics, value) => {
                    // One argument: the flag's value is optional.
                    if let Ok(Some(address)) = crate::prometheus::setting(&value) {
                        args.push(format!("{}={address}", key.flag));
                    }
                }
                (_, Value::String(text)) if !text.is_empty() => {
                    args.extend([key.flag.into(), text]);
                }
                (_, Value::Number(number)) => args.extend([key.flag.into(), number.to_string()]),
                _ => {}
            }
        }
        args.extend(self.system.extra_args.iter().cloned());
        args
    }
    fn settings(&self) -> Vec<Setting> {
        KEYS.iter()
            .map(|key| {
                let (value, changed) = self.value(key.name);
                let (kind, choices) = match &key.kind {
                    Kind::Address => ("address", vec![]),
                    Kind::Text => ("text", vec![]),
                    Kind::Number { .. } => ("number", vec![]),
                    Kind::Flag => ("flag", vec![]),
                    Kind::Metrics => ("metrics", vec![]),
                    Kind::Choice(choices) => {
                        ("choice", choices.iter().map(|c| (*c).to_owned()).collect())
                    }
                };
                Setting {
                    key: key.name.into(),
                    label: key.label.into(),
                    kind: kind.into(),
                    choices,
                    value,
                    changed,
                }
            })
            .collect()
    }
}

fn load_system(path: &Path) -> Result<SystemConfig> {
    let config: SystemConfig = match std::fs::read(path) {
        Ok(data) => serde_json::from_slice(&data)
            .with_context(|| format!("invalid host configuration {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SystemConfig::default(),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    for (key, value) in &config.settings {
        validate(key, value).with_context(|| format!("{}: setting {key}", path.display()))?;
    }
    Ok(config)
}

fn load_local(path: &Path) -> Local {
    let mut local: Local = std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default();
    // Never start a host with a value this version would refuse to save.
    local
        .overrides
        .retain(|key, value| validate(key, value).is_ok());
    local
}

fn save_local(path: &Path, local: &Local) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(local)?)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

// ------------------------------------------------------------------ frames

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Zeroizing<Vec<u8>>> {
    let length = reader.read_u32().await? as usize;
    ensure!(length <= MAX_FRAME, "message too large");
    let mut data = Zeroizing::new(vec![0; length]);
    reader.read_exact(&mut data).await?;
    Ok(data)
}
async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, data: &[u8]) -> Result<()> {
    ensure!(data.len() <= MAX_FRAME, "message too large");
    writer.write_u32(data.len() as u32).await?;
    writer.write_all(data).await?;
    writer.flush().await?;
    Ok(())
}

/// Daemon to agent.
#[derive(Serialize, Deserialize)]
enum ToAgent {
    Configure {
        accepting: bool,
        args: Vec<String>,
        /// The host stops for an account change (`Call::StopForAccount`).
        /// Agents from before it ignore the field and stop it plainly.
        #[serde(default)]
        account_changed: bool,
    },
    /// This user's session may not run the host; do not try again.
    Refused {
        reason: String,
    },
    /// Look again whether the host can start (`Call::AccountReady`). Sent
    /// only to agents that report `needs_setup` or `failed`, which know it.
    Recheck,
    Admin {
        id: u64,
        request: Request,
    },
}
/// Agent to daemon.
#[derive(Serialize, Deserialize)]
enum FromAgent {
    Host {
        running: bool,
        /// Not started: this computer is not set up yet.
        #[serde(default)]
        needs_setup: bool,
        /// Exited before it was ready; waits for a change.
        #[serde(default)]
        failed: bool,
        /// What the failed start waits for.
        #[serde(default)]
        missing: Option<Missing>,
        /// Why the host last stopped, when it said so.
        #[serde(default)]
        error: Option<HostError>,
        /// What macOS lets the host do.
        #[serde(default)]
        permissions: Option<Permissions>,
    },
    Admin {
        id: u64,
        response: Option<Value>,
        error: Option<String>,
    },
}

// ------------------------------------------------------------------ daemon

struct AgentLink {
    uid: u32,
    user: String,
    /// Distinguishes this connection from the one that replaces it.
    generation: u64,
    sender: mpsc::Sender<Zeroizing<Vec<u8>>>,
    running: bool,
    needs_setup: bool,
    failed: bool,
    missing: Option<Missing>,
    error: Option<HostError>,
    permissions: Option<Permissions>,
    waiting: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
}

/// `Call::WaitChange` connections held open at once, per user and in all:
/// each holds a socket and a task, and a local user must not be able to
/// use up the daemon's. A launcher holds one or two.
const WATCHERS_PER_USER: usize = 8;
const WATCHERS: usize = 64;

struct Daemon {
    private: bool,
    local_path: PathBuf,
    config: Config,
    agent: Option<AgentLink>,
    next: u64,
    /// The state's generation; bumped by `changed`. It starts at a random
    /// value: a launcher still waiting on a daemon that restarted (and so
    /// counts from the start again) gets the new state at once, instead of
    /// waiting for a generation it has seen.
    changes: tokio::sync::watch::Sender<u64>,
    /// Open `WaitChange` connections, by user.
    watchers: Arc<std::sync::Mutex<HashMap<u32, usize>>>,
}

/// Generations stay below `u64::MAX`, which callers may use as one never
/// seen.
const GENERATIONS: u64 = u64::MAX;

/// The first generation of a daemon's state: random (see `Daemon::changes`).
fn first_generation() -> u64 {
    rand::random::<u64>() % GENERATIONS
}

/// One open `WaitChange` connection; gives its place back when dropped.
struct Watcher {
    watchers: Arc<std::sync::Mutex<HashMap<u32, usize>>>,
    uid: u32,
}
impl Watcher {
    /// A place for `uid`, unless that user or everyone together hold
    /// the most allowed.
    fn take(watchers: &Arc<std::sync::Mutex<HashMap<u32, usize>>>, uid: u32) -> Option<Self> {
        let mut open = watchers.lock().unwrap_or_else(|p| p.into_inner());
        let total: usize = open.values().sum();
        if open.get(&uid).copied().unwrap_or(0) >= WATCHERS_PER_USER || total >= WATCHERS {
            return None;
        }
        *open.entry(uid).or_default() += 1;
        Some(Self {
            watchers: watchers.clone(),
            uid,
        })
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        let mut open = self.watchers.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(count) = open.get_mut(&self.uid) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.uid);
            }
        }
    }
}
impl Daemon {
    /// The state changed: wake `Call::WaitChange`.
    fn changed(&self) {
        self.changes
            .send_modify(|generation| *generation = generation.wrapping_add(1) % GENERATIONS);
    }
    fn state(&self) -> State {
        State {
            accepting: self.config.local.accepting,
            user: self.agent.as_ref().map(|a| a.user.clone()),
            host_running: self.agent.as_ref().is_some_and(|a| a.running),
            needs_setup: self.agent.as_ref().is_some_and(|a| a.needs_setup),
            host_failed: self.agent.as_ref().is_some_and(|a| a.failed),
            host_missing: self.agent.as_ref().and_then(|a| a.missing),
            host_error: self.agent.as_ref().and_then(|a| a.error.clone()),
            permissions: self.agent.as_ref().and_then(|a| a.permissions),
            generation: *self.changes.borrow(),
            version: Some(env!("CARGO_PKG_VERSION").into()),
            local_overrides: self.config.local_overrides(),
            settings: self.config.settings(),
        }
    }
    fn configure(&self, account_changed: bool) -> Result<Zeroizing<Vec<u8>>> {
        Ok(Zeroizing::new(serde_json::to_vec(&ToAgent::Configure {
            accepting: self.config.local.accepting,
            args: self.config.args(),
            account_changed,
        })?))
    }
    /// Tell the connected agent about a change.
    async fn push(&self) {
        self.push_for(false).await;
    }
    /// [`Self::push`]; `account_changed`: a stop is for an account change.
    async fn push_for(&self, account_changed: bool) {
        if let (Some(agent), Ok(message)) = (&self.agent, self.configure(account_changed)) {
            let _ = agent.sender.send(message).await;
        }
    }
}

pub(crate) fn username(uid: u32) -> Option<String> {
    let mut buffer = vec![0u8; 16384];
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result = std::ptr::null_mut();
    // getpwuid_r fills `entry` with pointers into `buffer`, both alive here.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return None;
    }
    Some(
        unsafe { std::ffi::CStr::from_ptr(entry.pw_name) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// Whether `user` (with primary group of `uid`) is a member of one of
/// `groups`, by name. Unknown group names match nobody.
fn in_groups(user: &str, uid: u32, groups: &[String]) -> bool {
    if groups.is_empty() {
        return false;
    }
    let Ok(name) = std::ffi::CString::new(user) else {
        return false;
    };
    let mut buffer = vec![0u8; 16384];
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result = std::ptr::null_mut();
    // getpwuid_r fills `entry` with pointers into `buffer`, both alive here.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return false;
    }
    // getgrouplist takes gid_t on Linux and int on macOS; `as _` serves both.
    let mut count: libc::c_int = 64;
    let mut member_of = vec![0 as libc::gid_t; count as usize];
    loop {
        let capacity = count;
        let status = unsafe {
            libc::getgrouplist(
                name.as_ptr(),
                entry.pw_gid as _,
                member_of.as_mut_ptr().cast(),
                &mut count,
            )
        };
        if status >= 0 {
            break;
        }
        // Too small: glibc reports the needed size, macOS does not.
        count = count.max(capacity * 2);
        if count > 65536 {
            return false;
        }
        member_of.resize(count as usize, 0);
    }
    member_of.truncate(count.max(0) as usize);
    groups.iter().any(|group| {
        let Ok(group) = std::ffi::CString::new(group.as_str()) else {
            return false;
        };
        let mut buffer = vec![0u8; 16384];
        let mut entry: libc::group = unsafe { std::mem::zeroed() };
        let mut result = std::ptr::null_mut();
        // As above: `entry` points into `buffer`.
        let status = unsafe {
            libc::getgrnam_r(
                group.as_ptr(),
                &mut entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        status == 0 && !result.is_null() && member_of.contains(&entry.gr_gid)
    })
}

async fn authorized(
    private: bool,
    pid: Option<i32>,
    uid: u32,
    token: Vec<u8>,
    action: Action,
) -> Result<bool> {
    let own = unsafe { libc::geteuid() };
    if private {
        return Ok(uid == own);
    }
    // Any local user may see the state (no secrets); root may do anything.
    if uid == 0 || action == Action::Status {
        return Ok(true);
    }

    tokio::time::timeout(PROMPT, platform::authorize(pid, uid, token, action))
        .await
        .context("authorization timed out")?
}

/// Returns once the peer of a request-reply connection has closed it (or,
/// against the protocol, sent more after its request). Readiness alone is
/// not enough: tokio keeps a socket marked readable until a read would
/// block, so right after the request was read it may still be set.
pub(crate) async fn peer_closed(stream: &UnixStream) {
    loop {
        if stream.readable().await.is_err() {
            return;
        }
        match stream.try_read(&mut [0; 1]) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            _ => return,
        }
    }
}

async fn admin(daemon: Arc<Mutex<Daemon>>, mut stream: UnixStream) -> Result<()> {
    let credentials = stream.peer_cred()?;
    let frame = tokio::time::timeout(Duration::from_secs(15), read_frame(&mut stream)).await??;
    let mut call: Call = serde_json::from_slice(&frame)?;
    drop(frame);
    // macOS: the caller's authorization, which the password prompt extends.
    let token = if platform::SENDS_TOKEN {
        tokio::time::timeout(Duration::from_secs(15), read_frame(&mut stream))
            .await??
            .to_vec()
    } else {
        Vec::new()
    };
    let mut reply = Reply::default();
    let (private, owner, watchers) = {
        let daemon = daemon.lock().await;
        (
            daemon.private,
            daemon
                .agent
                .as_ref()
                .is_some_and(|a| a.uid == credentials.uid()),
            daemon.watchers.clone(),
        )
    };
    // Held until this connection ends.
    let _watcher = match call {
        Call::WaitChange { .. } => match Watcher::take(&watchers, credentials.uid()) {
            Some(watcher) => Some(watcher),
            None => {
                reply.error = Some("Too many windows are following the sharing service.".into());
                return write_frame(&mut stream, &serde_json::to_vec(&reply)?).await;
            }
        },
        _ => None,
    };
    let action = call.action(owner);
    match authorized(private, credentials.pid(), credentials.uid(), token, action).await {
        Ok(true) => {
            let handled = async {
                if matches!(call, Call::WaitChange { .. }) {
                    // Nobody to answer once the caller has gone.
                    tokio::select! {
                        handled = handle(&daemon, &mut call) => Some(handled),
                        () = peer_closed(&stream) => None,
                    }
                } else {
                    Some(handle(&daemon, &mut call).await)
                }
            };
            match handled.await {
                Some(Ok(handled)) => reply = handled,
                Some(Err(error)) => reply.error = Some(format!("{error:#}")),
                None => return Ok(()),
            }
        }
        Ok(false) => {
            reply.denied = true;
            reply.error = Some(
                "Not authorized: this change needs an administrator. No change was made.".into(),
            );
        }
        Err(error) => reply.error = Some(format!("Could not check authorization: {error:#}")),
    }
    call.clear_password();
    write_frame(&mut stream, &serde_json::to_vec(&reply)?).await
}

async fn handle(daemon: &Arc<Mutex<Daemon>>, call: &mut Call) -> Result<Reply> {
    let mut reply = Reply::default();
    match call {
        Call::State => {}
        Call::WaitChange { generation } => {
            let mut changes = daemon.lock().await.changes.subscribe();
            let generation = *generation;
            changes
                .wait_for(|now| *now != generation)
                .await
                .context("the daemon is stopping")?;
        }
        Call::AccountReady => {
            let daemon = daemon.lock().await;
            if let Some(agent) = daemon.agent.as_ref().filter(|a| a.needs_setup || a.failed) {
                let message = Zeroizing::new(serde_json::to_vec(&ToAgent::Recheck)?);
                let _ = agent.sender.send(message).await;
            }
        }
        Call::SetAccepting(accepting) => {
            let mut daemon = daemon.lock().await;
            daemon.config.local.accepting = *accepting;
            save_local(&daemon.local_path, &daemon.config.local)?;
            daemon.push().await;
            daemon.changed();
        }
        Call::StopForAccount => {
            let mut daemon = daemon.lock().await;
            daemon.config.local.accepting = false;
            save_local(&daemon.local_path, &daemon.config.local)?;
            daemon.push_for(true).await;
            daemon.changed();
        }
        Call::Restart => {
            let daemon = daemon.lock().await;
            ensure!(
                daemon.config.local.accepting,
                "Sharing is off. Start it first."
            );
            let agent = daemon.agent.as_ref().context(
                "Nobody is logged in to a desktop on this computer, so there is nothing to restart.",
            )?;
            // A stop and a start, as agents of every version know them.
            let stop = Zeroizing::new(serde_json::to_vec(&ToAgent::Configure {
                accepting: false,
                args: daemon.config.args(),
                account_changed: false,
            })?);
            let _ = agent.sender.send(stop).await;
            daemon.push().await;
        }
        Call::SetConfig { key, value } => {
            let mut daemon = daemon.lock().await;
            ensure!(
                daemon.config.local_overrides(),
                "This computer's host settings are managed by its system configuration."
            );
            match value {
                Some(value) => {
                    validate(key, value)?;
                    daemon
                        .config
                        .local
                        .overrides
                        .insert(key.clone(), value.clone());
                }
                None => {
                    ensure!(KEYS.iter().any(|k| k.name == key), "unknown setting: {key}");
                    daemon.config.local.overrides.remove(key.as_str());
                }
            }
            save_local(&daemon.local_path, &daemon.config.local)?;
            daemon.push().await;
            daemon.changed();
        }
        Call::Host(request) => {
            let (receiver, sender, message) = {
                let mut daemon = daemon.lock().await;
                daemon.next += 1;
                let id = daemon.next;
                let agent = daemon.agent.as_mut().context(
                    "The host is not running: nobody is logged in to a desktop on this computer.",
                )?;
                ensure!(
                    agent.running,
                    "The host is stopped. Start it to change its settings."
                );
                let (sender, receiver) = oneshot::channel();
                agent.waiting.insert(id, sender);
                // Serialized by reference: the password stays in `call`,
                // which the caller clears.
                let message = Zeroizing::new(serde_json::to_vec(&serde_json::json!({
                    "Admin": { "id": id, "request": &*request }
                }))?);
                (receiver, agent.sender.clone(), message)
            };
            sender
                .send(message)
                .await
                .ok()
                .context("the desktop session's agent went away")?;
            let answer = tokio::time::timeout(Duration::from_secs(20), receiver)
                .await
                .context("the host did not answer")?
                .context("the desktop session's agent went away")?;
            reply.host = Some(answer.map_err(anyhow::Error::msg)?);
        }
    }
    reply.state = Some(daemon.lock().await.state());
    Ok(reply)
}

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

async fn agent_link(daemon: Arc<Mutex<Daemon>>, stream: UnixStream) -> Result<()> {
    let uid = stream.peer_cred()?.uid();
    let user = username(uid).context("unknown agent user")?;
    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let (mut reader, mut writer) = stream.into_split();
    let (sender, mut outgoing) = mpsc::channel::<Zeroizing<Vec<u8>>>(16);
    {
        let mut daemon = daemon.lock().await;
        let allowed = if daemon.private {
            uid == unsafe { libc::geteuid() }
        } else {
            daemon.config.system.users.contains(&user)
                || in_groups(&user, uid, &daemon.config.system.groups)
        };
        if !allowed {
            let reason = format!("user {user} may not run this computer's host");
            let message = serde_json::to_vec(&ToAgent::Refused {
                reason: reason.clone(),
            })?;
            drop(daemon);
            let _ = write_frame(&mut writer, &message).await;
            anyhow::bail!(reason);
        }
        // One desktop at a time. The same user's new session replaces the old.
        ensure!(
            daemon.agent.as_ref().is_none_or(|a| a.uid == uid),
            "another user's desktop already runs the host"
        );
        sender.send(daemon.configure(false)?).await.ok();
        daemon.agent = Some(AgentLink {
            uid,
            user: user.clone(),
            generation,
            sender,
            running: false,
            needs_setup: false,
            failed: false,
            missing: None,
            error: None,
            permissions: None,
            waiting: HashMap::new(),
        });
        daemon.changed();
    }
    tracing::info!(user, "desktop session agent connected");
    let write = async {
        while let Some(message) = outgoing.recv().await {
            write_frame(&mut writer, &message).await?;
        }
        anyhow::Ok(())
    };
    let read = async {
        loop {
            let frame = read_frame(&mut reader).await?;
            match serde_json::from_slice(&frame)? {
                FromAgent::Host {
                    running,
                    needs_setup,
                    failed,
                    missing,
                    error,
                    permissions,
                } => {
                    let mut daemon = daemon.lock().await;
                    if let Some(agent) =
                        daemon.agent.as_mut().filter(|a| a.generation == generation)
                    {
                        agent.running = running;
                        agent.needs_setup = needs_setup;
                        agent.failed = failed;
                        agent.missing = missing;
                        agent.error = error;
                        agent.permissions = permissions;
                        daemon.changed();
                    }
                }
                FromAgent::Admin {
                    id,
                    response,
                    error,
                } => {
                    let mut daemon = daemon.lock().await;
                    if let Some(waiter) = daemon
                        .agent
                        .as_mut()
                        .filter(|a| a.generation == generation)
                        .and_then(|a| a.waiting.remove(&id))
                    {
                        let _ = waiter.send(match (response, error) {
                            (Some(response), None) => Ok(response),
                            (_, error) => Err(error.unwrap_or_else(|| "no answer".into())),
                        });
                    }
                }
            }
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    };
    let result = tokio::select! { result = write => result, result = read => result };
    let mut daemon = daemon.lock().await;
    if daemon
        .agent
        .as_ref()
        .is_some_and(|a| a.generation == generation)
    {
        daemon.agent = None;
        daemon.changed();
        tracing::info!(user, "desktop session agent disconnected");
    }
    result
}

fn bind(path: &Path, mode: u32) -> Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(existing) = std::os::unix::net::UnixStream::connect(path) {
        drop(existing);
        anyhow::bail!("another teleport daemon already serves {}", path.display());
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

pub async fn run(options: Options) -> Result<()> {
    #[cfg(target_os = "macos")]
    if let Some(command) = options.command {
        return service_command(command);
    }
    // Its folders and log, made again when missing; then no longer root.
    #[cfg(target_os = "macos")]
    if !options.private {
        platform::prepare_daemon(&options.runtime_dir, &options.state_dir)?;
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(&options.runtime_dir)?;
    std::fs::create_dir_all(&options.state_dir)?;
    if options.private {
        std::fs::set_permissions(&options.runtime_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    // Everyone local may ask; each request is authorized on its own.
    let mode = if options.private { 0o600 } else { 0o666 };
    let admin_listener = bind(&options.runtime_dir.join("admin.sock"), mode)?;
    let agent_listener = bind(&options.runtime_dir.join("agent.sock"), mode)?;
    let local_path = options.state_dir.join("settings.json");
    let daemon = Arc::new(Mutex::new(Daemon {
        private: options.private,
        config: Config {
            system: load_system(&options.config)?,
            local: load_local(&local_path),
        },
        local_path,
        agent: None,
        next: 0,
        changes: tokio::sync::watch::channel(first_generation()).0,
        watchers: Default::default(),
    }));
    tracing::info!(
        runtime = %options.runtime_dir.display(),
        "teleport daemon ready"
    );
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            accepted = admin_listener.accept() => {
                let (stream, _) = accepted?;
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    if let Err(error) = admin(daemon, stream).await {
                        tracing::debug!("admin request failed: {error:#}");
                    }
                });
            }
            accepted = agent_listener.accept() => {
                let (stream, _) = accepted?;
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    if let Err(error) = agent_link(daemon, stream).await {
                        tracing::warn!("agent connection ended: {error:#}");
                    }
                });
            }
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    Ok(())
}

// ------------------------------------------------------------------- agent

/// The agent passes the host the writing end of a pipe in this variable.
/// What the host writes to it, each a byte and what follows it:
///
/// - `r`: it accepts connections (`signal_ready`);
/// - `p`, `w`, `d`: a failed start for a part of the session that is not
///   there yet ([`Missing::byte`]), then the pipe closes;
/// - `c` and two bytes (0 or 1): what macOS lets it do, screen recording
///   and control ([`Permissions`]); again whenever it learns otherwise;
/// - `e`, a 4-byte big-endian length, and that much JSON: the error it
///   stops with ([`HostError`]), then the pipe closes.
///
/// Agents of 0.12 read only the first byte: `r` comes before `c` and `e`
/// after a failed start reads to them as a failure without a reason.
const READY_FD: &str = "TELEPORT_READY_FD";
const PERMISSIONS: u8 = b'c';
const FAILED: u8 = b'e';
/// The longest `e` message read.
const MAX_ERROR: usize = 8192;

/// The host's end of the pipe, once taken from the environment.
struct HostPipe {
    file: Option<std::fs::File>,
    /// `r` was written.
    ready: bool,
    /// Messages for after `r` (which older agents must read first).
    after_ready: Vec<u8>,
}
static PIPE: std::sync::Mutex<HostPipe> = std::sync::Mutex::new(HostPipe {
    file: None,
    ready: false,
    after_ready: Vec::new(),
});

/// For the host, first thing: take the agent's pipe, so the programs the
/// host starts do not inherit it (and keep it open after the host exits).
/// Nothing when no agent started it.
pub fn claim_pipe() {
    use std::os::fd::FromRawFd;
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(fd) = std::env::var(READY_FD)
            .ok()
            .and_then(|value| value.parse::<std::os::fd::RawFd>().ok())
        else {
            return;
        };
        // Only a pipe is ours to write to and close.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } != 0
            || stat.st_mode & libc::S_IFMT != libc::S_IFIFO
        {
            return;
        }
        // Closed on exec from now on: only this process writes to it.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        // The agent's pipe, inherited for this.
        let file = std::fs::File::from(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        PIPE.lock().unwrap_or_else(|p| p.into_inner()).file = Some(file);
    });
}

/// Whether the sharing service's agent started this process (and still
/// listens).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn under_agent() -> bool {
    claim_pipe();
    PIPE.lock()
        .unwrap_or_else(|p| p.into_inner())
        .file
        .is_some()
}

/// When a message may be written.
#[derive(PartialEq)]
enum Timing {
    Now,
    /// After `r` (at once when it was written).
    AfterReady,
    /// Now, and close the pipe: the last message.
    Last,
}

/// Write `message` to the agent.
fn tell_agent(message: &[u8], when: Timing) {
    claim_pipe();
    let mut pipe = PIPE.lock().unwrap_or_else(|p| p.into_inner());
    if when == Timing::AfterReady && !pipe.ready {
        pipe.after_ready.extend_from_slice(message);
        return;
    }
    let mut data = message.to_vec();
    if message == b"r" {
        pipe.ready = true;
        data.append(&mut pipe.after_ready);
    }
    if let Some(file) = pipe.file.as_mut()
        && std::io::Write::write_all(file, &data).is_err()
    {
        // The agent stopped reading (one of 0.12 after the ready byte).
        pipe.file = None;
    }
    if when == Timing::Last {
        pipe.file = None;
    }
}

/// For the host: tell the agent that started it that it is ready. Nothing
/// when no agent started it.
pub fn signal_ready() {
    tell_agent(b"r", Timing::Now);
}

/// In the host, before it exits with a failed start: the part of the
/// desktop session that was missing. The agent waits for it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn signal_missing(missing: Missing) {
    tell_agent(&[missing.byte()], Timing::Last);
}

/// In the host: what macOS lets it do, at start and when it learns more.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn signal_permissions(permissions: Permissions) {
    tell_agent(
        &[
            PERMISSIONS,
            u8::from(permissions.screen_recording),
            u8::from(permissions.control),
        ],
        Timing::AfterReady,
    );
}

/// In the host, as it exits with `error`: why, for the app.
pub fn signal_failed(error: &anyhow::Error) {
    let Ok(json) = serde_json::to_vec(&HostError::from_error(error)) else {
        return;
    };
    let mut message = vec![FAILED];
    message.extend((json.len() as u32).to_be_bytes());
    message.extend(json);
    tell_agent(&message, Timing::Last);
}

/// What the agent read from the host's pipe.
#[derive(Debug, PartialEq)]
enum FromHost {
    Ready,
    Missing(Option<Missing>),
    Permissions(Permissions),
    Failed(HostError),
}

/// The first whole message at the start of `buffer`, and its length;
/// `None` until all of it is there.
fn parse_from_host(buffer: &[u8]) -> Option<(FromHost, usize)> {
    match *buffer.first()? {
        b'r' => Some((FromHost::Ready, 1)),
        PERMISSIONS => {
            let bytes = buffer.get(1..3)?;
            Some((
                FromHost::Permissions(Permissions {
                    screen_recording: bytes[0] != 0,
                    control: bytes[1] != 0,
                }),
                3,
            ))
        }
        FAILED => {
            let length = u32::from_be_bytes(buffer.get(1..5)?.try_into().ok()?) as usize;
            if length > MAX_ERROR {
                // Not from a host of ours: a reason without words.
                return Some((FromHost::Failed(HostError::default()), buffer.len()));
            }
            let json = buffer.get(5..5 + length)?;
            let error = serde_json::from_slice(json).unwrap_or_default();
            Some((FromHost::Failed(error), 5 + length))
        }
        byte => Some((FromHost::Missing(Missing::from_byte(byte)), 1)),
    }
}

/// `teleport agent` restarts a host that exited after it was ready, at
/// once. One that does so this many times in a row, each within
/// [`QUICK_EXIT`] of its start, is treated as a failed start: it waits for
/// a change or Try again, and the app shows its error. A failure bound, not
/// a schedule: nothing else tells a crash loop from bad luck.
const QUICK_EXITS: u32 = 5;
const QUICK_EXIT: Duration = Duration::from_secs(30);

/// A task that ends with its handle: dropping the handle aborts it.
struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct Host {
    child: Option<tokio::process::Child>,
    args: Vec<String>,
    accepting: bool,
    /// Not started: this computer is not set up yet (`platform::needs_setup`).
    needs_setup: bool,
    /// The running host said it is ready.
    ready: bool,
    /// Where it says so, and more (`READY_FD`).
    ready_pipe: Option<tokio::net::unix::pipe::Receiver>,
    /// What was read from it and not yet understood (a partial message).
    from_host: Vec<u8>,
    /// The host exited before it was ready (or could not be started). It is
    /// started again when something changes, not on a timer: a start that
    /// failed fails the same way until then.
    failed: bool,
    /// After a failed start, the end of another process's hold on the
    /// identity or the part of the session it waits for
    /// (`platform::released`). Aborted when replaced or dropped.
    released: Option<AbortOnDrop>,
    /// The failed start's reason: a part of the session not there yet.
    missing: Option<Missing>,
    /// Why the host last stopped, as it said.
    error: Option<HostError>,
    /// What macOS lets the host do, as it said.
    permissions: Option<Permissions>,
    /// When the running host was started.
    started: Option<std::time::Instant>,
    /// Exits in a row soon after a start ([`QUICK_EXITS`]).
    quick_exits: u32,
    /// The desktop session's environment for the next start, over this
    /// agent's own (Linux: the systemd user manager's).
    environment: Vec<(String, String)>,
}

/// The signal that stops the host for an account change: the macOS host
/// tells its sessions so (`direct_host`). Other hosts only know SIGTERM.
const ACCOUNT_CHANGED: libc::c_int = if cfg!(target_os = "macos") {
    libc::SIGUSR1
} else {
    libc::SIGTERM
};

impl Host {
    async fn stop(&mut self) {
        self.stop_with(libc::SIGTERM).await;
    }
    /// Stop the host with `signal` (SIGTERM, or [`ACCOUNT_CHANGED`]).
    async fn stop_with(&mut self, signal: libc::c_int) {
        if let Some(mut child) = self.child.take() {
            if let Some(pid) = child.id() {
                // The host ends its sessions and restores monitors on it.
                unsafe { libc::kill(pid as i32, signal) };
            }
            // A host that does not exit within this is hung: no signal
            // tells that apart from a slow exit.
            if tokio::time::timeout(Duration::from_secs(10), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
        }
        self.ready_pipe = None;
        self.from_host.clear();
        self.ready = false;
        self.started = None;
    }
    /// Forget a failure and what it waited for (a change, or sharing off).
    fn forget_failure(&mut self) {
        self.needs_setup = false;
        self.failed = false;
        self.released = None;
        self.missing = None;
        self.error = None;
        self.quick_exits = 0;
    }
    fn start(&mut self, identity: &Path) -> Result<()> {
        use std::os::fd::{AsRawFd, OwnedFd};
        let (reader, writer) = std::io::pipe().context("create the ready pipe")?;
        let writer = OwnedFd::from(writer);
        // Only the host inherits the writing end: this agent starts no
        // other programs.
        let flags = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFD) };
        ensure!(
            flags >= 0
                && unsafe {
                    libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, flags & !libc::FD_CLOEXEC)
                } == 0,
            "prepare the ready pipe"
        );
        let child = tokio::process::Command::new(crate::self_exe()?)
            .args(platform::host_arguments(&self.args, identity))
            .envs(
                self.environment
                    .iter()
                    .filter(|(name, _)| name != READY_FD)
                    .cloned(),
            )
            .env(READY_FD, writer.as_raw_fd().to_string())
            .kill_on_drop(true)
            .spawn()
            .context("start the host")?;
        drop(writer);
        self.ready_pipe = Some(tokio::net::unix::pipe::Receiver::from_owned_fd(
            OwnedFd::from(reader),
        )?);
        self.from_host.clear();
        self.child = Some(child);
        self.started = Some(std::time::Instant::now());
        self.ready = false;
        self.failed = false;
        self.released = None;
        self.missing = None;
        Ok(())
    }
    /// Start the host, unless this computer is not set up for it yet: then
    /// say so once. It is tried again when the setup changes (`SetupWatch`,
    /// `ToAgent::Recheck`) or the daemon configures it again.
    fn launch(&mut self, identity: &Path) {
        if let Some(hint) = platform::needs_setup(identity) {
            if !self.needs_setup {
                tracing::warn!("not starting the host: {hint}");
                self.needs_setup = true;
            }
            return;
        }
        if std::mem::take(&mut self.needs_setup) {
            tracing::info!("this computer is set up now; starting the host");
        }
        if let Err(error) = self.start(identity) {
            tracing::error!("{error:#}");
            self.error = Some(HostError::from_error(&error));
            self.fail(identity);
        }
    }
    /// The start failed: wait for a change, or for the identity to be free.
    fn fail(&mut self, identity: &Path) {
        self.failed = true;
        if self.released.is_none() {
            self.released =
                platform::released(identity, self.missing, &self.args, &self.environment)
                    .map(AbortOnDrop);
        }
    }
    /// Read what the host wrote, if anything. `direct`: ask the pipe itself,
    /// not tokio's record of its readiness (which only a wait updates): for
    /// bytes written just before the exit, when nothing waited for them.
    /// Whether the report to the daemon changed.
    fn take_ready(&mut self, direct: bool) -> bool {
        use std::os::fd::AsRawFd;
        let mut changed = false;
        loop {
            let Some(pipe) = &self.ready_pipe else {
                return changed;
            };
            let mut bytes = [0u8; 1024];
            let read = if direct {
                // A non-blocking pipe this agent owns; `bytes` outlives the call.
                let count =
                    unsafe { libc::read(pipe.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
                if count < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(count as usize)
                }
            } else {
                pipe.try_read(&mut bytes)
            };
            match read {
                Ok(0) => {
                    // Closed: nothing more to learn.
                    self.ready_pipe = None;
                }
                Ok(count) => {
                    self.from_host.extend_from_slice(&bytes[..count]);
                    changed |= self.understand();
                    if self.from_host.len() > MAX_ERROR + 8 {
                        self.ready_pipe = None;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return changed,
                Err(_) => self.ready_pipe = None,
            }
        }
    }
    /// Act on the whole messages read so far. Whether the report changed.
    fn understand(&mut self) -> bool {
        let mut changed = false;
        while let Some((message, length)) = parse_from_host(&self.from_host) {
            self.from_host.drain(..length);
            match message {
                FromHost::Ready => {
                    self.ready = true;
                    // It starts: an old error no longer applies.
                    changed |= self.error.take().is_some();
                }
                FromHost::Missing(missing) => {
                    self.missing = missing;
                    self.ready_pipe = None;
                }
                FromHost::Permissions(permissions) => {
                    changed |= self.permissions != Some(permissions);
                    self.permissions = Some(permissions);
                }
                FromHost::Failed(error) => {
                    self.error = Some(error.with_port_from(&self.args));
                    self.ready_pipe = None;
                    changed = true;
                }
            }
            if self.ready_pipe.is_none() {
                break;
            }
        }
        changed
    }
    /// The host exited. Whether to start it again now: yes when it had been
    /// ready (it ran, and may run again), unless it keeps exiting right
    /// after its start ([`QUICK_EXITS`]); after a failed start, no.
    fn exited(&mut self, identity: &Path) -> bool {
        self.child = None;
        // It may have said so just before it exited.
        self.take_ready(true);
        self.ready_pipe = None;
        self.from_host.clear();
        let ran = std::mem::take(&mut self.ready);
        let quick = self
            .started
            .take()
            .is_some_and(|started| started.elapsed() < QUICK_EXIT);
        self.permissions = None;
        if !self.accepting {
            return false;
        }
        if ran {
            self.quick_exits = if quick { self.quick_exits + 1 } else { 0 };
            if self.quick_exits < QUICK_EXITS {
                return true;
            }
            tracing::warn!(
                "the host exited {QUICK_EXITS} times in a row soon after it started; it starts again when its settings change, or on Try again"
            );
            if self
                .error
                .as_ref()
                .is_none_or(|e| e.problem == Problem::Other)
            {
                let detail = self.error.take().map(|e| e.detail).unwrap_or_default();
                self.error = Some(HostError {
                    problem: Problem::CrashLoop,
                    detail,
                });
            }
            self.fail(identity);
            return false;
        }
        if let Some(missing) = self.missing {
            tracing::warn!(
                "the host exited before it was ready: {} is not there yet; it starts when it is",
                missing.label()
            );
        } else {
            tracing::warn!(
                "the host exited before it was ready; it starts again when its settings or this computer's setup change, or on service start"
            );
        }
        self.fail(identity);
        false
    }
    fn report(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&FromAgent::Host {
            running: self.child.is_some(),
            needs_setup: self.needs_setup,
            failed: self.failed,
            missing: self.missing.filter(|_| self.failed),
            error: self.error.clone(),
            permissions: self.permissions.filter(|_| self.child.is_some()),
        })?)
    }
}

/// `teleport agent`: runs in the desktop session and keeps the host running
/// as the daemon directs. The host survives a daemon restart.
/// The daemon will not let this user's session run the host.
#[derive(Debug)]
struct Refused(String);
impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
impl std::error::Error for Refused {}

pub async fn agent(options: AgentOptions) -> Result<()> {
    #[cfg(target_os = "macos")]
    if options.user_log {
        platform::user_log();
    }
    let identity = match options.identity_dir {
        Some(directory) => directory,
        None => platform::default_identity()?,
    };
    let socket = options.runtime_dir.join("agent.sock");
    let mut host = Host::default();
    // Armed before the first look at the setup, so no change is missed.
    let mut setup = platform::SetupWatch::new(&identity);
    // The desktop session's environment, and its changes (Linux).
    let mut environment = platform::SessionEnvironment::new().await;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        let link = async {
            let stream = UnixStream::connect(&socket)
                .await
                .with_context(|| format!("connect to {}", socket.display()))?;
            serve_daemon(stream, &identity, &mut host, &mut setup, &mut environment).await
        };
        tokio::select! {
            result = link => {
                if let Err(error) = result {
                    if error.is::<Refused>() {
                        tracing::error!("{error}; not trying again");
                        break;
                    }
                    tracing::warn!("teleport daemon unavailable: {error:#}");
                }
            }
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
        // No signal tells when the daemon will take this agent: it may be
        // starting, or another desktop's agent may hold the place until it
        // leaves. So ask again after a while.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = terminate.recv() => break,
        }
    }
    host.stop().await;
    Ok(())
}

/// [`Host::launch`] with the desktop session's environment as it is now.
async fn launch(host: &mut Host, identity: &Path, environment: &mut platform::SessionEnvironment) {
    host.environment = environment.current().await;
    host.launch(identity);
}

async fn serve_daemon(
    stream: UnixStream,
    identity: &Path,
    host: &mut Host,
    setup: &mut platform::SetupWatch,
    environment: &mut platform::SessionEnvironment,
) -> Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let (sender, mut outgoing) = mpsc::channel::<Vec<u8>>(16);
    sender.send(host.report()?).await.ok();
    loop {
        let waiting = host.accepting && host.child.is_none() && (host.needs_setup || host.failed);
        let released = async {
            match host.released.as_mut() {
                Some(handle) => {
                    let _ = (&mut handle.0).await;
                }
                None => std::future::pending().await,
            }
        };
        let exited = async {
            match host.child.as_mut() {
                Some(child) => child.wait().await,
                None => std::future::pending().await,
            }
        };
        let ready = async {
            match host.ready_pipe.as_ref() {
                Some(pipe) => pipe.readable().await,
                None => std::future::pending().await,
            }
        };
        // The session's environment changed since the host was started
        // with it (Linux: `systemctl --user import-environment` at login).
        let since = host.environment.clone();
        let session_changed = environment.changed(&since);
        tokio::select! {
            frame = read_frame(&mut reader) => {
                let frame = frame?;
                match serde_json::from_slice(&frame)? {
                    ToAgent::Refused { reason } => return Err(Refused(reason).into()),
                    ToAgent::Configure { accepting, args, account_changed } => {
                        let restart = args != host.args;
                        host.accepting = accepting;
                        host.args = args;
                        if !accepting || restart {
                            host.stop_with(if account_changed { ACCOUNT_CHANGED } else { libc::SIGTERM }).await;
                        }
                        // A change, a stop or a start: an old failure and the
                        // crash count no longer apply.
                        host.quick_exits = 0;
                        if !accepting || restart {
                            host.forget_failure();
                        }
                        // Also a failed host: this is a change, or a start.
                        if accepting && host.child.is_none() {
                            launch(host, identity, environment).await;
                        }
                        sender.send(host.report()?).await.ok();
                    }
                    ToAgent::Recheck => {
                        if host.accepting && host.child.is_none() {
                            host.quick_exits = 0;
                            launch(host, identity, environment).await;
                            sender.send(host.report()?).await.ok();
                        }
                    }
                    ToAgent::Admin { id, mut request } => {
                        let directory = identity.to_owned();
                        let sender = sender.clone();
                        tokio::spawn(async move {
                            let result = tokio::task::spawn_blocking(move || {
                                let result = platform::host_call(&directory, &request);
                                platform::clear_password(&mut request);
                                result
                            })
                            .await;
                            let (response, error) = match result {
                                Ok(Ok(response)) => (Some(response), None),
                                Ok(Err(error)) => (None, Some(format!("{error:#}"))),
                                Err(error) => (None, Some(error.to_string())),
                            };
                            if let Ok(message) =
                                serde_json::to_vec(&FromAgent::Admin { id, response, error })
                            {
                                let _ = sender.send(message).await;
                            }
                        });
                    }
                }
            }
            message = outgoing.recv() => {
                if let Some(message) = message {
                    write_frame(&mut writer, &message).await?;
                }
            }
            _ = ready => {
                let was_ready = host.ready;
                let changed = host.take_ready(false);
                if host.ready && !was_ready {
                    tracing::info!("the host is ready");
                }
                if changed {
                    sender.send(host.report()?).await.ok();
                }
            }
            status = exited => {
                tracing::warn!("the host exited: {status:?}");
                if host.exited(identity) {
                    launch(host, identity, environment).await;
                }
                sender.send(host.report()?).await.ok();
            }
            () = released => {
                host.released = None;
                if waiting {
                    tracing::info!("what the host waited for is there; starting it");
                    launch(host, identity, environment).await;
                    sender.send(host.report()?).await.ok();
                }
            }
            () = setup.changed(), if waiting => {
                let before = (host.needs_setup, host.failed);
                launch(host, identity, environment).await;
                if before != (host.needs_setup, host.failed) || host.child.is_some() {
                    sender.send(host.report()?).await.ok();
                }
            }
            () = session_changed, if waiting && host.failed => {
                tracing::info!("the desktop session's environment changed; starting the host again");
                launch(host, identity, environment).await;
                sender.send(host.report()?).await.ok();
            }
        }
    }
}

// ------------------------------------------------------------------ client

/// The daemon's runtime directory, when a daemon serves this computer.
pub fn directory() -> Option<PathBuf> {
    let directory = runtime_dir();
    directory.join("admin.sock").exists().then_some(directory)
}

/// Where the daemon's sockets are, or would be.
pub fn runtime_dir() -> PathBuf {
    std::env::var_os("TELEPORT_DAEMON_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| RUNTIME_DIR.into())
}

/// The daemon to manage this computer's host through, or `None` when host
/// requests go to this user's own host: no daemon runs, or it has no desktop
/// session's agent while this user runs a session host of their own (the
/// user unit of installs older than the daemon; `teleport host` by hand).
#[cfg(target_os = "linux")]
pub fn serving() -> Option<PathBuf> {
    let directory = directory()?;
    let agent = call(&directory, &Call::State)
        .ok()
        .and_then(|reply| reply.state)
        .is_some_and(|state| state.user.is_some());
    (agent || !platform::own_host()).then_some(directory)
}

/// `host-admin service ACTION` as a request.
pub fn service_call(action: &str) -> Call {
    match action {
        "start" => Call::SetAccepting(true),
        "stop" => Call::SetAccepting(false),
        _ => Call::State,
    }
}

/// `host-admin config [KEY [VALUE|--reset]]` as a request.
pub fn config_call(key: Option<&str>, value: Option<&str>, reset: bool) -> Result<Call> {
    let Some(key) = key else {
        return Ok(Call::State);
    };
    ensure!(
        reset || value.is_some(),
        "give a value, or --reset to return to the system's value"
    );
    Ok(Call::SetConfig {
        key: key.to_owned(),
        // Numbers and true/false as such; everything else is text.
        value: value.map(|text| {
            serde_json::from_str::<Value>(text)
                .ok()
                .filter(|v| v.is_boolean() || v.is_u64())
                .unwrap_or_else(|| text.into())
        }),
    })
}

/// One request to the daemon. May wait for the user to answer a password
/// prompt.
pub fn call(directory: &Path, call: &Call) -> Result<Reply> {
    call_value(directory, call)
}

/// Block until the daemon's state differs from `generation`, then return
/// it: the daemon answers when it changes. No time limit: an idle daemon
/// answers nothing, and one that stops closes the connection.
pub fn wait_change(directory: &Path, generation: u64) -> Result<Reply> {
    exchange(directory, &Call::WaitChange { generation }, None)
}

/// `call` for a request built by reference (see `host_admin::send`).
pub fn call_value(directory: &Path, call: &impl Serialize) -> Result<Reply> {
    // A daemon that has not answered by then (a password prompt may stay
    // open for `PROMPT`) is hung: nothing else would tell.
    exchange(directory, call, Some(PROMPT + Duration::from_secs(30)))
}

fn exchange(directory: &Path, call: &impl Serialize, wait: Option<Duration>) -> Result<Reply> {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    // Only the directory's owner (root, the daemon's user, or this user in
    // private mode) can have put a socket there.
    let metadata = std::fs::metadata(directory)?;
    ensure!(
        metadata.permissions().mode() & 0o022 == 0,
        "unsafe teleport daemon directory"
    );
    let mut stream = std::os::unix::net::UnixStream::connect(directory.join("admin.sock"))
        .context("the teleport daemon is not running")?;
    stream.set_read_timeout(wait)?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    let data = Zeroizing::new(serde_json::to_vec(call)?);
    ensure!(data.len() <= 8192, "request too large");
    stream.write_all(&(data.len() as u32).to_be_bytes())?;
    stream.write_all(&data)?;
    if platform::SENDS_TOKEN {
        let token = platform::client_token();
        stream.write_all(&(token.len() as u32).to_be_bytes())?;
        stream.write_all(&token)?;
    }
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    ensure!(length <= MAX_FRAME, "answer too large");
    let mut data = vec![0; length];
    stream.read_exact(&mut data)?;
    let reply: Reply = serde_json::from_slice(&data)?;
    if let Some(error) = &reply.error {
        anyhow::bail!("{error}");
    }
    Ok(reply)
}

#[cfg(test)]
mod agent_tests {
    use super::*;
    use futures_util::FutureExt;

    #[test]
    fn a_host_that_ran_is_started_again_a_failed_start_waits() {
        let mut host = Host {
            accepting: true,
            ready: true,
            ..Host::default()
        };
        assert!(
            host.exited(Path::new("/nonexistent")),
            "it had been ready: start it again"
        );
        assert!(!host.failed);
        assert!(
            !host.exited(Path::new("/nonexistent")),
            "exited before it was ready"
        );
        assert!(host.failed);
        let mut host = Host::default();
        assert!(!host.exited(Path::new("/nonexistent")), "not accepting");
        assert!(!host.failed);
    }

    #[tokio::test]
    async fn the_host_says_it_is_ready_through_its_pipe() {
        use std::io::Write;
        let (reader, mut writer) = std::io::pipe().unwrap();
        let mut host = Host {
            accepting: true,
            ready_pipe: Some(
                tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into()).unwrap(),
            ),
            ..Host::default()
        };
        host.take_ready(false);
        assert!(!host.ready && host.ready_pipe.is_some());
        writer.write_all(b"r").unwrap();
        host.ready_pipe.as_ref().unwrap().readable().await.unwrap();
        host.take_ready(false);
        // It stays open for what the host says later.
        assert!(host.ready && host.ready_pipe.is_some());
        // A byte written just before the exit still counts.
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"r").unwrap();
        drop(writer);
        host.ready = false;
        host.ready_pipe =
            Some(tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into()).unwrap());
        // `exited` reads without waiting; the byte is in the pipe already.
        assert!(host.exited(Path::new("/nonexistent")));
        // Closed without a byte: a failed start.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(writer);
        host.ready_pipe =
            Some(tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into()).unwrap());
        assert!(!host.exited(Path::new("/nonexistent")));
        assert!(host.failed && host.missing.is_none());
    }

    /// At login the host may start before the desktop session is complete:
    /// it says which part was missing, and the agent waits for that part
    /// (here a socket appearing), then starts it, with no human and no timer.
    #[tokio::test]
    async fn a_host_missing_part_of_the_session_says_which() {
        use std::io::Write;
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(&[Missing::PipeWire.byte()]).unwrap();
        drop(writer);
        let mut host = Host {
            accepting: true,
            ready_pipe: Some(
                tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into()).unwrap(),
            ),
            ..Host::default()
        };
        assert!(!host.exited(Path::new("/nonexistent")));
        assert!(host.failed && host.missing == Some(Missing::PipeWire) && !host.ready);
        let report: FromAgent = serde_json::from_slice(&host.report().unwrap()).unwrap();
        assert!(matches!(
            report,
            FromAgent::Host {
                failed: true,
                missing: Some(Missing::PipeWire),
                ..
            }
        ));
        // A failure with a reason the agent can wait on (Linux) has a wake-up;
        // the Mac's hosts never send one.
        #[cfg(target_os = "linux")]
        assert!(host.released.is_some());
        // Stopping sharing forgets it.
        host.missing = None;
        host.failed = false;
        let report: FromAgent = serde_json::from_slice(&host.report().unwrap()).unwrap();
        assert!(matches!(report, FromAgent::Host { missing: None, .. }));
    }

    /// The Mac host without an account is not started (it would exit at
    /// once, again and again): the agent reports "needs setup" and waits
    /// for the identity directory to change or the daemon to say so.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_host_waiting_for_setup_is_not_started() {
        let root = tempfile::tempdir().unwrap();
        let identity = root.path().join("host");
        let mut host = Host {
            accepting: true,
            ..Host::default()
        };
        host.launch(&identity);
        assert!(host.child.is_none() && host.needs_setup && !host.failed);
        let report: FromAgent = serde_json::from_slice(&host.report().unwrap()).unwrap();
        assert!(matches!(
            report,
            FromAgent::Host {
                running: false,
                needs_setup: true,
                failed: false,
                missing: None,
                ..
            }
        ));
        host.launch(&identity);
        assert!(host.child.is_none() && host.needs_setup);
    }

    fn pipe_host() -> (Host, std::io::PipeWriter) {
        let (reader, writer) = std::io::pipe().unwrap();
        let host = Host {
            accepting: true,
            ready_pipe: Some(
                tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into()).unwrap(),
            ),
            ..Host::default()
        };
        (host, writer)
    }

    /// After `r` the host says what macOS allows, and as it exits why;
    /// the agent passes both on. A message split over reads waits for its
    /// rest.
    #[tokio::test]
    async fn the_host_says_what_it_may_do_and_why_it_stopped() {
        use std::io::Write;
        let (mut host, mut writer) = pipe_host();
        host.args = vec!["--listen".into(), "0.0.0.0:5000".into()];
        writer.write_all(&[b'r', PERMISSIONS, 0, 1]).unwrap();
        host.ready_pipe.as_ref().unwrap().readable().await.unwrap();
        assert!(host.take_ready(false));
        assert!(host.ready);
        assert_eq!(
            host.permissions,
            Some(Permissions {
                screen_recording: false,
                control: true
            })
        );
        let json = serde_json::to_vec(&HostError::from_error(&anyhow::anyhow!(
            "bind: Address already in use (os error 48)"
        )))
        .unwrap();
        let mut message = vec![FAILED];
        message.extend((json.len() as u32).to_be_bytes());
        message.extend(&json);
        // Half of it: nothing yet.
        writer.write_all(&message[..4]).unwrap();
        host.ready_pipe.as_ref().unwrap().readable().await.unwrap();
        assert!(!host.take_ready(false));
        assert!(host.error.is_none());
        writer.write_all(&message[4..]).unwrap();
        drop(writer);
        let report: FromAgent = {
            host.exited(Path::new("/nonexistent"));
            serde_json::from_slice(&host.report().unwrap()).unwrap()
        };
        let FromAgent::Host {
            error: Some(error), ..
        } = report
        else {
            panic!("no error passed on");
        };
        assert_eq!(error.problem, Problem::PortInUse { port: Some(5000) });
        // The next start that gets ready clears it.
        let (mut host2, mut writer) = pipe_host();
        host2.error = Some(error);
        writer.write_all(b"r").unwrap();
        host2.ready_pipe.as_ref().unwrap().readable().await.unwrap();
        assert!(host2.take_ready(false));
        assert!(host2.error.is_none());
    }

    #[test]
    fn messages_from_the_host_are_read_whole() {
        assert_eq!(parse_from_host(b""), None);
        assert_eq!(parse_from_host(b"r"), Some((FromHost::Ready, 1)));
        assert_eq!(parse_from_host(&[PERMISSIONS, 1]), None);
        assert_eq!(
            parse_from_host(&[PERMISSIONS, 1, 0, b'r']),
            Some((
                FromHost::Permissions(Permissions {
                    screen_recording: true,
                    control: false
                }),
                3
            ))
        );
        assert_eq!(
            parse_from_host(b"w"),
            Some((FromHost::Missing(Some(Missing::PipeWire)), 1))
        );
        // Words a newer host sends that this agent does not know: a reason
        // without words, not a lost message.
        let mut odd = vec![FAILED];
        odd.extend(2u32.to_be_bytes());
        odd.extend(b"{}");
        assert_eq!(
            parse_from_host(&odd),
            Some((FromHost::Failed(HostError::default()), 7))
        );
    }

    /// A host that crashes right after each start is started again a few
    /// times, then waits for a change or Try again, with a reason.
    #[test]
    fn a_host_crashing_right_after_its_start_stops_being_restarted() {
        let mut host = Host {
            accepting: true,
            ..Host::default()
        };
        for attempt in 1..=QUICK_EXITS {
            host.ready = true;
            host.started = Some(std::time::Instant::now());
            let again = host.exited(Path::new("/nonexistent"));
            assert_eq!(again, attempt < QUICK_EXITS, "attempt {attempt}");
        }
        assert!(host.failed);
        assert_eq!(host.error.as_ref().unwrap().problem, Problem::CrashLoop);
        // A host that ran a while resets the count.
        let mut host = Host {
            accepting: true,
            quick_exits: QUICK_EXITS - 1,
            ready: true,
            started: std::time::Instant::now().checked_sub(QUICK_EXIT * 2),
            ..Host::default()
        };
        assert!(host.exited(Path::new("/nonexistent")));
        assert_eq!(host.quick_exits, 0);
    }

    /// The wait for what a failed start needs ends with it: replacing or
    /// dropping it aborts the task (and its bus connection), so Start
    /// clicks do not pile them up.
    #[tokio::test]
    async fn a_dropped_wait_is_aborted() {
        let (sender, receiver) = oneshot::channel::<()>();
        let wait = AbortOnDrop(tokio::spawn(async move {
            let _sender = sender;
            std::future::pending::<()>().await
        }));
        drop(wait);
        // The aborted task drops the sender: the receiver hears of it.
        assert!(receiver.await.is_err());
    }

    /// Try again restarts the host as a stop and a start, which agents of
    /// every version know; the desktop's own user needs no password.
    #[tokio::test]
    async fn restarting_is_a_stop_and_a_start() {
        let (daemon, mut receiver) = test_daemon(false);
        handle(&daemon, &mut Call::Restart).await.unwrap();
        let configure = |message: Zeroizing<Vec<u8>>| match serde_json::from_slice(&message) {
            Ok(ToAgent::Configure { accepting, .. }) => accepting,
            _ => panic!("not a Configure"),
        };
        assert!(!configure(receiver.try_recv().unwrap()));
        assert!(configure(receiver.try_recv().unwrap()));
        assert_eq!(Call::Restart.action(true), Action::Status);
        assert_eq!(Call::Restart.action(false), Action::Service);
        // Sharing off: nothing to restart.
        daemon.lock().await.config.local.accepting = false;
        assert!(handle(&daemon, &mut Call::Restart).await.is_err());
    }

    #[test]
    fn open_waits_for_changes_are_limited() {
        let watchers = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let mine: Vec<_> = (0..WATCHERS_PER_USER)
            .map(|_| Watcher::take(&watchers, 501).unwrap())
            .collect();
        assert!(Watcher::take(&watchers, 501).is_none(), "one user's limit");
        let other = Watcher::take(&watchers, 502).unwrap();
        drop(mine);
        assert!(Watcher::take(&watchers, 501).is_some());
        drop(other);
        let all: Vec<_> = (0..WATCHERS)
            .map(|uid| Watcher::take(&watchers, uid as u32).unwrap())
            .collect();
        assert!(Watcher::take(&watchers, 9999).is_none(), "everyone's limit");
        drop(all);
        assert!(watchers.lock().unwrap().is_empty());
        assert!(first_generation() < GENERATIONS);
    }

    fn test_daemon(needs_setup: bool) -> (Arc<Mutex<Daemon>>, mpsc::Receiver<Zeroizing<Vec<u8>>>) {
        let (sender, receiver) = mpsc::channel(4);
        let daemon = Daemon {
            private: true,
            local_path: PathBuf::new(),
            config: Config {
                system: SystemConfig::default(),
                local: Local::default(),
            },
            agent: Some(AgentLink {
                uid: 501,
                user: "ej".into(),
                generation: 1,
                sender,
                running: false,
                needs_setup,
                failed: false,
                missing: None,
                error: None,
                permissions: None,
                waiting: HashMap::new(),
            }),
            next: 0,
            changes: tokio::sync::watch::channel(0).0,
            watchers: Default::default(),
        };
        (Arc::new(Mutex::new(daemon)), receiver)
    }

    #[tokio::test]
    async fn the_daemon_shows_a_host_waiting_for_setup() {
        let (daemon, _receiver) = test_daemon(true);
        let state = daemon.lock().await.state();
        assert!(state.needs_setup && !state.host_running && !state.host_failed);
        // Older agents and daemons leave the new fields out.
        let old: FromAgent = serde_json::from_str(r#"{"Host":{"running":true}}"#).unwrap();
        assert!(matches!(
            old,
            FromAgent::Host {
                running: true,
                needs_setup: false,
                failed: false,
                missing: None,
                ..
            }
        ));
        let mut json = serde_json::to_value(&state).unwrap();
        for key in [
            "needs_setup",
            "host_failed",
            "host_missing",
            "generation",
            "version",
        ] {
            json.as_object_mut().unwrap().remove(key);
        }
        let old: State = serde_json::from_value(json).unwrap();
        assert!(!old.needs_setup && old.generation == 0 && old.version.is_none());
        assert_eq!(state.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
        daemon.lock().await.agent = None;
        assert!(!daemon.lock().await.state().needs_setup);
    }

    /// `WaitChange` answers on the next change, not before, and not on a
    /// timer.
    #[tokio::test]
    async fn waiting_for_a_change_ends_with_the_change() {
        let (daemon, _receiver) = test_daemon(false);
        let mut call = Call::WaitChange { generation: 0 };
        let mut waiting = std::pin::pin!(handle(&daemon, &mut call));
        assert!((&mut waiting).now_or_never().is_none());
        daemon.lock().await.changed();
        let reply = waiting.await.unwrap();
        assert_eq!(reply.state.unwrap().generation, 1);
        // An old generation answers at once.
        let mut call = Call::WaitChange { generation: 0 };
        assert!(handle(&daemon, &mut call).now_or_never().is_some());
    }

    #[tokio::test]
    async fn account_ready_wakes_only_an_agent_waiting_for_setup() {
        let (daemon, mut receiver) = test_daemon(true);
        handle(&daemon, &mut Call::AccountReady).await.unwrap();
        let message = receiver.try_recv().unwrap();
        assert!(matches!(
            serde_json::from_slice(&message).unwrap(),
            ToAgent::Recheck
        ));
        let (daemon, mut receiver) = test_daemon(false);
        handle(&daemon, &mut Call::AccountReady).await.unwrap();
        assert!(
            receiver.try_recv().is_err(),
            "an older agent would not know it"
        );
        assert_eq!(Call::AccountReady.action(false), Action::Status);
        assert_eq!(
            Call::WaitChange { generation: 0 }.action(false),
            Action::Status
        );
    }
}

#[cfg(test)]
mod prometheus_tests {
    use super::*;

    /// Configurations from before the setting still load (it is off), and
    /// the setting reaches the host as `--prometheus ADDRESS`, loopback only.
    #[test]
    fn the_prometheus_setting_round_trips() {
        let old_system: SystemConfig =
            serde_json::from_str(r#"{"settings": {"listen": "127.0.0.1:4443"}}"#).unwrap();
        let old_local: Local =
            serde_json::from_str(r#"{"accepting": true, "overrides": {}}"#).unwrap();
        let config = Config {
            system: old_system,
            local: old_local,
        };
        assert!(!config.args().iter().any(|a| a.starts_with("--prometheus")));
        let shown = config.settings();
        let row = shown.iter().find(|s| s.key == "prometheus").unwrap();
        assert_eq!((row.kind.as_str(), &row.value), ("metrics", &Value::Null));
        for (value, args) in [
            (serde_json::json!(true), Some("127.0.0.1:14480")),
            (serde_json::json!("on"), Some("127.0.0.1:14480")),
            (serde_json::json!("[::1]:9999"), Some("[::1]:9999")),
            (serde_json::json!("off"), None),
            (serde_json::json!(false), None),
        ] {
            validate("prometheus", &value).unwrap();
            let mut local = Local::default();
            local.overrides.insert("prometheus".into(), value.clone());
            let saved: Local =
                serde_json::from_slice(&serde_json::to_vec(&local).unwrap()).unwrap();
            let config = Config {
                system: SystemConfig::default(),
                local: saved,
            };
            let given = config
                .args()
                .into_iter()
                .find_map(|a| a.strip_prefix("--prometheus=").map(str::to_owned));
            assert_eq!(given.as_deref(), args, "{value}");
        }
        for value in ["0.0.0.0:14480", "192.168.1.2:14480", "--input"] {
            assert!(
                validate("prometheus", &serde_json::json!(value)).is_err(),
                "{value}"
            );
        }
        // host-admin config prometheus on|off|ADDRESS
        for text in ["on", "off", "127.0.0.1:14490", "true"] {
            let Call::SetConfig {
                value: Some(value), ..
            } = config_call(Some("prometheus"), Some(text), false).unwrap()
            else {
                panic!("{text}");
            };
            validate("prometheus", &value).unwrap();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn config(system: &str, local: &str) -> Config {
        Config {
            system: serde_json::from_str(system).unwrap(),
            local: serde_json::from_str(local).unwrap(),
        }
    }

    #[test]
    fn local_overrides_win_unless_the_system_forbids_them() {
        let system = r#"{"settings": {"listen": "0.0.0.0:4443", "max_sessions": 8, "clipboard": true},
                         "extra_args": ["--wake-relay"]}"#;
        let local = r#"{"overrides": {"max_sessions": 2, "audio_source": "out.monitor", "clipboard": false}}"#;
        let layered = config(system, local);
        assert_eq!(
            layered.args(),
            [
                "--listen",
                "0.0.0.0:4443",
                "--audio-source",
                "out.monitor",
                "--max-sessions",
                "2",
                "--wake-relay"
            ]
        );
        let changed: Vec<_> = layered
            .settings()
            .into_iter()
            .filter(|s| s.changed)
            .map(|s| s.key)
            .collect();
        assert_eq!(changed, ["audio_source", "clipboard", "max_sessions"]);
        let locked = config(
            &system.replace("{\"settings\"", "{\"local_overrides\": false, \"settings\""),
            local,
        );
        assert_eq!(
            locked.args(),
            [
                "--listen",
                "0.0.0.0:4443",
                "--clipboard",
                "--max-sessions",
                "8",
                "--wake-relay"
            ]
        );
        assert!(locked.settings().iter().all(|s| !s.changed));
    }

    #[test]
    fn settings_cannot_smuggle_host_options() {
        for (key, value) in [
            ("listen", serde_json::json!("not an address")),
            ("audio_source", serde_json::json!("--pairing-file")),
            ("audio_source", serde_json::json!("a\nb")),
            ("max_sessions", serde_json::json!(9)),
            ("max_sessions", serde_json::json!("8")),
            ("virtual_display", serde_json::json!("sometimes")),
            ("clipboard", serde_json::json!("yes")),
            ("extra_args", serde_json::json!(["--input"])),
        ] {
            assert!(validate(key, &value).is_err(), "{key} {value}");
        }
        assert!(validate("listen", &serde_json::json!("0.0.0.0:4443")).is_ok());
        assert!(validate("privacy_mode", &serde_json::json!("request")).is_ok());
    }

    #[test]
    fn a_stop_for_an_account_change_reaches_the_agent_and_older_ones_read_it() {
        let message = serde_json::to_vec(&ToAgent::Configure {
            accepting: false,
            args: Vec::new(),
            account_changed: true,
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_slice(&message).unwrap(),
            ToAgent::Configure {
                accepting: false,
                account_changed: true,
                ..
            }
        ));
        // From a daemon that predates it: a plain stop.
        let older = br#"{"Configure":{"accepting":false,"args":[]}}"#;
        assert!(matches!(
            serde_json::from_slice(older).unwrap(),
            ToAgent::Configure {
                account_changed: false,
                ..
            }
        ));
        assert_ne!(ACCOUNT_CHANGED, libc::SIGKILL);
        #[cfg(target_os = "macos")]
        assert_eq!(ACCOUNT_CHANGED, libc::SIGUSR1);
    }

    #[test]
    fn each_request_needs_the_right_authorization() {
        let host = |request| Call::Host(request);
        assert_eq!(Call::State.action(false), Action::Status);
        assert_eq!(host(Request::Status).action(false), Action::Status);
        assert_eq!(Call::SetAccepting(false).action(true), Action::Service);
        assert_eq!(Call::StopForAccount.action(true), Action::Service);
        assert_eq!(Call::StopForAccount.action(false), Action::Service);
        assert_eq!(
            Call::SetConfig {
                key: "listen".into(),
                value: None
            }
            .action(true),
            Action::Configure
        );
        // The desktop's owner answers their own guests; anybody else needs
        // an administrator.
        assert_eq!(
            host(Request::AnswerGuest { id: 1, allow: true }).action(true),
            Action::Sessions
        );
        assert_eq!(
            host(Request::AnswerGuest { id: 1, allow: true }).action(false),
            Action::SessionsOther
        );
        // Accounts and devices always need an administrator.
        for owner in [true, false] {
            assert_eq!(
                host(Request::DisablePassword).action(owner),
                Action::Accounts
            );
            assert_eq!(
                host(Request::RevokeAllDevices).action(owner),
                Action::Accounts
            );
            assert_eq!(
                host(Request::SetPassword {
                    username: "a".into(),
                    password: "b".into()
                })
                .action(owner),
                Action::Accounts
            );
        }
    }

    #[test]
    fn allowed_users_by_group() {
        let uid = unsafe { libc::geteuid() };
        let user = username(uid).unwrap();
        let primary = unsafe {
            let entry = libc::getgrgid(libc::getegid());
            assert!(!entry.is_null());
            std::ffi::CStr::from_ptr((*entry).gr_name)
                .to_string_lossy()
                .into_owned()
        };
        assert!(in_groups(&user, uid, std::slice::from_ref(&primary)));
        assert!(in_groups(
            &user,
            uid,
            &["no-such-group-teleport-test".into(), primary]
        ));
        assert!(!in_groups(
            &user,
            uid,
            &["no-such-group-teleport-test".into()]
        ));
        assert!(!in_groups(&user, uid, &[]));
        let config: SystemConfig = serde_json::from_str(r#"{"groups": ["teleport"]}"#).unwrap();
        assert_eq!(config.groups, ["teleport"]);
        assert!(config.users.is_empty());
    }
}
