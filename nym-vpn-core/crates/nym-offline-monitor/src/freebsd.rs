// Copyright 2026 Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

//! Offline monitor that follows the presence of the system default routes.

use std::sync::Arc;

use nym_routing::{DefaultRouteEvent, Error as RoutingError, RouteManagerHandle};
use tokio::sync::{Mutex, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::Connectivity;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to initialize route monitor")]
    StartRouteMonitor(#[from] nym_routing::Error),
}

pub struct ConnectivityHandle {
    state: Arc<Mutex<Connectivity>>,
}

impl ConnectivityHandle {
    /// Returns host connectivity status.
    pub async fn connectivity(&self) -> Connectivity {
        *self.state.lock().await
    }
}

pub async fn spawn_monitor(
    notify_tx: watch::Sender<Connectivity>,
    route_manager: RouteManagerHandle,
    shutdown_token: CancellationToken,
) -> Result<ConnectivityHandle, Error> {
    monitor(notify_tx, route_manager, shutdown_token).await
}

/// Where the monitor learns about default routes: the route manager, or a fake in tests.
#[async_trait::async_trait]
trait DefaultRoutes: Send + Sync + 'static {
    async fn listener(&self) -> Result<mpsc::UnboundedReceiver<DefaultRouteEvent>, RoutingError>;

    /// Connectivity as the current default routes tell it.
    async fn connectivity(&self) -> Result<Connectivity, RoutingError>;
}

#[async_trait::async_trait]
impl DefaultRoutes for RouteManagerHandle {
    async fn listener(&self) -> Result<mpsc::UnboundedReceiver<DefaultRouteEvent>, RoutingError> {
        self.default_route_listener().await
    }

    async fn connectivity(&self) -> Result<Connectivity, RoutingError> {
        let (v4_route, v6_route) = self.get_default_routes().await?;
        Ok(Connectivity::Status {
            ipv4: v4_route.is_some(),
            ipv6: v6_route.is_some(),
        })
    }
}

async fn monitor(
    notify_tx: watch::Sender<Connectivity>,
    routes: impl DefaultRoutes,
    shutdown_token: CancellationToken,
) -> Result<ConnectivityHandle, Error> {
    // note: begin observing before initializing the state
    let mut route_listener = routes.listener().await?;

    let initial = match routes.connectivity().await {
        Ok(connectivity) => connectivity,
        Err(error) => {
            tracing::warn!("Failed to initialize offline monitor: {error}");
            // Fail open: assume that we have connectivity if we cannot determine the existence of
            // a default route, since we don't want to block the user from connecting.
            Connectivity::PresumeOnline
        }
    };
    tracing::info!(
        "Initial connectivity: {}",
        if initial.is_online() {
            "Connected"
        } else {
            "Offline"
        }
    );

    let state = Arc::new(Mutex::new(initial));
    let shared_state = state.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                event = route_listener.recv() => {
                    if event.is_none() {
                        break;
                    }
                    let Ok(connectivity) = routes.connectivity().await else {
                        break;
                    };
                    let mut state = shared_state.lock().await;
                    if *state != connectivity {
                        *state = connectivity;
                        if notify_tx.send(connectivity).is_err() {
                            break;
                        }
                    }
                }
                _ = shutdown_token.cancelled() => break,
            }
        }

        tracing::debug!("Offline monitor exiting");
    });

    Ok(ConnectivityHandle { state })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, time::Duration};

    /// Default routes that a test controls: each `connectivity` call takes the next answer, and
    /// `None` is an error.
    struct FakeRoutes {
        events: std::sync::Mutex<Option<mpsc::UnboundedReceiver<DefaultRouteEvent>>>,
        answers: std::sync::Mutex<VecDeque<Option<Connectivity>>>,
    }

    fn fake_routes(
        answers: impl IntoIterator<Item = Option<Connectivity>>,
    ) -> (FakeRoutes, mpsc::UnboundedSender<DefaultRouteEvent>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let routes = FakeRoutes {
            events: std::sync::Mutex::new(Some(events_rx)),
            answers: std::sync::Mutex::new(answers.into_iter().collect()),
        };
        (routes, events_tx)
    }

    #[async_trait::async_trait]
    impl DefaultRoutes for FakeRoutes {
        async fn listener(
            &self,
        ) -> Result<mpsc::UnboundedReceiver<DefaultRouteEvent>, RoutingError> {
            self.events
                .lock()
                .unwrap()
                .take()
                .ok_or(RoutingError::RouteManagerDown)
        }

        async fn connectivity(&self) -> Result<Connectivity, RoutingError> {
            self.answers
                .lock()
                .unwrap()
                .pop_front()
                .flatten()
                .ok_or(RoutingError::ManagerChannelDown)
        }
    }

    const ONLINE: Connectivity = Connectivity::Status {
        ipv4: true,
        ipv6: false,
    };
    const OFFLINE: Connectivity = Connectivity::Status {
        ipv4: false,
        ipv6: false,
    };

    /// Waits until the monitor has stopped listening for route events.
    async fn stopped(events_tx: &mpsc::UnboundedSender<DefaultRouteEvent>) {
        tokio::time::timeout(Duration::from_secs(5), events_tx.closed())
            .await
            .expect("the monitor did not stop");
    }

    #[tokio::test]
    async fn presumes_online_when_the_routes_are_unknown() {
        let (routes, events_tx) = fake_routes([None]);
        let (notify_tx, _notify_rx) = watch::channel(OFFLINE);
        let handle = monitor(notify_tx, routes, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(handle.connectivity().await, Connectivity::PresumeOnline);
        drop(events_tx);
    }

    #[tokio::test]
    async fn fails_without_a_route_listener() {
        let (routes, _events_tx) = fake_routes([]);
        routes.events.lock().unwrap().take();
        let (notify_tx, _notify_rx) = watch::channel(OFFLINE);
        assert!(matches!(
            monitor(notify_tx, routes, CancellationToken::new()).await,
            Err(Error::StartRouteMonitor(_))
        ));
    }

    #[tokio::test]
    async fn notifies_changes_and_stops_when_the_routes_cannot_be_read() {
        let (routes, events_tx) = fake_routes([Some(OFFLINE), Some(ONLINE), Some(ONLINE), None]);
        let (notify_tx, mut notify_rx) = watch::channel(OFFLINE);
        let handle = monitor(notify_tx, routes, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(handle.connectivity().await, OFFLINE);

        events_tx.send(DefaultRouteEvent::AddedOrChangedV4).unwrap();
        tokio::time::timeout(Duration::from_secs(5), notify_rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*notify_rx.borrow_and_update(), ONLINE);
        assert_eq!(handle.connectivity().await, ONLINE);

        // The same connectivity again is not notified, and an error stops the monitor.
        events_tx.send(DefaultRouteEvent::AddedOrChangedV6).unwrap();
        events_tx.send(DefaultRouteEvent::RemovedV6).unwrap();
        stopped(&events_tx).await;
        assert!(!notify_rx.has_changed().unwrap_or(false));
        assert_eq!(handle.connectivity().await, ONLINE);
    }

    #[tokio::test]
    async fn stops_when_nobody_is_notified() {
        let (routes, events_tx) = fake_routes([Some(ONLINE), Some(OFFLINE)]);
        let (notify_tx, notify_rx) = watch::channel(ONLINE);
        let handle = monitor(notify_tx, routes, CancellationToken::new())
            .await
            .unwrap();
        drop(notify_rx);
        events_tx.send(DefaultRouteEvent::RemovedV4).unwrap();
        stopped(&events_tx).await;
        // The state is updated before the notification fails.
        assert_eq!(handle.connectivity().await, OFFLINE);
    }

    #[tokio::test]
    async fn stops_on_shutdown_and_when_the_route_manager_goes_away() {
        let (routes, events_tx) = fake_routes([Some(ONLINE)]);
        let (notify_tx, _notify_rx) = watch::channel(ONLINE);
        let shutdown_token = CancellationToken::new();
        monitor(notify_tx, routes, shutdown_token.clone())
            .await
            .unwrap();
        shutdown_token.cancel();
        stopped(&events_tx).await;

        let (routes, events_tx) = fake_routes([Some(ONLINE)]);
        let (notify_tx, notify_rx) = watch::channel(ONLINE);
        monitor(notify_tx, routes, CancellationToken::new())
            .await
            .unwrap();
        drop(events_tx);
        // The monitor drops its sender when it ends.
        let mut notify_rx = notify_rx;
        tokio::time::timeout(Duration::from_secs(5), notify_rx.changed())
            .await
            .unwrap()
            .unwrap_err();
    }

    /// Follows the default routes of the machine, which needs one.
    #[tokio::test]
    #[ignore = "reads the routing table of the machine, which needs a default route"]
    async fn reports_the_default_routes_of_the_machine() {
        let route_manager = RouteManagerHandle::spawn().await.unwrap();
        let (notify_tx, _notify_rx) = watch::channel(Connectivity::PresumeOnline);
        let shutdown_token = CancellationToken::new();

        let handle = spawn_monitor(notify_tx, route_manager.clone(), shutdown_token.clone())
            .await
            .unwrap();
        let (v4, v6) = route_manager.get_default_routes().await.unwrap();
        assert_eq!(
            handle.connectivity().await,
            Connectivity::Status {
                ipv4: v4.is_some(),
                ipv6: v6.is_some(),
            }
        );
        assert!(handle.connectivity().await.is_online());

        shutdown_token.cancel();
        route_manager.stop().await;
    }

    fn route(args: &[&str]) -> String {
        let output = std::process::Command::new("/sbin/route")
            .arg("-n")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "route {args:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Puts the IPv4 default route back, even if the test fails.
    struct RestoreDefaultRoute(String);

    impl Drop for RestoreDefaultRoute {
        fn drop(&mut self) {
            let _ = std::process::Command::new("/sbin/route")
                .args(["-n", "add", "-inet", "default", &self.0])
                .status();
        }
    }

    /// Goes offline when the default route goes away and online when it is back, requires root.
    ///
    /// The machine has no IPv4 default route for a moment.
    #[tokio::test]
    #[ignore = "removes the default route of the machine for a moment, requires root"]
    async fn follows_the_default_route() {
        let gateway = route(&["get", "-inet", "default"])
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("gateway:")
                    .map(|g| g.trim().to_owned())
            })
            .expect("the test needs an IPv4 default route through a gateway");

        let route_manager = RouteManagerHandle::spawn().await.unwrap();
        let (notify_tx, mut notify_rx) = watch::channel(Connectivity::PresumeOnline);
        let shutdown_token = CancellationToken::new();
        let handle = spawn_monitor(notify_tx, route_manager.clone(), shutdown_token.clone())
            .await
            .unwrap();
        let ipv4 = |connectivity: Connectivity| match connectivity {
            Connectivity::Status { ipv4, .. } => ipv4,
            Connectivity::PresumeOnline => panic!("the routes are known"),
        };
        assert!(ipv4(handle.connectivity().await));

        let restore = RestoreDefaultRoute(gateway.clone());
        route(&["delete", "-inet", "default"]);
        tokio::time::timeout(std::time::Duration::from_secs(10), notify_rx.changed())
            .await
            .expect("no notification within 10 s")
            .unwrap();
        assert!(!ipv4(*notify_rx.borrow_and_update()));
        assert!(!ipv4(handle.connectivity().await));

        drop(restore);
        tokio::time::timeout(std::time::Duration::from_secs(10), notify_rx.changed())
            .await
            .expect("no notification within 10 s")
            .unwrap();
        assert!(ipv4(*notify_rx.borrow_and_update()));

        // The monitor ends with the route manager.
        route_manager.stop().await;
        drop(shutdown_token);
    }
}
