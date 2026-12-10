// Copyright 2026 Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

//! FreeBSD route manager.
//!
//! Routes are installed and removed by running route(8), and the system default routes are read
//! from `netstat -rn`. A `PF_ROUTE` socket tells the manager when the routing table changes, so the
//! default routes are only read again after a change.
//!
//! A default route through the tunnel is installed as two halves (`0.0.0.0/1` and `128.0.0.0/1`,
//! `::/1` and `8000::/1`). They are more specific than the system default route, so that route is
//! never replaced or deleted, and the routes through a tun device go away with the device if the
//! daemon dies.

use std::{
    collections::HashSet,
    ffi::CString,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    process::Stdio,
    time::Duration,
};

use ipnetwork::IpNetwork;
use tokio::{io::unix::AsyncFd, process::Command, sync::mpsc, time::Instant};

use super::{DefaultRouteEvent, RouteManagerCommand};
use crate::{AddressFamily, DefaultRouteInterfaces, NetNode, RequiredRoute};

const ROUTE_BINARY: &str = "/sbin/route";
const NETSTAT_BINARY: &str = "/usr/bin/netstat";

/// How long to wait for the routing table to settle after a change before reading it.
const ROUTE_CHANGE_DEBOUNCE: Duration = Duration::from_millis(200);

/// How often the default routes are read even if the routing socket reports no change.
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How often the default routes are read if the routing socket could not be opened.
const POLL_INTERVAL_WITHOUT_ROUTING_SOCKET: Duration = Duration::from_secs(2);

/// Interface name prefixes that are treated as tunnels rather than physical interfaces.
const TUNNEL_INTERFACE_PREFIXES: &[&str] = &["tun", "tap", "wg", "ipsec", "gif", "gre", "ovpn"];

/// Route manager error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Failed to run route(8).
    #[error("failed to run route(8)")]
    Spawn(#[source] std::io::Error),
    /// route(8) exited with an error.
    #[error("route(8) failed: {0}")]
    Route(String),
    /// There is no system default route to resolve a default node with.
    #[error("no default route found")]
    NoDefaultRoute,
}

/// The system default route for one address family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultRoute {
    /// Interface name.
    pub interface: String,

    /// Interface index.
    pub interface_index: u16,

    /// Router IP, if the default route has a gateway.
    pub router_ip: Option<IpAddr>,
}

/// A route that has been installed by this manager.
#[derive(Debug)]
struct InstalledRoute {
    prefix: IpNetwork,
}

pub struct RouteManagerImpl {
    required: HashSet<RequiredRoute>,
    installed: Vec<InstalledRoute>,
    listeners: Vec<mpsc::UnboundedSender<DefaultRouteEvent>>,
    default_routes: (Option<DefaultRoute>, Option<DefaultRoute>),
}

impl RouteManagerImpl {
    pub async fn new() -> Result<Self, Error> {
        let default_routes = (
            get_default_route(AddressFamily::Ipv4).await,
            get_default_route(AddressFamily::Ipv6).await,
        );
        Ok(Self {
            required: HashSet::new(),
            installed: Vec::new(),
            listeners: Vec::new(),
            default_routes,
        })
    }

    pub(crate) async fn run(mut self, mut manage_rx: mpsc::UnboundedReceiver<RouteManagerCommand>) {
        let mut route_socket = RouteSocket::open()
            .inspect_err(|error| {
                tracing::warn!(
                    "Failed to open a routing socket, polling the routing table: {error}"
                )
            })
            .ok();
        let poll_interval = if route_socket.is_some() {
            FALLBACK_POLL_INTERVAL
        } else {
            POLL_INTERVAL_WITHOUT_ROUTING_SOCKET
        };
        let mut poll = tokio::time::interval(poll_interval);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        // Set when the routing socket reported a change that has not been looked at yet.
        let mut pending_change: Option<Instant> = None;

        loop {
            tokio::select! {
                command = manage_rx.recv() => {
                    let Some(command) = command else { break };
                    if self.handle_command(command).await {
                        break;
                    }
                }
                result = next_route_change(route_socket.as_ref()) => {
                    if let Err(error) = result {
                        // The manager keeps working without the socket, by polling.
                        tracing::error!(
                            "Failed to read from the routing socket, polling from now on: {error}"
                        );
                        route_socket = None;
                        poll = tokio::time::interval(POLL_INTERVAL_WITHOUT_ROUTING_SOCKET);
                        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        continue;
                    }
                    pending_change.get_or_insert_with(|| Instant::now() + ROUTE_CHANGE_DEBOUNCE);
                }
                _ = sleep_until(pending_change) => {
                    pending_change = None;
                    self.poll_default_routes().await;
                }
                _ = poll.tick() => {
                    self.poll_default_routes().await;
                }
            }
        }

        self.remove_installed().await;
    }

    /// Handle a command. Returns `true` if the manager should shut down.
    async fn handle_command(&mut self, command: RouteManagerCommand) -> bool {
        match command {
            RouteManagerCommand::AddRoutes(routes, result_tx) => {
                let result = self.add_routes(routes).await;
                let _ = result_tx.send(result);
            }
            RouteManagerCommand::ClearRoutes => {
                self.required.clear();
                self.remove_installed().await;
            }
            RouteManagerCommand::RefreshRoutes => {
                self.default_routes = (
                    get_default_route(AddressFamily::Ipv4).await,
                    get_default_route(AddressFamily::Ipv6).await,
                );
                self.reapply_routes().await;
            }
            RouteManagerCommand::NewDefaultRouteListener(response_tx) => {
                let (tx, rx) = mpsc::unbounded_channel();
                self.listeners.push(tx);
                let _ = response_tx.send(rx);
            }
            RouteManagerCommand::GetDefaultRoutes(response_tx) => {
                let _ = response_tx.send(self.default_routes.clone());
            }
            RouteManagerCommand::Shutdown(done_tx) => {
                self.remove_installed().await;
                let _ = done_tx.send(());
                return true;
            }
        }
        false
    }

    async fn add_routes(&mut self, routes: HashSet<RequiredRoute>) -> Result<(), Error> {
        // A failed batch is undone as a whole, and only that batch: routes added earlier stay.
        let first_of_batch = self.installed.len();
        let mut added = Vec::new();
        for route in routes {
            if let Err(error) = self.install(&route).await {
                self.required.remove(&route);
                for route in &added {
                    self.required.remove(route);
                }
                self.remove_installed_from(first_of_batch).await;
                return Err(error);
            }
            if self.required.insert(route.clone()) {
                added.push(route);
            }
        }
        Ok(())
    }

    /// Install a single route and record it so that it is removed again later.
    ///
    /// A default route is installed as its two halves. See the module documentation.
    async fn install(&mut self, route: &RequiredRoute) -> Result<(), Error> {
        let (gateway, interface) = self.resolve_node(route)?;

        for prefix in split_default_route(route.prefix) {
            let args = route_args("add", &prefix, route.mtu, gateway, interface.as_deref());

            if let Err(error) = run_route(&args).await {
                // The same route may be left by a daemon that crashed, and is then taken over. A
                // route that goes elsewhere belongs to someone else, such as another VPN: changing
                // it here would also delete it on disconnect.
                if !existing_route_is_identical(&prefix, gateway, interface.as_deref()).await {
                    return Err(error);
                }
                tracing::info!("Route {prefix} already exists, taking it over");
                let change_args =
                    route_args("change", &prefix, route.mtu, gateway, interface.as_deref());
                run_route(&change_args).await?;
            }

            tracing::debug!("Added route {prefix}");
            self.installed.push(InstalledRoute { prefix });
        }
        Ok(())
    }

    fn resolve_node(
        &self,
        route: &RequiredRoute,
    ) -> Result<(Option<IpAddr>, Option<String>), Error> {
        match &route.node {
            NetNode::RealNode(node) => {
                Ok((node.get_address(), node.get_device().map(String::from)))
            }
            NetNode::DefaultNode => {
                let default_route = if route.prefix.is_ipv4() {
                    &self.default_routes.0
                } else {
                    &self.default_routes.1
                };
                let default_route = default_route.as_ref().ok_or(Error::NoDefaultRoute)?;
                Ok((
                    default_route.router_ip,
                    Some(default_route.interface.clone()),
                ))
            }
        }
    }

    async fn remove_installed(&mut self) {
        self.remove_installed_from(0).await;
    }

    /// Removes the routes installed from position `first` on.
    async fn remove_installed_from(&mut self, first: usize) {
        let first = first.min(self.installed.len());
        for route in self.installed.drain(first..) {
            let args = delete_args(&route.prefix);
            if let Err(error) = run_route(&args).await {
                tracing::warn!("Failed to remove route {}: {error}", route.prefix);
            }
        }
    }

    /// Remove all installed routes and add them again, resolving default nodes anew.
    async fn reapply_routes(&mut self) {
        self.remove_installed().await;
        for route in self.required.clone() {
            if let Err(error) = self.install(&route).await {
                tracing::error!("Failed to re-add route {}: {error}", route.prefix);
            }
        }
    }

    async fn poll_default_routes(&mut self) {
        let current = (
            get_default_route(AddressFamily::Ipv4).await,
            get_default_route(AddressFamily::Ipv6).await,
        );
        if current == self.default_routes {
            return;
        }

        let events = default_route_events(&self.default_routes, &current);
        self.default_routes = current;

        if self
            .required
            .iter()
            .any(|route| matches!(route.node, NetNode::DefaultNode))
        {
            self.reapply_routes().await;
        }

        self.listeners
            .retain(|listener| events.iter().all(|event| listener.send(*event).is_ok()));
    }
}

type DefaultRoutes = (Option<DefaultRoute>, Option<DefaultRoute>);

/// The events that tell listeners how the default routes changed from `old` to `new`.
fn default_route_events(old: &DefaultRoutes, new: &DefaultRoutes) -> Vec<DefaultRouteEvent> {
    let mut events = Vec::new();
    match (&old.0, &new.0) {
        (_, Some(_)) if old.0 != new.0 => events.push(DefaultRouteEvent::AddedOrChangedV4),
        (Some(_), None) => events.push(DefaultRouteEvent::RemovedV4),
        _ => (),
    }
    match (&old.1, &new.1) {
        (_, Some(_)) if old.1 != new.1 => events.push(DefaultRouteEvent::AddedOrChangedV6),
        (Some(_), None) => events.push(DefaultRouteEvent::RemovedV6),
        _ => (),
    }
    events
}

/// Get every interface currently holding a default route for the given address family.
pub async fn get_default_route_interfaces(
    family: AddressFamily,
) -> Result<DefaultRouteInterfaces, super::Error> {
    Ok(classify_default_routes(default_routes(family).await))
}

/// Splits default routes into physical and virtual interfaces. A tunnel-like interface counts as
/// physical when it is the uplink that [`select_default_route`] picks, as with PPPoE over
/// ppp(8), so that it is not reported as a competing VPN.
fn classify_default_routes(routes: Vec<DefaultRoute>) -> DefaultRouteInterfaces {
    let uplink = select_default_route(routes.clone()).map(|route| route.interface);
    let mut result = DefaultRouteInterfaces::default();
    for route in routes {
        if is_tunnel_like_interface(&route.interface) && uplink.as_ref() != Some(&route.interface) {
            result.virtual_.insert(route.interface);
        } else {
            result.physical.insert(route.interface);
        }
    }
    result
}

fn is_tunnel_like_interface(name: &str) -> bool {
    TUNNEL_INTERFACE_PREFIXES.iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    })
}

fn family_flag(is_ipv4: bool) -> &'static str {
    if is_ipv4 { "-inet" } else { "-inet6" }
}

/// Returns the prefixes to install for `prefix`: the two halves for a default route, otherwise
/// `prefix` itself.
fn split_default_route(prefix: IpNetwork) -> Vec<IpNetwork> {
    if prefix.prefix() != 0 {
        return vec![prefix];
    }
    let halves = match prefix {
        IpNetwork::V4(_) => [
            IpNetwork::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 1),
            IpNetwork::new(IpAddr::V4(Ipv4Addr::new(128, 0, 0, 0)), 1),
        ],
        IpNetwork::V6(_) => [
            IpNetwork::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 1),
            IpNetwork::new(IpAddr::V6(Ipv6Addr::new(0x8000, 0, 0, 0, 0, 0, 0, 0)), 1),
        ],
    };
    halves
        .into_iter()
        .map(|half| half.expect("a /1 prefix is valid"))
        .collect()
}

fn route_args(
    operation: &str,
    prefix: &IpNetwork,
    mtu: Option<u16>,
    gateway: Option<IpAddr>,
    interface: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "-n".to_owned(),
        operation.to_owned(),
        family_flag(prefix.is_ipv4()).to_owned(),
    ];
    push_destination(&mut args, prefix);

    match (gateway, interface) {
        (Some(gateway), Some(interface)) => {
            args.extend([
                gateway_arg(gateway, interface),
                "-ifp".to_owned(),
                interface.to_owned(),
            ]);
        }
        (Some(gateway), None) => args.push(gateway.to_string()),
        (None, Some(interface)) => args.extend(["-interface".to_owned(), interface.to_owned()]),
        (None, None) => (),
    }

    if let Some(mtu) = mtu {
        args.extend(["-mtu".to_owned(), mtu.to_string()]);
    }
    args
}

/// An IPv6 link-local gateway is only unique with its zone, as in `fe80::1%em0`.
fn gateway_arg(gateway: IpAddr, interface: &str) -> String {
    match gateway {
        IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80 => format!("{v6}%{interface}"),
        _ => gateway.to_string(),
    }
}

/// Whether the route to exactly `prefix` goes through `gateway` and `interface`.
async fn existing_route_is_identical(
    prefix: &IpNetwork,
    gateway: Option<IpAddr>,
    interface: Option<&str>,
) -> bool {
    let mut args = vec![
        "-n".to_owned(),
        "get".to_owned(),
        family_flag(prefix.is_ipv4()).to_owned(),
    ];
    push_destination(&mut args, prefix);
    match Command::new(binary(ROUTE_BINARY))
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .await
    {
        Ok(output) if output.status.success() => route_get_matches(
            &String::from_utf8_lossy(&output.stdout),
            prefix,
            gateway,
            interface,
        ),
        _ => false,
    }
}

/// Whether `route -n get` output describes a route to exactly `prefix` through `gateway` and
/// `interface`.
///
/// The output has lines such as `destination: 0.0.0.0`, `mask: 128.0.0.0`, `gateway: 10.0.0.1`
/// and `interface: em0`. route(8) writes the unspecified address as `default`, a link-local
/// gateway with its zone, and leaves out the mask of a host route.
fn route_get_matches(
    output: &str,
    prefix: &IpNetwork,
    gateway: Option<IpAddr>,
    interface: Option<&str>,
) -> bool {
    let field = |name: &str| {
        output
            .lines()
            .find_map(|line| line.trim().strip_prefix(name).map(str::trim))
    };
    let address = |value: &str| -> Option<IpAddr> {
        if value == "default" {
            return Some(if prefix.is_ipv4() {
                IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
            } else {
                IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
            });
        }
        value.split('%').next()?.parse().ok()
    };

    let destination_matches = field("destination:").and_then(address) == Some(prefix.network());
    let host_prefix = if prefix.is_ipv4() { 32 } else { 128 };
    let mask_matches = match field("mask:") {
        Some(mask) => address(mask) == Some(prefix.mask()),
        None => prefix.prefix() == host_prefix,
    };
    let gateway_matches =
        gateway.is_none_or(|gateway| field("gateway:").and_then(address) == Some(gateway));
    let interface_matches =
        interface.is_none_or(|interface| field("interface:") == Some(interface));
    destination_matches && mask_matches && gateway_matches && interface_matches
}

fn delete_args(prefix: &IpNetwork) -> Vec<String> {
    let mut args = vec![
        "-n".to_owned(),
        "delete".to_owned(),
        family_flag(prefix.is_ipv4()).to_owned(),
    ];
    push_destination(&mut args, prefix);
    args
}

fn push_destination(args: &mut Vec<String>, prefix: &IpNetwork) {
    let host_prefix = if prefix.is_ipv4() { 32 } else { 128 };
    if prefix.prefix() == host_prefix {
        args.extend(["-host".to_owned(), prefix.ip().to_string()]);
    } else {
        args.extend([
            "-net".to_owned(),
            format!("{}/{}", prefix.network(), prefix.prefix()),
        ]);
    }
}

/// The path of a system tool. Tests can replace route(8) and netstat(1) with fakes, to reach the
/// paths where they fail.
#[cfg(not(test))]
fn binary(path: &'static str) -> std::path::PathBuf {
    std::path::PathBuf::from(path)
}

#[cfg(test)]
fn binary(path: &'static str) -> std::path::PathBuf {
    tests::FAKE_BINARIES.with(|fakes| {
        fakes
            .borrow()
            .get(path)
            .cloned()
            .unwrap_or_else(|| std::path::PathBuf::from(path))
    })
}

async fn run_route(args: &[String]) -> Result<(), Error> {
    let output = Command::new(binary(ROUTE_BINARY))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(Error::Spawn)?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(Error::Route(format!(
            "`route {}`: {}",
            args.join(" "),
            stderr.trim()
        )))
    }
}

/// Look up the default route for the address family, or `None` if there is none.
async fn get_default_route(family: AddressFamily) -> Option<DefaultRoute> {
    select_default_route(default_routes(family).await)
}

/// Picks the system default route: the first one on a physical interface, or else the first one
/// on a tunnel-like interface.
///
/// The fallback matters for uplinks that are tunnels themselves, such as PPPoE through ppp(8),
/// which runs over a `tunN` device. A route through the VPN tunnel is never picked here, because
/// this manager installs it as two /1 halves, and netstat(1) lists only a /0 route as `default`.
fn select_default_route(routes: Vec<DefaultRoute>) -> Option<DefaultRoute> {
    let physical = routes
        .iter()
        .position(|route| !is_tunnel_like_interface(&route.interface));
    routes.into_iter().nth(physical.unwrap_or(0))
}

/// Returns every default route of `family` in the main routing table, in the order netstat(1)
/// lists them.
async fn default_routes(family: AddressFamily) -> Vec<DefaultRoute> {
    let family = match family {
        AddressFamily::Ipv4 => "inet",
        AddressFamily::Ipv6 => "inet6",
    };
    let output = match Command::new(binary(NETSTAT_BINARY))
        .args(["-rn", "-f", family])
        .stdin(Stdio::null())
        .output()
        .await
    {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            tracing::warn!(
                "netstat -rn failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return Vec::new();
        }
        Err(error) => {
            tracing::warn!("Failed to run netstat: {error}");
            return Vec::new();
        }
    };
    parse_netstat_default_routes(&String::from_utf8_lossy(&output.stdout))
        .into_iter()
        .filter_map(|(interface, router_ip)| {
            let interface_index = interface_index(&interface)?;
            Some(DefaultRoute {
                interface,
                interface_index,
                router_ip,
            })
        })
        .collect()
}

/// Parses the `default` rows of `netstat -rn` into (interface, gateway) pairs.
///
/// The columns are found from the header row, because they differ between FreeBSD versions and
/// with `-W`. A gateway that is not an address, such as `link#1`, is returned as `None`.
fn parse_netstat_default_routes(output: &str) -> Vec<(String, Option<IpAddr>)> {
    let mut columns = None;
    let mut routes = Vec::new();

    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.first() {
            Some(&"Destination") => {
                let gateway = fields.iter().position(|field| *field == "Gateway");
                let netif = fields.iter().position(|field| *field == "Netif");
                columns = gateway.zip(netif);
            }
            Some(&"default") => {
                let Some((gateway, netif)) = columns else {
                    continue;
                };
                let Some(interface) = fields.get(netif) else {
                    continue;
                };
                // An IPv6 link-local gateway carries a zone, such as `fe80::1%em0`.
                let router_ip = fields
                    .get(gateway)
                    .and_then(|value| value.split('%').next())
                    .and_then(|value| value.parse::<IpAddr>().ok());
                routes.push(((*interface).to_owned(), router_ip));
            }
            _ => (),
        }
    }
    routes
}

/// A `PF_ROUTE` socket, used only to learn that the routing table or an interface changed.
struct RouteSocket(AsyncFd<OwnedFd>);

impl RouteSocket {
    fn open() -> io::Result<Self> {
        // SAFETY: plain socket(2) call; the result is checked before use.
        let fd = unsafe {
            libc::socket(
                libc::PF_ROUTE,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::AF_UNSPEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a valid descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: the descriptor is owned by the `AsyncFd` and closed only when it is dropped.
        Ok(Self(unsafe { AsyncFd::register(fd) }?))
    }

    /// Waits for a message about a route, address or interface change.
    async fn next_change(&self) -> io::Result<()> {
        let mut buf = [0u8; 2048];
        loop {
            let mut guard = self.0.readable().await?;
            let read = guard.try_io(|fd| {
                // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match read {
                Ok(Ok(len)) if is_relevant_route_message(&buf[..len]) => return Ok(()),
                Ok(Ok(_)) => (),
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => (),
                // The socket buffer overflowed and messages were lost, so something changed.
                Ok(Err(error)) if error.raw_os_error() == Some(libc::ENOBUFS) => return Ok(()),
                Ok(Err(error)) => return Err(error),
                Err(_would_block) => (),
            }
        }
    }
}

/// Returns whether a routing socket message can change the default routes.
fn is_relevant_route_message(message: &[u8]) -> bool {
    // Every routing message starts with `u_short rtm_msglen; u_char rtm_version; u_char rtm_type`.
    let Some(&message_type) = message.get(3) else {
        return false;
    };
    [
        libc::RTM_ADD,
        libc::RTM_DELETE,
        libc::RTM_CHANGE,
        libc::RTM_NEWADDR,
        libc::RTM_DELADDR,
        libc::RTM_IFINFO,
        libc::RTM_IFANNOUNCE,
    ]
    .contains(&i32::from(message_type))
}

/// Waits for the next change from the routing socket, or forever without one.
async fn next_route_change(route_socket: Option<&RouteSocket>) -> io::Result<()> {
    match route_socket {
        Some(route_socket) => route_socket.next_change().await,
        None => std::future::pending().await,
    }
}

/// Sleeps until `deadline`, or forever without one.
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn interface_index(name: &str) -> Option<u16> {
    let name = CString::new(name).ok()?;
    // SAFETY: `name` is a valid NUL-terminated string.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    u16::try_from(index).ok().filter(|index| *index != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::HashMap, path::PathBuf};

    thread_local! {
        /// System tools replaced by fakes, for the test running on this thread. The tests that
        /// use them run on a current-thread runtime, so every task sees the same fakes.
        pub(super) static FAKE_BINARIES: RefCell<HashMap<&'static str, PathBuf>> =
            RefCell::default();
    }

    /// A fake system tool: a shell script that logs its arguments and then runs `body`.
    struct Fake {
        dir: tempfile::TempDir,
    }

    impl Fake {
        fn new(tool: &'static str, body: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("tool");
            let log = dir.path().join("log");
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\n{body}\n",
                    log.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            FAKE_BINARIES.with(|fakes| fakes.borrow_mut().insert(tool, path));
            Fake { dir }
        }

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            FAKE_BINARIES.with(|fakes| fakes.borrow_mut().clear());
        }
    }

    fn manager() -> RouteManagerImpl {
        RouteManagerImpl {
            required: HashSet::new(),
            installed: Vec::new(),
            listeners: Vec::new(),
            default_routes: (None, None),
        }
    }

    fn via_tun9(network: &str) -> RequiredRoute {
        RequiredRoute::new(
            network.parse().unwrap(),
            crate::Node::new("10.9.0.1".parse().unwrap(), "tun9".to_owned()),
        )
    }

    const ROUTE_GET_TUN9: &str = r#"echo '   route to: 198.51.100.0
destination: 198.51.100.0
       mask: 255.255.255.0
    gateway: 10.9.0.1
  interface: tun9'"#;

    #[tokio::test]
    async fn a_route_that_cannot_be_added_or_looked_up_is_an_error() {
        let route = Fake::new(
            ROUTE_BINARY,
            r#"echo "route: writing to routing socket: File exists" >&2; exit 1"#,
        );
        let mut manager = manager();
        let error = manager
            .add_routes(HashSet::from([via_tun9("198.51.100.0/24")]))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, Error::Route(message) if message.contains("File exists")),
            "{error:?}"
        );
        assert_eq!(
            route.calls(),
            [
                "-n add -inet -net 198.51.100.0/24 10.9.0.1 -ifp tun9",
                "-n get -inet -net 198.51.100.0/24",
            ]
        );
        assert!(manager.required.is_empty());
        assert!(manager.installed.is_empty());
    }

    #[tokio::test]
    async fn an_identical_route_is_taken_over_unless_it_cannot_be_changed() {
        let route = Fake::new(
            ROUTE_BINARY,
            &format!(
                r#"case "$2" in
  add) exit 1 ;;
  get) {ROUTE_GET_TUN9} ;;
esac"#
            ),
        );
        let mut manager = manager();
        manager
            .add_routes(HashSet::from([via_tun9("198.51.100.0/24")]))
            .await
            .unwrap();
        assert_eq!(manager.installed.len(), 1);
        assert_eq!(
            route.calls()[2],
            "-n change -inet -net 198.51.100.0/24 10.9.0.1 -ifp tun9"
        );
        drop(route);

        let _route = Fake::new(
            ROUTE_BINARY,
            &format!(
                r#"case "$2" in
  add|change) echo "route: not in table" >&2; exit 1 ;;
  get) {ROUTE_GET_TUN9} ;;
esac"#
            ),
        );
        let mut manager = self::manager();
        let error = manager
            .add_routes(HashSet::from([via_tun9("198.51.100.0/24")]))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Route(_)), "{error:?}");
        assert!(manager.installed.is_empty());
    }

    #[tokio::test]
    async fn a_failed_batch_is_undone_even_if_deleting_fails() {
        // Adding 203.0.113.0/24 fails, deleting anything fails.
        let route = Fake::new(
            ROUTE_BINARY,
            r#"case "$*" in
  *203.0.113.0/24*|*delete*) exit 1 ;;
esac"#,
        );
        let mut manager = manager();
        manager
            .add_routes(HashSet::from([via_tun9("198.51.100.0/24")]))
            .await
            .unwrap();
        let batch = HashSet::from([via_tun9("192.0.2.0/24"), via_tun9("203.0.113.0/24")]);
        manager.add_routes(batch).await.unwrap_err();
        assert_eq!(manager.installed.len(), 1);
        assert_eq!(
            manager.required,
            HashSet::from([via_tun9("198.51.100.0/24")])
        );

        manager.remove_installed().await;
        assert!(manager.installed.is_empty());
        assert!(
            route
                .calls()
                .contains(&"-n delete -inet -net 198.51.100.0/24".to_owned()),
            "{:?}",
            route.calls()
        );
    }

    #[tokio::test]
    async fn route_and_netstat_that_cannot_start() {
        let fake = Fake::new(ROUTE_BINARY, "");
        FAKE_BINARIES.with(|fakes| {
            let mut fakes = fakes.borrow_mut();
            fakes.insert(ROUTE_BINARY, PathBuf::from("/nonexistent/route"));
            fakes.insert(NETSTAT_BINARY, PathBuf::from("/nonexistent/netstat"));
        });
        let error = run_route(&["-n".to_owned()]).await.unwrap_err();
        assert!(matches!(error, Error::Spawn(_)), "{error:?}");
        assert!(!existing_route_is_identical(&"192.0.2.0/24".parse().unwrap(), None, None).await);
        assert!(default_routes(AddressFamily::Ipv4).await.is_empty());
        drop(fake);
    }

    #[tokio::test]
    async fn a_failing_netstat_means_no_default_route() {
        let netstat = Fake::new(NETSTAT_BINARY, "echo 'netstat: kvm_open' >&2; exit 1");
        assert!(default_routes(AddressFamily::Ipv6).await.is_empty());
        assert_eq!(netstat.calls(), ["-rn -f inet6"]);
    }

    #[tokio::test]
    async fn a_default_node_needs_a_default_route() {
        let mut manager = manager();
        let route = RequiredRoute::new("192.0.2.0/24".parse().unwrap(), NetNode::DefaultNode);
        assert!(matches!(
            manager.add_routes(HashSet::from([route])).await,
            Err(Error::NoDefaultRoute)
        ));
        let route = RequiredRoute::new("2001:db8::/32".parse().unwrap(), NetNode::DefaultNode);
        assert!(matches!(
            manager.install(&route).await,
            Err(Error::NoDefaultRoute)
        ));
    }

    /// A new default route is announced to listeners, and routes through the default node follow
    /// it. Listeners that went away are dropped.
    #[tokio::test]
    async fn follows_a_new_default_route() {
        let _netstat = Fake::new(
            NETSTAT_BINARY,
            r#"[ "$3" = inet ] && printf 'Internet:\nDestination Gateway Flags Netif Expire\ndefault 192.0.2.1 UGS lo0\n'"#,
        );
        let route = Fake::new(ROUTE_BINARY, "");
        let mut manager = manager();
        manager.required.insert(RequiredRoute::new(
            "198.51.100.0/24".parse().unwrap(),
            NetNode::DefaultNode,
        ));
        let (listener, mut events) = mpsc::unbounded_channel();
        let (gone, _) = mpsc::unbounded_channel();
        manager.listeners = vec![listener, gone];

        manager.poll_default_routes().await;
        let default_route = manager.default_routes.0.clone().unwrap();
        assert_eq!(default_route.interface, "lo0");
        assert_eq!(default_route.router_ip, Some("192.0.2.1".parse().unwrap()));
        assert_eq!(manager.default_routes.1, None);
        assert!(matches!(
            events.try_recv(),
            Ok(DefaultRouteEvent::AddedOrChangedV4)
        ));
        assert_eq!(manager.listeners.len(), 1);
        assert_eq!(
            route.calls(),
            ["-n add -inet -net 198.51.100.0/24 192.0.2.1 -ifp lo0"]
        );

        // Nothing changed, nothing happens.
        manager.poll_default_routes().await;
        assert!(events.try_recv().is_err());
        assert_eq!(route.calls().len(), 1);

        // A route that cannot be re-added is logged, the manager carries on.
        manager.default_routes.0 = None;
        FAKE_BINARIES.with(|fakes| {
            fakes
                .borrow_mut()
                .insert(ROUTE_BINARY, PathBuf::from("/nonexistent/route"))
        });
        manager.poll_default_routes().await;
        assert!(manager.installed.is_empty());
    }

    #[test]
    fn parses_ipv4_default_routes() {
        let output = "Routing tables\n\nInternet:\n\
            Destination        Gateway            Flags         Netif Expire\n\
            default            10.164.0.1         UGS          vtnet0\n\
            0.0.0.0/1          link#3             US             tun1\n\
            10.164.0.1         link#1             UHS          vtnet0\n";
        assert_eq!(
            parse_netstat_default_routes(output),
            [("vtnet0".to_owned(), Some("10.164.0.1".parse().unwrap()))]
        );
    }

    #[test]
    fn parses_wide_output_and_link_gateways() {
        let output = "Internet6:\n\
            Destination        Gateway            Flags     Nhop#    Mtu      Netif Expire\n\
            default            fe80::1%em0        UGS           4   1500        em0\n\
            default            link#5             US            7   1420       tun1\n";
        assert_eq!(
            parse_netstat_default_routes(output),
            [
                ("em0".to_owned(), Some("fe80::1".parse().unwrap())),
                ("tun1".to_owned(), None),
            ]
        );
    }

    #[test]
    fn splits_default_routes() {
        let halves = |prefix: &str| -> Vec<String> {
            split_default_route(prefix.parse().unwrap())
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(halves("0.0.0.0/0"), ["0.0.0.0/1", "128.0.0.0/1"]);
        assert_eq!(halves("::/0"), ["::/1", "8000::/1"]);
        assert_eq!(halves("192.0.2.1/32"), ["192.0.2.1/32"]);
    }

    #[test]
    fn prefers_physical_default_routes_and_falls_back_to_tunnels() {
        let route = |interface: &str, ip: &str| DefaultRoute {
            interface: interface.to_owned(),
            interface_index: 1,
            router_ip: Some(ip.parse().unwrap()),
        };
        let ppp = route("tun0", "198.51.100.1");
        let em0 = route("em0", "192.168.1.1");
        assert_eq!(
            select_default_route(vec![ppp.clone(), em0.clone()]),
            Some(em0.clone())
        );
        // PPPoE through ppp(8): the only default route is on a tun device.
        assert_eq!(select_default_route(vec![ppp.clone()]), Some(ppp.clone()));
        assert_eq!(select_default_route(vec![]), None);

        // The PPPoE uplink is physical; a tunnel next to a physical uplink is virtual.
        let only_ppp = classify_default_routes(vec![ppp.clone()]);
        assert!(only_ppp.physical.contains("tun0") && only_ppp.virtual_.is_empty());
        let both = classify_default_routes(vec![em0, ppp]);
        assert!(both.physical.contains("em0") && both.virtual_.contains("tun0"));
    }

    #[test]
    fn default_route_changes_become_events() {
        let route = |interface: &str, ip: &str| DefaultRoute {
            interface: interface.to_owned(),
            interface_index: 1,
            router_ip: Some(ip.parse().unwrap()),
        };
        let events = |old: DefaultRoutes, new: DefaultRoutes| -> Vec<String> {
            default_route_events(&old, &new)
                .iter()
                .map(|event| format!("{event:?}"))
                .collect()
        };
        let v4 = route("em0", "192.168.1.1");
        let v6 = route("em0", "fe80::1");

        assert!(events((None, None), (None, None)).is_empty());
        assert!(events((Some(v4.clone()), None), (Some(v4.clone()), None)).is_empty());
        assert_eq!(
            events((None, None), (Some(v4.clone()), Some(v6.clone()))),
            ["AddedOrChangedV4", "AddedOrChangedV6"]
        );
        assert_eq!(
            events((Some(v4.clone()), Some(v6.clone())), (None, None)),
            ["RemovedV4", "RemovedV6"]
        );
        // A new gateway on the same interface is a change.
        assert_eq!(
            events(
                (Some(v4.clone()), Some(v6.clone())),
                (Some(route("em0", "192.168.1.254")), Some(v6))
            ),
            ["AddedOrChangedV4"]
        );
        assert_eq!(
            events((Some(v4), None), (Some(route("wlan0", "10.0.0.1")), None)),
            ["AddedOrChangedV4"]
        );
    }

    #[test]
    fn tunnel_interfaces() {
        assert!(is_tunnel_like_interface("tun0"));
        assert!(is_tunnel_like_interface("wg1"));
        assert!(!is_tunnel_like_interface("vtnet0"));
        assert!(!is_tunnel_like_interface("tunnel"));
        for name in ["ovpn0", "gif0", "ipsec1", "tap0", "gre2"] {
            assert!(is_tunnel_like_interface(name), "{name}");
        }
        for name in ["wg", "ng0", "em0", "lo0", "bridge0"] {
            assert!(!is_tunnel_like_interface(name), "{name}");
        }
    }

    #[test]
    fn host_and_net_destinations() {
        let mut args = Vec::new();
        push_destination(&mut args, &"192.0.2.1/32".parse().unwrap());
        assert_eq!(args, ["-host", "192.0.2.1"]);

        let mut args = Vec::new();
        push_destination(&mut args, &"10.0.0.0/8".parse().unwrap());
        assert_eq!(args, ["-net", "10.0.0.0/8"]);

        let mut args = Vec::new();
        push_destination(&mut args, &"2001:db8::/32".parse().unwrap());
        assert_eq!(args, ["-net", "2001:db8::/32"]);
    }

    #[test]
    fn route_arguments() {
        let net = |s: &str| s.parse::<IpNetwork>().unwrap();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(
            route_args(
                "add",
                &net("0.0.0.0/1"),
                None,
                Some(ip("10.0.0.1")),
                Some("tun0")
            ),
            [
                "-n",
                "add",
                "-inet",
                "-net",
                "0.0.0.0/1",
                "10.0.0.1",
                "-ifp",
                "tun0"
            ]
        );
        assert_eq!(
            route_args(
                "add",
                &net("203.0.113.5/32"),
                Some(1400),
                Some(ip("10.164.0.1")),
                None
            ),
            [
                "-n",
                "add",
                "-inet",
                "-host",
                "203.0.113.5",
                "10.164.0.1",
                "-mtu",
                "1400"
            ]
        );
        assert_eq!(
            route_args("change", &net("::/1"), None, None, Some("tun0")),
            [
                "-n",
                "change",
                "-inet6",
                "-net",
                "::/1",
                "-interface",
                "tun0"
            ]
        );
        assert_eq!(
            route_args("add", &net("10.0.0.0/8"), None, None, None),
            ["-n", "add", "-inet", "-net", "10.0.0.0/8"]
        );
        // A link-local gateway needs its zone, a global one does not.
        assert_eq!(
            route_args(
                "add",
                &net("2001:db8::1/128"),
                None,
                Some(ip("fe80::1")),
                Some("em0")
            ),
            [
                "-n",
                "add",
                "-inet6",
                "-host",
                "2001:db8::1",
                "fe80::1%em0",
                "-ifp",
                "em0"
            ]
        );
        assert_eq!(
            route_args(
                "add",
                &net("2001:db8::1/128"),
                None,
                Some(ip("2001:db8::fe")),
                Some("em0")
            ),
            [
                "-n",
                "add",
                "-inet6",
                "-host",
                "2001:db8::1",
                "2001:db8::fe",
                "-ifp",
                "em0"
            ]
        );
        assert_eq!(
            delete_args(&net("128.0.0.0/1")),
            ["-n", "delete", "-inet", "-net", "128.0.0.0/1"]
        );
        assert_eq!(
            delete_args(&net("2001:db8::1/128")),
            ["-n", "delete", "-inet6", "-host", "2001:db8::1"]
        );
    }

    #[test]
    fn compares_existing_routes() {
        let half: IpNetwork = "0.0.0.0/1".parse().unwrap();
        let output = "   route to: 0.0.0.0\ndestination: default\n       mask: 128.0.0.0\n\
                      \x20   gateway: 10.0.2.2\n        fib: 0\n  interface: vtnet0\n\
                      \x20     flags: <UP,GATEWAY,DONE,STATIC>\n";
        let gateway = Some("10.0.2.2".parse().unwrap());
        assert!(route_get_matches(output, &half, gateway, Some("vtnet0")));
        assert!(route_get_matches(output, &half, None, Some("vtnet0")));
        // Another gateway or interface: the route belongs to someone else.
        assert!(!route_get_matches(
            output,
            &half,
            Some("10.0.2.3".parse().unwrap()),
            Some("vtnet0")
        ));
        assert!(!route_get_matches(output, &half, gateway, Some("tun0")));
        // The default route itself, found because no /1 route exists.
        let default = output.replace("128.0.0.0", "0.0.0.0");
        assert!(!route_get_matches(&default, &half, gateway, Some("vtnet0")));

        let host: IpNetwork = "203.0.113.5/32".parse().unwrap();
        let host_output = "   route to: 203.0.113.5\ndestination: 203.0.113.5\n\
                           \x20   gateway: 10.0.2.2\n  interface: vtnet0\n";
        assert!(route_get_matches(
            host_output,
            &host,
            gateway,
            Some("vtnet0")
        ));
        // A network route that covers the host is not the host route.
        let net_output = "   route to: 203.0.113.5\ndestination: 203.0.113.0\n\
                          \x20      mask: 255.255.255.0\n    gateway: 10.0.2.2\n";
        assert!(!route_get_matches(net_output, &host, gateway, None));

        let v6: IpNetwork = "8000::/1".parse().unwrap();
        let v6_output = "   route to: 8000::\ndestination: 8000::\n       mask: 8000::\n\
                         \x20   gateway: fe80::1%vtnet0\n  interface: vtnet0\n";
        assert!(route_get_matches(
            v6_output,
            &v6,
            Some("fe80::1".parse().unwrap()),
            Some("vtnet0")
        ));
        assert!(!route_get_matches("", &v6, None, None));
    }

    #[test]
    fn relevant_routing_messages() {
        let message = |kind: i32| [0u8, 0, 5, kind as u8];
        assert!(is_relevant_route_message(&message(libc::RTM_ADD)));
        assert!(is_relevant_route_message(&message(libc::RTM_DELETE)));
        assert!(is_relevant_route_message(&message(libc::RTM_IFANNOUNCE)));
        assert!(!is_relevant_route_message(&message(libc::RTM_GET)));
        assert!(!is_relevant_route_message(&message(libc::RTM_MISS)));
        assert!(!is_relevant_route_message(&[0, 0, 5]));
        assert!(!is_relevant_route_message(&[]));
    }

    #[test]
    fn parses_both_families_and_ignores_rows_before_a_header() {
        let output = "default            192.0.2.254        UGS             em9\n\
            Routing tables\n\nInternet:\n\
            Destination        Gateway            Flags         Netif Expire\n\
            default            192.168.1.1        UGS             em0\n\
            127.0.0.1          link#2             UH              lo0\n\n\
            Internet6:\n\
            Destination                       Gateway                       Flags         Netif Expire\n\
            default                           fe80::1%em0                   UG              em0\n";
        assert_eq!(
            parse_netstat_default_routes(output),
            [
                ("em0".to_owned(), Some("192.168.1.1".parse().unwrap())),
                ("em0".to_owned(), Some("fe80::1".parse().unwrap())),
            ]
        );
        assert!(parse_netstat_default_routes("").is_empty());
    }

    fn route_get(destination: &str) -> String {
        let output = std::process::Command::new(ROUTE_BINARY)
            .args(["-n", "get", destination])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// The routing socket reports a route that route(8) adds, requires root.
    #[tokio::test]
    #[ignore = "changes the routing table of the machine, requires root"]
    async fn routing_socket_reports_route_changes() {
        let socket = RouteSocket::open().unwrap();
        let route = |op: &str| {
            std::process::Command::new(ROUTE_BINARY)
                .args(["-n", op, "-host", "198.51.100.99", "-interface", "lo0"])
                .status()
                .unwrap()
        };
        assert!(route("add").success());
        let change = tokio::time::timeout(Duration::from_secs(5), socket.next_change()).await;
        route("delete");
        change.expect("no routing message within 5 s").unwrap();
    }

    /// Adds routes to the system routing table, requires root.
    #[tokio::test]
    #[ignore = "changes the routing table of the machine, requires root"]
    async fn adds_and_removes_routes() {
        use crate::{Node, RouteManagerHandle};

        let ifconfig = |args: &[&str]| {
            assert!(
                std::process::Command::new("/sbin/ifconfig")
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        ifconfig(&["tun9", "create"]);
        ifconfig(&["tun9", "inet", "10.9.9.1", "10.9.9.2", "up"]);

        let default_route = get_default_route(AddressFamily::Ipv4)
            .await
            .expect("the test needs a default route");

        let manager = RouteManagerHandle::spawn().await.unwrap();
        let routes = HashSet::from([
            // Through a node on the tunnel.
            RequiredRoute::new(
                "198.51.100.0/24".parse().unwrap(),
                Node::new("10.9.9.2".parse().unwrap(), "tun9".to_owned()),
            ),
            // Through the current default route, and with an MTU.
            RequiredRoute::new("203.0.113.5/32".parse().unwrap(), NetNode::DefaultNode).mtu(1400),
        ]);
        manager.add_routes(routes).await.unwrap();

        let tunnel_route = route_get("198.51.100.7");
        assert!(tunnel_route.contains("interface: tun9"), "{tunnel_route}");
        let default_node_route = route_get("203.0.113.5");
        assert!(
            default_node_route.contains(&format!("interface: {}", default_route.interface)),
            "{default_node_route}"
        );
        assert!(default_node_route.contains("1400"), "{default_node_route}");

        manager.clear_routes().unwrap();
        manager.stop().await;

        let cleared = route_get("198.51.100.7");
        assert!(!cleared.contains("interface: tun9"), "{cleared}");
        assert!(!route_get("203.0.113.5").contains("1400"));

        ifconfig(&["tun9", "destroy"]);
    }

    /// Re-adds routes on refresh and undoes only the failed batch, requires root.
    #[tokio::test]
    #[ignore = "changes the routing table of the machine, requires root"]
    async fn reapplies_routes_and_undoes_failed_batches() {
        use crate::{Node, RouteManagerHandle};

        let ifconfig = |args: &[&str]| {
            assert!(
                std::process::Command::new("/sbin/ifconfig")
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        ifconfig(&["tun6", "create"]);
        ifconfig(&["tun6", "inet", "10.6.6.1", "10.6.6.2", "up"]);
        let via_tunnel = |prefix: &str| {
            RequiredRoute::new(
                prefix.parse().unwrap(),
                Node::new("10.6.6.2".parse().unwrap(), "tun6".to_owned()),
            )
        };

        let manager = RouteManagerHandle::spawn().await.unwrap();
        manager
            .add_routes(HashSet::from([
                via_tunnel("198.51.100.0/24"),
                RequiredRoute::new("203.0.113.6/32".parse().unwrap(), NetNode::DefaultNode),
            ]))
            .await
            .unwrap();

        // Refreshing removes and re-adds every route. Commands run in order, so the next
        // request waits for the refresh.
        manager.refresh_routes().unwrap();
        manager.get_default_routes().await.unwrap();
        let refreshed = route_get("198.51.100.7");
        assert!(refreshed.contains("interface: tun6"), "{refreshed}");

        // One route of the batch cannot be added, so none of the batch stays.
        let result = manager
            .add_routes(HashSet::from([
                via_tunnel("192.0.2.0/25"),
                RequiredRoute::new(
                    "192.0.2.128/25".parse().unwrap(),
                    Node::device("nonexistent9".to_owned()),
                ),
            ]))
            .await;
        assert!(result.is_err(), "{result:?}");
        assert!(!route_get("192.0.2.7").contains("interface: tun6"));
        // Routes of earlier batches stay.
        assert!(route_get("198.51.100.7").contains("interface: tun6"));

        // Routes through a tunnel that is gone cannot be re-added, which is logged.
        ifconfig(&["tun6", "destroy"]);
        manager.refresh_routes().unwrap();
        manager.get_default_routes().await.unwrap();
        assert!(!route_get("198.51.100.7").contains("interface: tun6"));

        manager.clear_routes().unwrap();
        manager.stop().await;
    }

    /// A route that already exists is taken over only if it is the same route, requires root.
    #[tokio::test]
    #[ignore = "changes the routing table of the machine, requires root"]
    async fn takes_over_only_identical_routes() {
        use crate::{Node, RouteManagerHandle};

        let run = |program: &str, args: &[&str]| {
            assert!(
                std::process::Command::new(program)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "{program} {args:?}"
            );
        };
        run("/sbin/ifconfig", &["tun7", "create"]);
        run(
            "/sbin/ifconfig",
            &["tun7", "inet", "10.7.7.1", "10.7.7.2", "up"],
        );
        let via_tunnel = || {
            RequiredRoute::new(
                "198.51.100.0/24".parse().unwrap(),
                Node::new("10.7.7.2".parse().unwrap(), "tun7".to_owned()),
            )
        };
        let manager = RouteManagerHandle::spawn().await.unwrap();

        // Someone else's route to the same network.
        run(
            ROUTE_BINARY,
            &["-n", "add", "-net", "198.51.100.0/24", "-interface", "lo0"],
        );
        let result = manager.add_routes(HashSet::from([via_tunnel()])).await;
        let foreign = route_get("198.51.100.7");
        run(ROUTE_BINARY, &["-n", "delete", "-net", "198.51.100.0/24"]);
        assert!(result.is_err(), "{result:?}");
        assert!(foreign.contains("interface: lo0"), "{foreign}");

        // The same route, as a crashed daemon leaves it.
        run(
            ROUTE_BINARY,
            &[
                "-n",
                "add",
                "-net",
                "198.51.100.0/24",
                "10.7.7.2",
                "-ifp",
                "tun7",
            ],
        );
        manager
            .add_routes(HashSet::from([via_tunnel()]))
            .await
            .unwrap();
        manager.clear_routes().unwrap();
        manager.stop().await;
        let cleared = route_get("198.51.100.7");
        assert!(!cleared.contains("interface: tun7"), "{cleared}");

        run("/sbin/ifconfig", &["tun7", "destroy"]);
    }
}
