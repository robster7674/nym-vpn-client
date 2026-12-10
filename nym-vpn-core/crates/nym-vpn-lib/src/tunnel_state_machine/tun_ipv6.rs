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

/// Sets the IPv6 address of a tun device.
///
/// Duplicate address detection is turned off first, as on a point-to-point tunnel there is no one
/// to detect, and it would leave the address tentative, so unusable, for about a second. No
/// link-local address is added either: nothing on the tunnel uses one.
#[cfg(target_os = "freebsd")]
pub fn set_ipv6_addr(device_name: &str, ipv6_addr: Ipv6Addr) -> io::Result<()> {
    ifconfig(device_name, &ipv6_flag_args(device_name))?;
    ifconfig(device_name, &ipv6_args(device_name, ipv6_addr))
}

#[cfg(target_os = "freebsd")]
fn ipv6_flag_args(device_name: &str) -> Vec<String> {
    [device_name, "inet6", "-auto_linklocal", "no_dad"]
        .map(str::to_owned)
        .to_vec()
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

// `TUNGIFHEAD` from <net/if_tun.h>, to check the mode in tests.
#[cfg(all(test, target_os = "freebsd"))]
nix::ioctl_read_bad!(tun_get_ifhead, 0x4004_7461, nix::libc::c_int);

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
        assert_eq!(
            ipv6_flag_args("tun0"),
            ["tun0", "inet6", "-auto_linklocal", "no_dad"]
        );
    }

    /// Sums 16-bit words in the ones' complement way of IP checksums.
    fn checksum(chunks: &[&[u8]]) -> u16 {
        let bytes: Vec<u8> = chunks.concat();
        let mut sum: u32 = bytes
            .chunks(2)
            .map(|word| u32::from(u16::from_be_bytes([word[0], *word.get(1).unwrap_or(&0)])))
            .sum();
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    fn udp(src_port: u16, dst_port: u16, payload: &[u8], pseudo_header: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u16;
        let mut udp = [
            &src_port.to_be_bytes()[..],
            &dst_port.to_be_bytes(),
            &len.to_be_bytes(),
            &[0, 0],
            payload,
        ]
        .concat();
        let sum = checksum(&[pseudo_header, &udp]);
        udp[6..8].copy_from_slice(&sum.to_be_bytes());
        udp
    }

    fn udp_v6(src: Ipv6Addr, dst: Ipv6Addr, dst_port: u16, payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let pseudo = [
            &src.octets()[..],
            &dst.octets(),
            &len.to_be_bytes(),
            &[0, 0, 0, 17],
        ]
        .concat();
        let udp = udp(40000, dst_port, payload, &pseudo);
        let header = [
            &[0x60, 0, 0, 0][..],
            &(udp.len() as u16).to_be_bytes(),
            &[17, 64],
            &src.octets(),
            &dst.octets(),
        ]
        .concat();
        [header, udp].concat()
    }

    fn udp_v4(src: Ipv4Addr, dst: Ipv4Addr, dst_port: u16, payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u16;
        let pseudo = [
            &src.octets()[..],
            &dst.octets(),
            &[0, 17],
            &len.to_be_bytes(),
        ]
        .concat();
        let udp = udp(40000, dst_port, payload, &pseudo);
        let total = (20 + udp.len()) as u16;
        let mut header = [
            &[0x45, 0][..],
            &total.to_be_bytes(),
            &[0, 0, 0, 0, 64, 17, 0, 0],
            &src.octets(),
            &dst.octets(),
        ]
        .concat();
        let sum = checksum(&[&header]);
        header[10..12].copy_from_slice(&sum.to_be_bytes());
        [header, udp].concat()
    }

    /// Reads packets from the device until one ends with `payload`, for at most five seconds.
    fn receive(device: &tun::Device, payload: &[u8]) -> Vec<u8> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut buf = [0u8; 2000];
        while std::time::Instant::now() < deadline {
            if let Ok(len) = device.recv_timeout(&mut buf, std::time::Duration::from_millis(200))
                && buf[..len].ends_with(payload)
            {
                return buf[..len].to_vec();
            }
        }
        panic!("no packet with {payload:?} came out of the device");
    }

    /// The mixnet device carries IPv6 and IPv4 both ways with the address family header,
    /// requires root.
    #[test]
    #[ignore = "creates a tun device, requires root"]
    fn the_mixnet_device_carries_ipv6_and_ipv4() {
        use std::{net::UdpSocket, os::fd::AsRawFd, time::Duration};

        let run = |program: &str, args: &[&str]| {
            assert!(
                Command::new(program).args(args).status().unwrap().success(),
                "{program} {args:?}"
            );
        };
        let header_mode = |device: &tun::Device| {
            let mut on: nix::libc::c_int = -1;
            unsafe { tun_get_ifhead(device.as_raw_fd(), &mut on) }.unwrap();
            on
        };
        let mut config = tun::Configuration::default();
        config.tun_name("tun5");
        config.platform_config(|platform_config| {
            platform_config.packet_information(true);
        });
        let device = tun::create(&config).unwrap();
        assert_eq!(header_mode(&device), 1);

        let (local4, peer4) = (Ipv4Addr::new(10, 5, 5, 2), Ipv4Addr::new(10, 5, 5, 1));
        let (local6, peer6): (Ipv6Addr, Ipv6Addr) =
            ("fd00:5::2".parse().unwrap(), "fd00:5::1".parse().unwrap());
        set_ipv4_addr("tun5", local4, Some(IpAddr::V4(peer4)), 1400).unwrap();
        set_ipv6_addr("tun5", local6).unwrap();
        run(
            "/sbin/route",
            &[
                "-n",
                "add",
                "-inet6",
                "-host",
                &peer6.to_string(),
                "-interface",
                "tun5",
            ],
        );

        // Into the host: a packet written to the device reaches a socket on the tunnel address.
        let socket6 = UdpSocket::bind((local6, 0)).unwrap();
        socket6
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let port6 = socket6.local_addr().unwrap().port();
        device
            .send(&udp_v6(peer6, local6, port6, b"in over IPv6"))
            .unwrap();
        let mut buf = [0u8; 100];
        let (len, from) = socket6
            .recv_from(&mut buf)
            .expect("the IPv6 packet was not delivered");
        assert_eq!(&buf[..len], b"in over IPv6");
        assert_eq!(from.ip(), IpAddr::V6(peer6));

        let socket4 = UdpSocket::bind((local4, 0)).unwrap();
        socket4
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let port4 = socket4.local_addr().unwrap().port();
        device
            .send(&udp_v4(peer4, local4, port4, b"in over IPv4"))
            .unwrap();
        let (len, _) = socket4
            .recv_from(&mut buf)
            .expect("the IPv4 packet was not delivered");
        assert_eq!(&buf[..len], b"in over IPv4");

        // Out of the host: a datagram to the peer comes out of the device without the header.
        socket6.send_to(b"out over IPv6", (peer6, 9)).unwrap();
        let packet = receive(&device, b"out over IPv6");
        assert_eq!(packet[0] >> 4, 6, "{packet:?}");
        socket4.send_to(b"out over IPv4", (peer4, 9)).unwrap();
        let packet = receive(&device, b"out over IPv4");
        assert_eq!(packet[0] >> 4, 4, "{packet:?}");

        // Opened again without the header, the device is reset to IPv4 only.
        drop(device);
        let mut config = tun::Configuration::default();
        config.tun_name("tun5");
        let device = tun::create(&config).unwrap();
        assert_eq!(header_mode(&device), 0);
        drop(device);
        let _ = Command::new("/sbin/route")
            .args(["-n", "delete", "-inet6", "-host", &peer6.to_string()])
            .status();
        run("ifconfig", &["tun5", "destroy"]);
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
        assert!(!config.contains("tentative"), "{config}");
        assert!(config.contains("UP"), "{config}");

        // Errors of ifconfig are reported.
        assert!(set_ipv4_addr("tun8", Ipv4Addr::new(10, 8, 0, 2), None, 1280).is_err());
        assert!(set_ipv6_addr("tun8", "fd00:8::2".parse().unwrap()).is_err());
    }
}
