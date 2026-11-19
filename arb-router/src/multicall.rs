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
    let sqrt = u256_word(slot, 0)?;
    let tick = i32_word(slot, 1)?;
    let liq = u256_word(liq, 0)?;
    let lp_fee = if job.v4 { Some(i32_word(slot, 3)? as u32) } else { None };
    let protocol_fee = if job.v4 { Some(i32_word(slot, 2)? as u32) } else { None };
    Some(Decoded { sqrt, tick, liq, lp_fee, protocol_fee })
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

pub async fn refresh_all(provider: &HttpProvider, ctx: &Ctx) -> Result<RefreshStats> {
    let snapshot_ms = now_ms();

    // 1) job lista (kratok read lock)
    let jobs: Vec<Job> = {
        let g = ctx.pools.read().await;
        g.iter()
            .map(|p| match p.adapter {
                Adapter::V3 => Job {
                    idx: p.idx,
                    v4: false,
                    target: p.pool_addr,
                    slot: Bytes::from(slot0Call {}.abi_encode()),
                    liq: Bytes::from(liquidityCall {}.abi_encode()),
                },
                Adapter::V4PoolManager => Job {
                    idx: p.idx,
                    v4: true,
                    target: V4_STATE_VIEW,
                    slot: Bytes::from(getSlot0Call { poolId: p.pool_id }.abi_encode()),
                    liq: Bytes::from(getLiquidityCall { poolId: p.pool_id }.abi_encode()),
                },
            })
            .collect()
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
                    if d.sqrt == U256::ZERO {
                        failed += 1; // neinicijaliziran pool
                        continue;
                    }
                    let p = &mut g[idx];
                    if p.updated_at > snapshot_ms {
                        refreshed += 1; // WS event e postar — ostavi go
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