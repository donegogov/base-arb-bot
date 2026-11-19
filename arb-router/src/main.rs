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
            Adapter::V3 => addr_to_idx.insert(s.pool_addr, s.idx),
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
    });

    // ─── 4. HTTP + bootstrap ───
    let http_url = std::env::var("HTTP_RPC").context("HTTP_RPC")?;
    let http: HttpProvider = ProviderBuilder::new().on_http(http_url.parse()?);

    let t0 = std::time::Instant::now();
    match multicall::refresh_all(&http, &ctx).await {
        Ok(s) => tracing::info!("Bootstrap: {}/{} osvezeni (failed {}) za {:?}", s.refreshed, s.total, s.failed, t0.elapsed()),
        Err(e) => tracing::error!("Bootstrap failed: {e}"),
    }
    let found = scan_arb::scan_all(&ctx.pools, &ctx.routes, ctx.weth_idx).await;
    tracing::info!("Inicijalen scan: {} prilike", found.len());
    for opp in found.into_iter().take(3) {
        let _ = ctx.opp_tx.send(opp);
    }

    // ─── 5. Executor: troshi prilike od kanalot i prakja tx ───
    {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if let Err(e) = executor::run(ctx, opp_rx).await {
                tracing::error!("executor zavrshi: {e}");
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
                        tracing::info!(
                            "Refresh: {}/{} (failed {}) {:?}",
                            s.refreshed,
                            s.total,
                            s.failed,
                            st.elapsed()
                        );
                        let found = scan_arb::scan_all(&ctx.pools, &ctx.routes, ctx.weth_idx).await;
                        for opp in found.into_iter().take(3) {
                            let _ = ctx.opp_tx.send(opp);
                        }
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
        r = sup => tracing::error!("WS supervisor izlegol: {:?}", r),
        _ = tokio::signal::ctrl_c() => tracing::info!("Gasham"),
    }
    Ok(())
}

async fn ws_supervisor(ctx: Arc<Ctx>, http: HttpProvider, ws_url: String) {
    let reconnect = Duration::from_millis(env_u64("WS_RECONNECT_MS", 3000));
    let idle_ms = env_u64("WS_IDLE_TIMEOUT_MS", 120_000);
    loop {
        match ProviderBuilder::new().on_ws(WsConnect::new(ws_url.clone())).await {
            Ok(ws) => {
                tracing::info!("WS povrzan");
                ctx.last_event_ms.store(now_ms(), Ordering::Relaxed);
                // nadopolni propusteni events za vreme na prekinot
                if let Err(e) = multicall::refresh_all(&http, &ctx).await {
                    tracing::warn!("resync refresh: {e}");
                }
                let r = tokio::select! {
                    r = ws_v3::run(&ws, ctx.clone()) => r,
                    r = ws_v4::run(&ws, ctx.clone()) => r,
                    r = watchdog(&ctx, idle_ms) => r,
                };
                tracing::warn!("WS ciklus zavrshi: {:?}", r);
            }
            Err(e) => tracing::error!("WS connect: {e}"),
        }
        sleep(reconnect).await;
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
fn build_states(data: &DataJson) -> Result<Vec<PoolState>> {
    let mut states: Vec<PoolState> = Vec::with_capacity(data.pools.len());
    for (pos, p) in data.pools.iter().enumerate() {
        if p.idx != pos {
            return Err(anyhow!("pool.idx {} != pozicija {} (pool_path indeksira direktno)", p.idx, pos));
        }
        let v4 = p.state_chain_adapter == "v4_poolmanager";
        states.push(PoolState {
            idx: p.idx,
            pool_addr: if v4 { Address::ZERO } else { p.pool.parse().with_context(|| format!("adresa {}", p.pool))? },
            pool_id: if v4 { p.pool.parse().with_context(|| format!("poolId {}", p.pool))? } else { B256::ZERO },
            pool_str: p.pool.to_lowercase(),
            adapter: if v4 { Adapter::V4PoolManager } else { Adapter::V3 },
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