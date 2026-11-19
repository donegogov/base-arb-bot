//! multicall.rs — osvezuvanje na state na site pool-ovi preku Multicall3 aggregate3.
//!  * RPC povicite se pravat BEZ lock; write lock se zema samo kratko za zapis.
//!  * slot0 / getSlot0 se dekodiraat rachno (prvite zborovi) -> raboti za Uni(7), Pancake(7), Slipstream(6).
//!  * Ako WS event e postar od momentot na snapshot-ot, multicall ne go prezapisuva.

use std::time::Duration;

use alloy::{
    primitives::{address, Address, Bytes, U256},
    providers::Provider,
    rpc::types::TransactionRequest,
    sol,
    sol_types::SolCall,
};
use anyhow::{anyhow, Result};
use futures_util::{stream, StreamExt};

use crate::types::*;

pub const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
pub const V4_STATE_VIEW: Address = address!("A3c0c9b65baD0b08107Aa264b0f3dB444b867A71");

sol! {
    struct Call3 {
        address target;
        bool allowFailure;
        bytes callData;
    }
    struct Res3 {
        bool success;
        bytes returnData;
    }
    function aggregate3(Call3[] calldata calls) external payable returns (Res3[] memory returnData);

    // Samo za enkodiranje na calldata (izlezot se dekodira rachno)
    function slot0() external view returns (uint160 sqrtPriceX96, int24 tick);
    function liquidity() external view returns (uint128);
    function getSlot0(bytes32 poolId) external view returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee);
    function getLiquidity(bytes32 poolId) external view returns (uint128);
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
}

fn p_is_v2(p: &PoolState) -> bool {
    p.adapter == Adapter::V2
}

/// V3Hybrid: izvedi sqrtPriceX96 od rezervite.
/// price (token1/token0, human) = (r1/10^d1)/(r0/10^d0)
/// sqrtPriceX96 = sqrt(price) * 2^96
fn derive_sqrt_price(r0: U256, r1: U256, d0: u8, d1: u8) -> Option<U256> {
    let f0 = u256_to_f64(r0);
    let f1 = u256_to_f64(r1);
    if !(f0 > 0.0) || !(f1 > 0.0) {
        return None;
    }
    let price = (f1 / 10f64.powi(d1 as i32)) / (f0 / 10f64.powi(d0 as i32));
    if !(price > 0.0) || !price.is_finite() {
        return None;
    }
    let sqrt_price = price.sqrt() * 2f64.powi(96);
    if !sqrt_price.is_finite() || sqrt_price <= 0.0 {
        return None;
    }
    Some(U256::from(sqrt_price as u128))
}

pub struct RefreshStats {
    pub total: usize,
    pub refreshed: usize,
    pub failed: usize,
}

#[derive(Clone)]
struct Job {
    idx: usize,
    v4: bool,
    /// V2 pool: namesto slot0+liquidity citame getReserves() (rezervite gi nosi istiot slot).
    v2: bool,
    target: Address,
    slot: Bytes,
    liq: Bytes,
}

struct Decoded {
    sqrt: U256,
    tick: i32,
    liq: U256,
    lp_fee: Option<u32>,       // samo V4
    protocol_fee: Option<u32>, // samo V4
    reserve0: U256,            // samo V2
    reserve1: U256,            // samo V2
}

fn env_usize(k: &str, d: usize) -> usize {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

fn word(b: &[u8], i: usize) -> Option<&[u8]> {
    b.get(i * 32..(i + 1) * 32)
}
fn u256_word(b: &[u8], i: usize) -> Option<U256> {
    Some(U256::from_be_slice(word(b, i)?))
}
/// int24/uint24 se ABI-enkodirani na 32 bajti (sign-extended) -> poslednite 4 bajti = i32
fn i32_word(b: &[u8], i: usize) -> Option<i32> {
    let w = word(b, i)?;
    Some(i32::from_be_bytes(w[28..32].try_into().ok()?))
}

fn decode(job: &Job, slot: &[u8], liq: &[u8]) -> Option<Decoded> {
    if job.v2 && !slot.is_empty() && slot.len() >= 128 && liq.len() >= 32 {
        // V3Hybrid: slot=getReserves (2 zborovi), liq=liquidity (1 zbor)
        let reserve0 = u256_word(slot, 0)?;
        let reserve1 = u256_word(slot, 1)?;
        let liquidity = u256_word(liq, 0)?;
        return Some(Decoded {
            sqrt: U256::ZERO, // ke se presmeta vo refresh_all od rezervite
            tick: 0,
            liq: liquidity,
            lp_fee: None,
            protocol_fee: None,
            reserve0,
            reserve1,
        });
    }
    if job.v2 {
        // V2: slot = getReserves() -> word0=reserve0, word1=reserve1
        let reserve0 = u256_word(slot, 0)?;
        let reserve1 = u256_word(slot, 1)?;
        return Some(Decoded {
            sqrt: U256::ZERO,
            tick: 0,
            liq: U256::ZERO,
            lp_fee: None,
            protocol_fee: None,
            reserve0,
            reserve1,
        });
    }
    let sqrt = u256_word(slot, 0)?;
    let tick = i32_word(slot, 1)?;
    let liq = u256_word(liq, 0)?;
    let lp_fee = if job.v4 { Some(i32_word(slot, 3)? as u32) } else { None };
    let protocol_fee = if job.v4 { Some(i32_word(slot, 2)? as u32) } else { None };
    Some(Decoded { sqrt, tick, liq, lp_fee, protocol_fee, reserve0: U256::ZERO, reserve1: U256::ZERO })
}

async fn fetch_chunk(provider: &HttpProvider, jobs: &[Job]) -> Result<Vec<(usize, Option<Decoded>)>> {
    let mut calls: Vec<Call3> = Vec::with_capacity(jobs.len() * 2);
    for j in jobs {
        calls.push(Call3 { target: j.target, allowFailure: true, callData: j.slot.clone() });
        calls.push(Call3 { target: j.target, allowFailure: true, callData: j.liq.clone() });
    }
    let data = aggregate3Call { calls }.abi_encode();
    let req = TransactionRequest::default().to(MULTICALL3).input(Bytes::from(data).into());

    let mut last_err = anyhow!("no attempt");
    for attempt in 0..2 {
        match tokio::time::timeout(Duration::from_secs(20), provider.call(&req)).await {
            Ok(Ok(out)) => {
                let dec = aggregate3Call::abi_decode_returns(&out, true)?;
                let res = dec.returnData;
                if res.len() != jobs.len() * 2 {
                    return Err(anyhow!("multicall: neocekuvan broj na rezultati {}", res.len()));
                }
                let mut v = Vec::with_capacity(jobs.len());
                for (k, j) in jobs.iter().enumerate() {
                    let (rs, rl) = (&res[k * 2], &res[k * 2 + 1]);
                    let d = if rs.success && rl.success { decode(j, &rs.returnData, &rl.returnData) } else { None };
                    v.push((j.idx, d));
                }
                return Ok(v);
            }
            Ok(Err(e)) => last_err = anyhow!("rpc: {e}"),
            Err(_) => last_err = anyhow!("rpc timeout"),
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
    Err(last_err)
}


/// Osvezhi SAMO eden V2 pool (getReserves). Se koristi po V2 Swap event
/// (V2 event-ot ne gi nosi rezervite, za razlika od V3/Slipstream).
pub async fn refresh_one_v2(ctx: &Ctx, idx: usize) {
    let (target, is_hybrid) = {
        let g = ctx.pools.read().await;
        match g.get(idx) {
            Some(p) if p.adapter == Adapter::V2 => (p.pool_addr, false),
            Some(p) if p.adapter == Adapter::V3Hybrid => (p.pool_addr, true),
            _ => return,
        }
    };
    let req = TransactionRequest::default()
        .to(target)
        .input(Bytes::from(getReservesCall {}.abi_encode()).into());
    // V2 pool-ot ima getReserves(); ne treba multicall (eden povik).
    let http_url = match std::env::var("HTTP_RPC") {
        Ok(u) => u,
        Err(_) => return,
    };
    let provider = match alloy::providers::ProviderBuilder::new()
        .on_http(match http_url.parse() {
            Ok(u) => u,
            Err(_) => return,
        }) {
        p => p,
    };
    match tokio::time::timeout(Duration::from_secs(8), provider.call(&req)).await {
        Ok(Ok(out)) => {
            if out.len() < 64 {
                return;
            }
            let r0 = U256::from_be_slice(&out[0..32]);
            let r1 = U256::from_be_slice(&out[32..64]);
            if r0 == U256::ZERO || r1 == U256::ZERO {
                return;
            }
            let mut g = ctx.pools.write().await;
            let (dec0, dec1) = match g.get(idx) {
                Some(p) => (p.dec0, p.dec1),
                None => return,
            };
            let _ = (dec0, dec1);
            if let Some(p) = g.get_mut(idx) {
                p.reserve0 = r0;
                p.reserve1 = r1;
                // VAZHNO: za V3Hybrid NE go prepishuvame sqrt_price_x96 od rezervite —
                // getReserves() e stale; vistinskata cena doaga od Swap event (sqrtPriceX96).
                if !is_hybrid {
                    p.updated_at = now_ms();
                }
                // za hybrid: samo osvezuvame rezervite, sqrt-ot go nosi WS event-ot
            }
        }
        Ok(Err(e)) => tracing::debug!("refresh_one_v2 {idx}: {e}"),
        Err(_) => tracing::debug!("refresh_one_v2 {idx}: timeout"),
    }
}


/// Napravi Job za eden pool (spored adapter tipot).
fn mk_job(p: &PoolState) -> Job {
    match p.adapter {
        Adapter::V3 => Job {
            idx: p.idx,
            v4: false,
            v2: false,
            target: p.pool_addr,
            slot: Bytes::from(slot0Call {}.abi_encode()),
            liq: Bytes::from(liquidityCall {}.abi_encode()),
        },
        Adapter::V4PoolManager => Job {
            idx: p.idx,
            v4: true,
            v2: false,
            target: V4_STATE_VIEW,
            slot: Bytes::from(getSlot0Call { poolId: p.pool_id }.abi_encode()),
            liq: Bytes::from(getLiquidityCall { poolId: p.pool_id }.abi_encode()),
        },
        Adapter::V2 => Job {
            idx: p.idx,
            v4: false,
            v2: true,
            target: p.pool_addr,
            slot: Bytes::from(getReservesCall {}.abi_encode()),
            liq: Bytes::from(getReservesCall {}.abi_encode()),
        },
        Adapter::V3Hybrid => Job {
            idx: p.idx,
            v4: false,
            v2: true,
            target: p.pool_addr,
            slot: Bytes::from(getReservesCall {}.abi_encode()),
            liq: Bytes::from(liquidityCall {}.abi_encode()),
        },
    }
}


/// Pre-scan refresh: osvezhi SAMO pool-ovite koi gi koristat rutite zafateni od
/// eden WS event. Bez ova skenirame so sostojba stara do REFRESH_MS (30s) i
/// dobivame lazhni arbitrazhi koi SIM gi otfrla ("no profit").
/// Vrakja broj na osvezeni pool-ovi (0 ako se preskochi poradi throttle).
pub async fn refresh_pools(provider: &HttpProvider, ctx: &Ctx, indices: &[usize]) -> usize {
    if indices.is_empty() {
        return 0;
    }
    let snapshot_ms = now_ms();
    let jobs: Vec<Job> = {
        let g = ctx.pools.read().await;
        indices.iter().filter_map(|&i| g.get(i).map(mk_job)).collect()
    };
    if jobs.is_empty() {
        return 0;
    }
    let chunk = env_usize("MC_CHUNK", 40).max(1);
    let owned: Vec<Vec<Job>> = jobs.chunks(chunk).map(|c| c.to_vec()).collect();
    // Paralelno, no bez golem concurrency (da ne go preplavime RPC-to)
    let results: Vec<Result<Vec<(usize, Option<Decoded>)>>> = stream::iter(owned)
        .map(|c| async move { fetch_chunk(provider, &c).await.map_err(|e| anyhow!("{e} ({} pools)", c.len())) })
        .buffer_unordered(4)
        .collect()
        .await;

    let mut g = ctx.pools.write().await;
    let mut n = 0usize;
    for r in results {
        let Ok(v) = r else { continue };
        for (idx, d) in v {
            let Some(d) = d else { continue };
            let Some(p) = g.get_mut(idx) else { continue };
            if p.adapter == Adapter::V2 {
                if d.reserve0 == U256::ZERO || d.reserve1 == U256::ZERO {
                    continue;
                }
                p.reserve0 = d.reserve0;
                p.reserve1 = d.reserve1;
                p.updated_at = now_ms();
                n += 1;
                continue;
            }
            if p.adapter == Adapter::V3Hybrid {
                // Hybrid: sqrtPrice doaga od WS event; ovde samo rezervite/L
                if d.reserve0 == U256::ZERO || d.reserve1 == U256::ZERO {
                    continue;
                }
                p.reserve0 = d.reserve0;
                p.reserve1 = d.reserve1;
                if d.liq != U256::ZERO {
                    p.liquidity = d.liq;
                }
                n += 1;
                continue;
            }
            if d.sqrt == U256::ZERO {
                continue;
            }
            // Ne prezapisuvaj ako WS event-ot e postar (svezih podatok)
            if p.updated_at > snapshot_ms {
                n += 1;
                continue;
            }
            p.sqrt_price_x96 = d.sqrt;
            p.tick = d.tick;
            p.liquidity = d.liq;
            if p.dyn_fee {
                if let Some(f) = d.lp_fee {
                    p.last_known_fee = Some(f);
                }
            }
            if d.protocol_fee.is_some() {
                p.protocol_fee = d.protocol_fee;
            }
            p.updated_at = now_ms();
            n += 1;
        }
    }
    n
}

pub async fn refresh_all(provider: &HttpProvider, ctx: &Ctx) -> Result<RefreshStats> {
    let snapshot_ms = now_ms();

    // 1) job lista (kratok read lock)
    let jobs: Vec<Job> = {
        let g = ctx.pools.read().await;
        g.iter().map(mk_job).collect()
    };
    let total = jobs.len();

    // 2) RPC bez lock, paralelno
    let chunk = env_usize("MC_CHUNK", 40).max(1);
    let conc = env_usize("MC_CONCURRENCY", 6).max(1);
    let owned: Vec<Vec<Job>> = jobs.chunks(chunk).map(|c| c.to_vec()).collect();
    let results: Vec<Result<Vec<(usize, Option<Decoded>)>>> = stream::iter(owned)
        .map(|c| async move { fetch_chunk(provider, &c).await.map_err(|e| anyhow!("{e} ({} pools)", c.len())) })
        .buffer_unordered(conc)
        .collect()
        .await;

    // 3) zapis (kratok write lock)
    let mut refreshed = 0usize;
    let mut failed = 0usize;
    let mut g = ctx.pools.write().await;
    for r in results {
        match r {
            Err(e) => {
                tracing::warn!("multicall chunk failed: {e}");
                failed += chunk; // gruba procenka
            }
            Ok(v) => {
                for (idx, d) in v {
                    let Some(d) = d else {
                        failed += 1;
                        continue;
                    };
                    if p_is_v2(&g[idx]) || g[idx].adapter == Adapter::V3Hybrid {
                        if d.reserve0 == U256::ZERO || d.reserve1 == U256::ZERO {
                            failed += 1;
                            continue;
                        }
                    } else if d.sqrt == U256::ZERO {
                        failed += 1; // neinicjaliziran pool
                        continue;
                    }
                    let p = &mut g[idx];
                    if p.updated_at > snapshot_ms {
                        refreshed += 1; // WS event e postar — ostavi go
                        continue;
                    }
                    if p.adapter == Adapter::V2 {
                        p.reserve0 = d.reserve0;
                        p.reserve1 = d.reserve1;
                        p.updated_at = now_ms();
                        refreshed += 1;
                        continue;
                    }
                    if p.adapter == Adapter::V3Hybrid {
                        // getReserves() na Hydrex/Quickswap e STALE -> NE go koristime za cena.
                        // Cena/sqrt doagaat od Swap event (WS). Zatoa NE pipame sqrt_price_x96.
                        p.reserve0 = d.reserve0;
                        p.reserve1 = d.reserve1;
                        // liquidity()-to e verzodostojno (go dava getLiquidity) — go zemame
                        if d.liq != U256::ZERO {
                            p.liquidity = d.liq;
                        }
                        refreshed += 1; // ne menuva updated_at (WS event-ot e izvor na vistina)
                        continue;
                    }
                    p.sqrt_price_x96 = d.sqrt;
                    p.tick = d.tick;
                    p.liquidity = d.liq;
                    if p.dyn_fee {
                        if let Some(f) = d.lp_fee {
                            p.last_known_fee = Some(f);
                        }
                    }
                    if d.protocol_fee.is_some() {
                        p.protocol_fee = d.protocol_fee;
                    }
                    p.updated_at = now_ms();
                    refreshed += 1;
                }
            }
        }
    }
    let failed = failed.min(total);
    Ok(RefreshStats { total, refreshed, failed })
}