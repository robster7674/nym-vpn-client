// Copyright 2024 - Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

use sentry::ClientInitGuard;
use std::{path::Path, time::Duration};

/// Name of the file that holds the random Sentry user ID of this installation.
const INSTALL_ID_FILE: &str = "sentry-install-id";

/// Returns the random ID of this installation, stored in `dir`. A new ID is generated when none
/// is stored yet; if it can't be stored, it only lasts for this run.
fn install_id(dir: Option<&Path>) -> String {
    let path = dir.map(|dir| dir.join(INSTALL_ID_FILE));
    if let Some(id) = path
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|id| id.trim().to_owned())
        .filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return id;
    }

    let id: String = rand::random::<[u8; 16]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if let Some(path) = path {
        let stored = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, &id));
        if let Err(err) = stored {
            eprintln!("failed to store the Sentry install ID: {err}");
        }
    }
    id
}

/// Initializes Sentry. `install_id_dir` is where the random per-installation user ID is kept;
/// with `None`, a new ID is used for every run.
pub fn init_sentry(install_id_dir: Option<&Path>) -> Option<ClientInitGuard> {
    let Some(dsn) = sentry_dsn() else {
        eprintln!("failed to init sentry: SENTRY_DSN is not set");
        return None;
    };

    let os_info = nym_platform_metadata::SysInfo::new();
    let opts = sentry::ClientOptions::new()
        .maybe_release(sentry::release_name!())
        .dsn(&dsn)
        .send_default_pii(false)
        .sample_rate(1.0)
        .traces_sample_rate(1.0)
        .shutdown_timeout(Duration::from_secs(2))
        .server_name("nym");

    println!("Sentry monitoring enabled");
    let guard = sentry::init(opts);
    sentry::configure_scope(|scope| {
        scope.set_tag("os_version", &os_info.os_version);
        if !os_info.extra.is_empty() {
            scope.set_tag("extra_metadata", os_info.extra.join(", "));
        }
        scope.set_user(Some(sentry::User {
            // Random, so events can be grouped per installation without being linked to the
            // machine or the user.
            id: Some(install_id(install_id_dir)),
            ip_address: None,
            ..Default::default()
        }));
    });

    Some(guard)
}

// Note: desktop and mobile apps use different env variable to access DSN
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn sentry_dsn() -> Option<String> {
    std::env::var("SENTRY_DSN")
        .ok()
        .or_else(|| option_env!("SENTRY_DSN").map(|s| s.to_string()))
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn sentry_dsn() -> Option<String> {
    std::env::var("VPNLIB_SENTRY_DSN")
        .ok()
        .or_else(|| option_env!("VPNLIB_SENTRY_DSN").map(|s| s.to_string()))
}

#[cfg(test)]
mod tests {
    use super::install_id;

    #[test]
    fn install_id_is_random_and_stored() {
        let dir = tempfile::tempdir().unwrap();
        let id = install_id(Some(dir.path()));
        assert_eq!(id.len(), 32);
        assert_eq!(install_id(Some(dir.path())), id);
        assert_ne!(install_id(None), id);
    }
}
