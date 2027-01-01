use anyhow::{Context, Result};
use futures::StreamExt;
use payments_rs::onchain::{
    NewAddressRequest, OnChainProvider, ScrupleAddress, ScrupleAddressStore, ScrupleConfig,
    ScrupleOnChainProvider, WatchedScrupleAddress,
};
use std::env::args;
use std::sync::Arc;
use std::time::Duration;

struct FixedAddresses(Vec<String>);

#[async_trait::async_trait]
impl ScrupleAddressStore for FixedAddresses {
    async fn allocate(&self, _req: &NewAddressRequest) -> Result<String> {
        self.0.first().cloned().context("no addresses")
    }

    async fn watched(&self) -> Result<Vec<WatchedScrupleAddress>> {
        Ok(self
            .0
            .iter()
            .map(|a| WatchedScrupleAddress {
                address: a.clone(),
                deposits: vec![],
            })
            .collect())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    let url = args().nth(1).expect("usage: scruple <url> <address>...");
    let addresses: Vec<String> = args().skip(2).collect();
    let first: ScrupleAddress = addresses.first().expect("an address to watch").parse()?;

    let provider = ScrupleOnChainProvider::new(
        ScrupleConfig {
            url,
            network: first.network(),
            min_confirmations: 1,
            poll_interval: Duration::from_secs(60),
            request_timeout: Duration::from_secs(15),
        },
        Arc::new(FixedAddresses(addresses)),
    )?;
    println!("{:?}", provider.status().await?);
    for deposit in provider.deposits(&first).await? {
        println!("existing: {deposit:?}");
    }
    let mut updates = provider.subscribe_payments(None).await?;
    while let Some(update) = updates.next().await {
        println!("chain update: {update:?}");
    }
    Ok(())
}
