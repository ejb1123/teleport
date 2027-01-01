//! Locally trusted host profiles. Credentials never belong in the repository.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub name: String,
    pub address: String,
    #[serde(default)]
    pub pairing_file: Option<PathBuf>,
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// Optional MoQ relay for reaching this desktop from anywhere. Absent in
    /// profiles saved before relay support (and then never written).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<RelaySettings>,
    /// How to wake this desktop, as its host last reported it in an
    /// authenticated session (`Desktop::wake`, G23).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<crate::wake::WakeInfo>,
    /// This desktop's own connection settings from the launcher's Stream
    /// settings panel. Absent (never written) until they are first changed
    /// for this desktop; until then it uses the launcher's defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<StreamSettings>,
}

/// A saved desktop's connection settings, as stable keys (the client's own
/// argument values where there is one, e.g. `"width": "1920"`). Every field is
/// optional: a missing or unknown value falls back to the launcher's
/// default, so settings saved by another release always load.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsync: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma_444: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ten_bit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software_decoder: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smooth_pacing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_mouse: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_direction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_speed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gamepad_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_ctrl_cmd: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_local: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_warnings: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_metrics: Option<bool>,
}

impl StreamSettings {
    /// Bounded, printable values only: profiles.json is read on every start.
    pub fn validate(&self) -> Result<()> {
        for value in [
            &self.width,
            &self.fps,
            &self.bitrate,
            &self.codec,
            &self.chroma_444,
            &self.ten_bit,
            &self.encoder_preset,
            &self.host_display,
            &self.relative_mouse,
            &self.scroll_direction,
            &self.scroll_device,
            &self.scroll_speed,
            &self.gamepad_type,
            &self.keep_local,
            &self.microphone,
            &self.audio,
        ]
        .into_iter()
        .flatten()
        {
            ensure!(
                value.len() <= 64 && !value.chars().any(char::is_control),
                "invalid stream setting"
            );
        }
        Ok(())
    }
}

/// How a saved desktop is reached through a relay. Saved by the launcher's
/// relay form and meant to be filled in by pairing as well (`set_relay`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelaySettings {
    /// `moqt://relay.example:4444` (self-hosted) or a provider's `https://`
    /// WebTransport URL.
    pub url: String,
    /// Pin for a self-hosted relay's certificate (`teleport relay` prints it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// Private file (mode 0600, like pairing files) holding the relay access
    /// key. The key itself is never written to profiles.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<PathBuf>,
    /// Direct, relay, or direct first with automatic fallback to the relay.
    #[serde(default)]
    pub route: crate::relay::Route,
}

impl RelaySettings {
    pub fn validate(&self) -> Result<()> {
        validate_relay_url(&self.url)?;
        if let Some(pin) = &self.fingerprint {
            moq_native::tls::parse_fingerprint(pin)
                .map_err(|error| anyhow::anyhow!("invalid relay fingerprint: {error}"))?;
        }
        Ok(())
    }

    /// The relay access key, read from its private file.
    pub fn read_key(&self) -> Result<Option<zeroize::Zeroizing<String>>> {
        let Some(path) = &self.key_file else {
            return Ok(None);
        };
        check_private_file(path).context("relay key file")?;
        let key = zeroize::Zeroizing::new(fs::read_to_string(path)?);
        Ok(Some(zeroize::Zeroizing::new(key.trim().to_owned())))
    }

    /// Everything needed to connect to the relay, including the key.
    pub fn endpoint(&self) -> Result<crate::relay::Endpoint> {
        self.validate()?;
        Ok(crate::relay::Endpoint {
            url: self.url.parse()?,
            fingerprint: self.fingerprint.clone(),
            key: self.read_key()?.map(|key| key.to_string()),
        })
    }
}

pub fn validate_relay_url(url: &str) -> Result<()> {
    let parsed: url::Url = url
        .trim()
        .parse()
        .context("enter a relay URL, e.g. moqt://relay.example:4444")?;
    ensure!(
        matches!(parsed.scheme(), "moqt" | "moql" | "https"),
        "relay URLs start with moqt:// (self-hosted) or https:// (provider)"
    );
    ensure!(
        parsed.host_str().is_some_and(|host| !host.is_empty()),
        "the relay URL needs a host"
    );
    ensure!(
        parsed.username().is_empty() && parsed.password().is_none() && parsed.fragment().is_none(),
        "the relay URL must not contain a user name, password or fragment"
    );
    ensure!(url.len() <= 2048, "the relay URL is too long");
    Ok(())
}

/// A change to the saved relay access key.
pub enum RelayKey {
    /// Keep whatever key is saved (none stays none).
    Keep,
    /// Forget the saved key.
    Clear,
    /// Save this key (in a new private file).
    Set(zeroize::Zeroizing<String>),
}

/// Relay settings to save for a desktop (see `set_relay`).
pub struct RelayUpdate {
    pub url: String,
    pub fingerprint: Option<String>,
    pub key: RelayKey,
    pub route: crate::relay::Route,
}

impl Profile {
    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.address
        } else {
            &self.name
        }
    }

    pub fn trusted_fingerprint(&self) -> Result<Option<String>> {
        let saved = self
            .pairing_file
            .as_ref()
            .map(|path| {
                // Losing a credential must not discard a separately saved pin
                // or prevent signing in again against that exact identity.
                if self.fingerprint.is_some() && !path.try_exists()? {
                    return Ok(None);
                }
                check_private_file(path)?;
                Ok::<_, anyhow::Error>(Some(
                    crate::protocol::Pairing::read(path)?
                        .fingerprint
                        .to_ascii_lowercase(),
                ))
            })
            .transpose()?
            .flatten();
        if let Some(pin) = &self.fingerprint {
            let parsed = moq_native::tls::parse_fingerprint(pin)?;
            if let Some(saved) = &saved {
                ensure!(
                    moq_native::tls::parse_fingerprint(saved)? == parsed,
                    "saved host identity mismatch"
                );
            }
            Ok(Some(pin.to_ascii_lowercase()))
        } else {
            Ok(saved)
        }
    }
}

pub fn directory() -> Result<PathBuf> {
    // Roaming application data, e.g. C:\Users\me\AppData\Roaming\Teleport.
    #[cfg(windows)]
    let path =
        PathBuf::from(std::env::var_os("APPDATA").context("APPDATA is not set")?).join("Teleport");
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    #[cfg(target_os = "macos")]
    let path = PathBuf::from(home).join("Library/Application Support/Teleport");
    #[cfg(not(any(target_os = "macos", windows)))]
    let path = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".config"))
        .join("teleport");
    prepare_directory(&path)?;
    Ok(path)
}

fn prepare_directory(path: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "profile directory must be a real directory, not a symlink"
        );
    }
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    // An access list for this user only, inherited by every file inside.
    #[cfg(windows)]
    crate::windows::restrict_to_user(path)?;
    Ok(())
}

pub fn check_private_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "credentials must be a regular file, not a symlink"
    );
    ensure!(
        metadata.len() <= 64 * 1024,
        "credential/profile file is too large"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "credentials are accessible to other users; run chmod 600 on this file"
        );
    }
    #[cfg(windows)]
    crate::windows::check_private(path)?;
    Ok(())
}

pub fn load() -> Result<Vec<Profile>> {
    load_in(&directory()?)
}

/// Match an exact endpoint, never a display name or a partial address.
pub fn saved_profile<'a>(profiles: &'a [Profile], address: &str) -> Result<&'a Profile> {
    let mut matches = profiles.iter().filter(|profile| profile.address == address);
    let profile = matches
        .next()
        .with_context(|| format!("Sign in to {address} in Teleport first"))?;
    ensure!(
        matches.next().is_none(),
        "multiple saved desktops for {address}"
    );
    Ok(profile)
}

pub(crate) fn load_in(directory: &Path) -> Result<Vec<Profile>> {
    let path = directory.join("profiles.json");
    if fs::symlink_metadata(&path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(Vec::new());
    }
    check_private_file(&path)?;
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

/// Serialize mutations across launcher/CLI processes. Lock a separate stable
/// inode: locking profiles.json itself would be defeated by atomic replacement.
/// Always refresh the caller's view before checking identity or uniqueness.
fn lock_and_reload(directory: &Path, profiles: &mut Vec<Profile>) -> Result<fs::File> {
    prepare_directory(directory)?;
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let lock = options.open(directory.join("profiles.lock"))?;
    let metadata = lock.metadata()?;
    ensure!(metadata.is_file(), "profile lock must be a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
            "profile lock must be private and owned by this user"
        );
    }
    #[cfg(windows)]
    crate::windows::check_private(&directory.join("profiles.lock"))
        .context("profile lock must be private and owned by this user")?;
    lock.lock().context("lock saved desktop identities")?;
    *profiles = load_in(directory)?;
    Ok(lock)
}

pub(crate) fn private_write(path: &Path, data: &[u8]) -> Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", rand::random::<u64>()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    // Inherited from the directory on Windows, but set explicitly before any
    // secret is written, in case the directory's list was not inherited.
    #[cfg(windows)]
    crate::windows::restrict_to_user(&temporary)?;
    file.write_all(data)?;
    file.sync_all()?;
    fs::rename(temporary, path)?;
    Ok(())
}

pub fn validate_address(address: &str) -> Result<()> {
    ensure!(
        !address.is_empty()
            && !address.contains(['/', '@', '?', '#'])
            && !address.chars().any(char::is_whitespace),
        "enter a host:port address, not a URL"
    );
    let url: url::Url = format!("moqt://{address}").parse()?;
    ensure!(
        url.host_str().is_some() && url.port().is_some(),
        "include the port, e.g. desktop.local:4443"
    );
    Ok(())
}

pub fn save_desktop(name: &str, address: &str, profiles: &mut Vec<Profile>) -> Result<Profile> {
    save_desktop_in(name, address, profiles, &directory()?)
}

pub(crate) fn save_desktop_in(
    name: &str,
    address: &str,
    profiles: &mut Vec<Profile>,
    directory: &Path,
) -> Result<Profile> {
    validate_address(address)?;
    validate_name(name)?;
    let _lock = lock_and_reload(directory, profiles)?;
    ensure!(
        !profiles.iter().any(|profile| profile.address == address),
        "this desktop address is already saved"
    );
    let profile = Profile {
        name: name.trim().into(),
        address: address.into(),
        pairing_file: None,
        fingerprint: None,
        relay: None,
        wake: None,
        stream: None,
    };
    let mut updated = profiles.clone();
    updated.push(profile.clone());
    prepare_directory(directory)?;
    private_write(
        &directory.join("profiles.json"),
        &serde_json::to_vec_pretty(&updated)?,
    )?;
    *profiles = updated;
    Ok(profile)
}

/// Caller must explicitly show and approve a first-contact fingerprint. Existing
/// trust is immutable through this API, including trust in legacy pairing files.
pub fn approve_fingerprint(
    address: &str,
    fingerprint: &str,
    profiles: &mut Vec<Profile>,
) -> Result<Profile> {
    approve_fingerprint_in(address, fingerprint, profiles, &directory()?)
}

fn approve_fingerprint_in(
    address: &str,
    fingerprint: &str,
    profiles: &mut Vec<Profile>,
    directory: &Path,
) -> Result<Profile> {
    let parsed = moq_native::tls::parse_fingerprint(fingerprint)?;
    let _lock = lock_and_reload(directory, profiles)?;
    let mut updated = profiles.clone();
    let profile = updated
        .iter_mut()
        .find(|profile| profile.address == address)
        .context("save the desktop first")?;
    if let Some(existing) = profile.trusted_fingerprint()? {
        ensure!(
            moq_native::tls::parse_fingerprint(&existing)? == parsed,
            "HOST IDENTITY CHANGED: refusing to replace saved trust"
        );
    }
    profile.fingerprint = Some(fingerprint.trim().to_ascii_lowercase());
    let result = profile.clone();
    private_write(
        &directory.join("profiles.json"),
        &serde_json::to_vec_pretty(&updated)?,
    )?;
    *profiles = updated;
    Ok(result)
}

/// Save only credentials received through an authenticated pairing exchange or
/// explicitly imported from a trusted file. Network discovery is not trust.
pub fn save_pairing(
    address: &str,
    pairing: &crate::protocol::Pairing,
    profiles: &mut Vec<Profile>,
) -> Result<Profile> {
    save_pairing_in(address, pairing, profiles, &directory()?)
}

pub(crate) fn save_pairing_in(
    address: &str,
    pairing: &crate::protocol::Pairing,
    profiles: &mut Vec<Profile>,
    directory: &Path,
) -> Result<Profile> {
    store_pairing(address, pairing, profiles, directory, Trust::Keep)
}

/// Replace a saved desktop's approved identity with the one `pairing`
/// carries: the host was reinstalled or reset. Only for a pairing that a
/// fresh sign-in or pairing just produced (the account password or a
/// pairing code proved the host), after the user approved the new
/// fingerprint on the launcher's *identity changed* warning. The old pin
/// and its sign-in are replaced together, only once the new sign-in is
/// saved; what was learned from the old identity (its Wake-on-LAN card)
/// is dropped. Fails if the desktop is not saved or its identity did not
/// change, so it never stands in for a first approval.
pub fn replace_identity(
    address: &str,
    pairing: &crate::protocol::Pairing,
    profiles: &mut Vec<Profile>,
) -> Result<Profile> {
    replace_identity_in(address, pairing, profiles, &directory()?)
}

pub(crate) fn replace_identity_in(
    address: &str,
    pairing: &crate::protocol::Pairing,
    profiles: &mut Vec<Profile>,
    directory: &Path,
) -> Result<Profile> {
    store_pairing(address, pairing, profiles, directory, Trust::Replace)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trust {
    /// A pinned identity must match.
    Keep,
    /// The pinned identity is replaced ([`replace_identity`]).
    Replace,
}

fn store_pairing(
    address: &str,
    pairing: &crate::protocol::Pairing,
    profiles: &mut Vec<Profile>,
    directory: &Path,
    trust: Trust,
) -> Result<Profile> {
    validate_address(address)?;
    pairing.validate()?;
    let _lock = lock_and_reload(directory, profiles)?;
    let previous = profiles.iter().find(|profile| profile.address == address);
    let pin = previous
        .map(Profile::trusted_fingerprint)
        .transpose()?
        .flatten();
    let same = |pin: &str| -> Result<bool> {
        Ok(moq_native::tls::parse_fingerprint(pin)?
            == moq_native::tls::parse_fingerprint(&pairing.fingerprint)?)
    };
    let replaced = match (trust, &pin) {
        (Trust::Keep, Some(pin)) => {
            ensure!(
                same(pin)?,
                "HOST IDENTITY CHANGED: refusing to replace saved trust"
            );
            None
        }
        (Trust::Keep, None) => None,
        (Trust::Replace, Some(pin)) => {
            ensure!(!same(pin)?, "this desktop's identity did not change");
            previous.and_then(|profile| profile.pairing_file.clone())
        }
        (Trust::Replace, None) => {
            anyhow::bail!("this desktop has no approved identity to replace")
        }
    };
    prepare_directory(directory)?;
    let pairing_file = directory.join(format!("device-{:016x}.json", rand::random::<u64>()));
    private_write(&pairing_file, &serde_json::to_vec(&pairing)?)?;
    let profile = Profile {
        name: previous.map_or_else(String::new, |profile| profile.name.clone()),
        address: address.to_owned(),
        pairing_file: Some(pairing_file),
        fingerprint: Some(pairing.fingerprint.to_ascii_lowercase()),
        // Signing in again keeps how the desktop is reached.
        relay: previous.and_then(|profile| profile.relay.clone()),
        // The pin is unchanged (checked above), so the host is the same;
        // a replaced identity's wake card is not trusted for the new one.
        wake: previous
            .filter(|_| trust == Trust::Keep)
            .and_then(|profile| profile.wake.clone()),
        // Connection settings belong to the desktop, not to the sign-in.
        stream: previous.and_then(|profile| profile.stream.clone()),
    };
    // Keep the previous trusted credential until the updated index has been saved.
    let mut updated = profiles.clone();
    updated.retain(|p| p.address != address);
    updated.push(profile.clone());
    private_write(
        &directory.join("profiles.json"),
        &serde_json::to_vec_pretty(&updated)?,
    )?;
    *profiles = updated;
    // The replaced identity's sign-in is for a host that is gone.
    if let Some(old) = replaced.filter(|old| old.parent() == Some(directory)) {
        let _ = std::fs::remove_file(old);
    }
    Ok(profile)
}

/// Save (or with `None`, remove) a desktop's relay settings. Host trust is
/// untouched: the relay path authenticates the host with the same pin. Pairing
/// that learns relay settings from the host can call this after
/// `save_pairing`.
pub fn set_relay(
    address: &str,
    update: Option<RelayUpdate>,
    profiles: &mut Vec<Profile>,
) -> Result<Profile> {
    set_relay_in(address, update, profiles, &directory()?)
}

fn set_relay_in(
    address: &str,
    update: Option<RelayUpdate>,
    profiles: &mut Vec<Profile>,
    directory: &Path,
) -> Result<Profile> {
    let _lock = lock_and_reload(directory, profiles)?;
    let mut updated = profiles.clone();
    let profile = updated
        .iter_mut()
        .find(|profile| profile.address == address)
        .context("save the desktop first")?;
    let previous_key = profile
        .relay
        .as_ref()
        .and_then(|relay| relay.key_file.clone());
    let mut written_key = None;
    let relay = match update {
        None => None,
        Some(update) => {
            let fingerprint = update
                .fingerprint
                .map(|pin| pin.trim().to_ascii_lowercase())
                .filter(|pin| !pin.is_empty());
            let key_file = match update.key {
                RelayKey::Keep => previous_key.clone(),
                RelayKey::Clear => None,
                RelayKey::Set(key) => {
                    let key = key.trim();
                    if key.is_empty() {
                        None
                    } else {
                        ensure!(
                            key.len() <= 512 && !key.chars().any(char::is_control),
                            "the relay key must be at most 512 printable characters"
                        );
                        prepare_directory(directory)?;
                        let path =
                            directory.join(format!("relay-key-{:016x}", rand::random::<u64>()));
                        private_write(&path, key.as_bytes())?;
                        written_key = Some(path.clone());
                        Some(path)
                    }
                }
            };
            let settings = RelaySettings {
                url: update.url.trim().to_owned(),
                fingerprint,
                key_file,
                route: update.route,
            };
            if let Err(error) = settings.validate() {
                if let Some(path) = &written_key {
                    let _ = fs::remove_file(path);
                }
                return Err(error);
            }
            Some(settings)
        }
    };
    profile.relay = relay;
    let result = profile.clone();
    let current_key = result
        .relay
        .as_ref()
        .and_then(|relay| relay.key_file.clone());
    if let Err(error) = private_write(
        &directory.join("profiles.json"),
        &serde_json::to_vec_pretty(&updated)?,
    ) {
        if let Some(path) = &written_key {
            let _ = fs::remove_file(path);
        }
        return Err(error);
    }
    // Remove a replaced key, but only one this module created.
    if let Some(old) = previous_key
        && current_key.as_ref() != Some(&old)
        && old.parent() == Some(directory)
        && old
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("relay-key-"))
    {
        let _ = fs::remove_file(old);
    }
    *profiles = updated;
    Ok(result)
}

/// Save the wake info a host reported in a session authenticated with
/// `fingerprint`, on the saved desktop at `address` whose pin is that same
/// fingerprint (any other desktop is left alone). Returns whether it changed.
pub fn set_wake(
    address: &str,
    fingerprint: &str,
    wake: &crate::wake::WakeInfo,
    profiles: &mut Vec<Profile>,
) -> Result<bool> {
    set_wake_in(address, fingerprint, wake, profiles, &directory()?)
}

fn set_wake_in(
    address: &str,
    fingerprint: &str,
    wake: &crate::wake::WakeInfo,
    profiles: &mut Vec<Profile>,
    directory: &Path,
) -> Result<bool> {
    wake.validate()?;
    let pin = moq_native::tls::parse_fingerprint(fingerprint)?;
    let _lock = lock_and_reload(directory, profiles)?;
    let mut updated = profiles.clone();
    let Some(profile) = updated.iter_mut().find(|profile| {
        profile.address == address
            && profile
                .trusted_fingerprint()
                .ok()
                .flatten()
                .and_then(|saved| moq_native::tls::parse_fingerprint(&saved).ok())
                .is_some_and(|saved| saved == pin)
    }) else {
        return Ok(false);
    };
    if profile.wake.as_ref() == Some(wake) {
        return Ok(false);
    }
    profile.wake = Some(wake.clone());
    private_write(
        &directory.join("profiles.json"),
        &serde_json::to_vec_pretty(&updated)?,
    )?;
    *profiles = updated;
    Ok(true)
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty() && name.len() <= 120 && !name.chars().any(char::is_control),
        "enter a desktop name (up to 120 characters)"
    );
    Ok(())
}

/// Rename a saved desktop and/or change its address.
///
/// Host trust is kept: the pin (and the sign-in) are the host's identity,
/// not its address, and every connection checks that identity. A different
/// computer answering at the new address is refused as a changed identity,
/// never trusted. Moving the pin would be no safer, and clearing it would turn
/// the next connection into a first-contact approval for whatever answers.
pub fn edit_desktop(
    address: &str,
    name: &str,
    new_address: &str,
    profiles: &mut Vec<Profile>,
) -> Result<Profile> {
    edit_desktop_in(address, name, new_address, profiles, &directory()?)
}

pub(crate) fn edit_desktop_in(
    address: &str,
    name: &str,
    new_address: &str,
    profiles: &mut Vec<Profile>,
    directory: &Path,
) -> Result<Profile> {
    validate_address(new_address)?;
    validate_name(name)?;
    let _lock = lock_and_reload(directory, profiles)?;
    ensure!(
        new_address == address
            || !profiles
                .iter()
                .any(|profile| profile.address == new_address),
        "this desktop address is already saved"
    );
    let mut updated = profiles.clone();
    let profile = updated
        .iter_mut()
        .find(|profile| profile.address == address)
        .context("this desktop is no longer saved")?;
    profile.name = name.trim().into();
    profile.address = new_address.into();
    let result = profile.clone();
    private_write(
        &directory.join("profiles.json"),
        &serde_json::to_vec_pretty(&updated)?,
    )?;
    *profiles = updated;
    Ok(result)
}

/// A file this module created for one desktop (`device-*.json` sign-ins,
/// `relay-key-*` keys) directly in `directory`. Imported or legacy files
/// elsewhere are the user's own and are never deleted.
fn owned_file(path: &Path, directory: &Path, prefix: &str) -> bool {
    path.parent() == Some(directory)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(prefix))
}

/// Forget a saved desktop: its entry, and the sign-in and relay key files
/// that were created for it and that no other saved desktop refers to.
/// The host still lists this computer's device access until it is removed
/// there.
pub fn delete_desktop(address: &str, profiles: &mut Vec<Profile>) -> Result<()> {
    delete_desktop_in(address, profiles, &directory()?)
}

pub(crate) fn delete_desktop_in(
    address: &str,
    profiles: &mut Vec<Profile>,
    directory: &Path,
) -> Result<()> {
    let _lock = lock_and_reload(directory, profiles)?;
    let mut updated = profiles.clone();
    let index = updated
        .iter()
        .position(|profile| profile.address == address)
        .context("this desktop is no longer saved")?;
    let removed = updated.remove(index);
    // Save the index first: a failure leaves every file in place.
    private_write(
        &directory.join("profiles.json"),
        &serde_json::to_vec_pretty(&updated)?,
    )?;
    let referenced = |path: &PathBuf| {
        updated.iter().any(|profile| {
            profile.pairing_file.as_ref() == Some(path)
                || profile
                    .relay
                    .as_ref()
                    .and_then(|relay| relay.key_file.as_ref())
                    == Some(path)
        })
    };
    for (path, prefix) in [
        (removed.pairing_file.as_ref(), "device-"),
        (
            removed
                .relay
                .as_ref()
                .and_then(|relay| relay.key_file.as_ref()),
            "relay-key-",
        ),
    ] {
        if let Some(path) = path
            && owned_file(path, directory, prefix)
            && !referenced(path)
        {
            let _ = fs::remove_file(path);
        }
    }
    *profiles = updated;
    Ok(())
}

/// Save (or with `None`, forget) a desktop's own connection settings.
pub fn set_stream_settings(
    address: &str,
    settings: Option<StreamSettings>,
    profiles: &mut Vec<Profile>,
) -> Result<Profile> {
    set_stream_settings_in(address, settings, profiles, &directory()?)
}

pub(crate) fn set_stream_settings_in(
    address: &str,
    settings: Option<StreamSettings>,
    profiles: &mut Vec<Profile>,
    directory: &Path,
) -> Result<Profile> {
    if let Some(settings) = &settings {
        settings.validate()?;
    }
    let _lock = lock_and_reload(directory, profiles)?;
    let mut updated = profiles.clone();
    let profile = updated
        .iter_mut()
        .find(|profile| profile.address == address)
        .context("this desktop is no longer saved")?;
    profile.stream = settings;
    let result = profile.clone();
    private_write(
        &directory.join("profiles.json"),
        &serde_json::to_vec_pretty(&updated)?,
    )?;
    *profiles = updated;
    Ok(result)
}

#[cfg(test)]
mod tests {
    #[test]
    fn wake_info_is_saved_only_for_the_authenticated_desktop() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        super::save_desktop_in("Home", "home:4443", &mut profiles, dir.path())?;
        super::save_desktop_in("Other", "other:4443", &mut profiles, dir.path())?;
        let pin = "ab".repeat(32);
        super::approve_fingerprint_in("home:4443", &pin, &mut profiles, dir.path())?;
        let wake = crate::wake::WakeInfo {
            mac: Some("00:1b:21:3c:4d:5e".into()),
            wake_on_lan: Some(true),
            ipv4: Some("192.168.1.20/24".into()),
            wake_relay: false,
            suspend: true,
        };
        // Another host's identity, or an unpinned desktop, changes nothing.
        let other = "cd".repeat(32);
        assert!(!super::set_wake_in(
            "home:4443",
            &other,
            &wake,
            &mut profiles,
            dir.path()
        )?);
        assert!(!super::set_wake_in(
            "other:4443",
            &pin,
            &wake,
            &mut profiles,
            dir.path()
        )?);
        assert!(super::set_wake_in(
            "home:4443",
            &pin.to_ascii_uppercase(),
            &wake,
            &mut profiles,
            dir.path()
        )?);
        assert!(!super::set_wake_in(
            "home:4443",
            &pin,
            &wake,
            &mut profiles,
            dir.path()
        )?);
        let loaded = super::load_in(dir.path())?;
        assert_eq!(loaded[0].wake.as_ref(), Some(&wake));
        assert!(loaded[1].wake.is_none());
        // Malformed host data is refused.
        let bad = crate::wake::WakeInfo {
            mac: Some("ff:ff:ff:ff:ff:ff".into()),
            ..wake.clone()
        };
        assert!(super::set_wake_in("home:4443", &pin, &bad, &mut profiles, dir.path()).is_err());
        // Profiles without the field (older launchers) still load.
        let json = std::fs::read_to_string(dir.path().join("profiles.json"))?;
        assert!(json.contains("\"suspend\": true"));
        Ok(())
    }

    #[test]
    fn relay_settings_round_trip_keep_trust_and_store_the_key_privately() -> anyhow::Result<()> {
        use super::{RelayKey, RelayUpdate};
        use crate::relay::Route;
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        super::save_desktop_in("Home", "home:4443", &mut profiles, dir.path())?;
        let pin = "ab".repeat(32);
        super::approve_fingerprint_in("home:4443", &pin, &mut profiles, dir.path())?;
        let update = |key| RelayUpdate {
            url: " moqt://relay.example:4444 ".into(),
            fingerprint: Some("CD".repeat(32)),
            key,
            route: Route::Auto,
        };
        let saved = super::set_relay_in(
            "home:4443",
            Some(update(RelayKey::Set("relay secret".to_owned().into()))),
            &mut profiles,
            dir.path(),
        )?;
        let relay = saved.relay.clone().unwrap();
        assert_eq!(relay.url, "moqt://relay.example:4444");
        assert_eq!(relay.fingerprint, Some("cd".repeat(32)));
        let key_file = relay.key_file.clone().unwrap();
        super::check_private_file(&key_file)?;
        assert_eq!(relay.read_key()?.unwrap().as_str(), "relay secret");
        let index = std::fs::read_to_string(dir.path().join("profiles.json"))?;
        assert!(!index.contains("relay secret"), "key leaked into the index");
        let endpoint = relay.endpoint()?;
        assert_eq!(endpoint.key.as_deref(), Some("relay secret"));
        assert!(!format!("{endpoint:?}").contains("relay secret"));
        // Reloads equal, and trust is untouched.
        let loaded = super::load_in(dir.path())?;
        assert_eq!(loaded[0].relay.as_ref(), Some(&relay));
        assert_eq!(
            loaded[0].trusted_fingerprint()?.as_deref(),
            Some(pin.as_str())
        );

        // Keep preserves the key; a new key replaces (and removes) the old file.
        let kept = super::set_relay_in(
            "home:4443",
            Some(RelayUpdate {
                route: Route::Relay,
                ..update(RelayKey::Keep)
            }),
            &mut profiles,
            dir.path(),
        )?;
        assert_eq!(
            kept.relay.as_ref().unwrap().key_file.as_ref(),
            Some(&key_file)
        );
        assert_eq!(kept.relay.as_ref().unwrap().route, Route::Relay);
        let replaced = super::set_relay_in(
            "home:4443",
            Some(update(RelayKey::Set("second".to_owned().into()))),
            &mut profiles,
            dir.path(),
        )?;
        assert!(!key_file.exists());
        let second = replaced.relay.unwrap().key_file.unwrap();
        // Signing in again keeps the relay settings.
        let pairing = crate::protocol::Pairing {
            token: "aa".repeat(32),
            fingerprint: pin.clone(),
            device_key: None,
        };
        let paired = super::save_pairing_in("home:4443", &pairing, &mut profiles, dir.path())?;
        assert_eq!(
            paired.relay.as_ref().unwrap().key_file.as_ref(),
            Some(&second)
        );

        // Invalid settings change nothing and leave no stray key file.
        let before = std::fs::read(dir.path().join("profiles.json"))?;
        for bad in [
            "relay.example:4444",
            "http://relay.example:4444",
            "moqt://user:pw@relay.example:4444",
            "",
        ] {
            let result = super::set_relay_in(
                "home:4443",
                Some(RelayUpdate {
                    url: bad.into(),
                    ..update(RelayKey::Set("third".to_owned().into()))
                }),
                &mut profiles,
                dir.path(),
            );
            assert!(result.is_err(), "{bad}");
        }
        let bad_pin = super::set_relay_in(
            "home:4443",
            Some(RelayUpdate {
                fingerprint: Some("not hex".into()),
                ..update(RelayKey::Keep)
            }),
            &mut profiles,
            dir.path(),
        );
        assert!(bad_pin.is_err());
        assert_eq!(std::fs::read(dir.path().join("profiles.json"))?, before);
        let keys = std::fs::read_dir(dir.path())?
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("relay-key-")
            })
            .count();
        assert_eq!(keys, 1);

        // Removing relay settings removes the key file too.
        let removed = super::set_relay_in("home:4443", None, &mut profiles, dir.path())?;
        assert!(removed.relay.is_none());
        assert!(!second.exists());
        assert!(!std::fs::read_to_string(dir.path().join("profiles.json"))?.contains("relay"));
        assert!(super::set_relay_in("missing:4443", None, &mut profiles, dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn profiles_without_relay_fields_load_with_defaults() -> anyhow::Result<()> {
        // Written by an older release: no relay fields at all.
        let old: Vec<super::Profile> = serde_json::from_value(serde_json::json!([
            { "name": "Old", "address": "old:4443", "fingerprint": "ab".repeat(32) },
        ]))?;
        assert!(old[0].relay.is_none());
        // Relay settings with only a URL default to automatic routing.
        let minimal: super::Profile = serde_json::from_value(serde_json::json!({
            "address": "new:4443",
            "relay": { "url": "moqt://relay.example:4444" }
        }))?;
        let relay = minimal.relay.unwrap();
        assert_eq!(relay.route, crate::relay::Route::Auto);
        assert!(relay.key_file.is_none() && relay.fingerprint.is_none());
        assert!(relay.read_key()?.is_none());
        let routes: Vec<crate::relay::Route> =
            serde_json::from_str(r#"["auto","direct","relay"]"#)?;
        assert_eq!(
            routes,
            [
                crate::relay::Route::Auto,
                crate::relay::Route::Direct,
                crate::relay::Route::Relay
            ]
        );
        // Profiles without a relay serialize exactly as before.
        let json = serde_json::to_value(&old[0])?;
        assert!(json.get("relay").is_none());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn a_public_relay_key_file_is_refused() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("relay-key-public");
        super::private_write(&path, b"secret")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        let settings = super::RelaySettings {
            url: "moqt://relay.example:4444".into(),
            fingerprint: None,
            key_file: Some(path),
            route: crate::relay::Route::Auto,
        };
        assert!(settings.read_key().is_err());
        assert!(settings.endpoint().is_err());
        Ok(())
    }

    #[test]
    fn stale_instances_cannot_replace_pins_or_erase_other_desktops() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut first = Vec::new();
        super::save_desktop_in("Home", "home:4443", &mut first, dir.path())?;
        let mut stale_approval = first.clone();
        let mut stale_pairing = first.clone();
        let mut stale_add = first.clone();
        let pin = "ab".repeat(32);
        super::approve_fingerprint_in("home:4443", &pin, &mut first, dir.path())?;
        let before = std::fs::read(dir.path().join("profiles.json"))?;
        assert!(
            super::approve_fingerprint_in(
                "home:4443",
                &"cd".repeat(32),
                &mut stale_approval,
                dir.path()
            )
            .is_err()
        );
        let wrong = crate::protocol::Pairing {
            token: "aa".repeat(32),
            fingerprint: "cd".repeat(32),
            device_key: None,
        };
        assert!(
            super::save_pairing_in("home:4443", &wrong, &mut stale_pairing, dir.path()).is_err()
        );
        assert_eq!(std::fs::read(dir.path().join("profiles.json"))?, before);
        assert_eq!(
            stale_approval[0].trusted_fingerprint()?.as_deref(),
            Some(pin.as_str())
        );
        assert_eq!(
            stale_pairing[0].trusted_fingerprint()?.as_deref(),
            Some(pin.as_str())
        );
        super::save_desktop_in("Work", "work:4443", &mut stale_add, dir.path())?;
        let current = super::load_in(dir.path())?;
        assert_eq!(current.len(), 2);
        assert_eq!(current[0].label(), "Home");
        assert_eq!(
            current[0].trusted_fingerprint()?.as_deref(),
            Some(pin.as_str())
        );
        assert_eq!(current[1].label(), "Work");
        // A stale successful same-identity pairing also preserves the other entry.
        let correct = crate::protocol::Pairing {
            fingerprint: pin.clone(),
            ..wrong
        };
        let saved = super::save_pairing_in("home:4443", &correct, &mut first, dir.path())?;
        assert_eq!(saved.label(), "Home");
        assert_eq!(first.len(), 2);
        assert!(first.iter().any(|profile| profile.label() == "Work"));
        Ok(())
    }

    #[test]
    fn simultaneous_adds_preserve_both_desktops() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|name| {
                let directory = dir.path().to_owned();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut profiles = Vec::new();
                    barrier.wait();
                    super::save_desktop_in(name, &format!("{name}:4443"), &mut profiles, &directory)
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap()?;
        }
        let profiles = super::load_in(dir.path())?;
        assert_eq!(profiles.len(), 2);
        assert!(profiles.iter().any(|profile| profile.label() == "one"));
        assert!(profiles.iter().any(|profile| profile.label() == "two"));
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn profile_lock_rejects_symlink_and_public_file() -> anyhow::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("other");
        super::private_write(&target, b"untouched")?;
        let lock = dir.path().join("profiles.lock");
        symlink(&target, &lock)?;
        assert!(super::save_desktop_in("Home", "home:4443", &mut Vec::new(), dir.path()).is_err());
        assert_eq!(std::fs::read(&target)?, b"untouched");
        std::fs::remove_file(&lock)?;
        super::private_write(&lock, b"")?;
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644))?;
        assert!(super::save_desktop_in("Home", "home:4443", &mut Vec::new(), dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn legacy_profiles_load_and_drafts_need_no_credentials() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let legacy = crate::protocol::Pairing {
            token: "aa".repeat(32),
            fingerprint: "bb".repeat(32),
            device_key: None,
        };
        let credential = dir.path().join("legacy.json");
        super::private_write(&credential, &serde_json::to_vec(&legacy)?)?;
        super::private_write(
            &dir.path().join("profiles.json"),
            &serde_json::to_vec(&serde_json::json!([
                { "address": "old:4443", "pairing_file": credential }
            ]))?,
        )?;
        let mut profiles = super::load_in(dir.path())?;
        assert_eq!(profiles[0].label(), "old:4443");
        let credential_for = |profiles: &[super::Profile], address: &str| -> anyhow::Result<_> {
            let profile = super::saved_profile(profiles, address)?;
            Ok(crate::host_command::Target::saved(profile)?.pairing_file)
        };
        assert_eq!(credential_for(&profiles, "old:4443")?, credential);
        assert!(credential_for(&profiles, "old:4444").is_err());
        let mut duplicate = profiles.clone();
        duplicate.push(profiles[0].clone());
        assert!(credential_for(&duplicate, "old:4443").is_err());
        let mut changed = profiles.clone();
        changed[0].fingerprint = Some("cc".repeat(32));
        assert!(credential_for(&changed, "old:4443").is_err());
        assert_eq!(
            profiles[0].trusted_fingerprint()?.as_deref(),
            Some(legacy.fingerprint.as_str())
        );
        let draft = super::save_desktop_in("Work desktop", "new:4443", &mut profiles, dir.path())?;
        assert_eq!(draft.label(), "Work desktop");
        assert!(credential_for(&profiles, "new:4443").is_err());
        assert!(draft.pairing_file.is_none());
        assert!(draft.trusted_fingerprint()?.is_none());
        assert_eq!(super::load_in(dir.path())?.len(), 2);
        assert!(
            super::save_desktop_in("Duplicate", "new:4443", &mut profiles, dir.path()).is_err()
        );
        assert!(
            super::save_desktop_in("", "missing-name:4443", &mut profiles, dir.path()).is_err()
        );
        Ok(())
    }

    #[test]
    fn first_pin_persists_and_all_replacements_fail_closed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        super::save_desktop_in("Home", "home:4443", &mut profiles, dir.path())?;
        let pin = "ab".repeat(32);
        let approved = super::approve_fingerprint_in("home:4443", &pin, &mut profiles, dir.path())?;
        assert!(approved.pairing_file.is_none());
        assert_eq!(
            super::load_in(dir.path())?[0].fingerprint.as_deref(),
            Some(pin.as_str())
        );
        let mut pairing = crate::protocol::Pairing {
            token: "aa".repeat(32),
            fingerprint: pin.clone(),
            device_key: None,
        };
        let trusted = super::save_pairing_in("home:4443", &pairing, &mut profiles, dir.path())?;
        assert_eq!(trusted.label(), "Home");
        let before = std::fs::read(dir.path().join("profiles.json"))?;
        pairing.fingerprint = "cd".repeat(32);
        assert!(super::save_pairing_in("home:4443", &pairing, &mut profiles, dir.path()).is_err());
        assert!(
            super::approve_fingerprint_in(
                "home:4443",
                &pairing.fingerprint,
                &mut profiles,
                dir.path()
            )
            .is_err()
        );
        assert_eq!(std::fs::read(dir.path().join("profiles.json"))?, before);
        assert_eq!(
            profiles[0].trusted_fingerprint()?.as_deref(),
            Some(pin.as_str())
        );
        // A legacy credential's certificate is equally immutable without an
        // explicit fingerprint field in the profile index.
        profiles[0].fingerprint = None;
        super::private_write(
            &dir.path().join("profiles.json"),
            &serde_json::to_vec(&profiles)?,
        )?;
        assert!(super::save_pairing_in("home:4443", &pairing, &mut profiles, dir.path()).is_err());
        assert!(
            super::approve_fingerprint_in(
                "home:4443",
                &pairing.fingerprint,
                &mut profiles,
                dir.path()
            )
            .is_err()
        );
        profiles[0].fingerprint = Some(pin.clone());
        std::fs::remove_file(trusted.pairing_file.as_ref().unwrap())?;
        assert_eq!(
            profiles[0].trusted_fingerprint()?.as_deref(),
            Some(pin.as_str())
        );
        Ok(())
    }

    #[test]
    fn verified_pairing_is_saved_privately_and_replaces_selected_host() {
        let directory = tempfile::tempdir().unwrap();
        let mut profiles = Vec::new();
        let mut pairing = crate::protocol::Pairing {
            token: "aa".repeat(32),
            fingerprint: "bb".repeat(32),
            device_key: None,
        };
        let old = super::save_pairing_in(
            "desktop.local:4443",
            &pairing,
            &mut profiles,
            directory.path(),
        )
        .unwrap();
        super::check_private_file(old.pairing_file.as_ref().unwrap()).unwrap();
        super::check_private_file(&directory.path().join("profiles.json")).unwrap();
        pairing.token = "cc".repeat(32);
        let new = super::save_pairing_in(
            "desktop.local:4443",
            &pairing,
            &mut profiles,
            directory.path(),
        )
        .unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].pairing_file, new.pairing_file);
        assert_ne!(old.pairing_file, new.pairing_file);
        assert_eq!(
            crate::protocol::Pairing::read(new.pairing_file.as_ref().unwrap())
                .unwrap()
                .token,
            pairing.token
        );
        assert!(
            super::save_pairing_in(
                "https://desktop.local:4443",
                &pairing,
                &mut profiles,
                directory.path(),
            )
            .is_err()
        );
        pairing.token = "bad".into();
        assert!(
            super::save_pairing_in(
                "desktop.local:4443",
                &pairing,
                &mut profiles,
                directory.path(),
            )
            .is_err()
        );
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].pairing_file, new.pairing_file);
    }

    #[test]
    fn addresses_require_a_host_and_port_without_url_credentials() {
        for address in ["desktop.local:4443", "192.168.1.2:4443", "[::1]:4443"] {
            assert!(super::validate_address(address).is_ok(), "{address}");
        }
        for address in [
            "",
            "desktop.local",
            "user@desktop.local:4443",
            "desktop.local:4443/path",
            "desktop.local:4443?query",
            " desktop.local:4443",
        ] {
            assert!(super::validate_address(address).is_err(), "{address}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn refuses_symlinks_and_public_credentials() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pairing.json");
        super::private_write(&file, b"{}").unwrap();
        assert!(super::check_private_file(&file).is_ok());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(super::check_private_file(&file).is_err());
        let link = dir.path().join("link");
        symlink(&file, &link).unwrap();
        assert!(super::check_private_file(&link).is_err());
        let dir_link = dir.path().join("dir-link");
        symlink(dir.path(), &dir_link).unwrap();
        assert!(super::prepare_directory(&dir_link).is_err());
    }
    #[test]
    fn private_writes_replace_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials.json");
        super::private_write(&file, b"first").unwrap();
        super::private_write(&file, b"second").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    fn pairing(fingerprint: &str) -> crate::protocol::Pairing {
        crate::protocol::Pairing {
            token: "aa".repeat(32),
            fingerprint: fingerprint.to_owned(),
            device_key: None,
        }
    }

    /// A reinstalled host: a normal sign-in never replaces the pin; an
    /// explicit replacement does, keeping the desktop's name, relay and
    /// stream settings, dropping the old sign-in and wake card, and never
    /// stands in for a first approval or an unchanged identity.
    #[test]
    fn a_changed_identity_is_replaced_only_explicitly() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        super::save_desktop_in("Studio", "studio:4443", &mut profiles, dir.path())?;
        // No approved identity yet: nothing to replace.
        assert!(
            super::replace_identity_in(
                "studio:4443",
                &pairing(&"ab".repeat(32)),
                &mut profiles,
                dir.path()
            )
            .is_err()
        );
        let old = super::save_pairing_in(
            "studio:4443",
            &pairing(&"ab".repeat(32)),
            &mut profiles,
            dir.path(),
        )?;
        let old_file = old.pairing_file.clone().unwrap();
        let reinstalled = pairing(&"cd".repeat(32));
        let refused =
            super::save_pairing_in("studio:4443", &reinstalled, &mut profiles, dir.path())
                .err()
                .expect("a sign-in must not replace the pin");
        assert!(format!("{refused}").contains("IDENTITY CHANGED"));
        assert_eq!(
            super::load_in(dir.path())?[0].trusted_fingerprint()?,
            Some("ab".repeat(32))
        );
        // The same identity is not a replacement.
        assert!(
            super::replace_identity_in(
                "studio:4443",
                &pairing(&"ab".repeat(32)),
                &mut profiles,
                dir.path()
            )
            .is_err()
        );
        let new =
            super::replace_identity_in("studio:4443", &reinstalled, &mut profiles, dir.path())?;
        let saved = super::load_in(dir.path())?;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].label(), "Studio");
        assert_eq!(saved[0].trusted_fingerprint()?, Some("cd".repeat(32)));
        assert_eq!(saved[0].pairing_file, new.pairing_file);
        assert!(saved[0].wake.is_none());
        assert!(!old_file.exists(), "the old sign-in is removed");
        assert!(new.pairing_file.unwrap().exists());
        Ok(())
    }

    #[test]
    fn deleting_a_desktop_removes_only_its_own_files() -> anyhow::Result<()> {
        use super::{RelayKey, RelayUpdate};
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        super::save_desktop_in("Home", "home:4443", &mut profiles, dir.path())?;
        super::save_desktop_in("Work", "work:4443", &mut profiles, dir.path())?;
        let home = super::save_pairing_in(
            "home:4443",
            &pairing(&"ab".repeat(32)),
            &mut profiles,
            dir.path(),
        )?;
        let work = super::save_pairing_in(
            "work:4443",
            &pairing(&"cd".repeat(32)),
            &mut profiles,
            dir.path(),
        )?;
        let relay = |key: &str| RelayUpdate {
            url: "moqt://relay.example:4444".into(),
            fingerprint: None,
            key: RelayKey::Set(key.to_owned().into()),
            route: crate::relay::Route::Auto,
        };
        let home = super::set_relay_in("home:4443", Some(relay("one")), &mut profiles, dir.path())?
            .relay
            .and_then(|relay| relay.key_file)
            .zip(home.pairing_file)
            .unwrap();
        let work_key =
            super::set_relay_in("work:4443", Some(relay("two")), &mut profiles, dir.path())?
                .relay
                .and_then(|relay| relay.key_file)
                .unwrap();
        let work_pairing = work.pairing_file.unwrap();

        super::delete_desktop_in("home:4443", &mut profiles, dir.path())?;
        assert_eq!(profiles.len(), 1);
        assert_eq!(super::load_in(dir.path())?.len(), 1);
        assert!(!home.0.exists() && !home.1.exists(), "home's files remain");
        assert!(work_key.exists() && work_pairing.exists());
        assert_eq!(profiles[0].trusted_fingerprint()?, Some("cd".repeat(32)));
        assert!(super::delete_desktop_in("home:4443", &mut profiles, dir.path()).is_err());

        // A legacy or imported sign-in, and one another desktop still uses,
        // are never deleted.
        let legacy = dir.path().join("legacy.json");
        super::private_write(&legacy, &serde_json::to_vec(&pairing(&"ef".repeat(32)))?)?;
        super::private_write(
            &dir.path().join("profiles.json"),
            &serde_json::to_vec(&serde_json::json!([
                { "address": "old:4443", "pairing_file": legacy },
                { "address": "a:4443", "pairing_file": work_pairing },
                { "address": "b:4443", "pairing_file": work_pairing },
            ]))?,
        )?;
        super::delete_desktop_in("old:4443", &mut profiles, dir.path())?;
        super::delete_desktop_in("a:4443", &mut profiles, dir.path())?;
        assert!(legacy.exists() && work_pairing.exists());
        super::delete_desktop_in("b:4443", &mut profiles, dir.path())?;
        assert!(!work_pairing.exists());
        assert!(profiles.is_empty() && super::load_in(dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn editing_a_desktop_keeps_its_identity_and_settings() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        super::save_desktop_in("Home", "home:4443", &mut profiles, dir.path())?;
        super::save_desktop_in("Work", "work:4443", &mut profiles, dir.path())?;
        let pin = "ab".repeat(32);
        let saved = super::save_pairing_in("home:4443", &pairing(&pin), &mut profiles, dir.path())?;
        let settings = super::StreamSettings {
            fps: Some("120".into()),
            ..Default::default()
        };
        super::set_stream_settings_in(
            "home:4443",
            Some(settings.clone()),
            &mut profiles,
            dir.path(),
        )?;
        let edited = super::edit_desktop_in(
            "home:4443",
            " Studio ",
            "studio.lan:4443",
            &mut profiles,
            dir.path(),
        )?;
        assert_eq!(edited.label(), "Studio");
        assert_eq!(edited.address, "studio.lan:4443");
        // The sign-in and pin still name the same host: a different computer
        // at the new address fails the identity check instead of being trusted.
        assert_eq!(edited.pairing_file, saved.pairing_file);
        assert_eq!(edited.trusted_fingerprint()?.as_deref(), Some(pin.as_str()));
        assert!(
            super::approve_fingerprint_in(
                "studio.lan:4443",
                &"cd".repeat(32),
                &mut profiles,
                dir.path()
            )
            .is_err()
        );
        assert_eq!(edited.stream.as_ref(), Some(&settings));
        let loaded = super::load_in(dir.path())?;
        assert_eq!(loaded.len(), 2);
        assert_eq!(
            super::saved_profile(&loaded, "studio.lan:4443")?.label(),
            "Studio"
        );
        assert_eq!(super::saved_profile(&loaded, "work:4443")?.label(), "Work");
        assert!(super::saved_profile(&loaded, "home:4443").is_err());
        // Rename only.
        super::edit_desktop_in(
            "work:4443",
            "Office",
            "work:4443",
            &mut profiles,
            dir.path(),
        )?;
        assert_eq!(
            super::saved_profile(&profiles, "work:4443")?.label(),
            "Office"
        );
        // Refused: another desktop's address, bad input, a missing desktop.
        let before = std::fs::read(dir.path().join("profiles.json"))?;
        for (address, name, new_address) in [
            ("work:4443", "Office", "studio.lan:4443"),
            ("work:4443", "", "work:4443"),
            ("work:4443", "Office", "https://work"),
            ("work:4443", "Office", "work"),
            ("gone:4443", "Gone", "gone:4444"),
        ] {
            assert!(
                super::edit_desktop_in(address, name, new_address, &mut profiles, dir.path())
                    .is_err(),
                "{address} -> {name} {new_address}"
            );
        }
        assert_eq!(std::fs::read(dir.path().join("profiles.json"))?, before);
        Ok(())
    }

    #[test]
    fn stream_settings_round_trip_per_desktop() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        super::save_desktop_in("Home", "home:4443", &mut profiles, dir.path())?;
        super::save_desktop_in("Work", "work:4443", &mut profiles, dir.path())?;
        let settings = super::StreamSettings {
            width: Some("1920".into()),
            fps: Some("120".into()),
            vsync: Some(true),
            codec: Some("av1".into()),
            microphone: Some("echo-cancel".into()),
            ..Default::default()
        };
        super::set_stream_settings_in(
            "home:4443",
            Some(settings.clone()),
            &mut profiles,
            dir.path(),
        )?;
        let loaded = super::load_in(dir.path())?;
        assert_eq!(loaded[0].stream.as_ref(), Some(&settings));
        assert!(loaded[1].stream.is_none());
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("profiles.json"))?)?;
        assert_eq!(json[0]["stream"]["fps"], "120");
        assert!(json[0]["stream"].get("bitrate").is_none());
        assert!(json[1].get("stream").is_none());
        // Signing in again keeps them.
        super::save_pairing_in(
            "home:4443",
            &pairing(&"ab".repeat(32)),
            &mut profiles,
            dir.path(),
        )?;
        let home = super::saved_profile(&profiles, "home:4443")?;
        assert_eq!(home.stream.as_ref(), Some(&settings));
        // Bad values are refused; None forgets them.
        let bad = super::StreamSettings {
            codec: Some("x".repeat(65)),
            ..Default::default()
        };
        assert!(
            super::set_stream_settings_in("home:4443", Some(bad), &mut profiles, dir.path())
                .is_err()
        );
        super::set_stream_settings_in("home:4443", None, &mut profiles, dir.path())?;
        assert!(
            super::load_in(dir.path())?
                .iter()
                .all(|p| p.stream.is_none())
        );
        assert!(
            super::set_stream_settings_in("gone:4443", None, &mut profiles, dir.path()).is_err()
        );
        Ok(())
    }

    #[test]
    fn profiles_without_stream_settings_still_load() -> anyhow::Result<()> {
        // profiles.json as 0.11.0 wrote it.
        let dir = tempfile::tempdir()?;
        super::private_write(
            &dir.path().join("profiles.json"),
            br#"[
  {
    "name": "Old",
    "address": "old:4443",
    "pairing_file": null,
    "fingerprint": null
  }
]"#,
        )?;
        let mut profiles = super::load_in(dir.path())?;
        assert!(profiles[0].stream.is_none());
        // Unknown or partial settings (another release) load too.
        let partial: super::Profile = serde_json::from_value(serde_json::json!({
            "address": "new:4443",
            "stream": { "fps": "60", "future_setting": 3 }
        }))?;
        assert_eq!(partial.stream.unwrap().fps.as_deref(), Some("60"));
        // Writing another change leaves the old desktop without the field.
        super::save_desktop_in("New", "new:4443", &mut profiles, dir.path())?;
        let json = std::fs::read_to_string(dir.path().join("profiles.json"))?;
        assert!(!json.contains("stream"));
        Ok(())
    }
}
