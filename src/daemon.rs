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
#[cfg_attr(target_os = "linux", path = "daemon/linux.rs")]
#[cfg_attr(target_os = "macos", path = "daemon/macos.rs")]
mod platform;
use anyhow::{Context, Result, ensure};
use clap::Args;
#[cfg(target_os = "macos")]
pub use platform::{
    AdminOptions, ServiceCommand, admin_command, default_identity, install_from_app,
    service_command,
};
use platform::{KEYS, Request};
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
    /// Override one setting locally; `None` returns it to the system's value.
    SetConfig {
        key: String,
        value: Option<Value>,
    },
}
impl Call {
    /// The authorization a call needs. `owner`: the caller is the user
    /// whose desktop the host shares.
    pub fn action(&self, owner: bool) -> Action {
        match self {
            Self::State => Action::Status,
            Self::SetAccepting(_) => Action::Service,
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
    /// Whether local changes to settings are allowed at all.
    pub local_overrides: bool,
    pub settings: Vec<Setting>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Setting {
    pub key: String,
    pub label: String,
    /// "address", "text", "number", "flag" or "choice".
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
    Number { min: u64, max: u64 },
    Flag,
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
    },
    /// This user's session may not run the host; do not try again.
    Refused {
        reason: String,
    },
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
    waiting: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
}

struct Daemon {
    private: bool,
    local_path: PathBuf,
    config: Config,
    agent: Option<AgentLink>,
    next: u64,
}
impl Daemon {
    fn state(&self) -> State {
        State {
            accepting: self.config.local.accepting,
            user: self.agent.as_ref().map(|a| a.user.clone()),
            host_running: self.agent.as_ref().is_some_and(|a| a.running),
            needs_setup: self.agent.as_ref().is_some_and(|a| a.needs_setup),
            local_overrides: self.config.local_overrides(),
            settings: self.config.settings(),
        }
    }
    fn configure(&self) -> Result<Zeroizing<Vec<u8>>> {
        Ok(Zeroizing::new(serde_json::to_vec(&ToAgent::Configure {
            accepting: self.config.local.accepting,
            args: self.config.args(),
        })?))
    }
    /// Tell the connected agent about a change.
    async fn push(&self) {
        if let (Some(agent), Ok(message)) = (&self.agent, self.configure()) {
            let _ = agent.sender.send(message).await;
        }
    }
}

fn username(uid: u32) -> Option<String> {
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
    let (private, owner) = {
        let daemon = daemon.lock().await;
        (
            daemon.private,
            daemon
                .agent
                .as_ref()
                .is_some_and(|a| a.uid == credentials.uid()),
        )
    };
    let action = call.action(owner);
    match authorized(private, credentials.pid(), credentials.uid(), token, action).await {
        Ok(true) => match handle(&daemon, &mut call).await {
            Ok(handled) => reply = handled,
            Err(error) => reply.error = Some(format!("{error:#}")),
        },
        Ok(false) => {
            reply.denied = true;
            reply.error = Some("Not authorized. No change was made.".into());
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
        Call::SetAccepting(accepting) => {
            let mut daemon = daemon.lock().await;
            daemon.config.local.accepting = *accepting;
            save_local(&daemon.local_path, &daemon.config.local)?;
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
        sender.send(daemon.configure()?).await.ok();
        daemon.agent = Some(AgentLink {
            uid,
            user: user.clone(),
            generation,
            sender,
            running: false,
            needs_setup: false,
            waiting: HashMap::new(),
        });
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
                } => {
                    let mut daemon = daemon.lock().await;
                    if let Some(agent) =
                        daemon.agent.as_mut().filter(|a| a.generation == generation)
                    {
                        agent.running = running;
                        agent.needs_setup = needs_setup;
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

/// How often a host that waits for setup checks again. The check reads one
/// small file; nothing is logged until the answer changes.
const SETUP_CHECK: Duration = Duration::from_secs(5);
/// When a host that exited, or failed to start, is started again.
const RESTART: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Host {
    child: Option<tokio::process::Child>,
    args: Vec<String>,
    accepting: bool,
    /// When a crashed host may be started again, or a waiting one checked.
    retry: Option<tokio::time::Instant>,
    /// Not started: this computer is not set up yet (`platform::needs_setup`).
    needs_setup: bool,
}

impl Host {
    async fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Some(pid) = child.id() {
                // The host ends its sessions and restores monitors on SIGTERM.
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            }
            if tokio::time::timeout(Duration::from_secs(10), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
        }
    }
    fn start(&mut self, identity: &Path) -> Result<()> {
        let child = tokio::process::Command::new(crate::self_exe()?)
            .args(platform::host_arguments(&self.args, identity))
            .kill_on_drop(true)
            .spawn()
            .context("start the host")?;
        self.child = Some(child);
        self.retry = None;
        Ok(())
    }
    /// Start the host, unless this computer is not set up for it yet: then
    /// say so once and check again every `SETUP_CHECK`. The daemon learns
    /// either from the next report.
    fn launch(&mut self, identity: &Path, now: tokio::time::Instant) {
        if let Some(hint) = platform::needs_setup(identity) {
            if !self.needs_setup {
                tracing::warn!("not starting the host: {hint}");
                self.needs_setup = true;
            }
            self.retry = Some(now + SETUP_CHECK);
            return;
        }
        if std::mem::take(&mut self.needs_setup) {
            tracing::info!("this computer is set up now; starting the host");
        }
        if let Err(error) = self.start(identity) {
            tracing::error!("{error:#}");
            self.retry = Some(now + RESTART);
        }
    }
    /// The host exited at `now`: when to start it again.
    fn exited(&mut self, now: tokio::time::Instant) {
        self.child = None;
        if self.accepting {
            self.retry = Some(now + RESTART);
        }
    }
    fn report(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&FromAgent::Host {
            running: self.child.is_some(),
            needs_setup: self.needs_setup,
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
        platform::user_log()?;
    }
    let identity = match options.identity_dir {
        Some(directory) => directory,
        None => platform::default_identity()?,
    };
    let socket = options.runtime_dir.join("agent.sock");
    let mut host = Host::default();
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        let link = async {
            let stream = UnixStream::connect(&socket)
                .await
                .with_context(|| format!("connect to {}", socket.display()))?;
            serve_daemon(stream, &identity, &mut host).await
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
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = terminate.recv() => break,
        }
    }
    host.stop().await;
    Ok(())
}

async fn serve_daemon(stream: UnixStream, identity: &Path, host: &mut Host) -> Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let (sender, mut outgoing) = mpsc::channel::<Vec<u8>>(16);
    sender.send(host.report()?).await.ok();
    loop {
        let exited = async {
            match host.child.as_mut() {
                Some(child) => child.wait().await,
                None => std::future::pending().await,
            }
        };
        let retry = async {
            match host.retry {
                Some(when) => tokio::time::sleep_until(when).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            frame = read_frame(&mut reader) => {
                let frame = frame?;
                match serde_json::from_slice(&frame)? {
                    ToAgent::Refused { reason } => return Err(Refused(reason).into()),
                    ToAgent::Configure { accepting, args } => {
                        let restart = args != host.args;
                        host.accepting = accepting;
                        host.args = args;
                        if !accepting || restart {
                            host.stop().await;
                        }
                        if !accepting {
                            host.needs_setup = false;
                            host.retry = None;
                        }
                        if accepting && host.child.is_none() {
                            host.launch(identity, tokio::time::Instant::now());
                        }
                        sender.send(host.report()?).await.ok();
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
            status = exited => {
                tracing::warn!("the host exited: {status:?}");
                host.exited(tokio::time::Instant::now());
                sender.send(host.report()?).await.ok();
            }
            _ = retry => {
                host.retry = None;
                if host.accepting && host.child.is_none() {
                    let waiting = host.needs_setup;
                    host.launch(identity, tokio::time::Instant::now());
                    // Still waiting for setup: nothing new to report.
                    if !(waiting && host.needs_setup) {
                        sender.send(host.report()?).await.ok();
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------ client

/// The daemon's runtime directory, when a daemon serves this computer.
pub fn directory() -> Option<PathBuf> {
    let directory = std::env::var_os("TELEPORT_DAEMON_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| RUNTIME_DIR.into());
    directory.join("admin.sock").exists().then_some(directory)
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

/// `call` for a request built by reference (see `host_admin::send`).
pub fn call_value(directory: &Path, call: &impl Serialize) -> Result<Reply> {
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
    stream.set_read_timeout(Some(PROMPT + Duration::from_secs(30)))?;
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
    use tokio::time::Instant;

    #[test]
    fn an_exited_host_is_started_again_while_accepting() {
        let now = Instant::now();
        let mut host = Host {
            accepting: true,
            ..Host::default()
        };
        host.exited(now);
        assert_eq!(host.retry, Some(now + RESTART));
        host.accepting = false;
        host.retry = None;
        host.exited(now);
        assert_eq!(host.retry, None);
    }

    /// The Mac host without an account is not started (it would exit at
    /// once, again and again): the agent reports "needs setup", checks
    /// again later, and the daemon's state says so.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_host_waiting_for_setup_is_not_started() {
        let root = tempfile::tempdir().unwrap();
        let identity = root.path().join("host");
        let now = Instant::now();
        let mut host = Host {
            accepting: true,
            ..Host::default()
        };
        host.launch(&identity, now);
        assert!(host.child.is_none() && host.needs_setup);
        assert_eq!(host.retry, Some(now + SETUP_CHECK));
        let report: FromAgent = serde_json::from_slice(&host.report().unwrap()).unwrap();
        assert!(matches!(
            report,
            FromAgent::Host {
                running: false,
                needs_setup: true
            }
        ));
        // Still no account: the same state, the next check scheduled.
        let next = now + SETUP_CHECK;
        host.launch(&identity, next);
        assert!(host.child.is_none() && host.needs_setup);
        assert_eq!(host.retry, Some(next + SETUP_CHECK));
    }

    #[test]
    fn the_daemon_shows_a_host_waiting_for_setup() {
        let (sender, _receiver) = mpsc::channel(1);
        let mut daemon = Daemon {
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
                needs_setup: true,
                waiting: HashMap::new(),
            }),
            next: 0,
        };
        let state = daemon.state();
        assert!(state.needs_setup && !state.host_running);
        // Older agents and daemons leave it out: not waiting.
        let old: FromAgent = serde_json::from_str(r#"{"Host":{"running":true}}"#).unwrap();
        assert!(matches!(
            old,
            FromAgent::Host {
                running: true,
                needs_setup: false
            }
        ));
        let mut json = serde_json::to_value(&state).unwrap();
        json.as_object_mut().unwrap().remove("needs_setup");
        assert!(!serde_json::from_value::<State>(json).unwrap().needs_setup);
        daemon.agent = None;
        assert!(!daemon.state().needs_setup);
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
    fn each_request_needs_the_right_authorization() {
        let host = |request| Call::Host(request);
        assert_eq!(Call::State.action(false), Action::Status);
        assert_eq!(host(Request::Status).action(false), Action::Status);
        assert_eq!(Call::SetAccepting(false).action(true), Action::Service);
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
