//! How the host ends a client's connection: always with a reason.
//!
//! Dropping the last `moq_net::Session` clone closes the QUIC connection
//! with code 0 and the reason "dropped", which tells the client nothing
//! ("host closed the session before desktop negotiation: ... dropped (code
//! 0)"). Host paths that end a session go through [`close`] instead, so the
//! QUIC close carries why: the session engine's error, or the host stopping.

/// Close `session` with `reason` as the QUIC close reason. A session already
/// closed keeps its first reason.
pub fn close(session: &moq_net::Session, reason: &str) {
    #[cfg(test)]
    CLOSED.with(|closed| closed.borrow_mut().push(reason.to_owned()));
    session.abort(moq_net::Error::Transport(reason.to_owned()));
}

#[cfg(test)]
thread_local! {
    /// The reasons [`close`] sent on this thread (each test has its own).
    static CLOSED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The reasons [`close`] has sent on this thread since the last call.
#[cfg(test)]
pub fn take_closed() -> Vec<String> {
    CLOSED.with(|closed| std::mem::take(&mut *closed.borrow_mut()))
}

/// A connection on the loopback interface: the host's server (keep it: it
/// owns the endpoint), the accepted request (host side, not yet answered)
/// and the client's handshake (its endpoint and session), which finishes
/// once the host answers.
#[cfg(test)]
pub async fn loopback() -> anyhow::Result<(
    moq_native::Server,
    moq_native::Request,
    tokio::task::JoinHandle<anyhow::Result<(moq_native::Client, moq_net::Session)>>,
)> {
    use anyhow::Context;
    let version: moq_net::Version = crate::protocol::WIRE_VERSION
        .parse()
        .map_err(anyhow::Error::msg)?;
    let mut server = moq_native::ServerConfig::default();
    server.bind = Some("127.0.0.1:0".into());
    server.version = vec![version];
    server.tls.generate = vec!["teleport.local".into()];
    let mut server = server.init()?;
    let fingerprint = server
        .certificates()
        .fingerprints()
        .first()
        .context("no certificate")?
        .clone();
    let url: url::Url = format!("moqt://{}/teleport/test", server.local_addr()?).parse()?;
    let mut client = moq_native::ClientConfig::default();
    client.tls.fingerprint = vec![fingerprint];
    client.version = vec![version];
    let client = client
        .init()?
        .with_publisher(moq_net::Origin::random().produce())
        .with_subscriber(moq_net::Origin::random().produce());
    // The client endpoint goes with its session: dropping it closes it.
    let (failed, dial_failed) = tokio::sync::oneshot::channel();
    let connecting = tokio::spawn(async move {
        match client.connect(url).await {
            Ok(session) => Ok((client, session)),
            Err(error) => {
                // Nothing will reach the server: end the wait below.
                let error = anyhow::Error::from(error);
                let _ = failed.send(format!("{error:#}"));
                Err(error)
            }
        }
    });
    // The dial finishes only after the server answers its request, so
    // before the accept it can only fail.
    let request = tokio::select! {
        request = server.accept() => request.context("server closed")?,
        Ok(error) = dial_failed => anyhow::bail!("the loopback client could not connect: {error}"),
    };
    Ok((server, request, connecting))
}
