//! One-time code enrollment. SPAKE2 authenticates both endpoints without sending
//! the code; directional HKDF keys confirm the client and encrypt the credential.
//! Normal desktop connections ALWAYS use the resulting pinned TLS certificate.
use crate::protocol::Pairing;
use anyhow::{Context, Result, ensure};
use ring::{aead, digest, hkdf, hmac};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};

/// Clients from before device keys.
pub(crate) const MAGIC_V1: &[u8; 8] = b"TPPAIR01";
/// Clients that offer a device key before the credential is issued. The magic
/// is part of the SPAKE2 transcript, so a relay can neither strip nor add it.
pub(crate) const MAGIC: &[u8; 8] = b"TPPAIR02";
const SUPPORT: &[u8; 8] = b"TPHELP01";
const CLIENT: &[u8] = b"teleport/pair/v1/client";
const HOST: &[u8] = b"teleport/pair/v1/host";
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);
const LIFETIME: Duration = Duration::from_secs(300);
const ATTEMPTS: u8 = 5;

pub(crate) fn normalize(code: &str) -> Result<String> {
    ensure!(
        code.len() <= 32,
        "enter the six-digit pairing code from the host"
    );
    let code: String = code
        .chars()
        .filter(|c| *c != '-' && !c.is_ascii_whitespace())
        .collect();
    ensure!(
        code.len() == 6 && code.bytes().all(|c| c.is_ascii_digit()),
        "enter the six-digit pairing code from the host"
    );
    Ok(code)
}

pub fn validate_address(address: &str) -> Result<()> {
    ensure!(
        !address.is_empty()
            && !address.contains(['/', '@', '?', '#'])
            && !address.chars().any(char::is_whitespace),
        "enter host:port, not a URL"
    );
    let url: url::Url = format!("moqt://{address}").parse()?;
    ensure!(
        url.host_str().is_some() && url.port().is_some(),
        "include the host port, e.g. desktop.local:4443"
    );
    Ok(())
}

struct Keys {
    confirmation: hmac::Key,
    encryption: aead::LessSafeKey,
    transcript: Vec<u8>,
    /// Device key and credential binding (`crate::e2e::Registration`),
    /// used with [`MAGIC`].
    registration: crate::e2e::Registration,
}
impl Keys {
    fn new(magic: &[u8; 8], shared: &[u8], client: &[u8], host: &[u8]) -> Result<Self> {
        Self::with_context(magic, &[], shared, client, host)
    }
    /// `context` (an invite id) follows the magic in the transcript.
    fn with_context(
        magic: &[u8; 8],
        context: &[u8],
        shared: &[u8],
        client: &[u8],
        host: &[u8],
    ) -> Result<Self> {
        let mut transcript = magic.to_vec();
        transcript.extend_from_slice(context);
        transcript.extend_from_slice(client);
        transcript.extend_from_slice(host);
        let hash = digest::digest(&digest::SHA256, &transcript);
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, hash.as_ref()).extract(shared);
        struct Length;
        impl hkdf::KeyType for Length {
            fn len(&self) -> usize {
                32
            }
        }
        let derive = |label: &[u8]| -> Result<[u8; 32]> {
            let mut key = [0; 32];
            prk.expand(&[label], Length)
                .map_err(|_| anyhow::anyhow!("pairing key derivation failed"))?
                .fill(&mut key)
                .map_err(|_| anyhow::anyhow!("pairing key derivation failed"))?;
            Ok(key)
        };
        let confirmation =
            hmac::Key::new(hmac::HMAC_SHA256, &derive(b"teleport/client-confirm/v1")?);
        let encryption = aead::LessSafeKey::new(
            aead::UnboundKey::new(
                &aead::CHACHA20_POLY1305,
                &derive(b"teleport/host-credential/v1")?,
            )
            .map_err(|_| anyhow::anyhow!("pairing cipher initialization failed"))?,
        );
        let registration = crate::e2e::Registration::new(
            &derive(b"teleport/device-key-registration/v1")?,
            &transcript,
        )?;
        Ok(Self {
            confirmation,
            encryption,
            transcript,
            registration,
        })
    }
    fn seal(&self, pairing: &Pairing) -> Result<Vec<u8>> {
        let nonce: [u8; 12] = rand::random();
        let mut payload = serde_json::to_vec(pairing)?;
        self.encryption
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(&self.transcript),
                &mut payload,
            )
            .map_err(|_| anyhow::anyhow!("credential encryption failed"))?;
        let mut packet = nonce.to_vec();
        packet.extend_from_slice(&payload);
        Ok(packet)
    }
    fn open(&self, mut packet: Vec<u8>) -> Result<Pairing> {
        ensure!(packet.len() >= 28, "invalid encrypted pairing response");
        let nonce: [u8; 12] = packet[..12].try_into()?;
        let plaintext = self
            .encryption
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(&self.transcript),
                &mut packet[12..],
            )
            .map_err(|_| {
                anyhow::anyhow!("pairing authentication failed; check the code on the host")
            })?;
        let pairing: Pairing = serde_json::from_slice(plaintext)?;
        pairing.validate()?;
        Ok(pairing)
    }
}

async fn write_packet(stream: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> Result<()> {
    ensure!(data.len() <= 4096, "pairing message too large");
    stream.write_u16(data.len() as u16).await?;
    stream.write_all(data).await?;
    Ok(())
}
async fn read_packet(stream: &mut (impl AsyncRead + Unpin), maximum: usize) -> Result<Vec<u8>> {
    let length = stream.read_u16().await? as usize;
    ensure!(
        length > 0 && length <= maximum,
        "invalid pairing message length"
    );
    let mut data = vec![0; length];
    stream.read_exact(&mut data).await?;
    Ok(data)
}

pub async fn pair(address: &str, code: &str) -> Result<Pairing> {
    pair_with(address, code, true).await
}

/// A client from before device keys (`TPPAIR01`).
#[cfg(all(test, target_os = "linux"))]
pub(crate) async fn pair_without_device_key(address: &str, code: &str) -> Result<Pairing> {
    pair_with(address, code, false).await
}

async fn pair_with(address: &str, code: &str, device_key: bool) -> Result<Pairing> {
    validate_address(address)?;
    let code = normalize(code)?;
    tokio::time::timeout(TIMEOUT, async {
        let stream = TcpStream::connect(address).await.context(
            "cannot reach pairing service; start host with --pair and allow TCP on its port",
        )?;
        pair_over(stream, &code, device_key).await
    })
    .await
    .context("pairing timed out; check host code and TCP firewall")?
}

/// Client side of code pairing over any ordered byte stream: direct TCP, or a
/// relay stream (`crate::relay_enroll`). The caller bounds the time.
/// `device_key`: offer a device key, which the host stores with the issued
/// credential ([`MAGIC`]); false only to emulate clients from before device
/// keys ([`MAGIC_V1`]).
pub(crate) async fn pair_over(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    code: &str,
    device_key: bool,
) -> Result<Pairing> {
    exchange_code(stream, code, if device_key { MAGIC } else { MAGIC_V1 }).await
}

pub async fn quick_support(address: &str, code: &str) -> Result<Pairing> {
    validate_address(address)?;
    let code = normalize(code)?;
    tokio::time::timeout(TIMEOUT, async {
        let stream = TcpStream::connect(address)
            .await
            .context("cannot reach Quick Support on this host")?;
        exchange_code(stream, &code, SUPPORT).await
    })
    .await
    .context("Quick Support timed out")?
}

async fn exchange_code(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    code: &str,
    magic: &[u8; 8],
) -> Result<Pairing> {
    let code = normalize(code)?;
    let device_key = magic != MAGIC_V1;
    let (state, message) = Spake2::<Ed25519Group>::start_a(
        &Password::new(code.as_bytes()),
        &Identity::new(CLIENT),
        &Identity::new(HOST),
    );
    stream.write_all(magic).await?;
    write_packet(&mut stream, &message).await?;
    stream.flush().await?;
    // Hosts from before device keys close the connection on `TPPAIR02`.
    let remote = read_packet(&mut stream, 128)
        .await
        .context("no pairing answer; the host may need a newer Teleport")?;
    let shared = state
        .finish(&remote)
        .map_err(|_| anyhow::anyhow!("invalid pairing exchange"))?;
    let keys = Keys::new(magic, &shared, &message, &remote)?;
    let confirmation = hmac::sign(&keys.confirmation, &keys.transcript);
    // The device key goes before the credential exists (`crate::e2e::Registration`).
    let offer = match device_key {
        true => Some(crate::access::DeviceKeyOffer::new()?),
        false => None,
    };
    // A host that finds the confirmation wrong (another code) closes the
    // connection, possibly before the offer is written: a failed write
    // means the same as no answer.
    const REJECTED: &str =
        "pairing rejected; code may be wrong, used, expired, or locked after five attempts";
    async {
        write_packet(&mut stream, confirmation.as_ref()).await?;
        if let Some(offer) = &offer {
            write_packet(&mut stream, &offer.request(&keys.registration)).await?;
        }
        stream.flush().await?;
        anyhow::Ok(())
    }
    .await
    .context(REJECTED)?;
    let packet = read_packet(&mut stream, 4096).await.context(REJECTED)?;
    match offer {
        // Keyed unless the host explicitly (and authenticated) sent its own
        // pairing token, which has no device record.
        Some(offer) => offer
            .accept(&keys.registration, &packet)
            .context("pairing authentication failed; check the code on the host"),
        None => Ok(Pairing {
            device_key: None,
            ..keys.open(packet)?
        }),
    }
}

/// Guest invites (docs/guests.md): the same SPAKE2 exchange as `TPPAIR02`,
/// with the invite's 128-bit secret as the password. The invite id goes
/// first in the clear (so the host can pick the secret) and is bound into
/// the transcript. A device key is mandatory.
pub(crate) const MAGIC_INVITE: &[u8; 8] = b"TPINVT01";
/// Prefix of a guest invite link.
pub const INVITE_PREFIX: &str = "teleport://invite/";

/// `teleport://invite/<id>/<secret>[/<relay host id>]`; as secret as a
/// pairing code until it is used up or expires.
#[derive(Clone, PartialEq, Eq)]
pub struct InviteLink {
    /// 32 hex digits naming the invite on the host (not secret on its own).
    pub id: String,
    /// 32 hex digits: the SPAKE2 password.
    pub secret: String,
    /// The host's relay id (`relay_host`), for enrolling through a relay.
    pub relay_host: Option<String>,
}

impl std::fmt::Debug for InviteLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InviteLink")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// The link for invite `id` with `secret` (no relay host).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn invite_link(id: &str, secret: &str) -> String {
    format!("{INVITE_PREFIX}{id}/{secret}")
}

impl InviteLink {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(text.len() <= 160, "invalid invite link");
        let rest = text
            .strip_prefix(INVITE_PREFIX)
            .context("enter the invite link from the host (teleport://invite/...)")?;
        let parts: Vec<&str> = rest.split('/').collect();
        ensure!(
            (2..=3).contains(&parts.len())
                && parts
                    .iter()
                    .all(|part| part.len() == 32 && part.bytes().all(|b| b.is_ascii_hexdigit())),
            "invalid invite link"
        );
        Ok(Self {
            id: parts[0].to_ascii_lowercase(),
            secret: parts[1].to_ascii_lowercase(),
            relay_host: parts.get(2).map(|host| host.to_ascii_lowercase()),
        })
    }

    #[cfg(test)]
    pub fn link(&self) -> String {
        let base = invite_link(&self.id, &self.secret);
        match &self.relay_host {
            Some(host) => format!("{base}/{host}"),
            None => base,
        }
    }

    fn id_bytes(&self) -> Result<[u8; 16]> {
        let mut bytes = [0; 16];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&self.id[index * 2..index * 2 + 2], 16)?;
        }
        Ok(bytes)
    }
}

/// Enroll as a guest with an invite over direct TCP.
pub async fn join(address: &str, invite: &InviteLink) -> Result<Pairing> {
    validate_address(address)?;
    tokio::time::timeout(TIMEOUT, async {
        let stream = TcpStream::connect(address)
            .await
            .context("cannot reach the host's enrollment port (TCP, same port as the desktop)")?;
        join_over(stream, invite).await
    })
    .await
    .context("invite enrollment timed out; check the address and TCP firewall")?
}

/// Client side of invite enrollment over any ordered byte stream (TCP or
/// a relay stream). The caller bounds the time.
pub(crate) async fn join_over(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    invite: &InviteLink,
) -> Result<Pairing> {
    let id = invite.id_bytes()?;
    let (state, message) = Spake2::<Ed25519Group>::start_a(
        &Password::new(invite.secret.as_bytes()),
        &Identity::new(CLIENT),
        &Identity::new(HOST),
    );
    // A host that knows no live invite with this id closes the connection
    // after reading it, possibly before the rest is written: a write that
    // fails (EPIPE, reset) means the same as no answer.
    const NO_ANSWER: &str = "no answer; the invite may be used up, expired or revoked, or the host needs a newer Teleport";
    async {
        stream.write_all(MAGIC_INVITE).await?;
        write_packet(&mut stream, &id).await?;
        write_packet(&mut stream, &message).await?;
        stream.flush().await?;
        anyhow::Ok(())
    }
    .await
    .context(NO_ANSWER)?;
    let remote = read_packet(&mut stream, 128).await.context(NO_ANSWER)?;
    let shared = state
        .finish(&remote)
        .map_err(|_| anyhow::anyhow!("invalid invite exchange"))?;
    let keys = Keys::with_context(MAGIC_INVITE, &id, &shared, &message, &remote)?;
    let confirmation = hmac::sign(&keys.confirmation, &keys.transcript);
    let offer = crate::access::DeviceKeyOffer::new()?;
    // As above: a host that refuses may close before these are written.
    const REJECTED: &str = "invite rejected; it may be used up, expired or revoked";
    async {
        write_packet(&mut stream, confirmation.as_ref()).await?;
        write_packet(&mut stream, &offer.request(&keys.registration)).await?;
        stream.flush().await?;
        anyhow::Ok(())
    }
    .await
    .context(REJECTED)?;
    let packet = read_packet(&mut stream, 4096).await.context(REJECTED)?;
    offer
        .accept(&keys.registration, &packet)
        .context("invite authentication failed; check the link")
}

/// Host side of invite enrollment (`TPINVT01`): look up the invite, prove
/// its secret, take the device key, then spend one use and store the guest
/// device in one update before sealing its credential to the key.
#[cfg(target_os = "linux")]
pub(crate) async fn accept_invite(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    access: &crate::access::ServerState,
) -> Result<()> {
    let mut magic = [0; 8];
    stream.read_exact(&mut magic).await?;
    ensure!(&magic == MAGIC_INVITE, "unsupported invite protocol");
    let id: [u8; 16] = read_packet(stream, 16)
        .await?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid invite id"))?;
    let id_hex = crate::relay::hex(&id);
    let secret = access.invite_secret(&id_hex)?;
    let client = read_packet(stream, 128).await?;
    let (state, host) = Spake2::<Ed25519Group>::start_b(
        &Password::new(secret.as_bytes()),
        &Identity::new(CLIENT),
        &Identity::new(HOST),
    );
    let shared = state
        .finish(&client)
        .map_err(|_| anyhow::anyhow!("invalid invite exchange"))?;
    let keys = Keys::with_context(MAGIC_INVITE, &id, &shared, &client, &host)?;
    write_packet(stream, &host).await?;
    stream.flush().await?;
    let proof = read_packet(stream, 32).await?;
    hmac::verify(&keys.confirmation, &keys.transcript, &proof)
        .map_err(|_| anyhow::anyhow!("invite authentication failed"))?;
    // The key before anything is spent or issued: without it, nothing is.
    let device_key = crate::access::read_device_key(stream, &keys.registration).await?;
    let device = access.enroll_guest(&id_hex, &secret, &device_key)?;
    // Cancelled before delivery (the exchange dropped mid-write): nobody
    // holds the credential, so the device goes again. The use stays spent.
    struct Undelivered<'a> {
        access: &'a crate::access::ServerState,
        id: Option<String>,
    }
    impl Drop for Undelivered<'_> {
        fn drop(&mut self) {
            if let Some(id) = self.id.take()
                && let Err(error) = self.access.revoke_device(&id)
            {
                tracing::warn!(%error, "could not remove an undelivered guest device");
            }
        }
    }
    let mut guard = Undelivered {
        access,
        id: Some(device.id.clone()),
    };
    let packet = keys
        .registration
        .seal_credential(Some(&device_key), &serde_json::to_vec(&device.pairing)?);
    // `deliver` removes the device itself when the write fails.
    let result = access.deliver(stream, &device, &packet).await;
    guard.id = None;
    if result.is_ok() {
        tracing::info!(device = %device.id, "guest enrolled through an invite");
    }
    result
}

pub struct Enrollment(tokio::task::JoinHandle<()>);
impl Drop for Enrollment {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(target_os = "linux")]
/// `reserved`: the port, already bound (see `host::bind_server`).
pub async fn start(
    address: std::net::SocketAddr,
    pairing: Pairing,
    reserved: Option<tokio::net::TcpSocket>,
) -> Result<Enrollment> {
    enroll(address, pairing, reserved, |code| print_code(address, code)).await
}

pub(crate) fn print_code(address: std::net::SocketAddr, code: &str) {
    println!(
        "Pairing code: {}-{} (one use, expires in 5 minutes; TCP {})",
        &code[..3],
        &code[3..],
        address.port()
    );
}

pub(crate) async fn enroll(
    address: std::net::SocketAddr,
    pairing: Pairing,
    reserved: Option<tokio::net::TcpSocket>,
    display: impl FnOnce(&str),
) -> Result<Enrollment> {
    let listener = match reserved {
        Some(reserved) => reserved.listen(1024),
        None => tokio::net::TcpListener::bind(address).await,
    }
    .context("cannot open code pairing TCP port")?;
    let code = format!("{:06}", rand::random_range(0..1_000_000u32));
    display(&code);
    Ok(Enrollment(tokio::spawn(async move {
        if let Err(error) = serve(listener, &code, &pairing, LIFETIME).await {
            tracing::warn!(%error, "code pairing stopped");
        }
    })))
}

async fn serve(
    listener: tokio::net::TcpListener,
    code: &str,
    pairing: &Pairing,
    lifetime: Duration,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + lifetime;
    for _ in 0..ATTEMPTS {
        if tokio::time::Instant::now() >= deadline {
            return Ok(());
        }
        let Ok(accepted) = tokio::time::timeout_at(deadline, listener.accept()).await else {
            tracing::info!("pairing code expired; restart with --pair for a new code");
            return Ok(());
        };
        let (mut stream, _) = accepted?;
        let mut used = false;
        let result = tokio::time::timeout_at(
            deadline.min(tokio::time::Instant::now() + TIMEOUT),
            accept(&mut stream, code, pairing, &mut used, deadline),
        )
        .await;
        if used {
            tracing::info!("pairing code consumed; future connections use saved trust");
            return Ok(());
        }
        if !matches!(result, Ok(Ok(()))) {
            tracing::warn!("pairing attempt rejected (code not logged)");
        }
    }
    tracing::warn!("pairing disabled after five attempts; restart with --pair for a new code");
    Ok(())
}

pub(crate) async fn accept(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    code: &str,
    pairing: &Pairing,
    used: &mut bool,
    deadline: tokio::time::Instant,
) -> Result<()> {
    accept_with_access(
        stream,
        code,
        pairing,
        used,
        deadline,
        #[cfg(target_os = "linux")]
        None,
    )
    .await
}

#[cfg(target_os = "linux")]
pub(crate) struct DeviceEnrollment<'a> {
    pub access: &'a crate::access::ServerState,
    pub epoch: &'a std::sync::atomic::AtomicU64,
    pub generation: u64,
    pub support: Option<crate::access::SupportPermissions>,
}

pub(crate) async fn accept_with_access(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    code: &str,
    pairing: &Pairing,
    used: &mut bool,
    deadline: tokio::time::Instant,
    #[cfg(target_os = "linux")] access: Option<DeviceEnrollment<'_>>,
) -> Result<()> {
    let mut magic = [0; 8];
    stream.read_exact(&mut magic).await?;
    #[cfg(target_os = "linux")]
    let support = access.as_ref().is_some_and(|a| a.support.is_some());
    #[cfg(not(target_os = "linux"))]
    let support = false;
    ensure!(
        if support {
            &magic == SUPPORT
        } else {
            &magic == MAGIC || &magic == MAGIC_V1
        },
        "unsupported pairing protocol"
    );
    let keyed = &magic != MAGIC_V1;
    let client = read_packet(stream, 128).await?;
    let (state, host) = Spake2::<Ed25519Group>::start_b(
        &Password::new(code.as_bytes()),
        &Identity::new(CLIENT),
        &Identity::new(HOST),
    );
    let shared = state
        .finish(&client)
        .map_err(|_| anyhow::anyhow!("invalid pairing exchange"))?;
    let keys = Keys::new(&magic, &shared, &client, &host)?;
    write_packet(stream, &host).await?;
    stream.flush().await?;
    let proof = read_packet(stream, 32).await?;
    hmac::verify(&keys.confirmation, &keys.transcript, &proof)
        .map_err(|_| anyhow::anyhow!("pairing authentication failed"))?;
    // A capable client's device key, before the code is consumed: without it
    // nothing is issued and the code stays usable.
    let device_key = match keyed {
        true => Some(crate::access::read_device_key(stream, &keys.registration).await?),
        false => None,
    };
    ensure!(
        tokio::time::Instant::now() < deadline,
        "pairing code expired"
    );
    // Consume before releasing credentials, even if the peer disconnects mid-write.
    #[cfg(target_os = "linux")]
    if let Some(access) = &access {
        use std::sync::atomic::Ordering;
        access
            .epoch
            .compare_exchange(
                access.generation,
                access.generation.wrapping_add(1),
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .map_err(|_| anyhow::anyhow!("pairing code closed or replaced"))?;
    }
    *used = true;
    let seal =
        |pairing: &Pairing, stored: Option<&[u8; crate::e2e::DEVICE_PUBLIC_KEY_LEN]>| match keyed {
            true => Ok(keys
                .registration
                .seal_credential(stored, &serde_json::to_vec(pairing)?)),
            false => keys.seal(pairing),
        };
    #[cfg(target_os = "linux")]
    if let Some(access) = access {
        if let Some(grant) = access.support {
            let key = device_key
                .as_ref()
                .context("Quick Support requires a device key")?;
            let credential = access.access.support_session(key, grant)?;
            write_packet(stream, &seal(&credential, Some(key))?).await?;
            stream.flush().await?;
            return Ok(());
        }
        let device = access
            .access
            .enroll_device("Code-paired device", device_key.as_ref())?;
        let packet = seal(&device.pairing, device_key.as_ref())?;
        return access.access.deliver(stream, &device, &packet).await;
    }
    // Ephemeral enrollment: nothing is stored on the host. A keyed client
    // must still prove it holds the key before the code is spent.
    #[cfg(not(target_os = "linux"))]
    let _ = device_key;
    write_packet(stream, &seal(pairing, None)?).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn code_and_address_validation() {
        assert_eq!(normalize("123-456\n").unwrap(), "123456");
        for code in ["12345", "abcdef", "１２３４５６", "1234567"] {
            assert!(normalize(code).is_err());
        }
        for address in ["host", "host:123/a", "user@host:1", "host:2?x"] {
            assert!(validate_address(address).is_err());
        }
        assert!(validate_address("[::1]:4443").is_ok());
    }
    #[test]
    fn invite_links_round_trip_and_reject_garbage() {
        let id = "0123456789abcdef0123456789abcdef";
        let secret = "fedcba9876543210fedcba9876543210";
        let host = "00112233445566778899aabbccddeeff";
        let plain = InviteLink::parse(&format!(" {INVITE_PREFIX}{id}/{secret}\n")).unwrap();
        assert_eq!((plain.id.as_str(), plain.secret.as_str()), (id, secret));
        assert!(plain.relay_host.is_none());
        assert_eq!(plain.link(), invite_link(id, secret));
        let relayed = InviteLink::parse(&format!(
            "{INVITE_PREFIX}{}/{secret}/{host}",
            id.to_uppercase()
        ))
        .unwrap();
        assert_eq!(relayed.id, id);
        assert_eq!(relayed.relay_host.as_deref(), Some(host));
        assert_eq!(relayed.id_bytes().unwrap()[0], 0x01);
        // The secret never shows in debug output.
        assert!(!format!("{relayed:?}").contains(secret));
        for bad in [
            format!("teleport://relay/{id}/123-456"),
            format!("{INVITE_PREFIX}{id}"),
            format!("{INVITE_PREFIX}{id}/{secret}/{host}/{host}"),
            format!("{INVITE_PREFIX}{id}/{}", &secret[1..]),
            format!("{INVITE_PREFIX}{id}/{}g", &secret[1..]),
            format!("{INVITE_PREFIX}{id}/{secret}/"),
        ] {
            assert!(InviteLink::parse(&bad).is_err(), "{bad}");
        }
    }

    /// Invite enrollment over an in-memory stream: the link's secret enrolls
    /// a keyed guest device, a wrong secret or a used-up invite nothing, and
    /// a relay that drops the device key spends no use.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn invite_enrollment_binds_the_key_and_counts_uses() -> Result<()> {
        use crate::access::meddler::Action;
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir()?;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
        let host_token = Pairing {
            token: "a".repeat(64),
            fingerprint: "b".repeat(64),
            device_key: None,
        };
        let state = crate::access::ServerState::open(directory.path(), host_token)?;
        let invite = state.create_invite(
            "Friend",
            1,
            Duration::from_secs(600),
            crate::protocol::Permissions::GUEST_DEFAULT,
        )?;
        let link = InviteLink::parse(&invite.link())?;
        let exchange = |link: InviteLink, drop_key: bool| {
            let state = state.clone();
            async move {
                // Towards the host: 0 magic, 1 id, 2 SPAKE2, 3 confirmation, 4 key.
                let (client, host, relay) = crate::access::meddler::spawn(move |up, index, _| {
                    match drop_key && up && index == 4 {
                        true => Action::HangUp,
                        false => Action::Forward,
                    }
                });
                // The host hangs up when done, as `host_admin` does.
                let accept = async move {
                    let mut host = host;
                    accept_invite(&mut host, &state).await
                };
                let (joined, accepted) = tokio::join!(join_over(client, &link), accept);
                relay.abort();
                (joined, accepted)
            }
        };
        // Wrong secret: key confirmation fails, nothing spent.
        let wrong = InviteLink {
            secret: "0".repeat(32),
            ..link.clone()
        };
        let (joined, accepted) = exchange(wrong, false).await;
        assert!(joined.is_err() && accepted.is_err());
        // The device key dropped by a relay: nothing issued or spent.
        let (joined, accepted) = exchange(link.clone(), true).await;
        assert!(joined.is_err() && accepted.is_err());
        assert!(state.status().devices.is_empty());
        assert_eq!(state.invites().len(), 1);
        // The real link: a keyed guest device.
        let (joined, accepted) = exchange(link.clone(), false).await;
        let guest = joined?;
        accepted?;
        let public =
            crate::e2e::DeviceKey::from_hex(guest.device_key.as_deref().unwrap())?.public_key();
        let hash = crate::e2e::credential_hash(&guest.token).to_vec();
        assert!(state.begin_session_hash(hash.clone(), None).is_err());
        let lease = state.begin_session_hash(hash, Some(&public))?;
        assert_eq!(lease.access().unwrap().role, crate::protocol::Role::Guest);
        // Used up: replaying the link enrolls nothing more.
        let (joined, accepted) = exchange(link, false).await;
        assert!(joined.is_err() && accepted.is_err());
        assert_eq!(state.status().devices.len(), 1);
        Ok(())
    }

    #[test]
    fn authenticated_keys_reject_wrong_code_and_tampering() -> Result<()> {
        let (a, msg_a) = Spake2::<Ed25519Group>::start_a(
            &Password::new(b"123456"),
            &Identity::new(CLIENT),
            &Identity::new(HOST),
        );
        let (b, msg_b) = Spake2::<Ed25519Group>::start_b(
            &Password::new(b"123456"),
            &Identity::new(CLIENT),
            &Identity::new(HOST),
        );
        let ka = Keys::new(MAGIC, &a.finish(&msg_b).unwrap(), &msg_a, &msg_b)?;
        let kb = Keys::new(MAGIC, &b.finish(&msg_a).unwrap(), &msg_a, &msg_b)?;
        hmac::verify(
            &kb.confirmation,
            &kb.transcript,
            hmac::sign(&ka.confirmation, &ka.transcript).as_ref(),
        )
        .unwrap();
        let pairing = Pairing {
            token: "a".repeat(64),
            fingerprint: "b".repeat(64),
            device_key: None,
        };
        let mut encrypted = kb.seal(&pairing)?;
        assert_eq!(ka.open(encrypted.clone())?.token, pairing.token);
        encrypted[20] ^= 1;
        assert!(ka.open(encrypted).is_err());
        let wrong = Keys::new(MAGIC, b"wrong key", &msg_a, &msg_b)?;
        assert!(wrong.open(kb.seal(&pairing)?).is_err());
        Ok(())
    }
    #[cfg(target_os = "linux")]
    struct Meddled {
        client: Result<Pairing>,
        host: Result<()>,
        used: bool,
        /// A hash-only device record existed at some moment of the exchange.
        hash_only_seen: bool,
    }

    /// Code pairing through a [`crate::access::meddler`] relay, against a
    /// host with managed devices (`access`) or only its own pairing file.
    #[cfg(target_os = "linux")]
    async fn meddled_pair(
        access: Option<(&crate::access::ServerState, &std::sync::atomic::AtomicU64)>,
        device_key: bool,
        decide: impl Fn(bool, usize, &[u8]) -> crate::access::meddler::Action + Send + Sync + 'static,
    ) -> Meddled {
        let host_token = Pairing {
            token: "a".repeat(64),
            fingerprint: "b".repeat(64),
            device_key: None,
        };
        let (client, host, relay) = crate::access::meddler::spawn(decide);
        let mut used = false;
        let enrollment = access.map(|(access, epoch)| DeviceEnrollment {
            access,
            epoch,
            support: None,
            generation: epoch.load(std::sync::atomic::Ordering::SeqCst),
        });
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        let accept = async {
            // The host hangs up when done, as `serve` and `host_admin` do.
            let mut host = host;
            accept_with_access(
                &mut host,
                "123456",
                &host_token,
                &mut used,
                deadline,
                enrollment,
            )
            .await
        };
        let exchange = async { tokio::join!(pair_over(client, "123-456", device_key), accept) };
        let hash_only = || {
            access.is_some_and(|(access, _)| {
                access.relay_credentials().iter().any(|c| {
                    c.hash_only() && c.hash != crate::e2e::credential_hash(&host_token.token)
                })
            })
        };
        let mut hash_only_seen = false;
        let watcher = async {
            loop {
                hash_only_seen |= hash_only();
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let (client, host) = tokio::select! {
            result = exchange => result,
            _ = watcher => unreachable!(),
        };
        relay.abort();
        Meddled {
            client,
            host,
            used,
            hash_only_seen: hash_only_seen || hash_only(),
        }
    }

    /// The fix for a relay that dropped or delayed the device key around the
    /// credential: a capable client's device is created with its key or not
    /// at all, and the client keeps nothing unless the host bound its key.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn keyed_code_pairing_resists_a_meddling_relay() -> Result<()> {
        use crate::access::meddler::Action;
        use std::os::unix::fs::PermissionsExt;
        // Towards the host: 0 magic, 1 SPAKE2, 2 confirmation, 3 device key.
        // Towards the client: 0 SPAKE2, 1 credential.
        const KEY: usize = 3;
        let directory = tempfile::tempdir()?;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
        let host_token = Pairing {
            token: "a".repeat(64),
            fingerprint: "b".repeat(64),
            device_key: None,
        };
        let state = crate::access::ServerState::open(directory.path(), host_token.clone())?;
        let epoch = std::sync::atomic::AtomicU64::new(0);
        let access = Some((&*state, &epoch));
        let at_key = |action: fn() -> Action| {
            move |up: bool, index: usize, _: &[u8]| match up && index == KEY {
                true => action(),
                false => Action::Forward,
            }
        };

        // Device key dropped: nothing issued, the code is not even consumed.
        let run = meddled_pair(access, true, at_key(|| Action::HangUp)).await;
        assert!(run.client.is_err() && run.host.is_err() && !run.used && !run.hash_only_seen);
        assert!(state.status().devices.is_empty());

        // The host cannot deliver the credential: it removes the device.
        let run = meddled_pair(access, true, at_key(|| Action::ForwardThenHangUp)).await;
        assert!(run.client.is_err() && run.host.is_err() && run.used && !run.hash_only_seen);
        assert!(state.status().devices.is_empty());

        // Credential dropped after delivery: the client saves nothing; the
        // host keeps a keyed record nobody holds the key for. Pairing again
        // (with a new code) works.
        let run = meddled_pair(access, true, |up, index, _| match !up && index == 1 {
            true => Action::HangUp,
            false => Action::Forward,
        })
        .await;
        assert!(run.client.is_err() && run.host.is_ok() && run.used && !run.hash_only_seen);
        assert_eq!(state.status().devices.len(), 1);

        // Device key held back: no hash-only record at any point; keyed.
        let run = meddled_pair(
            access,
            true,
            at_key(|| Action::Delay(Duration::from_millis(300))),
        )
        .await;
        let paired = run.client?;
        run.host?;
        assert!(!run.hash_only_seen);
        let public =
            crate::e2e::DeviceKey::from_hex(paired.device_key.as_deref().unwrap())?.public_key();
        let hash = crate::e2e::credential_hash(&paired.token).to_vec();
        assert!(state.begin_session_hash(hash.clone(), None).is_err());
        drop(state.begin_session_hash(hash, Some(&public))?);

        // The magic is in the SPAKE2 transcript: stripping the capability, or
        // adding it to an old client's request, fails key confirmation.
        let swap = |to: &'static [u8; 8]| {
            move |up: bool, index: usize, _: &[u8]| match up && index == 0 {
                true => Action::Replace(to.to_vec()),
                false => Action::Forward,
            }
        };
        let run = meddled_pair(access, true, swap(MAGIC_V1)).await;
        assert!(run.client.is_err() && run.host.is_err() && !run.used);
        let run = meddled_pair(access, false, swap(MAGIC)).await;
        assert!(run.client.is_err() && run.host.is_err() && !run.used);
        assert_eq!(state.status().devices.len(), 2);

        // A client from before device keys still pairs, hash-only.
        let run = meddled_pair(access, false, |_, _, _| Action::Forward).await;
        let old = run.client?;
        run.host?;
        assert!(old.device_key.is_none() && run.hash_only_seen);
        assert!(state.authorized(&old.token));

        // A host pairing out its own token says so, authenticated: the
        // client saves it unkeyed (there is no device record to key).
        let run = meddled_pair(None, true, |_, _, _| Action::Forward).await;
        let shared = run.client?;
        run.host?;
        assert!(shared.token == host_token.token && shared.device_key.is_none());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets"]
    async fn code_pairing_rejects_wrong_reuse_expiry_and_exhaustion() -> Result<()> {
        let credential = Pairing {
            token: "a".repeat(64),
            fingerprint: "b".repeat(64),
            device_key: None,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?.to_string();
        let saved = credential.clone();
        let host = tokio::spawn(async move {
            serve(listener, "123456", &saved, Duration::from_secs(10)).await
        });
        assert!(pair(&address, "000000").await.is_err());
        let paired = pair(&address, "123456").await?;
        assert_eq!(paired.token, credential.token);
        // The host's own pairing file has no device record to key.
        assert!(paired.device_key.is_none());
        host.await??;
        assert!(pair(&address, "123456").await.is_err());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?.to_string();
        serve(listener, "123456", &credential, Duration::ZERO).await?;
        assert!(pair(&address, "123456").await.is_err());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?.to_string();
        let host = tokio::spawn(async move {
            serve(listener, "123456", &credential, Duration::from_secs(10)).await
        });
        for _ in 0..ATTEMPTS {
            assert!(pair(&address, "000000").await.is_err());
        }
        host.await??;
        assert!(pair(&address, "123456").await.is_err());
        Ok(())
    }
}
