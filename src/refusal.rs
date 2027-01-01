//! Typed refusals ([`protocol::Refused`]): how a host turns a connection
//! away with a reason the client can act on, instead of a bare close that
//! looks like a dropped connection.
//!
//! The host accepts the connection, writes the refusal where the desktop
//! metadata would be, and closes once the client has read it and left. A
//! client that predates refusals fails to read it as a desktop and fails as
//! it did on a bare close; nothing is negotiated first.

use crate::protocol::Refused;
use anyhow::Result;
use std::time::Duration;

/// Longest a refused connection is kept for its client to read the reason.
///
/// The client closing the connection after reading it is the signal the
/// host waits for. One that never closes (a client that predates refusals
/// and waits on, or a hostile one) gets nothing else and must not hold
/// the host's resources, and no event tells it apart from a slow reader:
/// so the host lets go after this, ample for a reply over a relay.
pub const LINGER: Duration = Duration::from_secs(10);

/// Refused connections held at once. More are closed bare (the client
/// retries), so a flood of bad credentials costs the host a bounded amount.
const MAX_REFUSING: usize = 16;

static REFUSING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_REFUSING);

/// Room to hold one more refused connection, if there is any.
pub fn permit() -> Option<tokio::sync::SemaphorePermit<'static>> {
    REFUSING.try_acquire().ok()
}

/// What a host keeps while the client reads its refusal.
pub struct Published {
    _broadcast: moq_net::broadcast::Producer,
    _metadata: moq_net::track::Producer,
}

/// Announce `refused` as the `desktop` broadcast's metadata on `outgoing`
/// (the origin the client reads the desktop from).
pub fn publish(outgoing: &moq_net::origin::Producer, refused: &Refused) -> Result<Published> {
    let mut broadcast = outgoing.create_broadcast("desktop", moq_net::broadcast::Route::new())?;
    let mut metadata = broadcast.create_track("desktop", None)?;
    let mut group = metadata.append_group()?;
    group.write_frame(moq_net::Timestamp::now(), serde_json::to_vec(refused)?)?;
    group.finish()?;
    broadcast.set_route(moq_net::broadcast::Route::announced())?;
    Ok(Published {
        _broadcast: broadcast,
        _metadata: metadata,
    })
}

/// Keep `published` until `gone` (the client left) or [`LINGER`].
#[cfg(target_os = "linux")]
pub async fn linger(published: Published, gone: impl std::future::Future<Output = ()>) {
    linger_until(published, gone, deadline()).await;
}

/// The end of a refused connection's [`LINGER`], counted from now: the
/// connection's handshake and the wait for the client to leave share it
/// ([`linger_until`]), so a refusal never holds the host longer.
pub fn deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + LINGER
}

/// Keep `published` until `gone` or `deadline` ([`deadline`]).
pub async fn linger_until(
    published: Published,
    gone: impl std::future::Future<Output = ()>,
    deadline: tokio::time::Instant,
) {
    let _ = tokio::time::timeout_at(deadline, gone).await;
    drop(published);
}

/// A connection attempt that `refused` ended, marked
/// [`Failure::Refused`](crate::connection::Failure::Refused) so the card can
/// say why and offer what fixes it (direct and relayed alike).
pub fn error(refused: &Refused) -> anyhow::Error {
    let reason = match &refused.text {
        Some(text) => format!("{}: {text}", refused.refused),
        None => refused.refused.to_string(),
    };
    anyhow::anyhow!(reason).context(crate::connection::Failure::Refused(refused.refused))
}

/// The [`Refusal`](crate::protocol::Refusal) a failed credential check carries (`access` marks
/// expired and used ones), else `AuthRejected`.
#[cfg(target_os = "linux")]
pub fn of(error: &anyhow::Error) -> crate::protocol::Refusal {
    error
        .downcast_ref::<crate::protocol::Refusal>()
        .copied()
        .unwrap_or(crate::protocol::Refusal::AuthRejected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Refusal;

    /// Read the desktop metadata as a client does.
    async fn first_metadata(origin: &moq_net::origin::Producer) -> Result<Vec<u8>> {
        let broadcast = origin
            .consume()
            .announced_broadcast("desktop")
            .await
            .ok_or_else(|| anyhow::anyhow!("not announced"))?;
        let mut track = broadcast.track("desktop")?.subscribe(None).await?;
        let mut group = track
            .recv_group()
            .await?
            .ok_or_else(|| anyhow::anyhow!("no group"))?;
        Ok(
            crate::protocol::read_frame(&mut group, crate::protocol::MAX_CONTROL)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no frame"))?
                .to_vec(),
        )
    }

    #[tokio::test]
    async fn a_published_refusal_reads_back_where_the_desktop_would_be() -> Result<()> {
        let outgoing = moq_net::Origin::random().produce();
        let refused = Refused::new(Refusal::SingleUseSpent, Some("Used already"));
        let published = publish(&outgoing, &refused)?;
        assert_eq!(
            Refused::parse(&first_metadata(&outgoing).await?),
            Some(refused)
        );
        // The client leaving ends the linger: without that signal this
        // would wait a day.
        linger_until(
            published,
            async {},
            tokio::time::Instant::now() + Duration::from_secs(86_400),
        )
        .await;
        Ok(())
    }

    /// The handshake used the linger up: nothing is left for the wait.
    #[tokio::test]
    async fn the_handshake_and_the_wait_share_one_linger() -> Result<()> {
        let outgoing = moq_net::Origin::random().produce();
        let published = publish(&outgoing, &Refused::new(Refusal::AuthRejected, None))?;
        let spent = tokio::time::Instant::now();
        linger_until(published, std::future::pending(), spent).await;
        assert!(deadline() - tokio::time::Instant::now() <= LINGER);
        Ok(())
    }

    #[tokio::test]
    async fn a_client_that_never_leaves_is_let_go() -> Result<()> {
        let outgoing = moq_net::Origin::random().produce();
        let published = publish(&outgoing, &Refused::new(Refusal::AuthRejected, None))?;
        // The bound applies without the client: with none left, at once.
        linger_until(
            published,
            std::future::pending(),
            tokio::time::Instant::now(),
        )
        .await;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn credential_errors_keep_their_refusal() {
        let spent = anyhow::anyhow!("used").context(Refusal::SingleUseSpent);
        assert_eq!(of(&spent), Refusal::SingleUseSpent);
        assert_eq!(of(&anyhow::anyhow!("unknown")), Refusal::AuthRejected);
    }
}
