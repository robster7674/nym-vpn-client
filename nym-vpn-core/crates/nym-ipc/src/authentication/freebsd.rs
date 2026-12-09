// Copyright 2026 - Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

//! Authentication of local clients on FreeBSD.
//!
//! The peer credentials of the Unix domain socket identify the client. Root and members of the
//! nym-vpn group are allowed. There is no interactive prompt, so other users are denied.

use std::ffi::CString;

use nix::unistd::{Gid, Uid, User, getgrouplist};
use tokio_stream::Stream;

use crate::{
    AuthenticationMaterial,
    authentication::{AuthenticationLayer, error::AuthenticationError},
    uds::Uds,
};

pub(crate) type Transport = tokio::net::UnixStream;

pub(crate) async fn is_authenticated(
    stream: &mut Transport,
    auth_material: AuthenticationMaterial,
) -> Result<(), AuthenticationError> {
    let cred = stream
        .peer_cred()
        .map_err(AuthenticationError::PeerCredentials)?;
    if user_in_group(Uid::from_raw(cred.uid()), auth_material.nym_vpn_gid) {
        Ok(())
    } else {
        Err(AuthenticationError::AuthorizationDenied)
    }
}

fn user_in_group(uid: Uid, gid: Option<Gid>) -> bool {
    if uid.is_root() {
        tracing::trace!("User is root");
        return true;
    }

    let Ok(Some(user)) = User::from_uid(uid) else {
        tracing::debug!("User {uid} could not be parsed or it disappeared");
        return false;
    };
    let Some(gid) = gid else {
        tracing::debug!("No nym-vpn group");
        return false;
    };
    if user.gid == gid {
        tracing::trace!("User is primary of the group");
        return true;
    }

    let Ok(name) = CString::new(user.name.as_bytes()) else {
        tracing::warn!("User name could not be parsed into CString");
        return false;
    };
    let Ok(group_list) = getgrouplist(&name, user.gid)
        .inspect_err(|err| tracing::warn!("Could not get the group list: {err:?}"))
    else {
        return false;
    };

    let in_group = group_list.contains(&gid);
    if !in_group {
        tracing::info!("Connecting user is not in the nym-vpn UNIX group");
    }
    in_group
}

/// Unlike Linux, the check is not skipped in debug builds: it is cheap, needs no prompt, and the
/// FreeBSD port is mostly tested with debug builds, so skipping it would leave it untested.
fn skip_authentication_checks(disable_client_verification: bool) -> bool {
    disable_client_verification
}

pub(crate) fn incoming(
    uds: Uds,
    auth_material: AuthenticationMaterial,
) -> impl Stream<Item = std::io::Result<Transport>> {
    let shutdown_token = auth_material.shutdown_token.clone();
    let auth_material = if skip_authentication_checks(auth_material.disable_client_verification) {
        None
    } else {
        Some(auth_material)
    };
    let auth_layer = AuthenticationLayer::new(uds, auth_material, shutdown_token);
    auth_layer.stream()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_always_in_the_group() {
        assert!(user_in_group(Uid::from_raw(0), None));
    }

    #[test]
    fn needs_an_existing_user_and_group() {
        let me = Uid::current();
        if me.is_root() {
            return;
        }
        assert!(!user_in_group(me, None));
        // No user has this uid.
        assert!(!user_in_group(
            Uid::from_raw(4_000_000_000),
            Some(Gid::from_raw(0))
        ));
    }

    #[test]
    fn primary_group_counts() {
        let me = Uid::current();
        let user = User::from_uid(me).unwrap().unwrap();
        assert!(user_in_group(me, Some(user.gid)));
    }

    fn material(nym_vpn_gid: Option<Gid>) -> AuthenticationMaterial {
        AuthenticationMaterial {
            disable_client_verification: false,
            nym_vpn_gid,
            shutdown_token: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// The peer of a socket pair is this process, so its user decides.
    #[tokio::test]
    async fn authenticates_by_peer_credentials() {
        let (mut stream, _peer) = Transport::pair().unwrap();
        let me = Uid::current();
        let user = User::from_uid(me).unwrap().unwrap();

        assert!(
            is_authenticated(&mut stream, material(Some(user.gid)))
                .await
                .is_ok()
        );
        let without_group = is_authenticated(&mut stream, material(None)).await;
        if me.is_root() {
            assert!(without_group.is_ok());
        } else {
            assert!(matches!(
                without_group,
                Err(AuthenticationError::AuthorizationDenied)
            ));
        }
    }

    #[test]
    fn verification_is_skipped_only_when_disabled() {
        assert!(skip_authentication_checks(true));
        assert!(!skip_authentication_checks(false));
    }
}
