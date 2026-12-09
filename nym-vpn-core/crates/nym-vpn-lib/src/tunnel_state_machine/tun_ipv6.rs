// Copyright 2023 - Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

#[cfg(target_os = "freebsd")]
use std::net::{IpAddr, Ipv4Addr};
use std::{io, net::Ipv6Addr, process::Command};

#[cfg(target_os = "linux")]
pub fn set_ipv6_addr(device_name: &str, ipv6_addr: Ipv6Addr) -> io::Result<()> {
    Command::new("ip")
        .args([
            "-6",
            "addr",
            "add",
            &ipv6_addr.to_string(),
            "dev",
            device_name,
        ])
        .output()?;
    Ok(())
}

#[cfg(target_os = "freebsd")]
pub fn set_ipv6_addr(device_name: &str, ipv6_addr: Ipv6Addr) -> io::Result<()> {
    ifconfig(device_name, &ipv6_args(device_name, ipv6_addr))
}

#[cfg(target_os = "freebsd")]
fn ipv6_args(device_name: &str, ipv6_addr: Ipv6Addr) -> Vec<String> {
    vec![
        device_name.to_owned(),
        "inet6".to_owned(),
        ipv6_addr.to_string(),
        "prefixlen".to_owned(),
        "128".to_owned(),
    ]
}

#[cfg(target_os = "macos")]
pub fn set_ipv6_addr(device_name: &str, ipv6_addr: Ipv6Addr) -> io::Result<()> {
    Command::new("ifconfig")
        .args([device_name, "inet6", "add", &ipv6_addr.to_string()])
        .output()?;
    Ok(())
}

/// Set the IPv4 address, destination and MTU of a tun device and bring it up.
///
/// The tun crate cannot configure a new device on FreeBSD: it first tries to delete an address that
/// does not exist yet. A tun device is point-to-point there and needs a destination, so the address
/// itself is used when there is none.
#[cfg(target_os = "freebsd")]
pub fn set_ipv4_addr(
    device_name: &str,
    ipv4_addr: Ipv4Addr,
    destination: Option<IpAddr>,
    mtu: u16,
) -> io::Result<()> {
    ifconfig(
        device_name,
        &ipv4_args(device_name, ipv4_addr, destination, mtu),
    )
}

#[cfg(target_os = "freebsd")]
fn ipv4_args(
    device_name: &str,
    ipv4_addr: Ipv4Addr,
    destination: Option<IpAddr>,
    mtu: u16,
) -> Vec<String> {
    let destination = destination.unwrap_or(IpAddr::V4(ipv4_addr));
    vec![
        device_name.to_owned(),
        "inet".to_owned(),
        format!("{ipv4_addr}/32"),
        destination.to_string(),
        "mtu".to_owned(),
        mtu.to_string(),
        "up".to_owned(),
    ]
}

#[cfg(target_os = "freebsd")]
fn ifconfig(device_name: &str, args: &[String]) -> io::Result<()> {
    let output = Command::new("ifconfig").args(args).output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ifconfig {device_name} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

#[cfg(all(test, target_os = "freebsd"))]
mod tests {
    use super::*;

    #[test]
    fn ifconfig_arguments() {
        assert_eq!(
            ipv4_args("tun0", Ipv4Addr::new(10, 1, 0, 2), None, 1420),
            [
                "tun0",
                "inet",
                "10.1.0.2/32",
                "10.1.0.2",
                "mtu",
                "1420",
                "up"
            ]
        );
        assert_eq!(
            ipv4_args(
                "tun1",
                Ipv4Addr::new(10, 1, 0, 2),
                Some(IpAddr::V4(Ipv4Addr::new(10, 1, 0, 1))),
                1280
            ),
            [
                "tun1",
                "inet",
                "10.1.0.2/32",
                "10.1.0.1",
                "mtu",
                "1280",
                "up"
            ]
        );
        assert_eq!(
            ipv6_args("tun0", "fd00::2".parse().unwrap()),
            ["tun0", "inet6", "fd00::2", "prefixlen", "128"]
        );
    }

    /// Configures a real tun device, requires root.
    #[test]
    #[ignore = "creates a tun device, requires root"]
    fn configures_a_tun_device() {
        let ifconfig = |args: &[&str]| {
            let output = Command::new("ifconfig").args(args).output().unwrap();
            assert!(output.status.success(), "ifconfig {args:?}");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        ifconfig(&["tun8", "create"]);

        set_ipv4_addr("tun8", Ipv4Addr::new(10, 8, 0, 2), None, 1280).unwrap();
        set_ipv6_addr("tun8", "fd00:8::2".parse().unwrap()).unwrap();
        let config = ifconfig(&["tun8"]);
        ifconfig(&["tun8", "destroy"]);

        assert!(config.contains("inet 10.8.0.2 --> 10.8.0.2"), "{config}");
        assert!(config.contains("mtu 1280"), "{config}");
        assert!(config.contains("inet6 fd00:8::2"), "{config}");
        assert!(config.contains("UP"), "{config}");

        // Errors of ifconfig are reported.
        assert!(set_ipv4_addr("tun8", Ipv4Addr::new(10, 8, 0, 2), None, 1280).is_err());
        assert!(set_ipv6_addr("tun8", "fd00:8::2".parse().unwrap()).is_err());
    }
}
