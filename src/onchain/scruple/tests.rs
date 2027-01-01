use super::*;
use crate::currency::CurrencyAmount;
use futures::stream::BoxStream;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

const ADDR_A: &str = "txsl1pcm9v2xan9ge4pra3c3gh5tvy9qf6776rns37vzvdkr9prxt47j2qau67fm";
const HASH_A: &str = "c6cac51bb32a33508fb1c4517a2d842813af7b439c23e6098db0ca119975f494";
const ADDR_B: &str = "txsl1pwnx2q0tw7njgv9atr239yk8ujj58tfswhk2kk55sdpkrsz4tn7fqpa80qs";

#[derive(Clone)]
struct StubTx {
    txid: String,
    height: i64,
    outputs: Vec<(String, u64)>,
    is_coinbase: bool,
    double_spend: bool,
}

struct Chain {
    network: String,
    tip: u64,
    synced: bool,
    txs: Vec<StubTx>,
    max_subscriptions: usize,
    rate_limit_next: u32,
    push: bool,
    subscribed: HashSet<String>,
    peak_subscribed: usize,
    connections: usize,
}

#[derive(Clone, Debug)]
enum Push {
    Changed,
    Drop,
}

#[derive(Clone)]
struct Stub {
    url: String,
    chain: Arc<Mutex<Chain>>,
    push: broadcast::Sender<Push>,
}

impl Stub {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (push, _) = broadcast::channel(64);
        let stub = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            chain: Arc::new(Mutex::new(Chain {
                network: "testnet".into(),
                tip: 100,
                synced: true,
                txs: vec![],
                max_subscriptions: 1000,
                rate_limit_next: 0,
                push: true,
                subscribed: HashSet::new(),
                peak_subscribed: 0,
                connections: 0,
            })),
            push,
        };
        let serving = stub.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serving.clone().serve(socket));
            }
        });
        stub
    }

    async fn serve(self, mut socket: TcpStream) {
        let mut head = [0u8; 11];
        while socket.peek(&mut head).await.unwrap_or(0) < head.len() {
            tokio::task::yield_now().await;
        }
        if &head == b"GET /health" {
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let body = {
                let c = self.chain.lock().unwrap();
                json!({"status": "ok", "network": c.network, "height": c.tip,
                    "node_height": c.tip, "synced": c.synced})
                .to_string()
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
            return;
        }
        let mut push = self.push.subscribe();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        {
            let mut c = self.chain.lock().unwrap();
            c.connections += 1;
            c.subscribed.clear();
        }
        loop {
            tokio::select! {
                msg = ws.next() => {
                    let Some(Ok(Message::Text(text))) = msg else { return };
                    let reply = self.answer(&serde_json::from_str(text.as_str()).unwrap());
                    if ws.send(Message::text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
                p = push.recv() => match p {
                    Ok(Push::Changed) => {
                        for m in self.notifications() {
                            if ws.send(Message::text(m.to_string())).await.is_err() {
                                return;
                            }
                        }
                    }
                    _ => return,
                },
            }
        }
    }

    fn notifications(&self) -> Vec<Value> {
        let c = self.chain.lock().unwrap();
        if !c.push {
            return vec![];
        }
        let mut ret = vec![json!({"jsonrpc": "2.0", "method": SUBSCRIBE_HEADERS,
            "params": [{"height": c.tip}]})];
        for hash in &c.subscribed {
            ret.push(json!({"jsonrpc": "2.0", "method": SUBSCRIBE_ADDRESS,
                "params": [hash, c.status(hash)]}));
        }
        ret
    }

    fn answer(&self, req: &Value) -> Value {
        let mut c = self.chain.lock().unwrap();
        if c.rate_limit_next > 0 {
            c.rate_limit_next -= 1;
            return json!({"jsonrpc": "2.0", "id": null,
                "error": {"code": CODE_RATE_LIMITED, "message": "rate limit exceeded"}});
        }
        let p = &req["params"];
        let arg = p[0].as_str().unwrap_or_default().to_string();
        let result = match req["method"].as_str().unwrap() {
            "server.features" => Ok(json!({"server_version": "stub/1", "network": c.network,
                "coinbase_maturity": 6, "max_subscriptions": c.max_subscriptions})),
            SUBSCRIBE_HEADERS => Ok(json!({"height": c.tip})),
            SUBSCRIBE_ADDRESS => {
                if !c.subscribed.contains(&arg) && c.subscribed.len() + 1 >= c.max_subscriptions {
                    Err((-32004, "maximum subscriptions per connection reached"))
                } else {
                    c.subscribed.insert(arg.clone());
                    c.peak_subscribed = c.peak_subscribed.max(c.subscribed.len());
                    Ok(c.status(&arg))
                }
            }
            "blockchain.address.unsubscribe" => Ok(json!(c.subscribed.remove(&arg))),
            "blockchain.address.get_history" => {
                let all = c.history(&arg);
                let offset = p[1].as_u64().unwrap() as usize;
                let limit = p[2].as_u64().unwrap() as usize;
                let items: Vec<Value> = all.iter().skip(offset).take(limit).cloned().collect();
                let has_more = offset + items.len() < all.len();
                Ok(json!({"items": items, "total": all.len(), "has_more": has_more}))
            }
            "blockchain.transaction.get" => c
                .txs
                .iter()
                .find(|t| t.txid == arg)
                .map(|t| {
                    let outputs: Vec<Value> = t
                        .outputs
                        .iter()
                        .enumerate()
                        .map(|(i, (hash, amount))| {
                            json!({"index": i, "amount": amount, "addr_version": 1,
                                "addr_hash": hash})
                        })
                        .collect();
                    json!({"double_spend_detected": t.double_spend, "outputs": outputs})
                })
                .ok_or((CODE_NOT_FOUND, "not found")),
            _ => Err((-32601, "method not found")),
        };
        match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": req["id"], "result": r}),
            Err((code, message)) => json!({"jsonrpc": "2.0", "id": req["id"],
                "error": {"code": code, "message": message}}),
        }
    }

    fn change(&self, f: impl FnOnce(&mut Chain)) {
        f(&mut self.chain.lock().unwrap());
        let _ = self.push.send(Push::Changed);
    }

    fn pay(&self, txid: &str, hash: &str, grains: u64, height: i64) {
        self.change(|c| c.txs.push(tx(txid, hash, grains, height)));
    }
}

impl Chain {
    fn history(&self, hash: &str) -> Vec<Value> {
        self.txs
            .iter()
            .filter(|t| t.outputs.iter().any(|(h, _)| h == hash))
            .map(|t| json!({"tx_hash": t.txid, "height": t.height, "is_coinbase": t.is_coinbase}))
            .collect()
    }

    fn status(&self, hash: &str) -> Value {
        let h = self.history(hash);
        if h.is_empty() {
            Value::Null
        } else {
            json!(json!(h).to_string())
        }
    }
}

fn tx(txid: &str, hash: &str, grains: u64, height: i64) -> StubTx {
    StubTx {
        txid: txid.into(),
        height,
        outputs: vec![("change".into(), 1), (hash.into(), grains)],
        is_coinbase: false,
        double_spend: false,
    }
}

#[derive(Default)]
struct MemStore {
    free: Mutex<Vec<String>>,
    watched: Mutex<Vec<WatchedScrupleAddress>>,
}

impl MemStore {
    fn watching(addresses: &[&str]) -> Arc<Self> {
        let s = Self::default();
        for a in addresses {
            s.watched.lock().unwrap().push(WatchedScrupleAddress {
                address: a.to_string(),
                deposits: vec![],
            });
        }
        Arc::new(s)
    }

    fn record(&self, txid: &str, settled: bool) {
        self.watched.lock().unwrap()[0].deposits = vec![KnownScrupleDeposit {
            txid: txid.into(),
            vout: 1,
            settled,
        }];
    }
}

#[async_trait]
impl ScrupleAddressStore for MemStore {
    async fn allocate(&self, _req: &NewAddressRequest) -> Result<String> {
        let a = self
            .free
            .lock()
            .unwrap()
            .pop()
            .context("address pool is empty")?;
        self.watched.lock().unwrap().push(WatchedScrupleAddress {
            address: a.clone(),
            deposits: vec![],
        });
        Ok(a)
    }

    async fn watched(&self) -> Result<Vec<WatchedScrupleAddress>> {
        Ok(self.watched.lock().unwrap().clone())
    }
}

fn config(url: &str) -> ScrupleConfig {
    ScrupleConfig {
        url: url.into(),
        network: ScrupleNetwork::Testnet,
        min_confirmations: 2,
        poll_interval: Duration::from_secs(600),
        request_timeout: Duration::from_secs(5),
    }
}

fn fast_poll(url: &str) -> ScrupleConfig {
    ScrupleConfig {
        poll_interval: Duration::from_millis(50),
        ..config(url)
    }
}

async fn watch(
    config: ScrupleConfig,
    store: Arc<MemStore>,
) -> (
    ScrupleOnChainProvider,
    BoxStream<'static, ChainPaymentUpdate>,
) {
    let p = ScrupleOnChainProvider::new(config, store).unwrap();
    let s = p.subscribe_payments(None).await.unwrap();
    (p, s)
}

async fn next(s: &mut BoxStream<'static, ChainPaymentUpdate>) -> ChainPaymentUpdate {
    timeout(Duration::from_secs(10), s.next())
        .await
        .expect("no update")
        .expect("stream ended")
}

async fn quiet(s: &mut BoxStream<'static, ChainPaymentUpdate>) {
    if let Ok(u) = timeout(Duration::from_millis(400), s.next()).await {
        panic!("unexpected update {u:?}");
    }
}

fn detected(txid: &str, grains: u64, confirmations: u32) -> ChainPaymentUpdate {
    ChainPaymentUpdate::Detected {
        address: ADDR_A.into(),
        txid: txid.into(),
        vout: 1,
        amount_msat: grains * 1000,
        confirmations,
        label: None,
    }
}

fn confirmed(txid: &str, grains: u64, confirmations: u32) -> ChainPaymentUpdate {
    ChainPaymentUpdate::Confirmed {
        address: ADDR_A.into(),
        txid: txid.into(),
        vout: 1,
        amount_msat: grains * 1000,
        confirmations,
        label: None,
    }
}

fn reverted(txid: &str) -> ChainPaymentUpdate {
    ChainPaymentUpdate::Reverted {
        address: ADDR_A.into(),
        txid: txid.into(),
        vout: 1,
    }
}

fn request() -> NewAddressRequest {
    NewAddressRequest {
        amount: CurrencyAmount::millisats(1000),
        memo: None,
        label: Some("order".into()),
    }
}

#[test]
fn addresses_from_the_reference_wallet_round_trip() {
    let a: ScrupleAddress = ADDR_A.parse().unwrap();
    assert_eq!(a.network(), ScrupleNetwork::Testnet);
    assert_eq!(a.version(), 1);
    assert_eq!(a.hash_hex(), HASH_A);
    assert_eq!(a.to_string(), ADDR_A);
    for network in [
        ScrupleNetwork::Mainnet,
        ScrupleNetwork::Testnet,
        ScrupleNetwork::Devnet,
    ] {
        for version in SUPPORTED_ADDRESS_VERSIONS {
            let a = ScrupleAddress {
                network,
                version,
                hash: [7; 32],
            };
            assert_eq!(a.to_string().parse::<ScrupleAddress>().unwrap(), a);
        }
        assert_eq!(
            network.to_string().parse::<ScrupleNetwork>().unwrap(),
            network
        );
    }
    assert!("regtest".parse::<ScrupleNetwork>().is_err());
}

const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";

const PHRASE_RECEIVE: [&str; 4] = [
    "txsl1pwzaqg8q7czlenjd22m38w5a8qd90wnuhzkl7udtfvrp9vj8820cq5mvr7f",
    "txsl1ppv8u2k820qezcj77ld3xyqh0rgrtclspgndfv3k4h5ax6z8cqz4swddfkc",
    "txsl1pq63ts5dx4u8fvw422jcrgn2p3zxqxxctsn5kv6ugtlzzyuv3wssqgk7e3x",
    "txsl1puykzs7vraxlm7x2vsvenxh6rcvsjyemd6u6s0jt47tt75uamkd6qy990m4",
];

#[test]
fn derivation_matches_the_reference_wallet() {
    let seed = ScrupleSeed::from_words(&format!("  {} ", PHRASE.to_uppercase())).unwrap();
    assert_eq!(seed.words().as_str(), PHRASE);
    for (n, expected) in PHRASE_RECEIVE.iter().enumerate() {
        let a = seed
            .receive_address(ScrupleNetwork::Testnet, n as u32)
            .unwrap();
        assert_eq!(a.to_string(), *expected);
    }
    assert!(
        seed.receive_address(ScrupleNetwork::Testnet, u32::MAX)
            .is_err()
    );
    assert_eq!(format!("{seed:?}"), "ScrupleSeed(redacted)");
}

#[test]
fn a_generated_phrase_has_24_words_and_restores() {
    let a = ScrupleSeed::generate().unwrap();
    let b = ScrupleSeed::generate().unwrap();
    assert_ne!(a.words().as_str(), b.words().as_str());
    assert_eq!(a.words().split_whitespace().count(), 24);
    let restored = ScrupleSeed::from_words(&a.words()).unwrap();
    assert_eq!(
        restored
            .receive_address(ScrupleNetwork::Mainnet, 7)
            .unwrap(),
        a.receive_address(ScrupleNetwork::Mainnet, 7).unwrap()
    );
    let twelve = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    for bad in ["", "secretword", twelve] {
        let e = ScrupleSeed::from_words(bad).unwrap_err().to_string();
        assert!(!e.contains("secretword") && !e.contains("abandon"), "{e}");
    }
}

#[tokio::test]
async fn recovery_scans_until_the_gap_is_unused() {
    let stub = Stub::start().await;
    let p = ScrupleOnChainProvider::new(config(&stub.url), MemStore::watching(&[])).unwrap();
    let seed = ScrupleSeed::from_words(PHRASE).unwrap();
    assert_eq!(p.last_used(&seed, 60).await.unwrap(), None);
    for (txid, n) in [("a", 3), ("b", 55), ("c", 110), ("d", 200)] {
        let a = seed.receive_address(ScrupleNetwork::Testnet, n).unwrap();
        stub.pay(txid, &a.hash_hex(), 10_000, 90);
    }
    assert_eq!(p.last_used(&seed, 60).await.unwrap(), Some(110));
    assert_eq!(p.last_used(&seed, 100).await.unwrap(), Some(200));
}

#[test]
fn unusable_addresses_are_refused() {
    let typo = ADDR_A.replace("pcm9", "pcm8");
    let legacy = format!("xsl1:{HASH_A}");
    let v3 = ScrupleAddress {
        network: ScrupleNetwork::Testnet,
        version: 3,
        hash: [7; 32],
    }
    .to_string();
    let bitcoin = "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0";
    for bad in ["", "hello", &typo, &legacy, &v3, bitcoin] {
        assert!(bad.parse::<ScrupleAddress>().is_err(), "{bad}");
    }
}

#[test]
fn config_is_validated() {
    let ok = config("https://electrum.example/");
    assert_eq!(ok.ws_url().unwrap(), "wss://electrum.example/ws");
    assert_eq!(
        config("http://127.0.0.1:50001").ws_url().unwrap(),
        "ws://127.0.0.1:50001/ws"
    );
    let bad = [
        ScrupleConfig {
            url: "electrum.example".into(),
            ..ok.clone()
        },
        ScrupleConfig {
            min_confirmations: 0,
            ..ok.clone()
        },
        ScrupleConfig {
            poll_interval: Duration::ZERO,
            ..ok.clone()
        },
        ScrupleConfig {
            request_timeout: Duration::ZERO,
            ..ok.clone()
        },
    ];
    for c in bad {
        assert!(ScrupleOnChainProvider::new(c, MemStore::watching(&[])).is_err());
    }
    let p = ScrupleOnChainProvider::new(ok.clone(), MemStore::watching(&[])).unwrap();
    assert_eq!(p.config(), &ok);
}

#[test]
fn confirmations_count_the_containing_block() {
    assert_eq!(confirmations(100, Some(100)), 1);
    assert_eq!(confirmations(100, Some(99)), 2);
    assert_eq!(confirmations(100, Some(101)), 0);
    assert_eq!(confirmations(100, None), 0);
}

#[tokio::test]
async fn a_payment_is_detected_then_confirmed_once() {
    let stub = Stub::start().await;
    let (_p, mut s) = watch(config(&stub.url), MemStore::watching(&[ADDR_A])).await;
    stub.pay("t1", HASH_A, 50_000, -1);
    assert_eq!(next(&mut s).await, detected("t1", 50_000, 0));
    stub.change(|c| {
        c.tip = 101;
        c.txs[0].height = 101;
    });
    quiet(&mut s).await;
    stub.change(|c| c.tip = 102);
    assert_eq!(next(&mut s).await, confirmed("t1", 50_000, 2));
    stub.change(|c| c.tip = 103);
    stub.change(|_| {});
    quiet(&mut s).await;
}

#[tokio::test]
async fn two_payments_to_one_address_are_two_deposits() {
    let stub = Stub::start().await;
    let (_p, mut s) = watch(config(&stub.url), MemStore::watching(&[ADDR_A])).await;
    stub.change(|c| {
        c.txs.push(tx("t1", HASH_A, 10_000, 90));
        c.txs.push(tx("t2", HASH_A, 20_000, 91));
    });
    assert_eq!(next(&mut s).await, confirmed("t1", 10_000, 11));
    assert_eq!(next(&mut s).await, confirmed("t2", 20_000, 10));
}

#[tokio::test]
async fn coinbase_waits_for_maturity() {
    let stub = Stub::start().await;
    stub.change(|c| {
        let mut t = tx("cb", HASH_A, 10_000, 98);
        t.is_coinbase = true;
        c.txs.push(t);
    });
    let (_p, mut s) = watch(config(&stub.url), MemStore::watching(&[ADDR_A])).await;
    assert_eq!(next(&mut s).await, detected("cb", 10_000, 3));
    stub.change(|c| c.tip = 103);
    assert_eq!(next(&mut s).await, confirmed("cb", 10_000, 6));
}

#[tokio::test]
async fn the_poll_finds_a_payment_that_was_never_pushed() {
    let stub = Stub::start().await;
    stub.change(|c| c.push = false);
    let (_p, mut s) = watch(fast_poll(&stub.url), MemStore::watching(&[ADDR_A])).await;
    quiet(&mut s).await;
    stub.pay("t1", HASH_A, 50_000, 90);
    assert_eq!(next(&mut s).await, confirmed("t1", 50_000, 11));
}

#[tokio::test]
async fn a_dropped_connection_is_reopened_and_caught_up() {
    let stub = Stub::start().await;
    let (_p, mut s) = watch(config(&stub.url), MemStore::watching(&[ADDR_A])).await;
    stub.pay("t0", HASH_A, 5_000, -1);
    assert_eq!(next(&mut s).await, detected("t0", 5_000, 0));
    stub.push.send(Push::Drop).unwrap();
    stub.chain
        .lock()
        .unwrap()
        .txs
        .push(tx("t1", HASH_A, 50_000, 95));
    assert_eq!(next(&mut s).await, confirmed("t1", 50_000, 6));
    assert!(stub.chain.lock().unwrap().connections >= 2);
}

#[tokio::test]
async fn an_unsettled_deposit_is_delivered_again_until_settled() {
    let stub = Stub::start().await;
    let store = MemStore::watching(&[ADDR_A]);
    stub.pay("t1", HASH_A, 50_000, 90);
    let (_p, mut s) = watch(fast_poll(&stub.url), store.clone()).await;
    for _ in 0..3 {
        assert_eq!(next(&mut s).await, confirmed("t1", 50_000, 11));
    }
    store.record("t1", true);
    while let Ok(Some(u)) = timeout(Duration::from_millis(400), s.next()).await {
        assert_eq!(u, confirmed("t1", 50_000, 11));
    }
    quiet(&mut s).await;
}

#[tokio::test]
async fn a_settled_deposit_is_not_repeated_after_a_restart() {
    let stub = Stub::start().await;
    let store = MemStore::watching(&[ADDR_A]);
    store.record("t1", true);
    stub.pay("t1", HASH_A, 50_000, 90);
    let (_p, mut s) = watch(fast_poll(&stub.url), store).await;
    quiet(&mut s).await;
}

#[tokio::test]
async fn a_reorged_deposit_is_reverted_after_another_block() {
    let stub = Stub::start().await;
    let store = MemStore::watching(&[ADDR_A]);
    store.record("t1", true);
    stub.pay("t1", HASH_A, 50_000, 90);
    let (_p, mut s) = watch(config(&stub.url), store).await;
    quiet(&mut s).await;
    stub.change(|c| c.txs.clear());
    quiet(&mut s).await;
    stub.change(|c| c.tip = 101);
    assert_eq!(next(&mut s).await, reverted("t1"));
    stub.change(|c| c.tip = 102);
    quiet(&mut s).await;
}

#[tokio::test]
async fn a_deposit_mined_again_after_a_reorg_is_not_reverted() {
    let stub = Stub::start().await;
    let store = MemStore::watching(&[ADDR_A]);
    store.record("t1", true);
    stub.pay("t1", HASH_A, 50_000, 90);
    let (_p, mut s) = watch(config(&stub.url), store).await;
    quiet(&mut s).await;
    stub.change(|c| c.txs[0].height = -1);
    stub.change(|c| c.tip = 101);
    stub.change(|c| {
        c.tip = 102;
        c.txs[0].height = 102;
    });
    quiet(&mut s).await;
}

#[tokio::test]
async fn nothing_is_reverted_while_the_server_resyncs() {
    let stub = Stub::start().await;
    let store = MemStore::watching(&[ADDR_A]);
    store.record("t1", true);
    let (_p, mut s) = watch(config(&stub.url), store).await;
    quiet(&mut s).await;
    stub.change(|c| {
        c.synced = false;
        c.tip = 101;
    });
    quiet(&mut s).await;
}

#[tokio::test]
async fn a_double_spent_payment_waits_for_a_block() {
    let stub = Stub::start().await;
    stub.change(|c| {
        let mut t = tx("t1", HASH_A, 10_000, -1);
        t.double_spend = true;
        c.txs.push(t);
    });
    let (_p, mut s) = watch(config(&stub.url), MemStore::watching(&[ADDR_A])).await;
    quiet(&mut s).await;
    stub.change(|c| {
        c.txs[0].height = 101;
        c.tip = 102;
    });
    assert_eq!(next(&mut s).await, confirmed("t1", 10_000, 2));
}

#[tokio::test]
async fn addresses_over_the_subscription_limit_are_polled() {
    let stub = Stub::start().await;
    stub.change(|c| c.max_subscriptions = 3);
    let others: Vec<String> = (0..5)
        .map(|i| {
            ScrupleAddress {
                network: ScrupleNetwork::Testnet,
                version: 1,
                hash: [i; 32],
            }
            .to_string()
        })
        .collect();
    let mut all: Vec<&str> = others.iter().map(String::as_str).collect();
    all.push(ADDR_A);
    let (_p, mut s) = watch(fast_poll(&stub.url), MemStore::watching(&all)).await;
    quiet(&mut s).await;
    stub.pay("t1", HASH_A, 10_000, 95);
    assert_eq!(next(&mut s).await, confirmed("t1", 10_000, 6));
    assert!(stub.chain.lock().unwrap().peak_subscribed <= 2);
}

#[tokio::test]
async fn a_rate_limited_call_is_retried() {
    let stub = Stub::start().await;
    stub.change(|c| c.rate_limit_next = 1);
    stub.pay("t1", HASH_A, 10_000, 95);
    let (_p, mut s) = watch(config(&stub.url), MemStore::watching(&[ADDR_A])).await;
    assert_eq!(next(&mut s).await, confirmed("t1", 10_000, 6));
}

#[tokio::test]
async fn a_new_address_is_watched_without_waiting_for_the_poll() {
    let stub = Stub::start().await;
    let store = Arc::new(MemStore {
        free: Mutex::new(vec![ADDR_A.into()]),
        ..Default::default()
    });
    let (p, mut s) = watch(config(&stub.url), store).await;
    let a = p.new_address(request()).await.unwrap();
    assert_eq!(a.address, ADDR_A);
    assert_eq!(a.label.as_deref(), Some("order"));
    stub.pay("t1", HASH_A, 10_000, 95);
    assert_eq!(next(&mut s).await, confirmed("t1", 10_000, 6));
    assert!(p.new_address(request()).await.is_err());
}

#[tokio::test]
async fn an_address_no_longer_watched_is_dropped() {
    let stub = Stub::start().await;
    let store = MemStore::watching(&[ADDR_A, ADDR_B, "not an address"]);
    let (p, mut s) = watch(config(&stub.url), store.clone()).await;
    quiet(&mut s).await;
    assert_eq!(stub.chain.lock().unwrap().subscribed.len(), 2);
    store.watched.lock().unwrap().remove(0);
    p.wake.notify_one();
    quiet(&mut s).await;
    assert!(!stub.chain.lock().unwrap().subscribed.contains(HASH_A));
}

#[tokio::test]
async fn a_server_on_another_network_is_refused() {
    let stub = Stub::start().await;
    stub.change(|c| c.network = "mainnet".into());
    stub.pay("t1", HASH_A, 10_000, 95);
    let (p, mut s) = watch(config(&stub.url), MemStore::watching(&[ADDR_A])).await;
    let e = p.status().await.unwrap_err().to_string();
    assert!(e.contains("expected testnet"), "{e}");
    assert!(connect(&config(&stub.url)).await.is_err());
    quiet(&mut s).await;
}

#[tokio::test]
async fn an_address_of_another_network_is_never_handed_out() {
    let foreign = ScrupleAddress {
        network: ScrupleNetwork::Mainnet,
        version: 1,
        hash: [7; 32],
    }
    .to_string();
    let store = Arc::new(MemStore {
        free: Mutex::new(vec![foreign]),
        ..Default::default()
    });
    let p = ScrupleOnChainProvider::new(config("http://127.0.0.1:1"), store).unwrap();
    assert!(p.new_address(request()).await.is_err());
}

#[tokio::test]
async fn status_usage_and_deposits_can_be_queried() {
    let stub = Stub::start().await;
    stub.pay("t1", HASH_A, 10_000, 95);
    let p = ScrupleOnChainProvider::new(config(&stub.url), MemStore::watching(&[])).unwrap();
    let st = p.status().await.unwrap();
    assert_eq!(
        (st.height, st.synced, st.max_subscriptions),
        (100, true, 1000)
    );
    let (a, b) = (ADDR_A.parse().unwrap(), ADDR_B.parse().unwrap());
    assert_eq!(p.used_addresses(&[a, b]).await.unwrap(), vec![ADDR_A]);
    assert_eq!(
        p.deposits(&ADDR_A.parse().unwrap()).await.unwrap(),
        vec![ScrupleDeposit {
            txid: "t1".into(),
            vout: 1,
            amount_msat: 10_000_000,
            confirmations: 6,
            is_coinbase: false,
        }]
    );
    stub.change(|c| c.synced = false);
    assert!(p.used_addresses(&[]).await.is_err());
}

#[tokio::test]
async fn sending_is_refused() {
    let p =
        ScrupleOnChainProvider::new(config("http://127.0.0.1:1"), MemStore::watching(&[])).unwrap();
    let e = p
        .send_coins(SendCoinsRequest {
            outputs: vec![],
            sat_per_vbyte: None,
            target_conf: None,
            label: None,
        })
        .await
        .unwrap_err();
    assert!(e.to_string().contains("watch-only"));
}
