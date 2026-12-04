// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! This example demonstrates using the gas station to create a transaction:
//!  - Reserve gas from the gas station
//!  - Create a transaction with the gas object reserved from the gas station
//!  - Sign the transaction with the user's own key
//!  - Execute the transaction with the gas station
//!
//! Unlike the `hook_*` examples, this one uses the SDK's own gas-station client
//! ([`GasStation`] with [`TransactionBuilder::execute_with_gas_sponsor`]).
//!
//! Before you run this example, make sure:
//!  - `USER_PRIVATE_KEY` is set to a bech32-encoded (`iotaprivkey1...`) ed25519 private
//!    key for the account that will act as the transaction *sender* -- e.g. one printed
//!    by `iota keytool generate ed25519`. This is **not** the gas station's sponsor
//!    account: the gas station supplies its own sponsor address and gas coins via
//!    `/v1/reserve_gas`, this key only needs to own (and sign for) the object being
//!    transferred below.
//!  - `GAS_STATION_AUTH` is set to the gas station's bearer token, if it requires one.
//!  - the IOTA gas station is running and configured for TESTNET.
//!  - the sender address owns at least one IOTA coin on testnet (it's transferred to
//!    itself below, purely to have something for the sponsored transaction to do).

use iota_sdk_crypto::ed25519::Ed25519PrivateKey;
use iota_sdk_crypto::ToFromBech32;
use iota_sdk_grpc_client::GrpcClient;
use iota_sdk_transaction_builder::{GasStation, TransactionBuilder};
use iota_sdk_types::StructTag;

const USER_PRIVATE_KEY_ENV: &str = "USER_PRIVATE_KEY";
const GAS_STATION_AUTH_ENV: &str = "GAS_STATION_AUTH";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let private_key = std::env::var(USER_PRIVATE_KEY_ENV).unwrap_or_else(|_| {
        panic!(
            "{USER_PRIVATE_KEY_ENV} must be set to a bech32-encoded (`iotaprivkey1...`) ed25519 private key"
        )
    });
    let keypair = Ed25519PrivateKey::from_bech32(&private_key).unwrap_or_else(|err| {
        panic!("{USER_PRIVATE_KEY_ENV} is not a valid bech32 private key: {err}")
    });
    let sender = keypair.public_key().derive_address();
    println!("Sender address: {sender}");

    let gas_station_url = url::Url::parse("http://localhost:9527")?;

    // The gas station only sponsors and executes, so chain reads still go through a fullnode.
    let client = GrpcClient::new_testnet()?;

    // Find a coin owned by the sender to use as this demo's payload: transfer one of the
    // sender's own IOTA coins back to themselves. (Mirrors the old wallet-context-based
    // version of this example, which grabbed "the first gas object owned by the
    // address" -- any object the sender owns would do here, a coin is just the simplest
    // one to look up.)
    let page = client
        .owned_objects(sender)
        .object_type(StructTag::new_gas_coin())
        .page_size(1)
        .await?
        .into_inner();
    let coin_id = page
        .items
        .first()
        .unwrap_or_else(|| panic!("{sender} owns no IOTA coins on testnet"))
        .object_reference()?
        .object_id;

    let mut gas_station = GasStation::builder(gas_station_url);
    if let Ok(auth) = std::env::var(GAS_STATION_AUTH_ENV) {
        if !auth.is_empty() {
            gas_station = gas_station.header(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_str(&format!("Bearer {auth}"))?,
            );
        }
    }
    let gas_station = gas_station.build();

    let mut builder = TransactionBuilder::new(sender).with_client(&client);
    builder.transfer_objects(sender, [coin_id]);

    // Builds the transaction, has the gas station sponsor and execute it, and returns the effects.
    let effects = builder
        .execute_with_gas_sponsor(&gas_station, &keypair)
        .await?;
    println!("Transaction effects: {effects:#?}");

    assert!(
        effects.as_v1().status.is_success(),
        "transaction did not succeed: {:?}",
        effects.as_v1().status
    );

    Ok(())
}
