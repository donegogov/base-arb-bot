//! ws_v3.rs — Swap events za V3-stil pool-ovi (Uniswap V3, Aerodrome Slipstream, PancakeSwap V3).
//! Pancake ima DRUG Swap event (dva dopolnitelni uint128 polinja) => drug topic0 => posebna pretplata.

use std::{pin::Pin, sync::atomic::Ordering, sync::Arc};

use alloy::{
    primitives::Address,
    primitives::U256,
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

mod hydrex {
    alloy::sol! {
        // Hydrex CLAMM Swap: (sender, recipient indexed) + (amount0, amount1, sqrtPriceX96, liquidity, tick, fee)
        event Swap(
            address indexed sender,
            address indexed recipient,
            int256 amount0,
            int256 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick,
            uint24 fee
        );
    }
}

mod v2 {
    alloy::sol! {
        // Uniswap V2 / Sushi / Baseswap / Solidly
        event Swap(
            address indexed sender,
            uint256 amount0In,
            uint256 amount1In,
            uint256 amount0Out,
            uint256 amount1Out,
            address indexed to
        );
    }
}

mod mintburn {
    alloy::sol! {
        // Uniswap V3 Mint/Burn — isti se kaj Pancake V3 i Slipstream (V3-kompatibilni).
        event Mint(
            address indexed sender,
            address indexed owner,
            int24 tickLower,
            int24 tickUpper,
            uint128 amount,
            uint256 amount0,
            uint256 amount1
        );
        event Burn(
            address indexed owner,
            int24 tickLower,
            int24 tickUpper,
            uint128 amount,
            uint256 amount0,
            uint256 amount1
        );
        // Uniswap V2 Sync — rezervi (Aerodrome classic / Solidly / Sushi V2)
        event Sync(uint112 reserve0, uint112 reserve1);
    }
}

type LogStream = Pin<Box<dyn Stream<Item = (u8, Log)> + Send>>;


pub async fn run(ws: &WsProvider, ctx: Arc<Ctx>) -> Result<()> {
    let (uni_addrs, pancake_addrs, v2_addrs, hydrex_addrs) = {
        let g = ctx.pools.read().await;
        let mut u = Vec::new();
        let mut p = Vec::new();
        let mut v2 = Vec::new();
        let mut hx = Vec::new();
        for s in g.iter() {
            if s.adapter == Adapter::V2 {
                v2.push(s.pool_addr);
                continue;
            }
            if s.adapter == Adapter::V3Hybrid {
                // Hydrex/Quickswap imaat SVOJ Swap topic (ne Uniswap V3)
                hx.push(s.pool_addr);
                continue;
            }
            if s.adapter != Adapter::V3 {
                continue;
            }
            if s.kind.starts_with("pancake") {
                p.push(s.pool_addr);
            } else {
                u.push(s.pool_addr);
            }
        }
        (u, p, v2, hx)
    };

    let mut streams: Vec<LogStream> = Vec::new();
    // VNIMANIE: prazen address filter = SITE adresi, zatoa se pretplatuvame samo ako ima pool-ovi.

    if !pancake_addrs.is_empty() {
        // Pancake Swap + Mint + Burn vo EDEN filter (topic0 OR).
        // VAZNO: Mint/Burn mora da se klasificiraat (4/5), ne site kako Swap (1)!
        let f = Filter::new()
            .address(pancake_addrs.clone())
            .topic0(vec![
                pancake::Swap::SIGNATURE_HASH,
                mintburn::Mint::SIGNATURE_HASH,
                mintburn::Burn::SIGNATURE_HASH,
            ]);
        let sub = subscribe_swaps(ws, &f).await?;
        let stream = sub.into_stream().map(|l| {
            let t0 = l.topics().first().copied();
            let k = if t0 == Some(mintburn::Mint::SIGNATURE_HASH) {
                4u8
            } else if t0 == Some(mintburn::Burn::SIGNATURE_HASH) {
                5u8
            } else {
                1u8
            };
            (k, l)
        });
        streams.push(stream.boxed());
    }
    // VAZHNO: public/RPC node-ovi imaat WS request limit (15/sec) — nema smisla
    // 5 odvoeni podpiski. Zatoa: uni + hydrex vo EDEN filter so topic OR.
    // EDEN filter za uni + hydrex + v2 + Mint/Burn/Sync (topic0 OR) — 1 podpiska.
    let mut or_addrs: Vec<Address> = Vec::new();
    or_addrs.extend(uni_addrs.iter().copied());
    or_addrs.extend(hydrex_addrs.iter().copied());
    or_addrs.extend(v2_addrs.iter().copied());
    if !or_addrs.is_empty() {
        let f = Filter::new()
            .address(or_addrs.clone())
            .topic0(vec![
                uni::Swap::SIGNATURE_HASH,
                hydrex::Swap::SIGNATURE_HASH,
                // V2: Sync e dovolen (nosi rezervi direktno); V2 Swap ne ni treba (RPC refresh).
                mintburn::Mint::SIGNATURE_HASH,
                mintburn::Burn::SIGNATURE_HASH,
                mintburn::Sync::SIGNATURE_HASH,
            ]);
        match subscribe_swaps(ws, &f).await {
            Ok(sub) => {
                let stream = sub.into_stream().map(|l| {
                    let t0 = l.topics().first().copied();
                    let k = if t0 == Some(hydrex::Swap::SIGNATURE_HASH) {
                        3u8
                    } else if t0 == Some(v2::Swap::SIGNATURE_HASH) {
                        2u8
                    } else if t0 == Some(mintburn::Mint::SIGNATURE_HASH) {
                        4u8
                    } else if t0 == Some(mintburn::Burn::SIGNATURE_HASH) {
                        5u8
                    } else if t0 == Some(mintburn::Sync::SIGNATURE_HASH) {
                        6u8
                    } else {
                        0u8
                    };
                    (k, l)
                });
                streams.push(stream.boxed());
            }
            Err(e) => return Err(anyhow!("uni+hydrex+v2 WS subscribe: {e}")),
        }
    }
    tracing::info!(
        "V3 WS ({}): {} uni/slipstream + {} pancake + {} v2 pool-ovi",
        if pending_logs_enabled() { "pendingLogs/Flashblocks" } else { "logs" },
        uni_addrs.len(),
        pancake_addrs.len(),
        v2_addrs.len() + hydrex_addrs.len()
    );
    if streams.is_empty() {
        std::future::pending::<()>().await;
    }

    let mut all = stream::select_all(streams);
    while let Some((ev_kind, log)) = all.next().await {
        if let Err(e) = handle(&ctx, &log, ev_kind).await {
            tracing::warn!("V3 event error: {e}");
        }
    }
    Err(anyhow!("V3 WS stream ended"))
}

/// Prvo zapisi go noviot state (brz write lock), pa SKENIRAJ VO POZADINA.
/// Porano skenot beshe `await` vo glavniot stream loop: so ~250 eventi/s (Base)
/// toa go zaglavuvashe chitanjeto na slednite eventi i botot zaostanuvashe sekundi.
async fn handle(ctx: &Arc<Ctx>, log: &Log, ev_kind: u8) -> Result<()> {
    let Some(&idx) = ctx.addr_to_idx.get(&log.address()) else { return Ok(()) };

    let now = now_ms();
    ctx.last_event_ms.store(now, Ordering::Relaxed);

    if ev_kind <= 3 {
        // ── Swap event: broj gi za da se VIDI deka swap-ovi teчат (sekoi 100-ti) ──
        static SW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let c = SW.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if c % 100 == 1 {
            tracing::info!("SWAP event #{} pool={} kind={}", c, idx, ev_kind);
        }
    }

    if ev_kind == 4 || ev_kind == 5 {
        // ── Mint / Burn (V3-stil pool): LIKVIDNOSTA se smeni. Event-ot nema
        // vkupna likvidnost (samo delta po tick-range) → ne mozeme lokalno da
        // presmetame. scan_pool pravi prescan refresh (250ms global throttle)
        // na SITE pool-ovi vo rutite VKLUCI go i event-pool-ot (updated_at mu
        // e star → refresh go prepisuva). Istiot pat kako za swap, so throttle
        // → bez RPC oluja pri burst od mint/burn.
        static MB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let c = MB.fetch_add(1, Ordering::Relaxed) + 1;
        if c % 100 == 1 {
            tracing::info!("mint/burn event #{} pool={}", c, idx);
        }
        let ctx2 = ctx.clone();
        tokio::spawn(async move {
            scan_arb::scan_pool(&ctx2, idx).await;
        });
        return Ok(());
    }

    if ev_kind == 6 {
        // ── V2 Sync: event-ot GI NOSI rezervite (reserve0/reserve1) → lokalno.
        let d = mintburn::Sync::decode_log_data(&log.inner.data, true)?;
        {
            let mut g = ctx.pools.write().await;
            let p = &mut g[idx];
            p.reserve0 = U256::from(d.reserve0);
            p.reserve1 = U256::from(d.reserve1);
            p.updated_at = now;
        }
        let ctx2 = ctx.clone();
        tokio::spawn(async move {
            scan_arb::scan_pool(&ctx2, idx).await;
        });
        return Ok(());
    }

    if ev_kind == 2 {
        // ── V2 Swap: nemame direktno rezervi od event-ot → refresh preku RPC.
        // Nema sqrtPrice/tick; getReserves() mora da se chita on-chain.
        let g = ctx.pools.read().await;
        let is_v2 = g.get(idx).map(|p| p.adapter == Adapter::V2).unwrap_or(false);
        drop(g);
        if is_v2 {
            {
                let mut g = ctx.pools.write().await;
                g[idx].updated_at = now;
            }
            let ctx2 = ctx.clone();
            tokio::spawn(async move {
                crate::multicall::refresh_one_v2(&ctx2, idx).await;
                scan_arb::scan_pool(&ctx2, idx).await;
            });
        }
        return Ok(());
    }

    let (sqrt, liq, tick) = if ev_kind == 3 {
        let d = hydrex::Swap::decode_log_data(&log.inner.data, true)?;
        (U256::from(d.sqrtPriceX96), U256::from(d.liquidity), d.tick.as_i32())
    } else if ev_kind == 1 {
        let d = pancake::Swap::decode_log_data(&log.inner.data, true)?;
        (U256::from(d.sqrtPriceX96), U256::from(d.liquidity), d.tick.as_i32())
    } else {
        let d = uni::Swap::decode_log_data(&log.inner.data, true)?;
        (U256::from(d.sqrtPriceX96), U256::from(d.liquidity), d.tick.as_i32())
    };

    // HIBRID (Hydrex/Quickswap): event-ot nosi sqrtPrice, no pool-ot nema slot0();
    // za sigurnost gi osvezuvame rezervite preku RPC (retko, samo na tie pool-ovi).
    let is_hybrid = {
        let g = ctx.pools.read().await;
        g.get(idx).map(|p| p.adapter == Adapter::V3Hybrid).unwrap_or(false)
    };

    {
        let mut g = ctx.pools.write().await;
        let p = &mut g[idx];
        p.sqrt_price_x96 = sqrt;
        p.liquidity = liq;
        p.tick = tick;
        p.updated_at = now;
    }
    if is_hybrid {
        let ctx2 = ctx.clone();
        tokio::spawn(async move {
            crate::multicall::refresh_one_v2(&ctx2, idx).await;
        });
    }
    // Sken vo pozadina (ne go blokira stream-ot).
    let ctx2 = ctx.clone();
    tokio::spawn(async move {
        scan_arb::scan_pool(&ctx2, idx).await;
    });
    Ok(())
}