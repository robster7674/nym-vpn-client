// Copyright 2026 Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

//! FreeBSD DNS monitor using resolvconf(8).
//!
//! The DNS servers are registered as an exclusive record, so that resolv.conf only lists the
//! servers of the tunnel while it is up. Removing the record restores the previous servers.
//!
//! Records are named `<interface>.nym`. Records with that suffix that are left over from a daemon
//! that crashed are removed when the monitor is created.

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::{io::AsyncWriteExt, process::Command};

use super::DnsConfig;

const RESOLVCONF: &str = "/sbin/resolvconf";

/// Suffix of the resolvconf(8) records this monitor creates.
const RECORD_SUFFIX: &str = ".nym";

pub type Result<T> = std::result::Result<T, Error>;

/// Errors that can happen in the FreeBSD DNS monitor.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// resolvconf(8) is not installed.
    #[error("{RESOLVCONF} was not found")]
    NoResolvconf,

    /// Failed to run resolvconf(8).
    #[error("failed to run resolvconf")]
    RunResolvconf(#[source] io::Error),

    /// resolvconf(8) failed to add a record.
    #[error("using resolvconf to add a record failed: {stderr}")]
    AddRecord { stderr: String },

    /// resolvconf(8) failed to delete a record.
    #[error("using resolvconf to delete a record failed: {stderr}")]
    DeleteRecord { stderr: String },
}

pub struct DnsMonitor {
    record_names: HashSet<String>,
    resolvconf: PathBuf,
}

impl DnsMonitor {
    fn with_resolvconf(resolvconf: PathBuf) -> Result<Self> {
        if !resolvconf.exists() {
            return Err(Error::NoResolvconf);
        }
        remove_stale_records(&resolvconf);
        Ok(DnsMonitor {
            record_names: HashSet::new(),
            resolvconf,
        })
    }
}

impl super::DnsMonitorT for DnsMonitor {
    type Error = Error;

    fn new() -> Result<Self> {
        Self::with_resolvconf(PathBuf::from(RESOLVCONF))
    }

    async fn set(&mut self, interface: &str, config: DnsConfig) -> Result<()> {
        let record_name = format!("{interface}{RECORD_SUFFIX}");
        let record_contents: String = config
            .addresses
            .iter()
            .map(|address| format!("nameserver {address}\n"))
            .collect();

        let mut child = Command::new(&self.resolvconf)
            .args(["-x", "-a", &record_name])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(Error::RunResolvconf)?;
        child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(record_contents.as_bytes())
            .await
            .map_err(Error::RunResolvconf)?;
        let output = child
            .wait_with_output()
            .await
            .map_err(Error::RunResolvconf)?;

        if !output.status.success() {
            return Err(Error::AddRecord {
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }

        self.record_names.insert(record_name);
        Ok(())
    }

    async fn reset(&mut self) -> Result<()> {
        let mut result = Ok(());

        for record_name in self.record_names.drain() {
            // A record that fails is skipped, the others are still removed.
            let output = match Command::new(&self.resolvconf)
                .args(["-d", &record_name, "-f"])
                .stdin(Stdio::null())
                .output()
                .await
            {
                Ok(output) => output,
                Err(error) => {
                    tracing::error!("Failed to run resolvconf for '{record_name}': {error}");
                    result = result.and(Err(Error::RunResolvconf(error)));
                    continue;
                }
            };

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                tracing::error!("Failed to delete resolvconf record '{record_name}': {stderr}");
                result = result.and(Err(Error::DeleteRecord { stderr }));
            }
        }

        result
    }
}

/// Removes the records of a daemon that did not reset its DNS configuration, for example because
/// it crashed. Without this, resolv.conf keeps pointing at a resolver that no longer exists.
fn remove_stale_records(resolvconf: &Path) {
    let output = match std::process::Command::new(resolvconf)
        .args(["-i", &format!("*{RECORD_SUFFIX}")])
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            tracing::warn!("Failed to list resolvconf records: {error}");
            return;
        }
    };
    // `resolvconf -i` exits with an error when no record matches.
    for record_name in stale_record_names(&String::from_utf8_lossy(&output.stdout)) {
        tracing::warn!("Removing stale resolvconf record '{record_name}'");
        let result = std::process::Command::new(resolvconf)
            .args(["-d", record_name, "-f"])
            .stdin(Stdio::null())
            .status();
        if !result.is_ok_and(|status| status.success()) {
            tracing::error!("Failed to remove resolvconf record '{record_name}'");
        }
    }
}

fn stale_record_names(listing: &str) -> impl Iterator<Item = &str> {
    listing
        .split_whitespace()
        .filter(|name| name.ends_with(RECORD_SUFFIX) && name.len() > RECORD_SUFFIX.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DnsMonitorT;

    #[test]
    fn finds_stale_records() {
        let names: Vec<_> = stale_record_names("tun0.nym tun1.nym\nvtnet0 .nym\n").collect();
        assert_eq!(names, ["tun0.nym", "tun1.nym"]);
        // Only whole `.nym` suffixes, as `resolvconf -i` lists them on one line.
        let names: Vec<_> = stale_record_names("lo0.nymx tun0.nym.bak em0 tun2.nym").collect();
        assert_eq!(names, ["tun2.nym"]);
    }

    fn dns(address: &str) -> DnsConfig {
        DnsConfig {
            addresses: vec![address.parse().unwrap()],
            port: 53,
        }
    }

    /// Writes an executable shell script standing in for resolvconf(8).
    fn fake_resolvconf(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.path().join("resolvconf");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn records_what_resolvconf_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let resolvconf = fake_resolvconf(
            &dir,
            &format!("echo \"$@\" >> {0}; cat >> {0}", log.display()),
        );
        let mut monitor = DnsMonitor::with_resolvconf(resolvconf).unwrap();
        monitor.set("tun3", dns("10.64.0.1")).await.unwrap();
        monitor.reset().await.unwrap();
        // Nothing is left to remove.
        monitor.reset().await.unwrap();

        let log = std::fs::read_to_string(log).unwrap();
        assert_eq!(
            log,
            "-i *.nym\n-x -a tun3.nym\nnameserver 10.64.0.1\n-d tun3.nym -f\n"
        );
    }

    #[tokio::test]
    async fn reports_resolvconf_failures() {
        let dir = tempfile::tempdir().unwrap();
        // Lists a stale record, and fails everything with a message.
        let resolvconf = fake_resolvconf(
            &dir,
            "cat > /dev/null; [ \"$1\" = -i ] && echo tun5.nym; echo broken >&2; exit 1",
        );
        let mut monitor = DnsMonitor::with_resolvconf(resolvconf).unwrap();

        let error = monitor.set("tun3", dns("10.64.0.1")).await.unwrap_err();
        assert!(
            matches!(&error, Error::AddRecord { stderr } if stderr.trim() == "broken"),
            "{error:?}"
        );

        monitor.record_names.insert("tun3.nym".to_owned());
        monitor.record_names.insert("tun4.nym".to_owned());
        let error = monitor.reset().await.unwrap_err();
        assert!(matches!(error, Error::DeleteRecord { .. }), "{error:?}");
        // Every record was tried, and none is tried again.
        assert!(monitor.record_names.is_empty());
    }

    #[tokio::test]
    async fn reports_a_missing_resolvconf() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("resolvconf");
        assert!(matches!(
            DnsMonitor::with_resolvconf(missing.clone()),
            Err(Error::NoResolvconf)
        ));
        // Listing stale records only logs the failure.
        remove_stale_records(&missing);

        // resolvconf disappears after the monitor was created.
        let mut monitor = DnsMonitor {
            record_names: HashSet::from(["tun3.nym".to_owned()]),
            resolvconf: missing,
        };
        let error = monitor.set("tun3", dns("10.64.0.1")).await.unwrap_err();
        assert!(matches!(error, Error::RunResolvconf(_)), "{error:?}");
        let error = monitor.reset().await.unwrap_err();
        assert!(matches!(error, Error::RunResolvconf(_)), "{error:?}");
    }

    /// Removes a record left by an earlier daemon, requires root.
    #[test]
    #[ignore = "changes /etc/resolv.conf, requires root"]
    fn removes_stale_records() {
        let mut add = std::process::Command::new(RESOLVCONF)
            .args(["-x", "-a", "tun9.nym"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            let mut stdin = add.stdin.take().unwrap();
            stdin.write_all(b"nameserver 127.9.9.9\n").unwrap();
        }
        assert!(add.wait().unwrap().success());
        let listing = || {
            let output = std::process::Command::new(RESOLVCONF)
                .args(["-i"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        assert!(listing().contains("tun9.nym"));

        remove_stale_records(Path::new(RESOLVCONF));
        assert!(!listing().contains("tun9.nym"), "{}", listing());
        let resolv_conf = std::fs::read_to_string("/etc/resolv.conf").unwrap();
        assert!(!resolv_conf.contains("127.9.9.9"), "{resolv_conf}");
    }

    /// Registers DNS servers with resolvconf, requires root.
    #[tokio::test]
    #[ignore = "changes /etc/resolv.conf, requires root"]
    async fn sets_and_resets_dns() {
        let before = std::fs::read_to_string("/etc/resolv.conf").unwrap();

        let mut monitor = DnsMonitor::new().unwrap();
        monitor
            .set(
                "tun9",
                DnsConfig {
                    addresses: vec!["127.1.2.3".parse().unwrap()],
                    port: 53,
                },
            )
            .await
            .unwrap();

        let during = std::fs::read_to_string("/etc/resolv.conf").unwrap();
        assert!(during.contains("nameserver 127.1.2.3"), "{during}");
        // The record is exclusive, so the servers of other interfaces are not used.
        assert_eq!(during.matches("nameserver").count(), 1, "{during}");

        monitor.reset().await.unwrap();

        let after = std::fs::read_to_string("/etc/resolv.conf").unwrap();
        assert_eq!(after, before);
    }
}
