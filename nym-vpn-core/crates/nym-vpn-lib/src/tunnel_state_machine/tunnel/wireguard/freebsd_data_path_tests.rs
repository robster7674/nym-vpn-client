// Copyright 2026 - Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

//! Root tests that move traffic through the WireGuard tunnels the daemon builds on FreeBSD.
//!
//! The peers are kernel WireGuard interfaces (wg(4)) in a vnet jail, reached over an epair(4),
//! so neither a Nym account nor a network is needed. The tunnels are built as `connected_tunnel`
//! builds them: one hop with wireguard-go on a tun device, and two hops with a netstack entry
//! tunnel that carries the exit tunnel through an in-tunnel UDP proxy.

use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use ipnetwork::IpNetwork;
use nym_crypto::asymmetric::x25519;
use nym_wg_go::{
    PeerConfig, netstack,
    stats::StatsReader,
    wireguard_go::{self, TunnelFd},
};

use super::fd::DupFd;
use crate::tunnel_state_machine::tun_ipv6;

const JAIL: &str = "nymwgtest";
const HOST: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const JAIL_ADDR: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);

fn run(program: &str, args: &[&str]) -> String {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn jexec(args: &[&str]) -> String {
    let mut all = vec![JAIL];
    all.extend(args);
    run("/usr/sbin/jexec", &all)
}

/// Whether `ping` gets an answer from `address` within 30 s.
fn ping(address: IpAddr) -> bool {
    let ping = if address.is_ipv4() { "ping" } else { "ping6" };
    Command::new("/usr/bin/timeout")
        .args(["30", ping, "-c", "3", &address.to_string()])
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// A vnet jail with an epair to the host, removed again on drop.
struct Peers {
    epair: String,
    tun_devices: Vec<String>,
    key_dir: tempfile::TempDir,
}

impl Peers {
    fn start() -> Self {
        // Left by an earlier run that was killed.
        let _ = Command::new("/usr/sbin/jail")
            .args(["-r", JAIL])
            .stderr(Stdio::null())
            .status();
        // A vnet jail cannot load kernel modules: wg(4) must be loaded on the host.
        run("/sbin/kldload", &["-n", "if_wg"]);
        let epair = run("/sbin/ifconfig", &["epair", "create"])
            .trim()
            .to_owned();
        let jail_side = format!("{}b", epair.trim_end_matches('a'));
        let peers = Peers {
            epair,
            tun_devices: Vec::new(),
            key_dir: tempfile::tempdir().unwrap(),
        };
        run(
            "/usr/sbin/jail",
            &[
                "-c",
                &format!("name={JAIL}"),
                "vnet",
                "persist",
                &format!("vnet.interface={jail_side}"),
            ],
        );
        run(
            "/sbin/ifconfig",
            &[&peers.epair, "inet", &format!("{HOST}/24"), "up"],
        );
        jexec(&["ifconfig", "lo0", "up"]);
        jexec(&[
            "ifconfig",
            &jail_side,
            "inet",
            &format!("{JAIL_ADDR}/24"),
            "up",
        ]);
        peers
    }

    /// Creates the kernel WireGuard interface `name` in the jail, with one peer. Returns the
    /// interface's public key.
    fn wireguard(
        &self,
        name: &str,
        port: u16,
        addresses: &[&str],
        peer: &x25519::PublicKey,
        allowed_ips: &str,
    ) -> x25519::PublicKey {
        // Created without a unit number and renamed, so the names do not depend on other interfaces.
        let created = jexec(&["ifconfig", "wg", "create"]);
        jexec(&["ifconfig", created.trim(), "name", name]);
        let key_file = self.key_dir.path().join(name);
        std::fs::write(&key_file, run("/usr/bin/wg", &["genkey"])).unwrap();
        let key_file = key_file.to_str().unwrap();
        jexec(&[
            "wg",
            "set",
            name,
            "listen-port",
            &port.to_string(),
            "private-key",
            key_file,
            "peer",
            &peer.to_base64(),
            "allowed-ips",
            allowed_ips,
        ]);
        for address in addresses {
            if address.contains(':') {
                jexec(&["ifconfig", name, "inet6", "-ifdisabled"]);
                jexec(&["ifconfig", name, "inet6", address]);
            } else {
                jexec(&["ifconfig", name, "inet", address, "up"]);
            }
        }
        let public_key = jexec(&["sh", "-c", &format!("wg pubkey < {key_file}")]);
        x25519::PublicKey::from_base64(public_key.trim()).unwrap()
    }

    /// A tun device as the tunnel monitor creates it for WireGuard, with an IPv4 point-to-point
    /// address and optionally an IPv6 address.
    fn tun(
        &mut self,
        name: &str,
        local: Ipv4Addr,
        remote: Ipv4Addr,
        ipv6: Option<(Ipv6Addr, Ipv6Addr)>,
        mtu: u16,
    ) -> tun::Device {
        let mut config = tun::Configuration::default();
        config.tun_name(name);
        let device = tun::create(&config).unwrap();
        self.tun_devices.push(name.to_owned());
        tun_ipv6::set_ipv4_addr(name, local, Some(IpAddr::V4(remote)), mtu).unwrap();
        if let Some((local, remote)) = ipv6 {
            tun_ipv6::set_ipv6_addr(name, local).unwrap();
            run(
                "/sbin/route",
                &[
                    "-n",
                    "add",
                    "-inet6",
                    "-host",
                    &remote.to_string(),
                    "-interface",
                    name,
                ],
            );
        }
        device
    }
}

impl Drop for Peers {
    fn drop(&mut self) {
        let _ = Command::new("/usr/sbin/jail").args(["-r", JAIL]).status();
        let _ = Command::new("/sbin/ifconfig")
            .args([&self.epair, "destroy"])
            .status();
        for tun in &self.tun_devices {
            let _ = Command::new("/sbin/ifconfig")
                .args([tun, "destroy"])
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// wireguard-go destroys the tun device when it stops.
fn assert_destroyed(name: &str) {
    let status = Command::new("/sbin/ifconfig")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "{name} still exists after the tunnel stopped"
    );
}

/// Shows the progress and libwg's log in the test output, so that a hang shows where it is.
fn log(step: &str) {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_test_writer()
        .try_init();
    eprintln!("-- {step}");
}

fn keypair() -> Arc<x25519::KeyPair> {
    Arc::new(x25519::KeyPair::new(&mut rand::rng()))
}

fn all_ips() -> Vec<IpNetwork> {
    vec!["0.0.0.0/0".parse().unwrap(), "::/0".parse().unwrap()]
}

/// One hop: wireguard-go on a tun device carries IPv4 and IPv6 both ways.
#[test]
#[ignore = "creates a vnet jail, an epair, wg(4) and tun devices, requires root"]
fn a_wireguard_tunnel_carries_ipv4_and_ipv6() {
    log("jail");
    let mut peers = Peers::start();
    let host_keys = keypair();
    let jail_key = peers.wireguard(
        "wg0",
        51820,
        &["10.99.0.2/24", "fd99::2/64"],
        host_keys.public_key(),
        "10.99.0.1/32,fd99::1/128",
    );
    let (local6, remote6): (Ipv6Addr, Ipv6Addr) =
        ("fd99::1".parse().unwrap(), "fd99::2".parse().unwrap());
    let device = peers.tun(
        "tun8",
        Ipv4Addr::new(10, 99, 0, 1),
        Ipv4Addr::new(10, 99, 0, 2),
        Some((local6, remote6)),
        1420,
    );

    let config = wireguard_go::Config {
        interface: wireguard_go::InterfaceConfig {
            listen_port: None,
            keypair: host_keys.clone(),
            mtu: 1420,
            azwg_config: None,
        },
        peers: vec![PeerConfig {
            public_key: jail_key,
            preshared_key: None,
            endpoint: SocketAddr::new(IpAddr::V4(JAIL_ADDR), 51820),
            allowed_ips: all_ips(),
        }],
    };
    let tun_config = wireguard_go::TunnelConfig::builder()
        .tun_fd(TunnelFd::Tun(device.dup_fd().unwrap()))
        .build();
    log("wireguard-go");
    let tunnel = wireguard_go::Tunnel::start(config, tun_config).unwrap();
    let stats = tunnel.stats_reader();
    log("ping");

    assert!(ping(IpAddr::V4(Ipv4Addr::new(10, 99, 0, 2))), "IPv4");
    assert!(ping(IpAddr::V6(remote6)), "IPv6");

    log("into the host");
    // Into the host: the jail sends to a socket on the tunnel address.
    let socket = UdpSocket::bind((Ipv4Addr::new(10, 99, 0, 1), 0)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let port = socket.local_addr().unwrap().port();
    jexec(&[
        "sh",
        "-c",
        &format!("echo into-the-host | nc -u -w 1 10.99.0.1 {port}"),
    ]);
    let mut buf = [0u8; 64];
    let (len, from) = socket.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..len], b"into-the-host\n");
    assert_eq!(from.ip(), IpAddr::V4(Ipv4Addr::new(10, 99, 0, 2)));

    let stats = stats.get_stats().unwrap();
    assert!(stats.all_peers_connected(), "{stats:?}");
    let peer = &stats.peers[0];
    assert!(peer.rx_bytes > 0 && peer.tx_bytes > 0, "{stats:?}");

    // As connected_tunnel does on FreeBSD: our descriptor goes first, or the stop waits for it.
    log("stop");
    drop(device);
    tunnel.stop();
    assert_destroyed("tun8");
}

/// Two hops as `connected_tunnel` builds them: a netstack entry tunnel, an in-tunnel UDP proxy
/// to the exit peer, and wireguard-go on a tun device for the exit tunnel, whose endpoint is the
/// proxy. The in-tunnel TCP proxy, used for the bandwidth metadata, is checked as well.
#[test]
#[ignore = "creates a vnet jail, an epair, wg(4) and tun devices, requires root"]
fn two_hop_tunnels_carry_traffic() {
    let mut peers = Peers::start();
    log("jail");
    let entry_keys = keypair();
    let exit_keys = keypair();
    let entry_key = peers.wireguard(
        "wg0",
        51820,
        &["10.99.0.2/24"],
        entry_keys.public_key(),
        "10.99.0.1/32",
    );
    let exit_key = peers.wireguard(
        "wg1",
        51821,
        &["10.98.0.2/24"],
        exit_keys.public_key(),
        "10.98.0.1/32",
    );

    log("netstack entry");
    let mut entry = netstack::Tunnel::start(netstack::Config {
        interface: netstack::InterfaceConfig {
            keypair: entry_keys,
            local_addrs: vec![IpAddr::V4(Ipv4Addr::new(10, 99, 0, 1))],
            // libwg cannot start a netstack tunnel without a DNS server.
            dns_addrs: vec![IpAddr::V4(Ipv4Addr::new(10, 99, 0, 2))],
            mtu: 1420,
            azwg_config: None,
        },
        peers: vec![PeerConfig {
            public_key: entry_key,
            preshared_key: None,
            endpoint: SocketAddr::new(IpAddr::V4(JAIL_ADDR), 51820),
            allowed_ips: all_ips(),
        }],
    })
    .unwrap();

    // The exit tunnel sends from a fixed port, the only one the proxy forwards.
    let client_port = 51830;
    let udp_proxy = entry
        .start_in_tunnel_udp_connection_proxy(0, client_port, "10.99.0.2:51821".parse().unwrap())
        .unwrap();

    let device = peers.tun(
        "tun9",
        Ipv4Addr::new(10, 98, 0, 1),
        Ipv4Addr::new(10, 98, 0, 2),
        None,
        1340,
    );
    let exit = wireguard_go::Tunnel::start(
        wireguard_go::Config {
            interface: wireguard_go::InterfaceConfig {
                listen_port: Some(client_port),
                keypair: exit_keys,
                mtu: 1340,
                azwg_config: None,
            },
            peers: vec![PeerConfig {
                public_key: exit_key,
                preshared_key: None,
                endpoint: udp_proxy.listen_addr(),
                allowed_ips: all_ips(),
            }],
        },
        wireguard_go::TunnelConfig::builder()
            .tun_fd(TunnelFd::Tun(device.dup_fd().unwrap()))
            .build(),
    )
    .unwrap();

    log("ping through two hops");
    assert!(
        ping(IpAddr::V4(Ipv4Addr::new(10, 98, 0, 2))),
        "through two hops"
    );
    assert!(
        exit.stats_reader()
            .get_stats()
            .unwrap()
            .all_peers_connected()
    );
    assert!(
        entry
            .stats_reader()
            .get_stats()
            .unwrap()
            .all_peers_connected()
    );

    log("tcp proxy");
    // A TCP connection through the entry tunnel to a listener in the jail.
    let mut listener = Command::new("/usr/sbin/jexec")
        .args([JAIL, "nc", "-l", "-N", "10.99.0.2", "7777"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    listener
        .stdin
        .take()
        .unwrap()
        .write_all(b"from-the-entry-peer\n")
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let tcp_proxy = entry
        .start_in_tunnel_tcp_connection_proxy("10.99.0.2:7777".parse().unwrap())
        .unwrap();
    let mut stream = TcpStream::connect(tcp_proxy.listen_addr()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut received = String::new();
    stream.read_to_string(&mut received).unwrap();
    assert_eq!(received, "from-the-entry-peer\n");
    // nc exits once this side closes the connection.
    drop(stream);
    let _ = listener.kill();
    let _ = listener.wait();

    log("stop");
    tcp_proxy.close();
    drop(device);
    exit.stop();
    udp_proxy.close();
    entry.stop();
    assert_destroyed("tun9");
}
