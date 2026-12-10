// Copyright 2016-2025 Mullvad VPN AB. All Rights Reserved.
// Copyright 2026 Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

//! FreeBSD firewall implemented with pf(4).
//!
//! The rules of a policy are rendered as pf.conf text and loaded into the `nym` anchor with
//! pfctl(8). The anchor has to be referenced from the main ruleset to take effect.
//!
//! If the main ruleset already contains `anchor "nym"`, for example because the host administrator
//! added it as the first filter rule to `/etc/pf.conf`, it is left alone and only the anchor is
//! changed. If pf is disabled or has no rules at all, this module loads a main ruleset that only
//! evaluates the anchor, and removes it again when the policy is reset. A main ruleset with rules
//! of its own that does not reference the anchor is never replaced: applying a policy fails
//! instead, because replacing it would drop the host's own filter and NAT rules, which on a router
//! such as OPNsense cuts off the whole network.
//!
//! After a policy change, only the connection states that the new policy would not allow are
//! killed, so that connections it still allows, such as the tunnel and LAN traffic when LAN access
//! is allowed, are not interrupted.
//!
//! What this module changed outside the anchor (a replaced main ruleset, pf enabled) is also
//! written to a state file in `/var/run`, so that a daemon started after a crash can undo it.
//!
//! Not supported yet: split tunnelling.

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use ipnetwork::IpNetwork;
use nym_firewall_config::{ALLOWED_LAN_MULTICAST_NETS, ALLOWED_LAN_NETS};

use super::{
    FirewallArguments, FirewallPolicy,
    net::{AllowedEndpoint, AllowedTunnelTraffic, Endpoint, TransportProtocol, TunnelInterface},
};

const ANCHOR_NAME: &str = "nym";
const PFCTL: &str = "/sbin/pfctl";
const KLDLOAD: &str = "/sbin/kldload";
const SYSCTL: &str = "/sbin/sysctl";
/// Records what has to be undone outside the anchor. `/var/run` is emptied at boot, when pf
/// starts from its configuration again anyway.
const STATE_FILE: &str = "/var/run/nym-vpnd.pf";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Failed to run pfctl(8).
    #[error("failed to run pfctl")]
    Spawn(#[source] io::Error),
    /// The main ruleset has rules of its own but does not evaluate the anchor.
    #[error(
        "the pf ruleset does not reference the \"{ANCHOR_NAME}\" anchor; add `anchor \"{ANCHOR_NAME}\"` \
         as the first filter rule of the ruleset, for example in /etc/pf.conf"
    )]
    AnchorNotReferenced,
    /// pfctl(8) exited with an error.
    #[error("pfctl failed: {0}")]
    Pfctl(String),
}

type Result<T> = std::result::Result<T, Error>;

pub struct Firewall {
    /// Whether pf was enabled before this firewall first enabled it.
    pf_was_enabled: Option<bool>,
    /// Whether the main ruleset was replaced because it did not reference the anchor.
    replaced_main_ruleset: bool,
    state_file: PathBuf,
}

/// What a firewall changed outside the anchor, as kept in the state file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Changes {
    replaced_main_ruleset: bool,
    enabled_pf: bool,
}

impl Changes {
    fn to_file_contents(self) -> String {
        format!(
            "replaced_main_ruleset={}\nenabled_pf={}\n",
            u8::from(self.replaced_main_ruleset),
            u8::from(self.enabled_pf)
        )
    }

    fn from_file_contents(contents: &str) -> Self {
        let flag = |name: &str| {
            contents
                .lines()
                .filter_map(|line| line.split_once('='))
                .any(|(key, value)| key.trim() == name && value.trim() == "1")
        };
        Changes {
            replaced_main_ruleset: flag("replaced_main_ruleset"),
            enabled_pf: flag("enabled_pf"),
        }
    }

    fn is_empty(self) -> bool {
        self == Changes::default()
    }
}

impl Firewall {
    pub fn from_args(_args: FirewallArguments) -> Result<Self> {
        Self::new()
    }

    pub fn new() -> Result<Self> {
        Self::with_state_file(PathBuf::from(STATE_FILE))
    }

    fn with_state_file(state_file: PathBuf) -> Result<Self> {
        // Loading the module fails if it is already loaded or compiled in, which is fine.
        let _ = Command::new(KLDLOAD)
            .args(["-n", "pf"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        // A daemon that crashed or was killed leaves its last policy in the anchor, which blocks
        // the host until something removes it. A new daemon starts from no policy.
        match pfctl(&["-a", ANCHOR_NAME, "-s", "rules"]) {
            Ok(rules) if !rules.trim().is_empty() => {
                tracing::warn!("Removing rules left in the pf \"{ANCHOR_NAME}\" anchor");
                if let Err(error) = pfctl(&["-a", ANCHOR_NAME, "-F", "all"]) {
                    tracing::error!("Failed to flush the pf \"{ANCHOR_NAME}\" anchor: {error}");
                }
            }
            Ok(_) => (),
            Err(error) => {
                tracing::debug!("Could not read the pf \"{ANCHOR_NAME}\" anchor: {error}")
            }
        }

        undo_changes_of_a_crashed_daemon(&state_file);
        warn_if_forwarding();

        Ok(Firewall {
            pf_was_enabled: None,
            replaced_main_ruleset: false,
            state_file,
        })
    }

    fn changes(&self) -> Changes {
        Changes {
            replaced_main_ruleset: self.replaced_main_ruleset,
            enabled_pf: self.pf_was_enabled == Some(false),
        }
    }

    fn save_changes(&self) {
        let changes = self.changes();
        let result = if changes.is_empty() {
            remove_state_file(&self.state_file)
        } else {
            std::fs::write(&self.state_file, changes.to_file_contents())
        };
        if let Err(error) = result {
            tracing::warn!("Failed to update {}: {error}", self.state_file.display());
        }
    }

    pub fn apply_policy(&mut self, policy: FirewallPolicy) -> Result<()> {
        if self.pf_was_enabled.is_none() {
            self.pf_was_enabled = Some(is_enabled()?);
        }

        // Checked for every policy: an administrator may reload pf at any time, and a policy in
        // an anchor that the main ruleset no longer evaluates would protect nothing.
        let rules = pfctl(&["-s", "rules"])?;
        if self.replaced_main_ruleset && !rules_are_only_ours(&rules) {
            tracing::warn!(
                "The pf ruleset was replaced since it was loaded, it is not ours anymore"
            );
            self.replaced_main_ruleset = false;
            self.save_changes();
        }
        if !anchor_is_evaluated_first(&rules) {
            // A loaded ruleset is kept even while pf is disabled: it is the admin's, and
            // `restore_state` could only empty it again.
            if !main_ruleset_is_empty()? {
                return Err(Error::AnchorNotReferenced);
            }
            tracing::info!(
                "pf has no ruleset of its own, loading one that evaluates the \"{ANCHOR_NAME}\" anchor"
            );
            pfctl_load(&[], &main_ruleset())?;
            self.replaced_main_ruleset = true;
        } else if !self.replaced_main_ruleset {
            warn_about_anchor_bypasses();
        }
        pfctl_load(&["-a", ANCHOR_NAME], &generate_rules(&policy))?;
        // Saved before pf is enabled, so a crash right after still finds it.
        self.save_changes();
        enable()?;

        // States that were approved by an earlier policy would otherwise stay valid.
        kill_disallowed_states(&policy);
        Ok(())
    }

    pub fn reset_policy(&mut self) -> Result<()> {
        // Run all steps even if one of them fails, and return the first error.
        let flush = pfctl(&["-a", ANCHOR_NAME, "-F", "all"]).map(|_| ());
        let restore = self.restore_state();
        flush.and(restore)
    }

    fn restore_state(&mut self) -> Result<()> {
        let replaced_main_ruleset = std::mem::take(&mut self.replaced_main_ruleset);
        let pf_was_enabled = self.pf_was_enabled.take();

        // Every step runs even if one fails; the first error is returned.
        let empty = if replaced_main_ruleset {
            // The main ruleset was empty before, so it is emptied again, unless an administrator
            // has loaded one of their own since.
            match pfctl(&["-s", "rules"]) {
                Ok(rules) if rules_are_only_ours(&rules) => pfctl_load(&[], ""),
                Ok(_) => {
                    tracing::info!("The pf ruleset changed since it was loaded, keeping it");
                    Ok(())
                }
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        };
        let disabled = if pf_was_enabled == Some(false) {
            disable()
        } else {
            Ok(())
        };
        // On failure the state file stays, so that the next daemon tries again.
        empty.and(disabled)?;
        if let Err(error) = remove_state_file(&self.state_file) {
            tracing::warn!("Failed to remove {}: {error}", self.state_file.display());
        }
        Ok(())
    }
}

/// The policy filters forwarded traffic too, so a host that routes for others stops doing so
/// while connected, and forwarded LAN traffic is blocked. This is logged, as it is easy to miss.
fn warn_if_forwarding() {
    for sysctl in ["net.inet.ip.forwarding", "net.inet6.ip6.forwarding"] {
        let forwarding = Command::new(binary(SYSCTL))
            .args(["-n", sysctl])
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|output| sysctl_is_set(&String::from_utf8_lossy(&output.stdout)));
        if forwarding {
            tracing::warn!(
                "{sysctl} is enabled: traffic this host forwards for others is blocked by the \
                 VPN firewall unless it goes through the tunnel"
            );
        }
    }
}

fn sysctl_is_set(value: &str) -> bool {
    value.trim().parse::<u64>().is_ok_and(|value| value != 0)
}

fn remove_state_file(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Undoes what a daemon that crashed or was killed changed outside the anchor.
///
/// The main ruleset is emptied only if it is still the one this module loads: an administrator
/// may have loaded their own since.
fn undo_changes_of_a_crashed_daemon(state_file: &Path) {
    let changes = match std::fs::read_to_string(state_file) {
        Ok(contents) => Changes::from_file_contents(&contents),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!("Failed to read {}: {error}", state_file.display());
            return;
        }
    };
    tracing::warn!("Undoing pf changes left by an earlier daemon: {changes:?}");

    // If an administrator loaded a ruleset of their own since, pf is theirs again: neither the
    // ruleset nor the enabled state is touched.
    let ruleset_is_ours = match pfctl(&["-s", "rules"]) {
        Ok(rules) => rules_are_only_ours(&rules),
        Err(error) => {
            tracing::error!("Failed to read the pf ruleset: {error}");
            false
        }
    };
    if !ruleset_is_ours {
        tracing::info!("The pf ruleset changed since, leaving pf as it is");
    } else {
        if changes.replaced_main_ruleset
            && let Err(error) = pfctl_load(&[], "")
        {
            tracing::error!("Failed to empty the pf ruleset: {error}");
        }
        if changes.enabled_pf
            && let Err(error) = disable()
        {
            tracing::error!("Failed to disable pf: {error}");
        }
    }
    if let Err(error) = remove_state_file(state_file) {
        tracing::warn!("Failed to remove {}: {error}", state_file.display());
    }
}

/// Whether `pfctl -s rules` shows only the main ruleset from [`main_ruleset`].
fn rules_are_only_ours(rules: &str) -> bool {
    let ours = [
        "scrub in all fragment reassemble".to_owned(),
        format!("anchor \"{ANCHOR_NAME}\" all"),
    ];
    rules
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .all(|line| ours.iter().any(|rule| line == rule))
}

/// Whether the main ruleset has no filter, NAT or redirection rules.
fn main_ruleset_is_empty() -> Result<bool> {
    Ok(pfctl(&["-s", "rules"])?.trim().is_empty() && pfctl(&["-s", "nat"])?.trim().is_empty())
}

/// Kills the connection states that `policy` would not allow if they were new.
///
/// pf keeps a state that a `pass` rule approved even after the rule is gone, so without this a
/// connection opened before the kill switch keeps going around the tunnel. Killing every state
/// would also cut connections that the policy allows, such as LAN traffic and the tunnel itself.
fn kill_disallowed_states(policy: &FirewallPolicy) {
    let states = match pfctl(&["-s", "states", "-vv"]) {
        Ok(states) => states,
        Err(error) => {
            tracing::error!("Failed to list pf states: {error}");
            return;
        }
    };

    for kill in plan_state_kills(policy, &parse_states(&states)) {
        let result = match &kill {
            // Both directions: connections this host opened and connections it accepted.
            StateKill::Pair(local, remote) => {
                let (local, remote) = (local.to_string(), remote.to_string());
                pfctl(&["-k", &local, "-k", &remote])
                    .and_then(|_| pfctl(&["-k", &remote, "-k", &local]))
            }
            StateKill::Id(id) => pfctl(&["-k", "id", "-k", id]),
        };
        if let Err(error) = result {
            tracing::warn!("Failed to kill pf states: {error}");
        }
    }
}

/// One pf state: this host's address, the peer's address, and `<id>/<creatorid>`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PfState {
    local: SocketAddr,
    remote: SocketAddr,
    id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum StateKill {
    /// Every state between two hosts.
    Pair(IpAddr, IpAddr),
    /// One state, by `<id>/<creatorid>`.
    Id(String),
}

/// Parses `pfctl -s states -vv`: a state line, then indented lines, one of them
/// `id: b67b196b00000000 creatorid: 1453ddff`.
fn parse_states(output: &str) -> Vec<PfState> {
    let mut states: Vec<PfState> = Vec::new();
    let mut current_is_state = false;
    for line in output.lines() {
        if !line.starts_with(char::is_whitespace) {
            let parsed = parse_state(line);
            current_is_state = parsed.is_some();
            if let Some((local, remote)) = parsed {
                states.push(PfState {
                    local,
                    remote,
                    id: None,
                });
            }
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if let (true, ["id:", id, "creatorid:", creator, ..]) = (current_is_state, &fields[..])
            && let Some(state) = states.last_mut()
        {
            state.id = Some(format!("{id}/{creator}"));
        }
    }
    states
}

/// Which states to kill so that only the ones `policy` allows remain.
///
/// Where every state between two hosts is disallowed, they are killed together, which takes
/// two pfctl calls however many states there are. Where the hosts also share an allowed state,
/// such as a tunnel to the same gateway, only the disallowed states are killed, one by one.
fn plan_state_kills(policy: &FirewallPolicy, states: &[PfState]) -> BTreeSet<StateKill> {
    let mut by_pair: std::collections::BTreeMap<(IpAddr, IpAddr), Vec<(&PfState, bool)>> =
        Default::default();
    for state in states {
        by_pair
            .entry((state.local.ip(), state.remote.ip()))
            .or_default()
            .push((state, state_is_allowed(policy, state.local, state.remote)));
    }

    let mut kills = BTreeSet::new();
    for ((local, remote), pair_states) in by_pair {
        if pair_states.iter().all(|(_, allowed)| *allowed) {
            continue;
        }
        let ids: Option<Vec<&String>> = pair_states
            .iter()
            .filter(|(_, allowed)| !allowed)
            .map(|(state, _)| state.id.as_ref())
            .collect();
        match ids {
            Some(ids) if pair_states.iter().any(|(_, allowed)| *allowed) => {
                kills.extend(ids.into_iter().cloned().map(StateKill::Id));
            }
            // All disallowed, or an id is missing: a disallowed state must not survive.
            _ => {
                kills.insert(StateKill::Pair(local, remote));
            }
        }
    }
    kills
}

/// Parses one line of `pfctl -s states` into the local and remote address of the state.
///
/// The line has the form `all tcp 10.0.0.2:22 <- 192.0.2.9:50000 ESTABLISHED:ESTABLISHED`. The
/// address left of the arrow is always this host's side. A translated address follows an address
/// in parentheses, and IPv6 ports are written as `2001:db8::1[443]`.
fn parse_state(line: &str) -> Option<(SocketAddr, SocketAddr)> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let arrow = fields
        .iter()
        .position(|field| *field == "->" || *field == "<-")?;
    let local = fields.get(2)?;
    let remote = fields.get(arrow + 1)?;
    Some((parse_state_address(local)?, parse_state_address(remote)?))
}

/// Parses `10.0.0.2:22`, `2001:db8::1[443]`, or a bare address for protocols without ports such
/// as ESP or GRE, which then gets port 0.
fn parse_state_address(field: &str) -> Option<SocketAddr> {
    if let Ok(ip) = field.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, 0));
    }
    if let Some((ip, port)) = field.strip_suffix(']').and_then(|f| f.split_once('[')) {
        return Some(SocketAddr::new(ip.parse().ok()?, port.parse().ok()?));
    }
    let (ip, port) = field.rsplit_once(':')?;
    Some(SocketAddr::new(ip.parse().ok()?, port.parse().ok()?))
}

/// Whether a connection between `local` and `remote` is allowed by `policy`. Mirrors what the
/// rules from [`generate_rules`] let through, without the user and protocol details.
fn state_is_allowed(policy: &FirewallPolicy, local: SocketAddr, remote: SocketAddr) -> bool {
    if local.ip().is_loopback() || remote.ip().is_loopback() {
        return true;
    }

    let tunnel_ips: Vec<IpAddr> = match policy.tunnel() {
        Some(TunnelInterface::One(exit)) => exit.ips.clone(),
        Some(TunnelInterface::Two { entry, exit }) => {
            entry.ips.iter().chain(&exit.ips).copied().collect()
        }
        None => Vec::new(),
    };
    if tunnel_ips.contains(&local.ip()) {
        return true;
    }

    // The tunnel to the entry gateway itself, on its own port only: other connections to the
    // gateway host are not allowed by the rules either.
    if policy
        .peer_endpoints()
        .iter()
        .any(|peer| peer.endpoint.address == remote)
    {
        return true;
    }
    if policy
        .allowed_endpoints()
        .iter()
        .any(|allowed| allowed.endpoint.address == remote)
    {
        return true;
    }
    if policy
        .dns_config()
        .is_some_and(|dns| dns.non_tunnel_dns().iter().any(|ep| ep.address == remote))
    {
        return true;
    }

    // DNS outside the tunnel is blocked before the LAN is allowed, so a resolver on the LAN is
    // not reachable either.
    if remote.port() == 53 {
        return false;
    }

    policy.allow_lan()
        && ALLOWED_LAN_NETS
            .iter()
            .chain(ALLOWED_LAN_MULTICAST_NETS.iter())
            .any(|net| net.contains(remote.ip()))
}

/// The main ruleset that evaluates the anchor.
fn main_ruleset() -> String {
    format!("set skip on lo0\nscrub in all fragment reassemble\nanchor \"{ANCHOR_NAME}\"\n")
}

/// Whether `pfctl -s rules` output evaluates the anchor for all traffic before any other filter
/// rule, so that no rule of the main ruleset can pass traffic that the policy blocks.
///
/// Only scrub rules may come first: they normalise packets but do not pass or block them. An
/// anchor restricted to some traffic, such as `anchor "nym" in on em0`, does not count.
fn anchor_is_evaluated_first(rules: &str) -> bool {
    let anchor = format!("anchor \"{ANCHOR_NAME}\" all");
    rules
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("scrub "))
        .is_some_and(|line| line == anchor)
}

/// Logs what in an administrator's ruleset lets traffic around the anchor: translation rules with
/// `pass`, whose traffic is not filtered at all, and interfaces that pf skips (`set skip on`).
/// The policy cannot see such traffic; the administrator has to change the ruleset.
fn warn_about_anchor_bypasses() {
    let nat = pfctl(&["-s", "nat"]).unwrap_or_default();
    let interfaces = pfctl(&["-s", "Interfaces", "-v"]).unwrap_or_default();
    for bypass in anchor_bypasses(&nat, &interfaces) {
        tracing::warn!("{bypass}: this traffic is not filtered by the VPN firewall");
    }
}

/// The rules and interfaces in `pfctl -s nat` and `pfctl -s Interfaces -v` output whose traffic
/// skips the filter rules, and so the anchor. The loopback interface is fine to skip.
fn anchor_bypasses(nat: &str, interfaces: &str) -> Vec<String> {
    let rules = nat.lines().map(str::trim).filter(|line| {
        ["nat pass", "rdr pass", "binat pass"]
            .iter()
            .any(|translation| line.starts_with(translation))
    });
    let skipped = interfaces.lines().filter_map(|line| {
        let name = line.trim().strip_suffix("(skip)")?.trim();
        (!name.starts_with("lo")).then(|| format!("pf skips interface {name}"))
    });
    rules
        .map(|rule| format!("pf rule `{rule}`"))
        .chain(skipped)
        .collect()
}

fn is_enabled() -> Result<bool> {
    Ok(status_is_enabled(&pfctl(&["-s", "info"])?))
}

/// Whether `pfctl -s info` output reports pf as enabled.
fn status_is_enabled(info: &str) -> bool {
    info.lines()
        .any(|line| line.trim_start().starts_with("Status: Enabled"))
}

fn enable() -> Result<()> {
    match pfctl(&["-e"]) {
        Ok(_) => Ok(()),
        // pfctl reports an error if pf is already enabled.
        Err(Error::Pfctl(message)) if message.contains("already enabled") => Ok(()),
        Err(error) => Err(error),
    }
}

fn disable() -> Result<()> {
    match pfctl(&["-d"]) {
        Ok(_) => Ok(()),
        // pfctl reports an error if pf is already disabled.
        Err(Error::Pfctl(message)) if message.contains("not enabled") => Ok(()),
        Err(error) => Err(error),
    }
}

/// The path of a system tool. Tests can replace pfctl(8) and sysctl(8) with fakes, to reach the
/// paths where they fail.
#[cfg(not(test))]
fn binary(path: &'static str) -> PathBuf {
    PathBuf::from(path)
}

#[cfg(test)]
fn binary(path: &'static str) -> PathBuf {
    tests::FAKE_BINARIES.with(|fakes| {
        fakes
            .borrow()
            .get(path)
            .cloned()
            .unwrap_or_else(|| PathBuf::from(path))
    })
}

fn pfctl(args: &[&str]) -> Result<String> {
    let output = Command::new(binary(PFCTL))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(Error::Spawn)?;
    check_output(args, output)
}

/// Load `rules` with `pfctl <args> -f -`.
fn pfctl_load(args: &[&str], rules: &str) -> Result<()> {
    use std::io::Write;

    let mut child = Command::new(binary(PFCTL))
        .args(args)
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(Error::Spawn)?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(rules.as_bytes())
        .map_err(Error::Spawn)?;
    let output = child.wait_with_output().map_err(Error::Spawn)?;
    check_output(args, output).map(|_| ())
}

fn check_output(args: &[&str], output: std::process::Output) -> Result<String> {
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(Error::Pfctl(format!(
            "`pfctl {}`: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Restricts a rule to processes of the root user.
fn root_user() -> String {
    format!("user {}", super::ROOT_UID)
}

fn proto(protocol: TransportProtocol) -> &'static str {
    match protocol {
        TransportProtocol::Udp => "udp",
        TransportProtocol::Tcp => "tcp",
    }
}

/// `flags S/SA` only applies to TCP rules.
fn state_options(protocol: Option<TransportProtocol>) -> &'static str {
    match protocol {
        Some(TransportProtocol::Udp) => "keep state",
        _ => "flags S/SA keep state",
    }
}

fn to_endpoint(endpoint: &Endpoint) -> String {
    format!(
        "to {} port {}",
        endpoint.address.ip(),
        endpoint.address.port()
    )
}

/// Render the rules of the policy as the content of the `nym` anchor.
fn generate_rules(policy: &FirewallPolicy) -> String {
    let mut rules = String::new();

    // The local DNS resolver listens on a loopback alias. The main ruleset may not skip lo0, so
    // loopback traffic has to pass before the DNS block below.
    rules.push_str("pass quick on lo0 all\n");
    allow_dhcp_client(&mut rules);
    allow_ndp(&mut rules);

    match policy {
        FirewallPolicy::Connecting {
            peer_endpoints,
            tunnel,
            allow_lan,
            dns_config,
            allowed_endpoints,
            allowed_entry_tunnel_traffic,
            allowed_exit_tunnel_traffic,
        } => {
            for dns in dns_config.non_tunnel_dns() {
                // Only root may use the non-tunnel DNS servers while connecting.
                let _ = writeln!(
                    rules,
                    "pass out quick proto {} {} {} {}",
                    proto(dns.protocol),
                    to_endpoint(dns),
                    state_options(Some(dns.protocol)),
                    root_user(),
                );
            }
            for endpoint in peer_endpoints.iter().chain(allowed_endpoints) {
                allow_endpoint(&mut rules, endpoint);
            }

            // Block DNS after the relay rules (the relay may use port 53) but before the LAN rules,
            // so that DNS does not leak to the LAN.
            block_dns(&mut rules);

            if let Some(tunnel) = tunnel {
                match tunnel {
                    TunnelInterface::One(exit) => {
                        allow_tunnel(&mut rules, &exit.interface, allowed_exit_tunnel_traffic);
                    }
                    TunnelInterface::Two { entry, exit } => {
                        allow_tunnel(&mut rules, &entry.interface, allowed_entry_tunnel_traffic);
                        allow_tunnel(&mut rules, &exit.interface, allowed_exit_tunnel_traffic);
                    }
                }
            }

            if *allow_lan {
                allow_lan_rules(&mut rules);
            }
        }
        FirewallPolicy::Connected {
            peer_endpoints,
            tunnel,
            allow_lan,
            dns_config,
        } => {
            let (entry, exit) = match tunnel {
                TunnelInterface::One(exit) => (None, exit),
                TunnelInterface::Two { entry, exit } => (Some(entry), exit),
            };

            // Only port 53 is allowed, since "block DNS" targets port 53 specifically.
            for dns in dns_config.tunnel_dns() {
                if dns.address.port() == 53 {
                    let _ = writeln!(
                        rules,
                        "pass out quick on {} proto {} {} {}",
                        exit.interface,
                        proto(dns.protocol),
                        to_endpoint(dns),
                        state_options(Some(dns.protocol)),
                    );
                }
            }
            for dns in dns_config.non_tunnel_dns() {
                // Requests to a local DNS server must not go through the tunnel.
                for protocol in ["tcp", "udp"] {
                    let _ = writeln!(
                        rules,
                        "block return out quick on {} proto {protocol} {}",
                        exit.interface,
                        to_endpoint(dns)
                    );
                }
                for protocol in [TransportProtocol::Tcp, TransportProtocol::Udp] {
                    let _ = writeln!(
                        rules,
                        "pass out quick proto {} {} {}",
                        proto(protocol),
                        to_endpoint(dns),
                        state_options(Some(protocol)),
                    );
                }
            }

            for endpoint in peer_endpoints {
                allow_endpoint(&mut rules, endpoint);
            }

            // Block DNS before allowing the tunnel and the LAN, so that it cannot leak to the
            // wrong addresses in the tunnel or on the LAN.
            block_dns(&mut rules);

            if *allow_lan {
                allow_lan_rules(&mut rules);
            }

            if let Some(entry) = entry {
                allow_tunnel(&mut rules, &entry.interface, &AllowedTunnelTraffic::All);
            }
            allow_tunnel(&mut rules, &exit.interface, &AllowedTunnelTraffic::All);
        }
        FirewallPolicy::Blocked {
            allow_lan,
            allowed_endpoints,
        } => {
            for endpoint in allowed_endpoints {
                allow_endpoint(&mut rules, endpoint);
            }
            if *allow_lan {
                // Block DNS before allowing the LAN, so that it does not leak to the LAN.
                block_dns(&mut rules);
                allow_lan_rules(&mut rules);
            }
        }
    }

    rules.push_str("block return out quick all\n");
    rules.push_str("block drop quick all\n");
    rules
}

/// Allow traffic to an endpoint, for the root user only unless all clients are allowed.
fn allow_endpoint(rules: &mut String, endpoint: &AllowedEndpoint) {
    let user = if endpoint.clients.allow_all() {
        String::new()
    } else {
        root_user()
    };
    let _ = writeln!(
        rules,
        "pass out quick proto {} {} {} {user}",
        proto(endpoint.endpoint.protocol),
        to_endpoint(&endpoint.endpoint),
        state_options(Some(endpoint.endpoint.protocol)),
    );
}

fn block_dns(rules: &mut String) {
    rules.push_str("block return out quick proto tcp to port 53\n");
    rules.push_str("block return out quick proto udp to port 53\n");
}

fn allow_tunnel(rules: &mut String, interface: &str, traffic: &AllowedTunnelTraffic) {
    let endpoints = match traffic {
        AllowedTunnelTraffic::None => return,
        AllowedTunnelTraffic::All => {
            let _ = writeln!(rules, "pass quick on {interface} {}", state_options(None));
            return;
        }
        AllowedTunnelTraffic::One(endpoint) => vec![endpoint],
        AllowedTunnelTraffic::Two(first, second) => vec![first, second],
    };
    for endpoint in endpoints {
        let _ = writeln!(
            rules,
            "pass quick on {interface} proto {} {} {}",
            proto(endpoint.protocol),
            to_endpoint(endpoint),
            state_options(Some(endpoint.protocol)),
        );
    }
}

fn allow_lan_rules(rules: &mut String) {
    for net in ALLOWED_LAN_NETS {
        let _ = writeln!(rules, "pass out quick from any to {net} keep state");
        let _ = writeln!(rules, "pass in quick from {net} to any keep state");
    }
    for net in ALLOWED_LAN_MULTICAST_NETS {
        let _ = writeln!(rules, "pass out quick to {net}");
    }

    let _ = writeln!(
        rules,
        "pass out quick inet proto udp from port {} to port {}",
        super::DHCPV4_SERVER_PORT,
        super::DHCPV4_CLIENT_PORT
    );
    let _ = writeln!(
        rules,
        "pass in quick proto udp from port {} to {} port {}",
        super::DHCPV4_CLIENT_PORT,
        Ipv4Addr::BROADCAST,
        super::DHCPV4_SERVER_PORT
    );
}

fn allow_dhcp_client(rules: &mut String) {
    let _ = writeln!(
        rules,
        "pass out quick inet proto udp from port {} to {} port {}",
        super::DHCPV4_CLIENT_PORT,
        Ipv4Addr::BROADCAST,
        super::DHCPV4_SERVER_PORT
    );
    let _ = writeln!(
        rules,
        "pass in quick inet proto udp from port {} to port {}",
        super::DHCPV4_SERVER_PORT,
        super::DHCPV4_CLIENT_PORT
    );

    for server in super::DHCPV6_SERVER_ADDRS {
        let _ = writeln!(
            rules,
            "pass out quick inet6 proto udp from {} port {} to {server} port {}",
            super::IPV6_LINK_LOCAL,
            super::DHCPV6_CLIENT_PORT,
            super::DHCPV6_SERVER_PORT
        );
    }
    let _ = writeln!(
        rules,
        "pass in quick inet6 proto udp from {} port {} to {} port {}",
        super::IPV6_LINK_LOCAL,
        super::DHCPV6_SERVER_PORT,
        super::IPV6_LINK_LOCAL,
        super::DHCPV6_CLIENT_PORT
    );
}

fn allow_ndp(rules: &mut String) {
    let link_local = IpNetwork::V6(super::IPV6_LINK_LOCAL);
    // pf expects the ICMPv6 type after the addresses.
    let _ = writeln!(
        rules,
        "pass out quick inet6 proto icmp6 from any to {} icmp6-type routersol",
        super::ROUTER_SOLICITATION_OUT_DST_ADDR
    );
    let _ = writeln!(
        rules,
        "pass in quick inet6 proto icmp6 from {link_local} to any icmp6-type routeradv"
    );
    let _ = writeln!(
        rules,
        "pass in quick inet6 proto icmp6 from {link_local} to any icmp6-type redir"
    );
    let _ = writeln!(
        rules,
        "pass out quick inet6 proto icmp6 from any to {} icmp6-type neighbrsol",
        super::SOLICITED_NODE_MULTICAST
    );
    let _ = writeln!(
        rules,
        "pass out quick inet6 proto icmp6 from any to {link_local} icmp6-type neighbrsol"
    );
    let _ = writeln!(
        rules,
        "pass in quick inet6 proto icmp6 from {link_local} to any icmp6-type neighbrsol"
    );
    let _ = writeln!(
        rules,
        "pass out quick inet6 proto icmp6 from any to {link_local} icmp6-type neighbradv"
    );
    let _ = writeln!(
        rules,
        "pass in quick inet6 proto icmp6 from any to any icmp6-type neighbradv"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{AllowedClients, AllowedDns, TunnelMetadata};
    use std::{cell::RefCell, collections::HashMap, net::IpAddr};

    thread_local! {
        /// System tools replaced by fakes, for the test running on this thread.
        pub(super) static FAKE_BINARIES: RefCell<HashMap<&'static str, PathBuf>> =
            RefCell::default();
    }

    /// A fake system tool: a shell script that logs its arguments and then runs `body`.
    struct Fake {
        dir: tempfile::TempDir,
    }

    impl Fake {
        /// Replaces `tool` for this thread with a script running `body`.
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

        /// The calls so far, one line of arguments each.
        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn state_file(&self) -> PathBuf {
            self.dir.path().join("state")
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            FAKE_BINARIES.with(|fakes| fakes.borrow_mut().clear());
        }
    }

    /// A pfctl that answers like one with pf disabled, no rules and one DNS state, and fails
    /// the calls that `fail` matches (a `case` pattern on all its arguments) with `error`.
    fn fake_pfctl(fail: &str, error: &str) -> Fake {
        Fake::new(
            PFCTL,
            &format!(
                r#"[ -t 0 ] || cat > /dev/null
case "$*" in
  {fail}) echo "{error}" >&2; exit 1 ;;
  "-s info") echo "Status: Disabled for 0 days 00:00:00" ;;
  "-s states -vv") printf 'all udp 10.0.0.9:5000 -> 192.0.2.1:53       MULTIPLE:SINGLE\n   id: 0100000000000001 creatorid: 2c4bc56d\n' ;;
esac"#
            ),
        )
    }

    #[test]
    fn finds_what_bypasses_the_anchor() {
        let nat = "nat on em0 inet from 10.0.0.0/8 to any -> (em0) round-robin\n\
                   rdr pass on em0 inet proto tcp from any to any port = 8080 -> 10.0.0.2\n\
                   binat pass on em1 inet from 10.0.0.3 to any -> 192.0.2.3\n";
        let interfaces = "all\nem0\nem1 (skip)\nlo0 (skip)\nlo\n";
        assert_eq!(
            anchor_bypasses(nat, interfaces),
            [
                "pf rule `rdr pass on em0 inet proto tcp from any to any port = 8080 -> 10.0.0.2`",
                "pf rule `binat pass on em1 inet from 10.0.0.3 to any -> 192.0.2.3`",
                "pf skips interface em1",
            ]
        );
        assert!(anchor_bypasses("", "lo0 (skip)\n").is_empty());
    }

    /// With an administrator's ruleset that evaluates the anchor, the ruleset is kept and what
    /// bypasses the anchor is looked up.
    #[test]
    fn an_admins_ruleset_is_used_and_checked() {
        let fake = Fake::new(
            PFCTL,
            r#"[ -t 0 ] || cat > /dev/null
case "$*" in
  "-s info") echo "Status: Enabled for 1 days 00:00:00" ;;
  "-s rules") printf 'scrub in all fragment reassemble\nanchor "nym" all\npass all\n' ;;
  "-s Interfaces -v") printf 'em0 (skip)\n' ;;
esac"#,
        );
        let mut firewall = firewall_for(&fake);
        firewall.apply_policy(blocked()).unwrap();
        assert!(!firewall.replaced_main_ruleset);
        assert!(!fake.state_file().exists());
        assert_eq!(
            fake.calls(),
            [
                "-a nym -s rules",
                "-s info",
                "-s rules",
                "-s nat",
                "-s Interfaces -v",
                "-a nym -f -",
                "-e",
                "-s states -vv",
            ]
        );
    }

    fn blocked() -> FirewallPolicy {
        FirewallPolicy::Blocked {
            allow_lan: false,
            allowed_endpoints: vec![peer()],
        }
    }

    fn firewall_for(fake: &Fake) -> Firewall {
        Firewall::with_state_file(fake.state_file()).unwrap()
    }

    #[test]
    fn applies_a_policy_through_pfctl() {
        let fake = fake_pfctl("never", "");
        let mut firewall = firewall_for(&fake);
        firewall.apply_policy(blocked()).unwrap();
        assert!(firewall.replaced_main_ruleset);
        assert_eq!(
            std::fs::read_to_string(fake.state_file()).unwrap(),
            "replaced_main_ruleset=1\nenabled_pf=1\n"
        );
        firewall.reset_policy().unwrap();
        assert!(!fake.state_file().exists());
        assert_eq!(
            fake.calls(),
            [
                "-a nym -s rules",
                "-s info",
                "-s rules",
                "-s rules",
                "-s nat",
                "-f -",
                "-a nym -f -",
                "-e",
                "-s states -vv",
                // The DNS state is not allowed by the policy.
                "-k 10.0.0.9 -k 192.0.2.1",
                "-k 192.0.2.1 -k 10.0.0.9",
                "-a nym -F all",
                "-s rules",
                "-f -",
                "-d",
            ]
        );
    }

    #[test]
    fn reports_failures_to_start_pfctl() {
        let fake = Fake::new(PFCTL, "");
        let state_file = fake.state_file();
        FAKE_BINARIES.with(|fakes| {
            fakes
                .borrow_mut()
                .insert(PFCTL, PathBuf::from("/nonexistent/pfctl"))
        });
        let mut firewall = Firewall::with_state_file(state_file).unwrap();
        assert!(matches!(
            firewall.apply_policy(blocked()),
            Err(Error::Spawn(_))
        ));
        assert!(matches!(pfctl_load(&[], ""), Err(Error::Spawn(_))));
        drop(fake);
    }

    #[test]
    fn reports_pfctl_errors() {
        let fake = fake_pfctl("'-s info'", "pfctl: /dev/pf: Permission denied");
        let mut firewall = firewall_for(&fake);
        let error = firewall.apply_policy(blocked()).unwrap_err();
        assert!(
            matches!(&error, Error::Pfctl(message) if message.contains("Permission denied")),
            "{error:?}"
        );

        // A ruleset that pfctl cannot load.
        let fake = fake_pfctl("'-a nym -f -'", "stdin:3: syntax error");
        let mut firewall = firewall_for(&fake);
        assert!(matches!(
            firewall.apply_policy(blocked()),
            Err(Error::Pfctl(_))
        ));
        // pfctl that exits without reading its input.
        let fake = Fake::new(PFCTL, "exit 1");
        assert!(pfctl_load(&[], &"pass all\n".repeat(200_000)).is_err());
        drop(fake);
    }

    #[test]
    fn tolerates_pf_already_being_on_or_off() {
        let fake = fake_pfctl("-e|-d", "pfctl: pf already enabled, pf not enabled");
        assert!(enable().is_ok());
        assert!(disable().is_ok());
        drop(fake);
        let fake = fake_pfctl("-e|-d", "pfctl: DIOCSTART: Operation not permitted");
        assert!(matches!(enable(), Err(Error::Pfctl(_))));
        assert!(matches!(disable(), Err(Error::Pfctl(_))));
        drop(fake);
    }

    #[test]
    fn carries_on_when_states_cannot_be_listed_or_killed() {
        let fake = fake_pfctl("'-s states -vv'", "pfctl: DIOCGETSTATES failed");
        kill_disallowed_states(&blocked());
        assert_eq!(fake.calls(), ["-s states -vv"]);
        drop(fake);

        let fake = fake_pfctl("-k*", "pfctl: DIOCKILLSTATES failed");
        kill_disallowed_states(&blocked());
        assert_eq!(fake.calls(), ["-s states -vv", "-k 10.0.0.9 -k 192.0.2.1"]);
    }

    #[test]
    fn startup_carries_on_when_the_anchor_cannot_be_flushed() {
        let fake = Fake::new(
            PFCTL,
            r#"case "$*" in
  "-a nym -s rules") echo 'block drop quick all' ;;
  "-a nym -F all") echo "pfctl: busy" >&2; exit 1 ;;
esac"#,
        );
        firewall_for(&fake);
        assert_eq!(fake.calls(), ["-a nym -s rules", "-a nym -F all"]);
        drop(fake);

        let fake = fake_pfctl(
            "'-a nym -s rules'",
            "pfctl: /dev/pf: No such file or directory",
        );
        firewall_for(&fake);
        assert_eq!(fake.calls(), ["-a nym -s rules"]);
    }

    #[test]
    fn a_ruleset_replaced_by_an_admin_is_not_ours_anymore() {
        let fake = Fake::new(
            PFCTL,
            r#"case "$*" in
  "-s rules") echo 'pass all' ;;
esac"#,
        );
        let mut firewall = firewall_for(&fake);
        firewall.pf_was_enabled = Some(true);
        firewall.replaced_main_ruleset = true;
        assert!(matches!(
            firewall.apply_policy(blocked()),
            Err(Error::AnchorNotReferenced)
        ));
        assert!(!firewall.replaced_main_ruleset);
        // The admin's ruleset is kept when the policy is reset.
        firewall.replaced_main_ruleset = true;
        firewall.reset_policy().unwrap();
        assert!(
            !fake.calls().contains(&"-f -".to_owned()),
            "{:?}",
            fake.calls()
        );
    }

    #[test]
    fn restore_keeps_the_state_file_when_it_fails() {
        let fake = fake_pfctl("'-s rules'", "pfctl: busy");
        let mut firewall = firewall_for(&fake);
        firewall.pf_was_enabled = Some(true);
        firewall.replaced_main_ruleset = true;
        firewall.save_changes();
        assert!(matches!(firewall.reset_policy(), Err(Error::Pfctl(_))));
        assert!(fake.state_file().exists());
        drop(fake);

        let fake = fake_pfctl("-d", "pfctl: DIOCSTOP: Operation not permitted");
        let mut firewall = firewall_for(&fake);
        firewall.pf_was_enabled = Some(false);
        firewall.save_changes();
        assert!(matches!(firewall.reset_policy(), Err(Error::Pfctl(_))));
        assert!(fake.state_file().exists());
    }

    #[test]
    fn a_state_file_that_cannot_be_written_is_logged() {
        let fake = fake_pfctl("never", "");
        let mut firewall =
            Firewall::with_state_file(fake.dir.path().join("missing/state")).unwrap();
        firewall.apply_policy(blocked()).unwrap();
        firewall.reset_policy().unwrap();
    }

    #[test]
    fn undoes_a_crashed_daemon_only_as_far_as_pfctl_allows() {
        // The state file cannot be read: it is a directory.
        let fake = fake_pfctl("never", "");
        std::fs::create_dir(fake.state_file()).unwrap();
        undo_changes_of_a_crashed_daemon(&fake.state_file());
        assert!(fake.calls().is_empty());
        drop(fake);

        // The ruleset cannot be read, so pf is left as it is.
        let fake = fake_pfctl("'-s rules'", "pfctl: busy");
        std::fs::write(fake.state_file(), "replaced_main_ruleset=1\nenabled_pf=1\n").unwrap();
        undo_changes_of_a_crashed_daemon(&fake.state_file());
        assert_eq!(fake.calls(), ["-s rules"]);
        assert!(!fake.state_file().exists());
        drop(fake);

        // Emptying the ruleset and disabling pf fail, which is logged.
        let fake = fake_pfctl("'-f -'|-d", "pfctl: busy");
        std::fs::write(fake.state_file(), "replaced_main_ruleset=1\nenabled_pf=1\n").unwrap();
        undo_changes_of_a_crashed_daemon(&fake.state_file());
        assert_eq!(fake.calls(), ["-s rules", "-f -", "-d"]);
    }

    #[test]
    fn warns_about_forwarding() {
        let sysctl = Fake::new(SYSCTL, "echo 1");
        warn_if_forwarding();
        assert_eq!(
            sysctl.calls(),
            ["-n net.inet.ip.forwarding", "-n net.inet6.ip6.forwarding"]
        );
    }

    #[test]
    fn from_args_starts_from_no_policy() {
        let fake = fake_pfctl("never", "");
        let firewall = Firewall::from_args(FirewallArguments {
            initial_state: crate::InitialFirewallState::None,
            allow_lan: false,
        })
        .unwrap();
        assert_eq!(firewall.pf_was_enabled, None);
        assert_eq!(firewall.state_file, Path::new(STATE_FILE));
        drop(fake);
    }

    #[test]
    fn rules_for_two_tunnels_and_the_lan() {
        let entry = TunnelMetadata {
            interface: "tun1".to_owned(),
            ips: vec![IpAddr::V4(Ipv4Addr::new(10, 1, 0, 2))],
            ipv4_gateway: None,
            ipv6_gateway: None,
        };
        let exit = TunnelMetadata {
            interface: "tun2".to_owned(),
            ips: vec![IpAddr::V4(Ipv4Addr::new(10, 2, 0, 2))],
            ipv4_gateway: None,
            ipv6_gateway: None,
        };
        let endpoint =
            |port| Endpoint::new(Ipv4Addr::new(10, 1, 0, 1), port, TransportProtocol::Udp);
        let rules = generate_rules(&FirewallPolicy::Connecting {
            peer_endpoints: vec![peer()],
            tunnel: Some(TunnelInterface::Two {
                entry: entry.clone(),
                exit: exit.clone(),
            }),
            allow_lan: true,
            dns_config: AllowedDns::new(vec![], vec![]),
            allowed_endpoints: vec![],
            allowed_entry_tunnel_traffic: AllowedTunnelTraffic::Two(
                endpoint(51820),
                endpoint(51821),
            ),
            allowed_exit_tunnel_traffic: AllowedTunnelTraffic::All,
        });
        assert!(
            rules.contains("pass quick on tun1 proto udp to 10.1.0.1 port 51820"),
            "{rules}"
        );
        assert!(
            rules.contains("pass quick on tun1 proto udp to 10.1.0.1 port 51821"),
            "{rules}"
        );
        assert!(
            rules.contains("pass quick on tun2 flags S/SA keep state"),
            "{rules}"
        );
        assert!(
            rules.contains("pass out quick from any to 192.168.0.0/16 keep state"),
            "{rules}"
        );

        let rules = generate_rules(&FirewallPolicy::Connected {
            peer_endpoints: vec![peer()],
            tunnel: TunnelInterface::Two { entry, exit },
            allow_lan: true,
            dns_config: AllowedDns::new(vec![], vec![]),
        });
        assert!(
            rules.contains("pass quick on tun1 flags S/SA keep state"),
            "{rules}"
        );
        assert!(
            rules.contains("pass quick on tun2 flags S/SA keep state"),
            "{rules}"
        );
    }

    fn tunnel() -> TunnelInterface {
        TunnelInterface::One(TunnelMetadata {
            interface: "tun0".to_owned(),
            ips: vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))],
            ipv4_gateway: None,
            ipv6_gateway: None,
        })
    }

    fn peer() -> AllowedEndpoint {
        AllowedEndpoint::new(
            Endpoint::new(Ipv4Addr::new(203, 0, 113, 7), 51820, TransportProtocol::Udp),
            AllowedClients::Root,
        )
    }

    #[test]
    fn parses_pf_states() {
        let parse = |line| parse_state(line).map(|(l, r)| (l.to_string(), r.to_string()));
        assert_eq!(
            parse("all tcp 10.164.0.5:22 <- 192.0.2.9:53122       ESTABLISHED:ESTABLISHED"),
            Some(("10.164.0.5:22".into(), "192.0.2.9:53122".into()))
        );
        assert_eq!(
            parse("all udp 10.164.0.5:41000 -> 203.0.113.7:51820       MULTIPLE:MULTIPLE"),
            Some(("10.164.0.5:41000".into(), "203.0.113.7:51820".into()))
        );
        assert_eq!(
            parse(
                "all tcp 198.51.100.1:5555 (192.168.1.10:4444) -> 192.0.2.80:80       SYN_SENT:CLOSED"
            ),
            Some(("198.51.100.1:5555".into(), "192.0.2.80:80".into()))
        );
        assert_eq!(
            parse("all tcp 2001:db8::2[50000] -> 2001:db8::80[443]       ESTABLISHED:ESTABLISHED"),
            Some(("[2001:db8::2]:50000".into(), "[2001:db8::80]:443".into()))
        );
        assert_eq!(parse("No ALTQ support in kernel"), None);
    }

    #[test]
    fn keeps_only_states_the_policy_allows() {
        let policy = FirewallPolicy::Connected {
            peer_endpoints: vec![peer()],
            tunnel: tunnel(),
            allow_lan: true,
            dns_config: AllowedDns::new(vec![], vec![]),
        };
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        let physical = "10.164.0.5:40000";

        // In the tunnel, to the entry gateway, to the LAN, and on loopback.
        assert!(state_is_allowed(
            &policy,
            addr("10.0.0.2:40000"),
            addr("192.0.2.80:443")
        ));
        assert!(state_is_allowed(
            &policy,
            addr(physical),
            addr("203.0.113.7:51820")
        ));
        assert!(state_is_allowed(
            &policy,
            addr(physical),
            addr("192.168.1.20:22")
        ));
        assert!(state_is_allowed(
            &policy,
            addr("127.0.0.1:53"),
            addr("127.0.0.1:40000")
        ));
        // Anything else around the tunnel.
        assert!(!state_is_allowed(
            &policy,
            addr(physical),
            addr("192.0.2.80:443")
        ));
        // Another port on the entry gateway, and DNS to a resolver on the LAN.
        assert!(!state_is_allowed(
            &policy,
            addr(physical),
            addr("203.0.113.7:443")
        ));
        assert!(!state_is_allowed(
            &policy,
            addr(physical),
            addr("192.168.1.1:53")
        ));

        let blocked = FirewallPolicy::Blocked {
            allow_lan: false,
            allowed_endpoints: vec![],
        };
        assert!(!state_is_allowed(
            &blocked,
            addr(physical),
            addr("192.168.1.20:22")
        ));
    }

    #[test]
    fn parses_other_pf_state_forms() {
        let parse = |line| parse_state(line).map(|(l, r)| (l.to_string(), r.to_string()));
        // A state bound to an interface (`set state-policy if-bound`).
        assert_eq!(
            parse("vtnet0 tcp 10.0.0.5:22 <- 192.0.2.9:5000       ESTABLISHED:ESTABLISHED"),
            Some(("10.0.0.5:22".into(), "192.0.2.9:5000".into()))
        );
        // ICMP states carry the ICMP id as the port.
        assert_eq!(
            parse("all icmp 10.0.0.5:51234 -> 1.1.1.1:51234       0:0"),
            Some(("10.0.0.5:51234".into(), "1.1.1.1:51234".into()))
        );
        assert_eq!(
            parse("all ipv6-icmp fe80::1[34] -> ff02::2[34]       NO_TRAFFIC:NO_TRAFFIC"),
            Some(("[fe80::1]:34".into(), "[ff02::2]:34".into()))
        );
        assert_eq!(parse("ALTQ related functions disabled"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn allowed_states_follow_endpoints_and_families() {
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        let api = AllowedEndpoint::new(
            Endpoint::new(Ipv4Addr::new(198, 51, 100, 10), 443, TransportProtocol::Tcp),
            AllowedClients::All,
        );
        let connecting = FirewallPolicy::Connecting {
            peer_endpoints: vec![],
            tunnel: None,
            allow_lan: true,
            dns_config: AllowedDns::new(vec![], vec![]),
            allowed_endpoints: vec![api],
            allowed_entry_tunnel_traffic: AllowedTunnelTraffic::None,
            allowed_exit_tunnel_traffic: AllowedTunnelTraffic::None,
        };
        let physical = addr("10.164.0.5:40000");
        // An allowed endpoint is allowed only on its own port.
        assert!(state_is_allowed(
            &connecting,
            physical,
            addr("198.51.100.10:443")
        ));
        assert!(!state_is_allowed(
            &connecting,
            physical,
            addr("198.51.100.10:80")
        ));
        // IPv6 LAN, link-local and loopback.
        let v6 = addr("[2001:db8::5]:40000");
        assert!(state_is_allowed(&connecting, v6, addr("[fd00::1]:22")));
        assert!(state_is_allowed(&connecting, v6, addr("[fe80::1]:22")));
        assert!(state_is_allowed(
            &connecting,
            addr("[::1]:53"),
            addr("[::1]:40000")
        ));
        assert!(!state_is_allowed(
            &connecting,
            v6,
            addr("[2001:db8::80]:443")
        ));

        // Both tunnels of a two-hop connection.
        let meta = |name: &str, ip: [u8; 4]| TunnelMetadata {
            interface: name.to_owned(),
            ips: vec![IpAddr::V4(Ipv4Addr::from(ip))],
            ipv4_gateway: None,
            ipv6_gateway: None,
        };
        let two_hop = FirewallPolicy::Connected {
            peer_endpoints: vec![peer()],
            tunnel: TunnelInterface::Two {
                entry: meta("tun0", [10, 0, 0, 2]),
                exit: meta("tun1", [10, 1, 0, 2]),
            },
            allow_lan: false,
            dns_config: AllowedDns::new(vec![], vec![]),
        };
        let remote = addr("192.0.2.80:443");
        assert!(state_is_allowed(&two_hop, addr("10.0.0.2:40000"), remote));
        assert!(state_is_allowed(&two_hop, addr("10.1.0.2:40000"), remote));
        assert!(!state_is_allowed(&two_hop, physical, remote));
    }

    // Raw string: the indentation of the detail lines is part of the format.
    const STATES_VV: &str = r#"No ALTQ support in kernel
ALTQ related functions disabled
all tcp 10.0.2.15:40028 -> 10.0.2.2:22       ESTABLISHED:ESTABLISHED
   [463826616 + 65536]  [0 + 256]
   age 00:00:00, expires in 00:01:30, 1:1 pkts, 60:40 bytes, anchor 0, rule 0
   id: b67b196b00000000 creatorid: 1453ddff
   origif: vtnet0
all udp 10.0.2.15:41000 -> 203.0.113.7:51820       MULTIPLE:MULTIPLE
   age 00:01:00, expires in 00:00:59, 9:9 pkts, 900:900 bytes, rule 3
   id: b77b196b00000000 creatorid: 1453ddff
all tcp 10.0.2.15:41001 -> 203.0.113.7:443       ESTABLISHED:ESTABLISHED
   id: b87b196b00000000 creatorid: 1453ddff
all icmp 10.0.2.15:16901 -> 10.0.2.2:8       0:0
   age 00:00:00, expires in 00:00:10, 1:1 pkts, 84:84 bytes, anchor 0, rule 0
"#;

    #[test]
    fn parses_verbose_pf_states() {
        let states = parse_states(STATES_VV);
        let summary: Vec<_> = states
            .iter()
            .map(|state| (state.remote.to_string(), state.id.clone()))
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "10.0.2.2:22".into(),
                    Some("b67b196b00000000/1453ddff".into())
                ),
                (
                    "203.0.113.7:51820".into(),
                    Some("b77b196b00000000/1453ddff".into())
                ),
                (
                    "203.0.113.7:443".into(),
                    Some("b87b196b00000000/1453ddff".into())
                ),
                ("10.0.2.2:8".into(), None),
            ]
        );
    }

    #[test]
    fn kills_disallowed_states_without_cutting_allowed_ones() {
        let policy = FirewallPolicy::Connected {
            peer_endpoints: vec![peer()],
            tunnel: tunnel(),
            allow_lan: false,
            dns_config: AllowedDns::new(vec![], vec![]),
        };
        let kills = plan_state_kills(&policy, &parse_states(STATES_VV));
        let local: IpAddr = "10.0.2.15".parse().unwrap();
        // 10.0.2.2 has only disallowed states (LAN is not allowed): killed as a pair. The
        // gateway also carries the tunnel, so only the HTTPS state to it is killed.
        assert_eq!(
            kills.into_iter().collect::<Vec<_>>(),
            [
                StateKill::Pair(local, "10.0.2.2".parse().unwrap()),
                StateKill::Id("b87b196b00000000/1453ddff".into()),
            ]
        );

        // A pair with an allowed state and a disallowed state without an id is killed
        // whole: a disallowed state must not survive.
        let states = vec![
            PfState {
                local: "10.0.2.15:41000".parse().unwrap(),
                remote: "203.0.113.7:51820".parse().unwrap(),
                id: Some("1/1".into()),
            },
            PfState {
                local: "10.0.2.15:41001".parse().unwrap(),
                remote: "203.0.113.7:443".parse().unwrap(),
                id: None,
            },
        ];
        assert_eq!(
            plan_state_kills(&policy, &states)
                .into_iter()
                .collect::<Vec<_>>(),
            [StateKill::Pair(local, "203.0.113.7".parse().unwrap())]
        );

        // Nothing to kill when everything is allowed.
        let allowed = &states[..1];
        assert!(plan_state_kills(&policy, allowed).is_empty());
    }

    #[test]
    fn changes_survive_the_state_file() {
        for changes in [
            Changes::default(),
            Changes {
                replaced_main_ruleset: true,
                enabled_pf: false,
            },
            Changes {
                replaced_main_ruleset: true,
                enabled_pf: true,
            },
        ] {
            assert_eq!(
                Changes::from_file_contents(&changes.to_file_contents()),
                changes
            );
        }
        assert!(Changes::from_file_contents("").is_empty());
        assert!(Changes::from_file_contents("garbage\nenabled_pf=yes\n").is_empty());
    }

    #[test]
    fn recognises_only_its_own_main_ruleset() {
        assert!(rules_are_only_ours(
            "scrub in all fragment reassemble\nanchor \"nym\" all\n"
        ));
        assert!(rules_are_only_ours("anchor \"nym\" all\n"));
        assert!(!rules_are_only_ours(
            "scrub in all fragment reassemble\nanchor \"nym\" all\npass in all\n"
        ));
        assert!(!rules_are_only_ours(
            "block drop in quick proto tcp to port 9\n"
        ));
    }

    #[test]
    fn requires_the_anchor_as_the_first_filter_rule() {
        assert!(anchor_is_evaluated_first(
            "scrub in all fragment reassemble\nanchor \"nym\" all\n"
        ));
        assert!(anchor_is_evaluated_first(
            "\n  anchor \"nym\" all\npass in quick on em0 all\n"
        ));
        // After a rule that could pass traffic first.
        assert!(!anchor_is_evaluated_first(
            "pass out quick all\nanchor \"nym\" all\n"
        ));
        // Restricted to part of the traffic.
        assert!(!anchor_is_evaluated_first("anchor \"nym\" in on em0 all\n"));
        assert!(!anchor_is_evaluated_first("anchor \"nymx\" all\n"));
        assert!(!anchor_is_evaluated_first("anchor \"other\" all\n"));
        assert!(!anchor_is_evaluated_first(""));
        assert!(!anchor_is_evaluated_first(
            "scrub in all fragment reassemble\n"
        ));
    }

    #[test]
    fn reads_sysctl_flags() {
        assert!(sysctl_is_set("1\n"));
        assert!(!sysctl_is_set("0\n"));
        assert!(!sysctl_is_set(""));
        assert!(!sysctl_is_set("unknown oid"));
    }

    #[test]
    fn parses_states_without_ports() {
        assert_eq!(
            parse_state("all esp 10.0.0.2 -> 192.0.2.1       NO_TRAFFIC:SINGLE"),
            Some((
                "10.0.0.2:0".parse().unwrap(),
                "192.0.2.1:0".parse().unwrap()
            ))
        );
        assert_eq!(
            parse_state("all gre 2001:db8::2 -> 2001:db8::1       MULTIPLE:MULTIPLE"),
            Some((
                "[2001:db8::2]:0".parse().unwrap(),
                "[2001:db8::1]:0".parse().unwrap()
            ))
        );
        // A state without ports to a host that is not allowed is killed.
        let policy = FirewallPolicy::Blocked {
            allow_lan: false,
            allowed_endpoints: vec![peer()],
        };
        let states = parse_states("all esp 10.0.0.2 -> 192.0.2.1       NO_TRAFFIC:SINGLE\n");
        assert_eq!(
            plan_state_kills(&policy, &states),
            BTreeSet::from([StateKill::Pair(
                "10.0.0.2".parse().unwrap(),
                "192.0.2.1".parse().unwrap()
            )])
        );
    }

    #[test]
    fn reads_the_pf_status() {
        let enabled = "Status: Enabled for 0 days 00:12:01           Debug: Urgent\n\n\
                       State Table                          Total             Rate\n";
        let disabled = "Status: Disabled for 0 days 00:00:00         Debug: Urgent\n";
        assert!(status_is_enabled(enabled));
        assert!(!status_is_enabled(disabled));
        assert!(!status_is_enabled(""));
    }

    #[test]
    fn loopback_passes_before_dns_is_blocked() {
        let rules = generate_rules(&FirewallPolicy::Blocked {
            allow_lan: true,
            allowed_endpoints: vec![],
        });
        let loopback = rules.find("pass quick on lo0 all").unwrap();
        let block_dns = rules.find("to port 53").unwrap();
        assert!(loopback < block_dns, "{rules}");
    }

    #[test]
    fn blocked_policy_drops_everything_else() {
        let rules = generate_rules(&FirewallPolicy::Blocked {
            allow_lan: false,
            allowed_endpoints: vec![peer()],
        });
        assert!(
            rules.contains("pass out quick proto udp to 203.0.113.7 port 51820 keep state user 0")
        );
        assert!(!rules.contains("10.0.0.0/8"));
        assert!(rules.ends_with("block return out quick all\nblock drop quick all\n"));
    }

    #[test]
    fn connected_policy_allows_tunnel_and_blocks_dns() {
        let rules = generate_rules(&FirewallPolicy::Connected {
            peer_endpoints: vec![peer()],
            tunnel: tunnel(),
            allow_lan: true,
            dns_config: AllowedDns::new(vec![], vec![]),
        });
        let block_dns = rules
            .find("block return out quick proto udp to port 53")
            .unwrap();
        let allow_tunnel = rules
            .find("pass quick on tun0 flags S/SA keep state")
            .unwrap();
        let allow_lan = rules.find("pass out quick from any to 10.0.0.0/8").unwrap();
        assert!(
            block_dns < allow_lan,
            "DNS must be blocked before the LAN is allowed"
        );
        assert!(block_dns < allow_tunnel);
    }

    #[test]
    fn connecting_policy_limits_tunnel_traffic() {
        let endpoint = Endpoint::new(Ipv4Addr::new(10, 1, 0, 1), 8080, TransportProtocol::Tcp);
        let rules = generate_rules(&FirewallPolicy::Connecting {
            peer_endpoints: vec![peer()],
            tunnel: Some(tunnel()),
            allow_lan: false,
            dns_config: AllowedDns::new(vec![], vec![]),
            allowed_endpoints: vec![],
            allowed_entry_tunnel_traffic: AllowedTunnelTraffic::None,
            allowed_exit_tunnel_traffic: AllowedTunnelTraffic::One(endpoint),
        });
        assert!(
            rules.contains(
                "pass quick on tun0 proto tcp to 10.1.0.1 port 8080 flags S/SA keep state"
            )
        );
        assert!(!rules.contains("pass quick on tun0 flags"));
    }

    /// Check the generated rulesets with the pf parser, without loading them.
    #[test]
    #[ignore = "requires pfctl and the pf kernel module"]
    fn generated_rules_parse_with_pfctl() {
        let dns = Endpoint::new(Ipv4Addr::new(10, 0, 0, 1), 53, TransportProtocol::Udp);
        let policies = [
            FirewallPolicy::Blocked {
                allow_lan: true,
                allowed_endpoints: vec![peer()],
            },
            FirewallPolicy::Connecting {
                peer_endpoints: vec![peer()],
                tunnel: Some(tunnel()),
                allow_lan: true,
                dns_config: AllowedDns::new(vec![], vec![dns]),
                allowed_endpoints: vec![peer()],
                allowed_entry_tunnel_traffic: AllowedTunnelTraffic::None,
                allowed_exit_tunnel_traffic: AllowedTunnelTraffic::All,
            },
            FirewallPolicy::Connected {
                peer_endpoints: vec![peer()],
                tunnel: tunnel(),
                allow_lan: true,
                dns_config: AllowedDns::new(
                    vec![Endpoint::new(
                        Ipv4Addr::new(10, 64, 0, 1),
                        53,
                        TransportProtocol::Udp,
                    )],
                    vec![dns],
                ),
            },
        ];

        for policy in policies {
            let rules = generate_rules(&policy);
            let mut child = Command::new(PFCTL)
                .args(["-n", "-a", ANCHOR_NAME, "-f", "-"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), rules.as_bytes()).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "pfctl rejected the rules of `{policy}`: {}\n{rules}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// The tests that change pf share the state of the machine, so they run one at a time.
    static PF_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Resets the firewall when the test ends, also when it fails.
    /// A daemon killed with a replaced main ruleset and pf enabled by it, then started again,
    /// requires root.
    #[test]
    #[ignore = "changes the pf configuration of the machine, requires root"]
    fn undoes_the_changes_of_a_crashed_daemon() {
        let _lock = PF_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let was_enabled = is_enabled().unwrap();
        let state_file =
            std::env::temp_dir().join(format!("nym-firewall-test-{}.pf", std::process::id()));

        let _ = pfctl(&["-d"]);
        pfctl_load(&[], "").unwrap();
        let mut crashed = Firewall::with_state_file(state_file.clone()).unwrap();
        crashed
            .apply_policy(FirewallPolicy::Blocked {
                allow_lan: false,
                allowed_endpoints: vec![peer()],
            })
            .unwrap();
        assert!(is_enabled().unwrap());
        // The daemon dies without resetting its policy.
        std::mem::forget(crashed);
        assert!(state_file.exists());

        let _restarted = Firewall::with_state_file(state_file.clone()).unwrap();
        assert!(!is_enabled().unwrap());
        assert!(pfctl(&["-s", "rules"]).unwrap().trim().is_empty());
        assert!(
            pfctl(&["-a", ANCHOR_NAME, "-s", "rules"])
                .unwrap()
                .trim()
                .is_empty()
        );
        assert!(!state_file.exists());

        if was_enabled {
            enable().unwrap();
        }
    }

    struct ResetOnDrop(Firewall);

    impl Drop for ResetOnDrop {
        fn drop(&mut self) {
            let _ = self.0.reset_policy();
        }
    }

    /// Loads a policy into pf and removes it again. This blocks all network traffic for the
    /// duration of the test, including an SSH session to the machine.
    #[test]
    #[ignore = "changes the pf configuration of the machine, requires root"]
    fn applies_and_resets_policy() {
        let _lock = PF_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let was_enabled = is_enabled().unwrap();
        let mut firewall = ResetOnDrop(Firewall::new().unwrap());

        firewall
            .0
            .apply_policy(FirewallPolicy::Blocked {
                allow_lan: false,
                allowed_endpoints: vec![peer()],
            })
            .unwrap();

        assert!(is_enabled().unwrap());
        let anchor_rules = pfctl(&["-a", ANCHOR_NAME, "-s", "rules"]).unwrap();
        assert!(anchor_rules.contains("203.0.113.7"), "{anchor_rules}");
        assert!(
            anchor_rules.contains("block drop quick all"),
            "{anchor_rules}"
        );
        assert!(pfctl(&["-s", "rules"]).unwrap().contains("anchor \"nym\""));

        firewall.0.reset_policy().unwrap();

        assert_eq!(is_enabled().unwrap(), was_enabled);
        assert!(
            pfctl(&["-a", ANCHOR_NAME, "-s", "rules"])
                .unwrap()
                .trim()
                .is_empty()
        );
    }

    /// A main ruleset with rules of its own that does not reference the anchor is not replaced.
    #[test]
    #[ignore = "changes the pf configuration of the machine, requires root"]
    fn refuses_to_replace_a_ruleset_without_the_anchor() {
        let _lock = PF_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let was_enabled = is_enabled().unwrap();

        let marker = "block drop in quick proto tcp to port 9";
        pfctl_load(&[], &format!("set skip on lo0\n{marker}\n")).unwrap();
        enable().unwrap();
        let mut firewall = ResetOnDrop(Firewall::new().unwrap());

        let result = firewall.0.apply_policy(FirewallPolicy::Blocked {
            allow_lan: false,
            allowed_endpoints: vec![peer()],
        });
        assert!(
            matches!(result, Err(Error::AnchorNotReferenced)),
            "{result:?}"
        );
        let after = pfctl(&["-s", "rules"]).unwrap();
        assert!(after.contains("port = discard"), "{after}");

        // Put the machine back as it was.
        drop(firewall);
        pfctl_load(&[], "").unwrap();
        if !was_enabled {
            let _ = pfctl(&["-d"]);
        }
    }

    /// When an administrator reloads pf while a policy is active, the next policy is refused
    /// instead of being loaded into an anchor that nothing evaluates, and the administrator's
    /// ruleset is kept when the policy is reset.
    #[test]
    #[ignore = "changes the pf configuration of the machine, requires root"]
    fn notices_when_the_ruleset_is_replaced() {
        let _lock = PF_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let was_enabled = is_enabled().unwrap();
        pfctl_load(&[], "").unwrap();
        let mut firewall = ResetOnDrop(Firewall::new().unwrap());
        let policy = || FirewallPolicy::Blocked {
            allow_lan: false,
            allowed_endpoints: vec![peer()],
        };
        firewall.0.apply_policy(policy()).unwrap();
        assert!(firewall.0.replaced_main_ruleset);

        let marker = "block drop in quick proto tcp to port 9";
        pfctl_load(&[], &format!("set skip on lo0\n{marker}\n")).unwrap();
        let result = firewall.0.apply_policy(policy());
        assert!(
            matches!(result, Err(Error::AnchorNotReferenced)),
            "{result:?}"
        );
        assert!(!firewall.0.replaced_main_ruleset);

        firewall.0.reset_policy().unwrap();
        let after = pfctl(&["-s", "rules"]).unwrap();
        assert!(after.contains("port = discard"), "{after}");

        // Put the machine back as it was.
        drop(firewall);
        pfctl_load(&[], "").unwrap();
        if !was_enabled {
            let _ = pfctl(&["-d"]);
        }
    }

    /// A main ruleset that already references the anchor is kept as it is.
    #[test]
    #[ignore = "changes the pf configuration of the machine, requires root"]
    fn keeps_a_main_ruleset_that_references_the_anchor() {
        let _lock = PF_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let was_enabled = is_enabled().unwrap();

        let marker = "block drop in quick proto tcp to port 9";
        pfctl_load(
            &[],
            &format!("set skip on lo0\nanchor \"{ANCHOR_NAME}\"\n{marker}\n"),
        )
        .unwrap();
        let mut firewall = ResetOnDrop(Firewall::new().unwrap());

        firewall
            .0
            .apply_policy(FirewallPolicy::Blocked {
                allow_lan: false,
                allowed_endpoints: vec![peer()],
            })
            .unwrap();
        let during = pfctl(&["-s", "rules"]).unwrap();
        assert!(during.contains("port = discard"), "{during}");
        assert!(!firewall.0.replaced_main_ruleset);

        firewall.0.reset_policy().unwrap();
        let after = pfctl(&["-s", "rules"]).unwrap();
        assert!(after.contains("anchor \"nym\""), "{after}");
        assert!(after.contains("port = discard"), "{after}");
        assert_eq!(is_enabled().unwrap(), was_enabled);

        // Put the machine back as it was.
        pfctl_load(&[], "").unwrap();
        if !was_enabled {
            let _ = pfctl(&["-d"]);
        }
    }
}
