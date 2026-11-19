//! ws_v4.rs — Swap events od V4 PoolManager, filtrirani samo na tvoite poolId-a (topic1).

use std::sync::{atomic::Ordering, Arc};

use alloy::{
    primitives::{address, Address, B256, U256},
    rpc::types::{Filter, Log},
    sol,
    sol_types::SolEvent,
};
use anyhow::{anyhow, Result};
use futures_util::StreamExt;

use crate::{scan_arb, types::*};

pub const V4_POOL_MANAGER: Address = address!("498581fF718922c3F8e6A244956aF099B2652b2b");

sol! {
    event Swap(
        bytes32 indexed id,
        address indexed sender,
        int128 amount0,
        int128 amount1,
        uint160 sqrtPriceX96,
        uint128 liquidity,
        int24 tick,
        uint24 fee
    );
}

pub async fn run(ws: &WsProvider, ctx: Arc<Ctx>) -> Result<()> {
    let ids: Vec<B256> = ctx.id_to_idx.keys().copied().collect();
    if ids.is_empty() {
        tracing::info!("V4 WS: nema V4 pool-ovi");
        std::future::pending::<()>().await;
    }

    let filter = Filter::new()
        .address(V4_POOL_MANAGER)
        .event_signature(Swap::SIGNATURE_HASH)
        .topic1(ids.clone());
    let sub = subscribe_swaps(ws, &filter).await?;
    let mut stream = sub.into_stream();
    tracing::info!(
        "V4 WS aktiven ({}): {} poolId (PoolManager {})",
        if pending_logs_enabled() { "pendingLogs/Flashblocks" } else { "logs" },
        ids.len(),
        V4_POOL_MANAGER
    );

    while let Some(log) = stream.next().await {
        if let Err(e) = handle(&ctx, &log).await {
            tracing::warn!("V4 event error: {e}");
        }
    }
    Err(anyhow!("V4 WS stream ended"))
}

async fn handle(ctx: &Arc<Ctx>, log: &Log) -> Result<()> {
    let d = Swap::decode_log_data(&log.inner.data, true)?;
    let Some(&idx) = ctx.id_to_idx.get(&d.id) else { return Ok(()) };

    let now = now_ms();
    ctx.last_event_ms.store(now, Ordering::Relaxed);
    {
        let mut g = ctx.pools.write().await;
        let p = &mut g[idx];
        p.sqrt_price_x96 = U256::from(d.sqrtPriceX96);
        p.liquidity = U256::from(d.liquidity);
        p.tick = d.tick.as_i32();
        if p.dyn_fee {
            p.last_known_fee = Some(d.fee.to::<u32>()); // fee od event-ot = tekovniot lpFee
        }
        p.updated_at = now;
    }
    // Sken vo pozadina (ne go blokira stream-ot) — isto kako ws_v3.
    let ctx2 = ctx.clone();
    tokio::spawn(async move {
        scan_arb::scan_pool(&ctx2, idx).await;
    });
    Ok(())
}