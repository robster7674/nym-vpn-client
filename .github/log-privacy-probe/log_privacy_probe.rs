// Copyright 2026 - Nym Technologies SA <contact@nymtech.net>
// SPDX-License-Identifier: GPL-3.0-only

//! Experiment for nymtech/nym-vpn-client#7403. Not part of the fix.
//!
//! Sets up logging the way the daemon does (`-v`, file log), then drives the real
//! `VpnApiClient` against local endpoints with a throwaway account and device key:
//! one that answers 404 to everything and one where nothing listens. Prints the
//! account ID, device key and a marker so the workflow can grep the file log and
//! the unified log for them.

use std::{sync::Arc, time::Duration};

use nym_crypto::asymmetric::ed25519;
use nym_http_api_client::Url;
use nym_vpn_api_client::{
    VpnApiClient,
    types::{Device, VpnAccount},
};
use nym_vpn_lib::logging::{Options, setup_logging};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[tokio::main]
async fn main() {
    let log_dir = std::env::args().nth(1).expect("usage: log_privacy_probe <log dir>");
    let marker = std::env::var("PROBE_MARKER").expect("PROBE_MARKER not set");

    let setup = setup_logging(Options {
        verbosity_level: tracing::Level::DEBUG,
        enable_stdout_log: false,
        enable_json_log: false,
        log_file_path: Some(std::path::Path::new(&log_dir).join("probe.log")),
        sentry: false,
    });

    let (account, _mnemonic) = VpnAccount::generate_new().expect("account");
    let seed: [u8; 32] = rand::random();
    let private_key = ed25519::PrivateKey::from_bytes(&seed).expect("private key");
    let keypair = ed25519::KeyPair::from_bytes(
        &private_key.to_bytes(),
        &private_key.public_key().to_bytes(),
    )
    .expect("keypair");
    let device = Device::from(Arc::new(keypair));
    println!("ACCOUNT={}", account.id());
    println!("DEVICE={}", device.identity_key());

    // WARN maps to an os_log type that is always kept, so the unified-log check does not
    // depend on the OS's info/debug persistence settings.
    tracing::warn!("{marker}");

    // Local API that answers 404 to every request.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    let not_found = VpnApiClient::new(
        vec![Url::new(format!("http://127.0.0.1:{port}/api/"), None).expect("url")],
        None,
    )
    .expect("client");
    // Port 9 (discard) on loopback: nothing listens, so requests fail to send.
    let unreachable = VpnApiClient::new(
        vec![Url::new("http://127.0.0.1:9/api/", None).expect("url")],
        None,
    )
    .expect("client");

    for (name, client) in [("not_found", &not_found), ("unreachable", &unreachable)] {
        let limit = Duration::from_secs(60);
        let summary =
            tokio::time::timeout(limit, client.get_account_summary_with_device(&account, &device))
                .await;
        println!("{name} summary_with_device ok={:?}", summary.map(|r| r.is_ok()));
        let canonical =
            tokio::time::timeout(limit, client.get_canonical_account_identity(&account)).await;
        println!("{name} canonical_identity ok={:?}", canonical.map(|r| r.is_ok()));
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(setup);
}
