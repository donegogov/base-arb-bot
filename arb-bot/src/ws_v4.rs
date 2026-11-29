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

sol! {
    // PoolManager ModifyLiquidity — LIKVIDNOSTA se smeni za nekoj pool (id=topic1).
    event ModifyLiquidity(
        bytes32 indexed id,
        address indexed sender,
        int24 tickLower,
        int24 tickUpper,
        int128 liquidityDelta,
        uint256 amount0,
        uint256 amount1
    );
}

pub async fn run(ws: &WsProvider, ctx: Arc<Ctx>) -> Result<()> {
    let ids: Vec<B256> = ctx.id_to_idx.keys().copied().collect();
    if ids.is_empty() {
        tracing::info!("V4 WS: nema V4 pool-ovi");
        std::future::pending::<()>().await;
    }

    // 1) Swap stream (postoecki)
    let filter = Filter::new()
        .address(V4_POOL_MANAGER)
        .event_signature(Swap::SIGNATURE_HASH)
        .topic1(ids.clone());
    let sub = subscribe_swaps(ws, &filter).await?;
    let swap_stream = sub.into_stream().map(|l| (0u8, l));

    // 2) ModifyLiquidity stream — liquidity promeni (Mint/Burn ekvivalent za V4)
    let filter2 = Filter::new()
        .address(V4_POOL_MANAGER)
        .event_signature(ModifyLiquidity::SIGNATURE_HASH)
        .topic1(ids.clone());
    let sub2 = subscribe_swaps(ws, &filter2).await?;
    let ml_stream = sub2.into_stream().map(|l| (1u8, l));

    let mut all = futures_util::stream::select_all(vec![swap_stream.boxed(), ml_stream.boxed()]);
    tracing::info!(
        "V4 WS aktiven ({}): {} poolId (PoolManager {})",
        if pending_logs_enabled() { "pendingLogs/Flashblocks" } else { "logs" },
        ids.len(),
        V4_POOL_MANAGER
    );

    while let Some((kind, log)) = all.next().await {
        if let Err(e) = handle(&ctx, &log, kind).await {
            tracing::warn!("V4 event error: {e}");
        }
    }
    Err(anyhow!("V4 WS stream ended"))
}

async fn handle(ctx: &Arc<Ctx>, log: &Log, kind: u8) -> Result<()> {
    let now = now_ms();
    if kind == 1 {
        // ModifyLiquidity: likvidnosta se smeni → ne mozeme lokalno (samo delta).
        // scan_pool pravi prescan refresh (250ms global throttle) na site pool-ovi
        // vo rutite, vkluci go i event-pool-ot → bez RPC oluja.
        let d = ModifyLiquidity::decode_log_data(&log.inner.data, true)?;
        let Some(&idx) = ctx.id_to_idx.get(&d.id) else { return Ok(()) };
        ctx.last_event_ms.store(now, Ordering::Relaxed);
        static ML: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let c = ML.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if c % 100 == 1 {
            tracing::info!("v4 ModifyLiquidity event #{} pool={}", c, idx);
        }
        let ctx2 = ctx.clone();
        tokio::spawn(async move {
            scan_arb::scan_pool(&ctx2, idx).await;
        });
        return Ok(());
    }

    let d = Swap::decode_log_data(&log.inner.data, true)?;
    let Some(&idx) = ctx.id_to_idx.get(&d.id) else { return Ok(()) };
    ctx.last_event_ms.store(now, Ordering::Relaxed);
    static SW4: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let c = SW4.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if c % 100 == 1 {
        tracing::info!("V4 SWAP event #{} pool={}", c, idx);
    }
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