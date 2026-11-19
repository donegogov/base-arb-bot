//! ws_v3.rs — Swap events za V3-stil pool-ovi (Uniswap V3, Aerodrome Slipstream, PancakeSwap V3).
//! Pancake ima DRUG Swap event (dva dopolnitelni uint128 polinja) => drug topic0 => posebna pretplata.

use std::{pin::Pin, sync::atomic::Ordering, sync::Arc};

use alloy::{
    primitives::U256,
    providers::Provider,
    rpc::types::{Filter, Log},
    sol_types::SolEvent,
};
use anyhow::{anyhow, Result};
use futures_util::{stream, Stream, StreamExt};

use crate::{scan_arb, types::*};

mod uni {
    alloy::sol! {
        event Swap(
            address indexed sender,
            address indexed recipient,
            int256 amount0,
            int256 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick
        );
    }
}

mod pancake {
    alloy::sol! {
        event Swap(
            address indexed sender,
            address indexed recipient,
            int256 amount0,
            int256 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick,
            uint128 protocolFeesToken0,
            uint128 protocolFeesToken1
        );
    }
}

type LogStream = Pin<Box<dyn Stream<Item = (bool, Log)> + Send>>;

pub async fn run(ws: &WsProvider, ctx: Arc<Ctx>) -> Result<()> {
    let (uni_addrs, pancake_addrs) = {
        let g = ctx.pools.read().await;
        let mut u = Vec::new();
        let mut p = Vec::new();
        for s in g.iter().filter(|s| s.adapter == Adapter::V3) {
            if s.kind == "pancake_v3" {
                p.push(s.pool_addr);
            } else {
                u.push(s.pool_addr);
            }
        }
        (u, p)
    };

    let mut streams: Vec<LogStream> = Vec::new();
    // VNIMANIE: prazen address filter = SITE adresi, zatoa se pretplatuvame samo ako ima pool-ovi.
    if !uni_addrs.is_empty() {
        let f = Filter::new().address(uni_addrs.clone()).event_signature(uni::Swap::SIGNATURE_HASH);
        let sub = ws.subscribe_logs(&f).await?;
        streams.push(sub.into_stream().map(|l| (false, l)).boxed());
    }
    if !pancake_addrs.is_empty() {
        let f = Filter::new().address(pancake_addrs.clone()).event_signature(pancake::Swap::SIGNATURE_HASH);
        let sub = ws.subscribe_logs(&f).await?;
        streams.push(sub.into_stream().map(|l| (true, l)).boxed());
    }
    tracing::info!("V3 WS: {} uni/slipstream + {} pancake pool-ovi", uni_addrs.len(), pancake_addrs.len());
    if streams.is_empty() {
        std::future::pending::<()>().await;
    }

    let mut all = stream::select_all(streams);
    while let Some((is_pancake, log)) = all.next().await {
        if let Err(e) = handle(&ctx, &log, is_pancake).await {
            tracing::warn!("V3 event error: {e}");
        }
    }
    Err(anyhow!("V3 WS stream ended"))
}

async fn handle(ctx: &Arc<Ctx>, log: &Log, is_pancake: bool) -> Result<()> {
    let Some(&idx) = ctx.addr_to_idx.get(&log.address()) else { return Ok(()) };

    let (sqrt, liq, tick) = if is_pancake {
        let d = pancake::Swap::decode_log_data(&log.inner.data, true)?;
        (U256::from(d.sqrtPriceX96), U256::from(d.liquidity), d.tick.as_i32())
    } else {
        let d = uni::Swap::decode_log_data(&log.inner.data, true)?;
        (U256::from(d.sqrtPriceX96), U256::from(d.liquidity), d.tick.as_i32())
    };

    let now = now_ms();
    ctx.last_event_ms.store(now, Ordering::Relaxed);
    {
        let mut g = ctx.pools.write().await;
        let p = &mut g[idx];
        p.sqrt_price_x96 = sqrt;
        p.liquidity = liq;
        p.tick = tick;
        p.updated_at = now;
    }
    scan_arb::scan_pool(ctx, idx).await;
    Ok(())
}