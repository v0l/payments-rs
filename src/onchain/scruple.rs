use crate::onchain::{
    ChainPaymentUpdate, NewAddressRequest, NewAddressResponse, OnChainProvider, PaymentCursor,
    SendCoinsRequest, SendCoinsResponse, sats_to_msat,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use bip39::{Language, Mnemonic};
use futures::{SinkExt, Stream, StreamExt};
use log::{debug, info, warn};
use rand_chacha::ChaCha20Rng;
use rand_core::{OsRng, RngCore, SeedableRng};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqisign_rs::Level1;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use zeroize::Zeroizing;

const SUBSCRIBE_ADDRESS: &str = "blockchain.address.subscribe";
const SUBSCRIBE_HEADERS: &str = "blockchain.headers.subscribe";
const CODE_NOT_FOUND: i64 = -32001;
const CODE_RATE_LIMITED: i64 = -32003;
const PROTOCOL_MAX_HISTORY_PAGE: usize = 1000;
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const UPDATE_CHANNEL_SIZE: usize = 64;
const SUPPORTED_ADDRESS_VERSIONS: [u8; 2] = [1, 2];
const SINGLE_KEY_VERSION: u8 = 1;
const SEED_WORDS: usize = 24;
const SEED_ENTROPY_BYTES: usize = 32;
const SCAN_BATCH: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScrupleNetwork {
    Mainnet,
    Testnet,
    Devnet,
}

impl ScrupleNetwork {
    pub fn hrp(&self) -> &'static str {
        match self {
            ScrupleNetwork::Mainnet => "xsl",
            ScrupleNetwork::Testnet => "txsl",
            ScrupleNetwork::Devnet => "dxsl",
        }
    }
}

impl Display for ScrupleNetwork {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ScrupleNetwork::Mainnet => "mainnet",
            ScrupleNetwork::Testnet => "testnet",
            ScrupleNetwork::Devnet => "devnet",
        })
    }
}

impl FromStr for ScrupleNetwork {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "mainnet" => Ok(ScrupleNetwork::Mainnet),
            "testnet" => Ok(ScrupleNetwork::Testnet),
            "devnet" => Ok(ScrupleNetwork::Devnet),
            other => bail!("unknown Scruple network: {other}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScrupleAddress {
    network: ScrupleNetwork,
    version: u8,
    hash: [u8; 32],
}

impl ScrupleAddress {
    pub fn network(&self) -> ScrupleNetwork {
        self.network
    }

    pub fn version(&self) -> u8 {
        self.version
    }

    pub fn hash_hex(&self) -> String {
        hex::encode(self.hash)
    }
}

impl FromStr for ScrupleAddress {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        let (hrp, version, program) =
            bech32::segwit::decode(s).map_err(|e| anyhow!("invalid Scruple address {s}: {e}"))?;
        let network = match hrp.to_lowercase().as_str() {
            "xsl" => ScrupleNetwork::Mainnet,
            "txsl" => ScrupleNetwork::Testnet,
            "dxsl" => ScrupleNetwork::Devnet,
            other => bail!("{other} is not a Scruple address prefix"),
        };
        let version = version.to_u8();
        ensure!(
            SUPPORTED_ADDRESS_VERSIONS.contains(&version),
            "unsupported Scruple address version {version}"
        );
        let hash = program
            .try_into()
            .map_err(|_| anyhow!("Scruple address hash must be 32 bytes"))?;
        Ok(Self {
            network,
            version,
            hash,
        })
    }
}

impl Display for ScrupleAddress {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let hrp = bech32::Hrp::parse(self.network.hrp()).map_err(|_| std::fmt::Error)?;
        let version = bech32::Fe32::try_from(self.version).map_err(|_| std::fmt::Error)?;
        let text = bech32::segwit::encode(hrp, version, &self.hash).map_err(|_| std::fmt::Error)?;
        f.write_str(&text)
    }
}

#[derive(Clone)]
pub struct ScrupleSeed {
    mnemonic: Mnemonic,
}

impl std::fmt::Debug for ScrupleSeed {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScrupleSeed(redacted)")
    }
}

impl ScrupleSeed {
    pub fn generate() -> Result<Self> {
        let mut entropy = Zeroizing::new([0u8; SEED_ENTROPY_BYTES]);
        OsRng
            .try_fill_bytes(entropy.as_mut())
            .map_err(|e| anyhow!("no randomness available: {e}"))?;
        Ok(Self {
            mnemonic: Mnemonic::from_entropy(entropy.as_ref())?,
        })
    }

    pub fn from_words(words: &str) -> Result<Self> {
        let words = Zeroizing::new(
            words
                .split_whitespace()
                .map(str::to_lowercase)
                .collect::<Vec<_>>()
                .join(" "),
        );
        let mnemonic = Mnemonic::parse_in(Language::English, words.as_str())
            .map_err(|_| anyhow!("invalid recovery phrase"))?;
        ensure!(
            mnemonic.word_count() == SEED_WORDS,
            "the recovery phrase must have {SEED_WORDS} words"
        );
        Ok(Self { mnemonic })
    }

    pub fn words(&self) -> Zeroizing<String> {
        Zeroizing::new(self.mnemonic.to_string())
    }

    pub fn receive_address(&self, network: ScrupleNetwork, n: u32) -> Result<ScrupleAddress> {
        let index = n
            .checked_mul(2)
            .ok_or_else(|| anyhow!("Scruple derivation index overflow"))?;
        let master = Zeroizing::new(self.mnemonic.to_seed(""));
        Ok(derive_address(&master, network, index))
    }
}

fn derive_address(master: &[u8; 64], network: ScrupleNetwork, index: u32) -> ScrupleAddress {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"scruple-hd-v1");
    hasher.update(master);
    hasher.update(&index.to_le_bytes());
    let mut rng = ChaCha20Rng::from_seed(*hasher.finalize().as_bytes());
    let (public, _) = sqisign_rs::generate::<Level1>(&mut rng);
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"scruple-addr-v1");
    hasher.update(public.to_bytes().as_slice());
    ScrupleAddress {
        network,
        version: SINGLE_KEY_VERSION,
        hash: *hasher.finalize().as_bytes(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrupleConfig {
    pub url: String,
    pub network: ScrupleNetwork,
    pub min_confirmations: u32,
    pub poll_interval: Duration,
    pub request_timeout: Duration,
}

impl ScrupleConfig {
    fn validate(&self) -> Result<()> {
        self.ws_url()?;
        ensure!(
            self.min_confirmations >= 1,
            "min_confirmations must be at least 1"
        );
        ensure!(!self.poll_interval.is_zero(), "poll_interval must not be 0");
        ensure!(
            !self.request_timeout.is_zero(),
            "request_timeout must not be 0"
        );
        Ok(())
    }

    fn base_url(&self) -> &str {
        self.url.trim_end_matches('/')
    }

    fn ws_url(&self) -> Result<String> {
        let base = self.base_url();
        let rest = base
            .strip_prefix("https://")
            .map(|r| format!("wss://{r}"))
            .or_else(|| base.strip_prefix("http://").map(|r| format!("ws://{r}")))
            .ok_or_else(|| anyhow!("Scruple electrum URL must start with http:// or https://"))?;
        Ok(format!("{rest}/ws"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownScrupleDeposit {
    pub txid: String,
    pub vout: u32,
    pub settled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedScrupleAddress {
    pub address: String,
    pub deposits: Vec<KnownScrupleDeposit>,
}

#[async_trait]
pub trait ScrupleAddressStore: Send + Sync {
    async fn allocate(&self, req: &NewAddressRequest) -> Result<String>;

    async fn watched(&self) -> Result<Vec<WatchedScrupleAddress>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrupleServerStatus {
    pub server_version: String,
    pub network: String,
    pub height: u64,
    pub node_height: u64,
    pub synced: bool,
    pub max_subscriptions: usize,
    pub coinbase_maturity: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrupleDeposit {
    pub txid: String,
    pub vout: u32,
    pub amount_msat: u64,
    pub confirmations: u32,
    pub is_coinbase: bool,
}

#[derive(Clone)]
pub struct ScrupleOnChainProvider {
    config: ScrupleConfig,
    store: Arc<dyn ScrupleAddressStore>,
    wake: Arc<Notify>,
}

impl ScrupleOnChainProvider {
    pub fn new(config: ScrupleConfig, store: Arc<dyn ScrupleAddressStore>) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            store,
            wake: Arc::new(Notify::new()),
        })
    }

    pub fn config(&self) -> &ScrupleConfig {
        &self.config
    }

    pub async fn status(&self) -> Result<ScrupleServerStatus> {
        let health = health(&self.config).await?;
        let (_, features) = connect(&self.config).await?;
        Ok(ScrupleServerStatus {
            server_version: features.server_version,
            network: features.network,
            height: health.height.unwrap_or(0),
            node_height: health.node_height.unwrap_or(0),
            synced: health.synced,
            max_subscriptions: features.max_subscriptions,
            coinbase_maturity: features.coinbase_maturity,
        })
    }

    pub async fn used_addresses(&self, addresses: &[ScrupleAddress]) -> Result<Vec<String>> {
        ensure_synced(&self.config).await?;
        let (mut client, _) = connect(&self.config).await?;
        let mut used = Vec::new();
        for a in addresses {
            let page = client.history(&a.hash_hex(), 0, 1).await?;
            if page.total > 0 {
                used.push(a.to_string());
            }
        }
        Ok(used)
    }

    pub async fn last_used(&self, seed: &ScrupleSeed, gap: u32) -> Result<Option<u32>> {
        ensure_synced(&self.config).await?;
        let (mut client, _) = connect(&self.config).await?;
        let master = Zeroizing::new(seed.mnemonic.to_seed(""));
        let mut last = None;
        let mut n = 0u32;
        while n < last
            .map_or(0, |l: u32| l.saturating_add(1))
            .saturating_add(gap)
        {
            let network = self.config.network;
            let keys = master.clone();
            let batch = tokio::task::spawn_blocking(move || {
                (n..n.saturating_add(SCAN_BATCH))
                    .map(|i| (i, derive_address(&keys, network, i.saturating_mul(2))))
                    .collect::<Vec<_>>()
            })
            .await?;
            for (i, address) in batch {
                if client.history(&address.hash_hex(), 0, 1).await?.total > 0 {
                    last = Some(i);
                }
            }
            n = n
                .checked_add(SCAN_BATCH)
                .context("Scruple derivation index overflow")?;
        }
        Ok(last)
    }

    pub async fn deposits(&self, address: &ScrupleAddress) -> Result<Vec<ScrupleDeposit>> {
        let (mut client, _) = connect(&self.config).await?;
        let tip = client.subscribe_headers().await?.height;
        let mut ret = Vec::new();
        for item in client.full_history(&address.hash_hex()).await? {
            let tx = client.transaction(&item.tx_hash).await?;
            for (vout, amount_msat) in tx.outputs_to(address) {
                ret.push(ScrupleDeposit {
                    txid: item.tx_hash.clone(),
                    vout,
                    amount_msat,
                    confirmations: confirmations(tip, item.confirmed_height()),
                    is_coinbase: item.is_coinbase,
                });
            }
        }
        Ok(ret)
    }
}

#[async_trait]
impl OnChainProvider for ScrupleOnChainProvider {
    async fn new_address(&self, req: NewAddressRequest) -> Result<NewAddressResponse> {
        let address = self.store.allocate(&req).await?;
        let parsed: ScrupleAddress = address.parse()?;
        ensure!(
            parsed.network == self.config.network,
            "address {address} is not a {} address",
            self.config.network
        );
        self.wake.notify_one();
        Ok(NewAddressResponse {
            address,
            label: req.label,
        })
    }

    async fn subscribe_payments(
        &self,
        _from: Option<PaymentCursor>,
    ) -> Result<Pin<Box<dyn Stream<Item = ChainPaymentUpdate> + Send>>> {
        let (tx, rx) = mpsc::channel(UPDATE_CHANNEL_SIZE);
        let watcher = Watcher {
            config: self.config.clone(),
            store: self.store.clone(),
            wake: self.wake.clone(),
            tx,
            watches: HashMap::new(),
            order: Vec::new(),
            tip: 0,
            connected: false,
        };
        tokio::spawn(watcher.run());
        Ok(Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|u| (u, rx))
        })))
    }

    async fn send_coins(&self, _req: SendCoinsRequest) -> Result<SendCoinsResponse> {
        bail!("The Scruple provider is watch-only: it holds no key and cannot send coins")
    }
}

#[derive(Debug, Deserialize)]
struct Health {
    network: String,
    height: Option<u64>,
    node_height: Option<u64>,
    synced: bool,
}

#[derive(Debug, Deserialize)]
struct Features {
    server_version: String,
    network: String,
    coinbase_maturity: u32,
    max_subscriptions: usize,
}

#[derive(Debug, Deserialize)]
struct Header {
    height: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct HistoryItem {
    tx_hash: String,
    height: i64,
    is_coinbase: bool,
}

impl HistoryItem {
    fn confirmed_height(&self) -> Option<u64> {
        u64::try_from(self.height).ok()
    }
}

#[derive(Debug, Deserialize)]
struct HistoryPage {
    items: Vec<HistoryItem>,
    total: usize,
    has_more: bool,
}

#[derive(Debug, Deserialize)]
struct Transaction {
    #[serde(default)]
    double_spend_detected: bool,
    outputs: Vec<TxOutput>,
}

#[derive(Debug, Deserialize)]
struct TxOutput {
    index: u32,
    amount: u64,
    addr_version: u8,
    addr_hash: String,
}

impl Transaction {
    fn outputs_to(&self, address: &ScrupleAddress) -> Vec<(u32, u64)> {
        let hash = address.hash_hex();
        self.outputs
            .iter()
            .filter(|o| {
                o.addr_version == address.version && o.addr_hash.eq_ignore_ascii_case(&hash)
            })
            .map(|o| (o.index, sats_to_msat(o.amount)))
            .collect()
    }
}

fn confirmations(tip: u64, height: Option<u64>) -> u32 {
    match height {
        Some(h) if h <= tip => u32::try_from(tip - h + 1).unwrap_or(u32::MAX),
        _ => 0,
    }
}

async fn health(config: &ScrupleConfig) -> Result<Health> {
    let url = format!("{}/health", config.base_url());
    let body = reqwest::Client::builder()
        .user_agent(crate::USER_AGENT)
        .timeout(config.request_timeout)
        .build()?
        .get(&url)
        .send()
        .await
        .with_context(|| format!("{url} is not reachable"))?
        .bytes()
        .await?;
    let health: Health = serde_json::from_slice(&body)
        .with_context(|| format!("{url} did not answer with a health report"))?;
    ensure!(
        health.network == config.network.to_string(),
        "Scruple electrum server is on {}, expected {}",
        health.network,
        config.network
    );
    Ok(health)
}

async fn ensure_synced(config: &ScrupleConfig) -> Result<()> {
    let h = health(config).await?;
    ensure!(
        h.synced,
        "Scruple electrum server is still syncing ({:?} of {:?})",
        h.height,
        h.node_height
    );
    Ok(())
}

async fn connect(config: &ScrupleConfig) -> Result<(Client, Features)> {
    let url = config.ws_url()?;
    let (ws, _) = timeout(config.request_timeout, connect_async(&url))
        .await
        .map_err(|_| anyhow!("timed out connecting to {url}"))?
        .with_context(|| format!("cannot connect to {url}"))?;
    let mut client = Client {
        ws,
        next_id: 0,
        timeout: config.request_timeout,
        notifications: VecDeque::new(),
    };
    let features: Features = client.call("server.features", json!([])).await?;
    ensure!(
        features.network == config.network.to_string(),
        "Scruple electrum server is on {}, expected {}",
        features.network,
        config.network
    );
    Ok((client, features))
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
}

impl Display for RpcError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<RpcError>()
        .is_some_and(|e| e.code == CODE_NOT_FOUND)
}

#[derive(Debug, PartialEq, Eq)]
enum Notification {
    Tip(u64),
    Address(String),
}

fn parse_notification(msg: &Value) -> Option<Notification> {
    let first = msg.get("params")?.get(0)?;
    match msg.get("method")?.as_str()? {
        SUBSCRIBE_HEADERS => Some(Notification::Tip(first.get("height")?.as_u64()?)),
        SUBSCRIBE_ADDRESS => Some(Notification::Address(first.as_str()?.to_string())),
        _ => None,
    }
}

struct Client {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    timeout: Duration,
    notifications: VecDeque<Notification>,
}

impl Client {
    async fn read(&mut self) -> Result<Value> {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    return serde_json::from_str(text.as_str()).context("server sent invalid JSON");
                }
                Some(Ok(Message::Close(_))) | None => bail!("server closed the connection"),
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e).context("connection failed"),
            }
        }
    }

    async fn next_notification(&mut self) -> Result<Notification> {
        loop {
            if let Some(n) = self.notifications.pop_front() {
                return Ok(n);
            }
            let msg = self.read().await?;
            self.notifications.extend(parse_notification(&msg));
        }
    }

    async fn request(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.ws.send(Message::text(body.to_string())).await?;
        loop {
            let msg = self.read().await?;
            if msg.get("method").is_some() {
                self.notifications.extend(parse_notification(&msg));
                continue;
            }
            let reply_to = msg.get("id").cloned().unwrap_or(Value::Null);
            let error = msg.get("error").filter(|e| !e.is_null());
            if reply_to != json!(id) && !(reply_to.is_null() && error.is_some()) {
                continue;
            }
            if let Some(e) = error {
                return Err(RpcError {
                    code: e.get("code").and_then(Value::as_i64).unwrap_or_default(),
                    message: format!(
                        "{method}: {}",
                        e.get("message").and_then(Value::as_str).unwrap_or("error")
                    ),
                }
                .into());
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn call<T: DeserializeOwned>(&mut self, method: &str, params: Value) -> Result<T> {
        let mut backoff = MIN_BACKOFF;
        loop {
            let wait = self.timeout;
            let result = timeout(wait, self.request(method, &params))
                .await
                .map_err(|_| anyhow!("{method} timed out after {wait:?}"))?;
            match result {
                Err(e)
                    if backoff <= wait
                        && e.downcast_ref::<RpcError>()
                            .is_some_and(|e| e.code == CODE_RATE_LIMITED) =>
                {
                    debug!("Scruple electrum rate limit, waiting {backoff:?}");
                    sleep(backoff).await;
                    backoff *= 2;
                }
                r => {
                    return serde_json::from_value(r?)
                        .with_context(|| format!("unexpected reply to {method}"));
                }
            }
        }
    }

    async fn subscribe_headers(&mut self) -> Result<Header> {
        self.call(SUBSCRIBE_HEADERS, json!([])).await
    }

    async fn history(&mut self, hash: &str, offset: usize, limit: usize) -> Result<HistoryPage> {
        self.call(
            "blockchain.address.get_history",
            json!([hash, offset, limit]),
        )
        .await
    }

    async fn full_history(&mut self, hash: &str) -> Result<Vec<HistoryItem>> {
        let mut items = Vec::new();
        loop {
            let page = self
                .history(hash, items.len(), PROTOCOL_MAX_HISTORY_PAGE)
                .await?;
            let empty = page.items.is_empty();
            items.extend(page.items);
            if !page.has_more || empty {
                return Ok(items);
            }
        }
    }

    async fn transaction(&mut self, txid: &str) -> Result<Transaction> {
        self.call("blockchain.transaction.get", json!([txid, true]))
            .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Announced {
    Nothing,
    Detected,
    Confirmed,
}

#[derive(Debug, Clone)]
struct Seen {
    amount_msat: Option<u64>,
    announced: Announced,
    missing_since: Option<u64>,
}

struct Watch {
    text: String,
    address: ScrupleAddress,
    status: Option<String>,
    subscribed: bool,
    stale: bool,
    seen: HashMap<(String, u32), Seen>,
}

impl Watch {
    fn unfinished(&self) -> bool {
        self.stale
            || self
                .seen
                .values()
                .any(|s| s.announced != Announced::Confirmed || s.missing_since.is_some())
    }

    fn merge_known(&mut self, known: &[KnownScrupleDeposit]) {
        for d in known {
            let announced = if d.settled {
                Announced::Confirmed
            } else {
                Announced::Detected
            };
            self.seen
                .entry((d.txid.clone(), d.vout))
                .and_modify(|s| s.announced = announced)
                .or_insert(Seen {
                    amount_msat: None,
                    announced,
                    missing_since: None,
                });
        }
        for (key, seen) in self.seen.iter_mut() {
            let listed = known.iter().any(|d| d.txid == key.0 && d.vout == key.1);
            if !listed && seen.announced == Announced::Confirmed {
                seen.announced = Announced::Detected;
            }
        }
        self.stale |= self.unfinished();
    }
}

struct Watcher {
    config: ScrupleConfig,
    store: Arc<dyn ScrupleAddressStore>,
    wake: Arc<Notify>,
    tx: mpsc::Sender<ChainPaymentUpdate>,
    watches: HashMap<String, Watch>,
    order: Vec<String>,
    tip: u64,
    connected: bool,
}

impl Watcher {
    async fn run(mut self) {
        let mut backoff = MIN_BACKOFF;
        let tx = self.tx.clone();
        loop {
            self.connected = false;
            let result = tokio::select! {
                _ = tx.closed() => return,
                r = self.session() => r,
            };
            if let Err(e) = result {
                warn!("Scruple electrum session ended: {e:#}");
            }
            if self.connected {
                backoff = MIN_BACKOFF;
            }
            tokio::select! {
                _ = tx.closed() => return,
                _ = sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(self.config.poll_interval.max(MIN_BACKOFF));
        }
    }

    async fn session(&mut self) -> Result<()> {
        ensure_synced(&self.config).await?;
        let (mut client, features) = connect(&self.config).await?;
        for w in self.watches.values_mut() {
            w.subscribed = false;
            w.stale = true;
        }
        self.tip = client.subscribe_headers().await?.height;
        info!(
            "Connected to {} ({}) at height {}",
            self.config.base_url(),
            features.server_version,
            self.tip
        );
        self.sync(&mut client, &features).await?;
        self.connected = true;
        let wake = self.wake.clone();
        let mut poll = interval(self.config.poll_interval);
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        poll.reset();
        loop {
            tokio::select! {
                n = client.next_notification() => match n? {
                    Notification::Tip(height) => {
                        self.tip = height;
                        for hash in self.order.clone() {
                            if self.watches.get(&hash).is_some_and(Watch::unfinished) {
                                self.refresh(&mut client, &features, &hash).await?;
                            }
                        }
                    }
                    Notification::Address(hash) => {
                        self.refresh(&mut client, &features, &hash).await?;
                    }
                },
                _ = wake.notified() => self.sync(&mut client, &features).await?,
                _ = poll.tick() => {
                    ensure_synced(&self.config).await?;
                    self.tip = client.subscribe_headers().await?.height;
                    self.sync(&mut client, &features).await?;
                }
            }
        }
    }

    async fn load_watched(&mut self, client: &mut Client) -> Result<()> {
        self.order.clear();
        for w in self.store.watched().await? {
            let address: ScrupleAddress = match w.address.parse() {
                Ok(a) => a,
                Err(e) => {
                    warn!("Not watching {}: {e}", w.address);
                    continue;
                }
            };
            let hash = address.hash_hex();
            let watch = self.watches.entry(hash.clone()).or_insert_with(|| Watch {
                text: w.address.clone(),
                address,
                status: None,
                subscribed: false,
                stale: true,
                seen: HashMap::new(),
            });
            watch.merge_known(&w.deposits);
            self.order.push(hash);
        }
        let keep: HashSet<&String> = self.order.iter().collect();
        let gone: Vec<(String, bool)> = self
            .watches
            .iter()
            .filter(|(h, _)| !keep.contains(h))
            .map(|(h, w)| (h.clone(), w.subscribed))
            .collect();
        for (hash, subscribed) in gone {
            if subscribed {
                client.unsubscribe(&hash).await?;
            }
            self.watches.remove(&hash);
        }
        Ok(())
    }

    async fn sync(&mut self, client: &mut Client, features: &Features) -> Result<()> {
        self.load_watched(client).await?;
        let slots = features.max_subscriptions.saturating_sub(2);
        let order = self.order.clone();
        for hash in order.iter().skip(slots) {
            if let Some(w) = self.watches.get_mut(hash)
                && w.subscribed
            {
                client.unsubscribe(hash).await?;
                w.subscribed = false;
            }
        }
        for (i, hash) in order.iter().enumerate() {
            let status: Option<String> = client.call(SUBSCRIBE_ADDRESS, json!([hash])).await?;
            let keep = i < slots;
            if !keep {
                client.unsubscribe(hash).await?;
            }
            let Some(w) = self.watches.get_mut(hash) else {
                continue;
            };
            w.subscribed = keep;
            if w.status != status {
                w.stale = true;
                w.status = status;
            }
            if w.unfinished() {
                self.refresh(client, features, hash).await?;
            }
        }
        Ok(())
    }

    async fn refresh(
        &mut self,
        client: &mut Client,
        features: &Features,
        hash: &str,
    ) -> Result<()> {
        let tip = self.tip;
        let Some(w) = self.watches.get_mut(hash) else {
            return Ok(());
        };
        w.stale = false;
        let mut present = HashSet::new();
        for item in client.full_history(hash).await? {
            let known = w
                .seen
                .iter()
                .any(|((txid, _), s)| *txid == item.tx_hash && s.amount_msat.is_some());
            if !known {
                let tx = match client.transaction(&item.tx_hash).await {
                    Ok(tx) => tx,
                    Err(e) if is_not_found(&e) => {
                        w.stale = true;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let outputs = tx.outputs_to(&w.address);
                if tx.double_spend_detected && item.confirmed_height().is_none() {
                    warn!(
                        "Ignoring double spent transaction {} until it confirms",
                        item.tx_hash
                    );
                    w.stale = !outputs.is_empty();
                    continue;
                }
                for (vout, amount) in outputs {
                    w.seen
                        .entry((item.tx_hash.clone(), vout))
                        .or_insert(Seen {
                            amount_msat: None,
                            announced: Announced::Nothing,
                            missing_since: None,
                        })
                        .amount_msat = Some(amount);
                }
            }
            let confs = confirmations(tip, item.confirmed_height());
            let required = if item.is_coinbase {
                self.config
                    .min_confirmations
                    .max(features.coinbase_maturity)
            } else {
                self.config.min_confirmations
            };
            for ((txid, vout), s) in w.seen.iter_mut() {
                let Some(amount_msat) = s.amount_msat.filter(|_| *txid == item.tx_hash) else {
                    continue;
                };
                present.insert((txid.clone(), *vout));
                s.missing_since = None;
                let next = if confs >= required {
                    Announced::Confirmed
                } else {
                    Announced::Detected
                };
                if next <= s.announced {
                    continue;
                }
                let (address, txid, vout) = (w.text.clone(), txid.clone(), *vout);
                let update = match next {
                    Announced::Confirmed => ChainPaymentUpdate::Confirmed {
                        address,
                        txid,
                        vout,
                        amount_msat,
                        confirmations: confs,
                        label: None,
                    },
                    _ => ChainPaymentUpdate::Detected {
                        address,
                        txid,
                        vout,
                        amount_msat,
                        confirmations: confs,
                        label: None,
                    },
                };
                self.tx.send(update).await?;
                s.announced = next;
            }
        }
        let mut reverted = Vec::new();
        for (key, s) in w.seen.iter_mut().filter(|(k, _)| !present.contains(*k)) {
            match s.missing_since {
                Some(since) if tip > since => reverted.push(key.clone()),
                Some(_) => {}
                None => s.missing_since = Some(tip),
            }
        }
        if !reverted.is_empty() {
            ensure_synced(&self.config).await?;
        }
        for key in reverted {
            w.seen.remove(&key);
            self.tx
                .send(ChainPaymentUpdate::Reverted {
                    address: w.text.clone(),
                    txid: key.0,
                    vout: key.1,
                })
                .await?;
        }
        Ok(())
    }
}

impl Client {
    async fn unsubscribe(&mut self, hash: &str) -> Result<bool> {
        self.call("blockchain.address.unsubscribe", json!([hash]))
            .await
    }
}

#[cfg(test)]
mod tests;
