//! Authentication for explicitly started direct shares. A stable certificate
//! does not enable a login method or make a one-time pairing token persistent.
use crate::{access, identity, pairing, protocol::Pairing};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use zeroize::Zeroizing;

#[derive(clap::Args, Default)]
#[group(skip)]
pub struct Options {
    /// Keep this host's TLS identity in a private local directory.
    #[arg(long)]
    identity_dir: Option<PathBuf>,
    /// Enable this host's existing Teleport account and password-enrolled devices.
    #[arg(long, requires = "identity_dir", conflicts_with_all = ["pair", "set_password"])]
    password_login: bool,
    /// Create or replace this host's Teleport account and revoke password devices.
    /// Prompts for a new passphrase locally. Never supply a password on the command line.
    #[arg(
        long,
        value_name = "USERNAME",
        requires = "identity_dir",
        conflicts_with = "pair"
    )]
    set_password: Option<String>,
}

impl Options {
    /// The identity directory, when there is one (`--identity-dir`).
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    pub fn identity_dir(&self) -> Option<&std::path::Path> {
        self.identity_dir.as_deref()
    }

    fn validate(&self, pair: bool) -> Result<()> {
        ensure!(
            [pair, self.password_login, self.set_password.is_some()]
                .into_iter()
                .filter(|v| *v)
                .count()
                == 1,
            "choose exactly one of --pair, --password-login or --set-password USERNAME"
        );
        ensure!(
            pair || self.identity_dir.is_some(),
            "account login requires --identity-dir"
        );
        if let Some(name) = &self.set_password {
            access::validate_username(name)?;
        }
        Ok(())
    }
}

enum Gate {
    Code {
        token: String,
        _enrollment: pairing::Enrollment,
    },
    Password {
        state: Arc<access::ServerState>,
        listener: tokio::task::JoinHandle<()>,
    },
}

pub struct Access {
    gate: Gate,
}

impl Drop for Access {
    fn drop(&mut self) {
        if let Gate::Password { listener, .. } = &self.gate {
            listener.abort();
        }
    }
}

impl Access {
    /// Check once at admission. Single-use credentials are consumed here.
    pub fn authorized(&self, path: &str) -> bool {
        let Some(value) = path.strip_prefix("/teleport/") else {
            return false;
        };
        match &self.gate {
            Gate::Code { token, .. } => {
                !token.is_empty() && bool::from(value.as_bytes().ct_eq(token.as_bytes()))
            }
            Gate::Password { state, .. } => state.accept_password_login(value),
        }
    }
}

// A single process owns the account database and the persistent attempt budget.
// Keep the lock through shutdown of every in-flight enrollment.
fn lock_database(dir: &std::path::Path) -> Result<fs::File> {
    try_lock_database(dir)?.context("another direct host is using this identity")
}

/// The database lock, or `None` while another process (the running host)
/// holds it.
fn try_lock_database(dir: &std::path::Path) -> Result<Option<fs::File>> {
    let path = dir.join("direct-host.lock");
    if !path.try_exists()? {
        identity::write_new(&path, b"")?;
    }
    identity::private_file(&path)?;
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Whether another process (a host) holds `dir`'s account database.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn database_busy(dir: &Path) -> bool {
    let path = dir.join("direct-host.lock");
    fs::OpenOptions::new()
        .read(true)
        .open(path)
        .is_ok_and(|file| matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)))
}

/// Block until no process holds `dir`'s account database: the lock's
/// release (the holder's exit) ends the wait.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn wait_database_free(dir: &Path) -> Result<()> {
    let file = fs::OpenOptions::new()
        .read(true)
        .open(dir.join("direct-host.lock"))?;
    file.lock()?;
    Ok(())
}

/// The username of the Teleport account kept in `dir`, read without
/// creating or locking anything. `None` when there is no account (or no
/// database yet): the host cannot start with `--password-login`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn stored_account(dir: &Path) -> Result<Option<String>> {
    #[derive(serde::Deserialize)]
    struct Stored {
        #[serde(default)]
        account: Option<Account>,
    }
    #[derive(serde::Deserialize)]
    struct Account {
        username: String,
    }
    let path = dir.join("access.json");
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    ensure!(data.len() <= 256 * 1024, "access database too large");
    let stored: Stored = serde_json::from_slice(&data)
        .with_context(|| format!("invalid access database {}", path.display()))?;
    match stored.account {
        Some(account) => {
            access::validate_username(&account.username)?;
            Ok(Some(account.username))
        }
        None => Ok(None),
    }
}

/// The host fingerprint guests compare when they pair: SHA-256 of the
/// identity's certificate, as the host reports it. `None` before the
/// identity exists (it is created with the account).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn fingerprint(dir: &Path) -> Result<Option<String>> {
    let certificate = dir.join("certificate.pem");
    if !certificate.try_exists()? {
        return Ok(None);
    }
    let der = identity::read_pem(&certificate, "CERTIFICATE")?;
    Ok(Some(
        ring::digest::digest(&ring::digest::SHA256, &der)
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    ))
}

/// What became of `save_account`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub enum Saved {
    Saved,
    /// The running host holds the database: stop it first, then try again.
    Busy,
}

/// Create or replace the Teleport account in `dir`, as `--set-password`
/// does (the same checks; password devices are revoked), without a prompt.
/// Creates the host identity first if there is none. The caller keeps the
/// password in zeroizing memory.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn save_account(dir: &Path, username: &str, password: &str) -> Result<Saved> {
    access::validate_username(username)?;
    access::validate_password(password)?;
    identity::open(dir)?;
    let fingerprint = fingerprint(dir)?.context("missing host certificate")?;
    let Some(_lock) = try_lock_database(dir)? else {
        return Ok(Saved::Busy);
    };
    let pairing = Pairing {
        // As `start`: never the persistent host's shared token.
        token: identity::token(),
        fingerprint,
        device_key: None,
    };
    access::ServerState::open(dir, pairing)?.set_password(username, password)?;
    Ok(Saved::Saved)
}

fn set_password(state: &access::ServerState, name: &str) -> Result<()> {
    let first = Zeroizing::new(rpassword::prompt_password("New Teleport passphrase: ")?);
    access::validate_password(&first)?;
    let second = Zeroizing::new(rpassword::prompt_password("Confirm passphrase: ")?);
    ensure!(first == second, "passphrases do not match");
    state.set_password(name, &first)
}

async fn accept_logins(listener: TcpListener, state: Arc<access::ServerState>, _lock: fs::File) {
    let mut pending = FuturesUnordered::new();
    loop {
        tokio::select! {
            result = listener.accept(), if pending.len() < 8 => match result {
                Ok((stream, peer)) => pending.push(access::handle(stream, peer.ip(), state.clone())),
                Err(error) => {
                    tracing::warn!(%error, "password listener stopped");
                    return;
                }
            },
            Some(result) = pending.next(), if !pending.is_empty() => {
                if result.is_err() {
                    tracing::debug!("password enrollment refused");
                }
            }
        }
    }
}

pub async fn start(
    mut config: moq_native::ServerConfig,
    options: &Options,
    pair: bool,
    display: impl FnOnce(SocketAddr, &str),
) -> Result<(moq_native::Server, Access)> {
    options.validate(pair)?;
    if let Some(dir) = &options.identity_dir {
        let identity = identity::open(dir)?;
        config.tls.cert = vec![identity.certificate];
        config.tls.key = vec![identity.key];
    } else {
        config.tls.generate = vec!["teleport.local".into()];
    }
    let server = config.init()?;
    let address = server.local_addr()?;
    let pairing = Pairing {
        // Never use the persistent host's shared token for either portable mode.
        token: identity::token(),
        fingerprint: server
            .certificates()
            .fingerprints()
            .first()
            .context("missing host certificate")?
            .clone(),
        device_key: None,
    };
    println!("Host fingerprint: {}", pairing.fingerprint);
    let gate = if pair {
        let enrollment = pairing::enroll(address, pairing.clone(), None, |code| {
            display(address, code)
        })
        .await?;
        Gate::Code {
            token: pairing.token,
            _enrollment: enrollment,
        }
    } else {
        let dir = options
            .identity_dir
            .as_deref()
            .context("missing identity directory")?;
        let lock = lock_database(dir)?;
        let state = access::ServerState::open(dir, pairing)?;
        let listener = TcpListener::bind(address)
            .await
            .context("cannot bind TCP for password enrollment")?;
        if let Some(name) = &options.set_password {
            set_password(&state, name)?;
        } else {
            ensure!(
                state.status().username.is_some(),
                "no Teleport account configured, use --set-password USERNAME"
            );
        }
        let listener = tokio::spawn(accept_logins(listener, state.clone(), lock));
        Gate::Password { state, listener }
    };
    Ok((server, Access { gate }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_cli_rejects_mixed_access_modes() {
        use clap::Parser;
        #[derive(Parser)]
        struct Host {
            #[command(flatten)]
            options: crate::direct_host::Options,
        }
        assert!(Host::try_parse_from(["host", "--pair"]).is_ok());
        assert!(Host::try_parse_from(["host", "--password-login"]).is_err());
        let args = ["host", "--identity-dir", "private", "--password-login"];
        assert!(Host::try_parse_from(args).is_ok());
        assert!(Host::try_parse_from(args.into_iter().chain(["--pair"])).is_err());
        assert!(Host::try_parse_from(args.into_iter().chain(["--set-password", "user"])).is_err());
    }

    #[test]
    fn access_is_an_explicit_choice() {
        let mut options = Options::default();
        assert!(options.validate(false).is_err());
        assert!(options.validate(true).is_ok());
        options.password_login = true;
        assert!(options.validate(true).is_err());
        assert!(options.validate(false).is_err());
        options.identity_dir = Some(PathBuf::from("host"));
        assert!(options.validate(false).is_ok());
        options.set_password = Some("test".into());
        assert!(options.validate(false).is_err());
        options.password_login = false;
        assert!(options.validate(false).is_ok());
        assert!(options.validate(true).is_err());
        options.set_password = Some("bad username".into());
        assert!(options.validate(false).is_err());
    }

    fn config() -> moq_native::ServerConfig {
        let mut config = moq_native::ServerConfig::default();
        config.bind = Some("127.0.0.1:0".into());
        config
    }

    #[tokio::test]
    async fn password_device_persists_without_enabling_legacy_access() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("host");
        let host = identity::open(&dir)?;
        let pairing = Pairing {
            fingerprint: "a".repeat(64),
            token: host.token,
            device_key: None,
        };
        let password = Zeroizing::new(identity::token());
        let state = access::ServerState::open(&dir, pairing.clone())?;
        state.set_password("studio", &password)?;
        let (client, server) = tokio::io::duplex(8192);
        let (result, login) = tokio::join!(
            access::handle(server, "127.0.0.1".parse()?, state.clone()),
            access::login_relayed(client, "studio", &password, "client")
        );
        result?;
        let saved = login?;
        drop(state);
        let state = access::ServerState::open(&dir, pairing.clone())?;
        assert!(state.accept_password_login(&saved.token));
        assert!(!state.accept_password_login(&pairing.token));
        state.disable_password()?;
        assert!(!state.accept_password_login(&saved.token));
        identity::private_file(&dir.join("access.json"))?;
        Ok(())
    }

    /// The launcher's account setup: the same account `--set-password`
    /// writes, readable without the host, refused while the host runs.
    #[tokio::test]
    async fn account_saved_without_a_prompt_signs_in() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("host");
        assert_eq!(stored_account(&dir)?, None);
        assert_eq!(fingerprint(&dir)?, None);
        // Checked before anything is written.
        assert!(save_account(&dir, "studio", "short").is_err());
        assert!(save_account(&dir, "bad name", "a strong passphrase here").is_err());
        assert!(!dir.exists());
        let password = Zeroizing::new("correct horse battery staple".to_owned());
        assert_eq!(save_account(&dir, "studio", &password)?, Saved::Saved);
        assert_eq!(stored_account(&dir)?.as_deref(), Some("studio"));
        let fingerprint = fingerprint(&dir)?.context("fingerprint")?;
        assert!(fingerprint.len() == 64 && fingerprint.bytes().all(|b| b.is_ascii_hexdigit()));
        identity::private_file(&dir.join("access.json"))?;
        // The host opens the database with the fingerprint it serves.
        let pairing = Pairing {
            token: identity::token(),
            fingerprint,
            device_key: None,
        };
        let state = access::ServerState::open(&dir, pairing)?;
        let (client, server) = tokio::io::duplex(8192);
        let (result, login) = tokio::join!(
            access::handle(server, "127.0.0.1".parse()?, state.clone()),
            access::login_relayed(client, "studio", &password, "client")
        );
        result?;
        login?;
        drop(state);
        // A running host holds the database: nothing is changed.
        let lock = lock_database(&dir)?;
        assert_eq!(
            save_account(&dir, "other", "another strong passphrase")?,
            Saved::Busy
        );
        assert_eq!(stored_account(&dir)?.as_deref(), Some("studio"));
        assert!(database_busy(&dir));
        // Waiting for the database ends with the holder letting go.
        let waiter = {
            let dir = dir.clone();
            std::thread::spawn(move || wait_database_free(&dir))
        };
        drop(lock);
        waiter.join().unwrap()?;
        assert!(!database_busy(&dir));
        assert_eq!(
            save_account(&dir, "other", "another strong passphrase")?,
            Saved::Saved
        );
        assert_eq!(stored_account(&dir)?.as_deref(), Some("other"));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires local TCP and UDP sockets"]
    async fn code_and_password_modes_do_not_share_grants() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("host");
        let mut options = Options {
            identity_dir: Some(dir.clone()),
            ..Default::default()
        };
        let mut code = String::new();
        let (server, access) = start(config(), &options, true, |_, v| code = v.to_owned()).await?;
        let address = server.local_addr()?.to_string();
        let paired = pairing::pair(&address, &code).await?;
        let code_path = format!("/teleport/{}", paired.token);
        assert!(access.authorized(&code_path));
        for path in [
            "/teleport/",
            "/other/secret",
            "/teleport/secret/",
            "/teleport/SECRET",
        ] {
            assert!(!access.authorized(path));
        }
        drop((access, server));
        options.password_login = true;
        assert!(
            start(config(), &options, false, |_, _| panic!())
                .await
                .is_err()
        );
        let password = identity::token();
        let state = access::ServerState::open(&dir, paired.clone())?;
        state.set_password("studio", &password)?;
        let other = state.enroll_device("unrelated", None)?;
        drop(state);
        let (server, access) = start(config(), &options, false, |_, _| panic!()).await?;
        assert!(!access.authorized(&code_path));
        assert!(!access.authorized(&format!("/teleport/{}", other.pairing.token)));
        assert!(!access.authorized(&format!("/teleport/{}", identity::open(&dir)?.token)));
        assert!(lock_database(&dir).is_err());
        let address = server.local_addr()?.to_string();
        assert!(
            access::login(&address, "studio", "incorrect password", "client")
                .await
                .is_err()
        );
        let once = access::login_once(&address, "studio", &password, "client").await?;
        let once_path = format!("/teleport/{}", once.token);
        assert!(access.authorized(&once_path));
        assert!(!access.authorized(&once_path));
        let saved = access::login(&address, "studio", &password, "client").await?;
        assert_eq!(saved.fingerprint, paired.fingerprint);
        assert!(saved.device_key.is_some());
        let saved_path = format!("/teleport/{}", saved.token);
        assert!(access.authorized(&saved_path));
        assert!(!access.authorized(&format!("{saved_path}/")));
        let database = fs::read_to_string(dir.join("access.json"))?;
        assert!(!database.contains(&password) && !database.contains(&saved.token));
        drop((access, server));
        tokio::task::yield_now().await;
        let (server, access) = start(config(), &options, false, |_, _| panic!()).await?;
        assert!(access.authorized(&saved_path));
        let Gate::Password { state, .. } = &access.gate else {
            unreachable!()
        };
        state.set_password("studio", &identity::token())?;
        assert!(!access.authorized(&saved_path));
        drop((access, server));
        options.password_login = false;
        let (_, access) = start(config(), &options, true, |_, _| {}).await?;
        assert!(!access.authorized(&saved_path));
        assert!(!access.authorized(&code_path));
        Ok(())
    }
}
