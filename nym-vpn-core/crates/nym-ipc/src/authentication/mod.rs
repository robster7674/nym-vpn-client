// Copyright 2026 - Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{Transport, incoming, is_authenticated};
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use nix::unistd::{Gid, Group};

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "freebsd")]
pub(crate) use freebsd::{Transport, incoming, is_authenticated};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::SigningRequirements;
#[allow(unused)]
#[cfg(target_os = "macos")]
pub(crate) use macos::{Transport, incoming, is_authenticated, skip_authentication_checks};

#[cfg(target_os = "windows")]
mod windows;
use tokio::io::AsyncWrite;
#[cfg(target_os = "windows")]
pub(crate) use windows::{Transport, incoming, is_authenticated};

pub(crate) mod error;

use async_stream::try_stream;
use tokio_stream::{Stream, StreamExt};

use std::{io::Result, time::Duration};

use futures::stream::FuturesUnordered;

use crate::auth_result::{AuthenticaticationQuery, AuthenticaticationResult};

pub(crate) async fn authorize(stream: impl AsyncWrite + Unpin) {
    AuthenticaticationResult::Accepted.send(stream).await;
}

#[derive(Clone)]
pub struct AuthenticationLayer<T> {
    listener: T,
    auth_material: Option<AuthenticationMaterial>,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    shutdown_token: tokio_util::sync::CancellationToken,
}

impl<T> AuthenticationLayer<T> {
    fn new(
        listener: T,
        auth_material: Option<AuthenticationMaterial>,
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        shutdown_token: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            listener,
            auth_material,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            shutdown_token,
        }
    }
}

#[derive(Clone)]
#[allow(unused)]
pub struct AuthenticationMaterial {
    pub(crate) disable_client_verification: bool,
    #[cfg(target_os = "windows")]
    pub(crate) nym_certificate_serial_number: String,
    #[cfg(target_os = "macos")]
    pub(crate) signing_requirements: SigningRequirements,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub(crate) nym_vpn_gid: Option<Gid>,
    #[cfg(unix)]
    pub(crate) shutdown_token: tokio_util::sync::CancellationToken,
}

impl AuthenticationMaterial {
    pub fn new(
        disable_client_verification: bool,
        #[cfg(target_os = "windows")] nym_certificate_serial_number: String,
        #[cfg(target_os = "macos")] signing_requirements: SigningRequirements,
        #[cfg(any(target_os = "linux", target_os = "freebsd"))] nym_vpn_group: &str,
        #[cfg(unix)] shutdown_token: tokio_util::sync::CancellationToken,
    ) -> Self {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let nym_vpn_gid = Group::from_name(nym_vpn_group)
            .inspect_err(|err| tracing::warn!("Could not get the group {nym_vpn_group}: {err}"))
            .inspect(|g| {
                if g.is_none() {
                    tracing::warn!("Not group found for {nym_vpn_group}")
                }
            })
            .ok()
            .flatten()
            .map(|g| g.gid);

        Self {
            disable_client_verification,
            #[cfg(target_os = "windows")]
            nym_certificate_serial_number,
            #[cfg(target_os = "macos")]
            signing_requirements,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            nym_vpn_gid,
            #[cfg(unix)]
            shutdown_token,
        }
    }
}

async fn authorized_stream(
    stream: &mut Transport,
    auth_material: Option<AuthenticationMaterial>,
) -> AuthenticaticationResult {
    // do the authentication checks as soon as possible, before we start reading/writing to the stream
    let result = if let Some(auth_material) = auth_material {
        match is_authenticated(stream, auth_material).await {
            Ok(()) => {
                tracing::debug!("Client connection got authorized");
                AuthenticaticationResult::Accepted
            }
            #[cfg(target_os = "linux")]
            Err(err @ error::AuthenticationError::NoAuthenticationAgent) => {
                tracing::warn!("Connection did not get authenticated: {err:?}");
                AuthenticaticationResult::NoAuthenticationAgent
            }
            Err(err) => {
                // Surface auth failures at warn so they appear in the default
                // log level. Without this the actual reason for a stuck
                // "Authentication required" modal is hidden behind RUST_LOG=debug.
                tracing::warn!("Connection did not get authenticated: {err:?}");
                AuthenticaticationResult::Denied
            }
        }
    } else {
        tracing::debug!("Skipping authentication checks");
        AuthenticaticationResult::Accepted
    };

    // A client that never sends its query must not hold the connection open.
    match tokio::time::timeout(QUERY_TIMEOUT, AuthenticaticationQuery::recv(&mut *stream)).await {
        Ok(query) if query.status() => {}
        Ok(_) => tracing::warn!("Query not recognized"),
        Err(_) => tracing::warn!("Client did not send its query in time"),
    }

    result
}

/// How long a client has to send its query after connecting.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for authenticating one connection. It is longer than the
/// polkit prompt on Linux, which waits up to a minute for the user.
const AUTHENTICATION_TIMEOUT: Duration = Duration::from_secs(90);
/// Connections being authenticated at the same time. Further connections wait
/// in the listen backlog.
const MAX_PENDING_AUTHENTICATIONS: usize = 32;
/// Pause after a failed accept, such as when the daemon runs out of file
/// descriptors, so the loop does not spin.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// Authenticates one connection and answers the client. Returns the stream
/// when the client was accepted.
async fn authenticate(
    mut stream: Transport,
    auth_material: Option<AuthenticationMaterial>,
) -> Option<Transport> {
    let handshake = async {
        match authorized_stream(&mut stream, auth_material).await {
            AuthenticaticationResult::Accepted => {
                authorize(&mut stream).await;
                true
            }
            result => {
                result.send(&mut stream).await;
                false
            }
        }
    };
    match tokio::time::timeout(AUTHENTICATION_TIMEOUT, handshake).await {
        Ok(true) => Some(stream),
        Ok(false) => None,
        Err(_) => {
            tracing::warn!("Client authentication timed out");
            None
        }
    }
}

enum Next {
    Shutdown,
    Authenticated(Option<Transport>),
    Accepted(Option<Result<Transport>>),
}

impl<T: Unpin + Stream<Item = Result<Transport>>> AuthenticationLayer<T> {
    /// Accepts connections and yields those that pass authentication.
    ///
    /// Connections are authenticated concurrently, so one client that stalls
    /// the handshake cannot block the others, and a failed accept is logged
    /// instead of ending the server.
    fn stream(mut self) -> impl Stream<Item = Result<Transport>> {
        try_stream! {
            let mut pending = FuturesUnordered::new();
            loop {
                #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
                let shutdown_signal = std::future::pending::<()>();
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                let shutdown_signal = self.shutdown_token.cancelled();

                let can_accept = pending.len() < MAX_PENDING_AUTHENTICATIONS;
                let next = tokio::select! {
                    _ = shutdown_signal => Next::Shutdown,
                    Some(stream) = pending.next(), if !pending.is_empty() => Next::Authenticated(stream),
                    stream = self.listener.next(), if can_accept => Next::Accepted(stream),
                };
                match next {
                    Next::Shutdown | Next::Accepted(None) => break,
                    Next::Authenticated(Some(stream)) => yield stream,
                    Next::Authenticated(None) => {}
                    Next::Accepted(Some(Ok(stream))) => {
                        pending.push(authenticate(stream, self.auth_material.clone()));
                    }
                    Next::Accepted(Some(Err(err))) => {
                        tracing::error!("Failed to accept a client connection: {err}");
                        tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                    }
                }
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "freebsd")))]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::UnboundedReceiverStream;
    use tokio_util::sync::CancellationToken;

    type Incoming = mpsc::UnboundedSender<Result<Transport>>;

    /// An authentication layer without checks, fed by a channel of connections.
    fn layer() -> (
        Incoming,
        CancellationToken,
        impl Stream<Item = Result<Transport>>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let layer =
            AuthenticationLayer::new(UnboundedReceiverStream::new(rx), None, shutdown.clone());
        (tx, shutdown, layer.stream())
    }

    /// Returns the server end of a new connection and its client end.
    fn connection() -> (Transport, Transport) {
        Transport::pair().unwrap()
    }

    async fn handshake(client: &mut Transport) -> AuthenticaticationResult {
        AuthenticaticationQuery::query(&mut *client).await;
        AuthenticaticationResult::recv(&mut *client).await
    }

    #[tokio::test]
    async fn a_stalled_client_does_not_block_others() {
        let (tx, _shutdown, stream) = layer();
        tokio::pin!(stream);

        // The first client connects and never sends its query.
        let (stalled, _stalled_client) = connection();
        tx.send(Ok(stalled)).unwrap();
        let (server, mut client) = connection();
        tx.send(Ok(server)).unwrap();

        let (result, accepted) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(handshake(&mut client), stream.next())
        })
        .await
        .expect("the second client waited for the stalled one");
        assert_eq!(result, AuthenticaticationResult::Accepted);
        assert!(matches!(accepted, Some(Ok(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_sends_no_query_is_answered_after_the_timeout() {
        let (tx, _shutdown, stream) = layer();
        tokio::pin!(stream);
        let (server, mut client) = connection();
        tx.send(Ok(server)).unwrap();

        let accepted = stream.next().await;
        assert!(matches!(accepted, Some(Ok(_))));
        assert_eq!(
            client.read_u8().await.unwrap(),
            u8::from(AuthenticaticationResult::Accepted)
        );
    }

    /// A query this server does not know is logged, the client is answered all the same.
    #[tokio::test]
    async fn a_client_with_an_unknown_query_is_answered() {
        use tokio::io::AsyncWriteExt;

        let (tx, _shutdown, stream) = layer();
        tokio::pin!(stream);
        let (server, mut client) = connection();
        tx.send(Ok(server)).unwrap();
        client.write_u8(0xff).await.unwrap();

        let accepted = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("the server waited for the query timeout");
        assert!(matches!(accepted, Some(Ok(_))));
        assert_eq!(
            AuthenticaticationResult::recv(&mut client).await,
            AuthenticaticationResult::Accepted
        );
    }

    #[tokio::test]
    async fn accept_errors_do_not_end_the_server() {
        let (tx, _shutdown, stream) = layer();
        tokio::pin!(stream);
        tx.send(Err(std::io::Error::other("too many open files")))
            .unwrap();
        let (server, mut client) = connection();
        tx.send(Ok(server)).unwrap();

        let (result, accepted) = tokio::join!(handshake(&mut client), stream.next());
        assert_eq!(result, AuthenticaticationResult::Accepted);
        assert!(matches!(accepted, Some(Ok(_))));
    }

    #[tokio::test]
    async fn shutdown_ends_the_server_while_a_client_stalls() {
        let (tx, shutdown, stream) = layer();
        tokio::pin!(stream);
        let (stalled, _stalled_client) = connection();
        tx.send(Ok(stalled)).unwrap();

        shutdown.cancel();
        let next = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("shutdown waited for the stalled client");
        assert!(next.is_none());
    }

    #[test]
    fn looks_up_the_group_by_name() {
        let root_group = Group::from_gid(Gid::from_raw(0)).unwrap().unwrap();
        let material =
            AuthenticationMaterial::new(false, &root_group.name, CancellationToken::new());
        assert_eq!(material.nym_vpn_gid, Some(Gid::from_raw(0)));
        assert!(!material.disable_client_verification);

        let material =
            AuthenticationMaterial::new(true, "no-such-group-9", CancellationToken::new());
        assert_eq!(material.nym_vpn_gid, None);
        assert!(material.disable_client_verification);
    }

    #[tokio::test]
    async fn the_server_ends_with_its_listener() {
        let (tx, _shutdown, stream) = layer();
        tokio::pin!(stream);
        drop(tx);
        assert!(stream.next().await.is_none());
    }
}
