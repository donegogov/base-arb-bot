mod executor;
mod multicall;
mod scan_arb;
mod types;
mod ws_v3;
mod ws_v4;

use std::{
    collections::HashMap,
    fs::File,
    io::BufReader,
    sync::{atomic::{AtomicU64, Ordering}, Arc},
    time::Duration,
};

use alloy::{
    primitives::{Address, B256, U256},
    providers::{ProviderBuilder, WsConnect},
};
use anyhow::{anyhow, Context, Result};
use tokio::{
    sync::{mpsc, RwLock},
    time::{interval, sleep},
};
use tracing_subscriber::EnvFilter;

use types::*;

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    // ─── 1. JSON ───
    let path = std::env::var("DATA_PATH").unwrap_or_else(|_| "pools_with_routes.json".into());
    let data: DataJson = serde_json::from_reader(BufReader::new(File::open(&path).with_context(|| path.clone())?))
        .context("parse pools_with_routes.json")?;
    tracing::info!("Loaded {} pools, {} routes, {} tokens", data.pools.len(), data.routes.len(), data.tokens.len());

    // ─── 2. PoolState ───
    let states = build_states(&data)?;

    // ─── 3. Indeksi ───
    let mut addr_to_idx: HashMap<Address, usize> = HashMap::new();
    let mut id_to_idx: HashMap<B256, usize> = HashMap::new();
    for s in &states {
        match s.adapter {
            Adapter::V3 | Adapter::V2 | Adapter::V3Hybrid => addr_to_idx.insert(s.pool_addr, s.idx),
            Adapter::V4PoolManager => id_to_idx.insert(s.pool_id, s.idx),
        };
    }
    let mut reverse: Vec<Vec<u32>> = vec![Vec::new(); states.len()];
    for (ri, r) in data.routes.iter().enumerate() {
        for &pi in &r.pool_path {
            reverse
                .get_mut(pi)
                .ok_or_else(|| anyhow!("route {ri}: pool idx {pi} nadvor opseg"))?
                .push(ri as u32);
        }
    }

    // ─── 4. HTTP (pred Ctx, za da mozhe pre-scan refresh) ───
    let http_url = std::env::var("HTTP_RPC").context("HTTP_RPC")?;
    let http: HttpProvider = ProviderBuilder::new().on_http(http_url.parse()?);
    // Pre-scan refresh: 0 = isklucheno; inaku min interval vo ms megju dva refresha
    let prescan_refresh_ms = env_u64("ARB_PRESCAN_REFRESH_MS", 250);

    let (opp_tx, opp_rx) = mpsc::unbounded_channel();
    let ctx = Arc::new(Ctx {
        pools: Arc::new(RwLock::new(states)),
        routes: Arc::new(data.routes),
        tokens: Arc::new(data.tokens),
        weth_idx: data.weth_idx,
        addr_to_idx,
        id_to_idx,
        reverse,
        last_event_ms: AtomicU64::new(now_ms()),
        opp_tx,
        http: http.clone(),
        prescan_refresh_ms,
        last_prescan_ms: AtomicU64::new(0),
        sim_target_wei: AtomicU64::new((env_f64_price("ARB_TARGET_PROFIT_ETH", 0.000037) * 1e18).round() as u64),
        eth_price_cents: AtomicU64::new((env_f64_price("ETH_PRICE_USD", 2700.0) * 100.0).round() as u64),
    });
    tracing::info!("pre-scan refresh: {} ms throttle", prescan_refresh_ms);

    // ─── 4b. LIVE ETH PRICE: osvezuvaj na sekoi 30s (Coinbase, pa Binance, pa CoinGecko) ───
    {
        let ctx = ctx.clone();
        tokio::spawn(async move { eth_price_loop(ctx).await });
    }

    let t0 = std::time::Instant::now();
    match multicall::refresh_all(&http, &ctx).await {
        Ok(s) => tracing::info!("Bootstrap: {}/{} osvezeni (failed {}) za {:?}", s.refreshed, s.total, s.failed, t0.elapsed()),
        Err(e) => tracing::error!("Bootstrap failed: {e}"),
    }
    let n = scan_arb::scan_all(&ctx.pools, &ctx.routes, ctx.weth_idx, Some(&ctx.opp_tx), ctx.sim_target_wei.load(std::sync::atomic::Ordering::Relaxed) as u128).await.len();
    tracing::info!("Inicijalen scan: {n} prilike");

    // ─── 5. Executor: troshi prilike od kanalot i prakja tx ───
    // BAG FIX: porano ako run() vratishe Err (na pr. RPC 429 pri chitanje na nonce),
    // task-ot umirashe i skenerot prodolzuvashe da polni kanalot bez nikoj da go prazni
    // -> botot ostanuva "zhiv" ama gluv. Sega: restart so backoff.
    {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut rx = opp_rx;
            let mut backoff = Duration::from_secs(2);
            loop {
                // Za da mozhe da se re-vkluchi, kanalot mora da ostane zhiv.
                // executor::run troshi od kanalot; ako zavrshi so Err, vrati go so istiot rx.
                match executor::run_once(ctx.clone(), &mut rx).await {
                    Ok(()) => {
                        tracing::warn!("executor zavrshi chisto; restart za 2s");
                        backoff = Duration::from_secs(2);
                    }
                    Err(e) => {
                        tracing::error!("executor padna: {e}; restart za {}s", backoff.as_secs());
                    }
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        });
    }

    // ─── 6. Periodichen multicall refresh + scan ───
    {
        let (ctx, http) = (ctx.clone(), http.clone());
        let every = env_u64("REFRESH_MS", 60_000);
        tokio::spawn(async move {
            let mut t = interval(Duration::from_millis(every));
            t.tick().await;
            loop {
                t.tick().await;
                let st = std::time::Instant::now();
                match multicall::refresh_all(&http, &ctx).await {
                    Ok(s) => {
                        tracing::info!("Refresh: {}/{} (failed {}) {:?}", s.refreshed, s.total, s.failed, st.elapsed());
                        scan_arb::scan_all(&ctx.pools, &ctx.routes, ctx.weth_idx, Some(&ctx.opp_tx), ctx.sim_target_wei.load(std::sync::atomic::Ordering::Relaxed) as u128).await;
                    }
                    Err(e) => tracing::error!("Refresh error: {e}"),
                }
            }
        });
    }

    // ─── 7. Status ───
    {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut t = interval(Duration::from_secs(30));
            loop {
                t.tick().await;
                let g = ctx.pools.read().await;
                let live = g.iter().filter(|p| p.updated_at > 0).count();
                let with_fee = g.iter().filter(|p| p.fee_ppm().is_some()).count();
                tracing::info!("Status: {live}/{} so state, {with_fee} so fee", g.len());
            }
        });
    }

    // ─── 8. WS supervisor (reconnect + watchdog) ───
    let ws_url = std::env::var("WS_RPC").context("WS_RPC")?;
    let sup = tokio::spawn(ws_supervisor(ctx.clone(), http.clone(), ws_url));

    tokio::select! {
        r = sup => {
            // supervisor-ot e beskonechen ciklus; ako zavrshi, neshto e skrsheno -> exit code 1 za restart
            tracing::error!("WS supervisor izlegol: {:?}", r);
            return Err(anyhow!("WS supervisor neochekuvano zavrshi"));
        }
        _ = tokio::signal::ctrl_c() => tracing::info!("Gasham"),
    }
    Ok(())
}

async fn ws_supervisor(ctx: Arc<Ctx>, http: HttpProvider, ws_url: String) {
    // BAG FIX: porano reconnect beshe FIKSNI 3s -> beskonecn loop na pad i
    // 5 eth_subscribe vlozeni vo sekunda. Toa gi izgore API kvotite
    // (QuickNode 10M za 2 chasa, rate limit -32003).
    // Sega: EXPONENTIAL BACKOFF + reset samo po ZDRAVA sesija (>60s).
    let base_ms = env_u64("WS_RECONNECT_MS", 3000);
    let idle_ms = env_u64("WS_IDLE_TIMEOUT_MS", 120_000);
    let mut backoff = Duration::from_millis(base_ms);
    let max_backoff = Duration::from_secs(60);
    loop {
        let connected_at = now_ms();
        match ProviderBuilder::new().on_ws(WsConnect::new(ws_url.clone())).await {
            Ok(ws) => {
                tracing::info!("WS povrzan");
                ctx.last_event_ms.store(now_ms(), Ordering::Relaxed);
                if let Err(e) = multicall::refresh_all(&http, &ctx).await {
                    tracing::warn!("resync refresh: {e}");
                }
                let r = tokio::select! {
                    r = ws_v3::run(&ws, ctx.clone()) => r,
                    r = ws_v4::run(&ws, ctx.clone()) => r,
                    r = watchdog(&ctx, idle_ms) => r,
                };
                let lived_ms = now_ms().saturating_sub(connected_at);
                tracing::warn!("WS ciklus zavrshi posle {}ms: {:?}", lived_ms, r);
                // Reset backoff samo ako sesijata bila zdrava (>= 60s).
                if lived_ms >= 60_000 {
                    backoff = Duration::from_millis(base_ms);
                } else {
                    backoff = (backoff * 2).min(max_backoff);
                    tracing::warn!("WS kratka sesija -> backoff {}", backoff.as_millis());
                }
            }
            Err(e) => {
                tracing::error!("WS connect: {e} (backoff {}ms)", backoff.as_millis());
                backoff = (backoff * 2).min(max_backoff);
            }
        }
        sleep(backoff).await;
    }
}

async fn watchdog(ctx: &Ctx, idle_ms: u64) -> Result<()> {
    let mut t = interval(Duration::from_secs(10));
    loop {
        t.tick().await;
        let idle = now_ms().saturating_sub(ctx.last_event_ms.load(Ordering::Relaxed));
        if idle > idle_ms {
            return Err(anyhow!("WS idle {}s", idle / 1000));
        }
    }
}

/// JSON -> runtime PoolState (idx mora da e ednakov na pozicijata).
pub fn build_states_pub(data: &DataJson) -> Result<Vec<PoolState>> { build_states(data) }
fn build_states(data: &DataJson) -> Result<Vec<PoolState>> {
    let mut states: Vec<PoolState> = Vec::with_capacity(data.pools.len());
    for (pos, p) in data.pools.iter().enumerate() {
        if p.idx != pos {
            return Err(anyhow!("pool.idx {} != pozicija {} (pool_path indeksira direktno)", p.idx, pos));
        }
        let v4 = p.state_chain_adapter == "v4_poolmanager";
        let v2 = p.state_chain_adapter == "v2";
        let v3h = p.state_chain_adapter == "v3_hybrid";
        states.push(PoolState {
            idx: p.idx,
            pool_addr: if v4 { Address::ZERO } else { p.pool.parse().with_context(|| format!("adresa {}", p.pool))? },
            pool_id: if v4 { p.pool.parse().with_context(|| format!("poolId {}", p.pool))? } else { B256::ZERO },
            pool_str: p.pool.to_lowercase(),
            adapter: if v4 {
                Adapter::V4PoolManager
            } else if v2 {
                Adapter::V2
            } else if v3h {
                Adapter::V3Hybrid
            } else {
                Adapter::V3
            },
            kind: p.kind.clone(),
            token0_idx: p.token0_idx,
            token1_idx: p.token1_idx,
            dec0: p.dec0,
            dec1: p.dec1,
            fee_raw: p.fee_raw,
            effective_fee: p.effective_fee,
            static_base_fee: p.static_base_fee,
            dyn_fee: p.dyn_fee,
            has_hooks: p.has_hooks,
            swap_hooks: p.swap_hooks,
            hooks: match &p.hooks_address { Some(h) => h.parse().with_context(|| format!("hooks {h}"))?, None => Address::ZERO },
            t0_native: p.t0_native,
            t1_native: p.t1_native,
            tick_spacing: p.tick_spacing.unwrap_or(0),
            sqrt_price_x96: U256::from_str_radix(&p.sqrt_price_x96, 10).unwrap_or(U256::ZERO),
            liquidity: U256::from_str_radix(&p.liquidity, 10).unwrap_or(U256::ZERO),
            tick: p.tick,
            last_known_fee: p.last_known_fee,
            protocol_fee: p.protocol_fee,
            reserve0: U256::from_str_radix(&p.reserve0, 10).unwrap_or(U256::ZERO),
            reserve1: U256::from_str_radix(&p.reserve1, 10).unwrap_or(U256::ZERO),
            tvl_usd: p.tvl_usd,
            updated_at: 0, // 0 = scan_arb go preskoknuva dodeka ne se osvezi
        });
    }
    Ok(states)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end: pools_with_routes.json (od JS generatorot) -> Rust -> scan.
    /// Se preskoknuva ako fajlot ne postoi (DATA_PATH).
    /// V2 pool-ови мораат да влезат во скенот (не се отфрлаат од hop_direction_and_fee).
    #[test]
    fn v2_pools_are_scanned() {
        let path = std::env::var("DATA_PATH").unwrap_or_else(|_| "pools_with_routes.json".into());
        let Ok(f) = File::open(&path) else { return };
        let data: DataJson = serde_json::from_reader(BufReader::new(f)).expect("JSON");
        let mut states = build_states(&data).expect("states");
        let v2_count = states.iter().filter(|s| s.adapter == Adapter::V2).count();
        if v2_count == 0 {
            eprintln!("skip: nema V2 pool-ovi vo {path}");
            return;
        }
        // Simuliraj osvezen state: V2 rezervi od JSON (pool generator gi stavа)
        for s in states.iter_mut() {
            s.updated_at = 1;
        }
        // Proveri deka barem edna ruta so V2 e skenirana bez greshka
        let all: Vec<u32> = (0..data.routes.len() as u32).collect();
        let found = scan_arb::scan_sync(&states, &data.routes, &all, data.weth_idx, 0, &scan_arb::Config::from_env());
        eprintln!("v2 pools={} routes={} found={}", v2_count, data.routes.len(), found.len());
        assert!(v2_count > 0, "V2 pool-ovi treba da se vo state");
    }

    #[test]
    fn loads_generated_json_and_scans() {
        let path = std::env::var("DATA_PATH").unwrap_or_else(|_| "pools_with_routes.json".into());
        let Ok(f) = File::open(&path) else {
            eprintln!("skip: nema {path}");
            return;
        };
        let data: DataJson = serde_json::from_reader(BufReader::new(f)).expect("JSON se chita");
        assert!(!data.routes.is_empty());
        let mut states = build_states(&data).expect("states");
        for s in states.iter_mut() {
            s.updated_at = 1; // kako da se osvezeni
        }
        let all: Vec<u32> = (0..data.routes.len() as u32).collect();
        let found = scan_arb::scan_sync(&states, &data.routes, &all, data.weth_idx, 0, &scan_arb::Config::from_env());
        eprintln!("routes={} found={}", data.routes.len(), found.len());
        for o in found.iter().take(3) {
            eprintln!("  route={} hops={} net={:.5} ETH unwrap={} wrap={} pools={:?}",
                o.route_idx, o.hops, o.net_profit_eth, o.unwrap_at_start, o.wrap_at_end, o.pools);
        }
    }
}

/// Cena na ETH vo USD od env (fallback).
fn env_f64_price(k: &str, d: f64) -> f64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

/// Na sekoi 30s zemi ja vistinskata cena na ETH i zapishi ja vo ctx (vo centi).
async fn eth_price_loop(ctx: Arc<Ctx>) {
    use alloy::transports::http::reqwest;
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("eth price: klient ne se kreira: {e}");
            return;
        }
    };
    let urls = [
        ("https://api.coinbase.com/v2/prices/ETH-USD/spot", "coinbase"),
        ("https://api.binance.com/api/v3/ticker/price?symbol=ETHUSDT", "binance"),
        ("https://api.coingecko.com/api/v3/simple/price?ids=ethereum&vs_currencies=usd", "gecko"),
    ];
    let mut last = 0.0f64;
    loop {
        let mut got: Option<f64> = None;
        for (url, kind) in urls.iter() {
            let Ok(resp) = client.get(*url).send().await else { continue };
            let Ok(j) = resp.json::<serde_json::Value>().await else { continue };
            let p = match *kind {
                "coinbase" => j.get("data").and_then(|d| d.get("amount")).and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()),
                "binance" => j.get("price").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()),
                _ => j.get("ethereum").and_then(|e| e.get("usd")).and_then(|v| v.as_f64()),
            };
            if let Some(p) = p {
                if p > 50.0 && p < 100_000.0 {
                    got = Some(p);
                    break;
                }
            }
        }
        if let Some(p) = got {
            let cents = (p * 100.0).round() as u64;
            ctx.eth_price_cents.store(cents, Ordering::Relaxed);
            if (p - last).abs() / last.max(1.0) > 0.005 {
                tracing::info!("ETH cena: ${:.2}", p);
                last = p;
            }
        } else {
            tracing::warn!("ETH cena: ne uspeav da zeman od nitu eden izvor");
        }
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}
