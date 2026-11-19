//! executor.rs — port na arb-executor.cjs.
//! Prima Opportunity od scan_arb (mpsc), gradi `executeArb(...)` calldata za tvojot kontrakt,
//! go SIMULIRA so eth_estimateGas (revert = minProfit/minOut ne e zadovolen -> ne se plakja gas),
//! pa prakja tx so eksplicitni fee-ovi. Eden tx vo let; ostanatite prilike se otfrlaat dodeka trae.
//!
//! ENV:
//!   ARB_PRIVATE_KEY      (zadolzhitelno; bez nego executor-ot samo logira = dry-run)
//!   ARB_CONTRACT         (default kako vo JS)
//!   ARB_FLASH=1          isFlashLoan
//!   ARB_MIN_OUT_BPS      9500  (95% od ocekuvaniot izlez po hop)
//!   ARB_MIN_PROFIT_PCT   70    (% od ocekuvaniot bruto profit kako minProfit)
//!   ARB_MAX_FEE_GWEI     0.1 / ARB_PRIORITY_GWEI 0.01
//!   ARB_GAS_BUFFER_PCT   30
//!   ARB_MAX_OPP_AGE_MS   1500  (postara prilika = otfrli)
//!   ARB_ALLOW_NATIVE=1   dozvoli ruti so native ETH na V4 (kontraktot MORA da znae da wrap/unwrap!)
//!   ARB_DRY_RUN=1        simuliraj (estimateGas), ne prakjaj
//!   ARB_PANCAKE_ROUTER_TYPE 1 (klasichen SwapRouter so deadline) ili 0 (SmartRouter, bez deadline)
//!   ARB_PANCAKE_ROUTER   adresa na Pancake router (default 0x1b81...)

use std::{sync::Arc, time::Duration};

use alloy::{
    network::EthereumWallet,
    primitives::{
        address,
        aliases::{I24, U160, U24},
        Address, Bytes, U256,
    },
    providers::{Provider, ProviderBuilder},
    rpc::types::TransactionRequest,
    signers::local::PrivateKeySigner,
    sol,
    sol_types::SolCall,
};
use anyhow::{anyhow, Context, Result};
use tokio::sync::mpsc;

use crate::{scan_arb::Opportunity, types::*};

sol! {
    struct SwapStep {
        uint8 poolType;      // 0 = V3-stil preku router, 1 = V4 PoolManager
        uint8 routerType;    // 0 = Uniswap, 1 = Pancake, 2 = Slipstream
        address router;
        address tokenIn;
        address tokenOut;
        uint24 fee;
        int24 tickSpacing;
        address hooks;
        uint256 minOut;
        uint160 sqrtPriceLimitX96;
    }
    function executeArb(bool isFlashLoan, uint256 borrowAmount, SwapStep[] swaps, uint256 minProfit, uint256 deadline);
}

const UNI_ROUTER: Address = address!("2626664c2603336E57B271c5C0b26F421741e481");
const PANCAKE_ROUTER: Address = address!("1b81D678ffb9C0263b24A97847620C99d213eB14");
const SLIPSTREAM_ROUTER: Address = address!("BE6D8f0d05cC4be24d5167a3eF062215bE6D18a5");
const DEFAULT_CONTRACT: Address = address!("A94aE7a727a136b93EC7aFef6A898D9C147c4f38");

fn env_f64(k: &str, d: f64) -> f64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}
fn env_bool(k: &str) -> bool {
    matches!(std::env::var(k).as_deref(), Ok("1") | Ok("true"))
}

struct Cfg {
    contract: Address,
    flash: bool,
    min_out_bps: u64,
    min_profit_pct: u64,
    max_fee_wei: u128,
    priority_wei: u128,
    gas_buffer_pct: u64,
    max_age_ms: u64,
    allow_native: bool,
    dry_run: bool,
    pancake_router: Address,
    pancake_router_type: u8,
}

impl Cfg {
    fn from_env() -> Result<Self> {
        let contract = match std::env::var("ARB_CONTRACT") {
            Ok(s) => s.parse().context("ARB_CONTRACT")?,
            Err(_) => DEFAULT_CONTRACT,
        };
        Ok(Cfg {
            contract,
            flash: !matches!(std::env::var("ARB_FLASH").as_deref(), Ok("0") | Ok("false")),
            min_out_bps: env_f64("ARB_MIN_OUT_BPS", 9500.0) as u64,
            min_profit_pct: env_f64("ARB_MIN_PROFIT_PCT", 70.0) as u64,
            max_fee_wei: (env_f64("ARB_MAX_FEE_GWEI", 0.1) * 1e9) as u128,
            priority_wei: (env_f64("ARB_PRIORITY_GWEI", 0.01) * 1e9) as u128,
            gas_buffer_pct: env_f64("ARB_GAS_BUFFER_PCT", 30.0) as u64,
            max_age_ms: env_f64("ARB_MAX_OPP_AGE_MS", 1500.0) as u64,
            allow_native: env_bool("ARB_ALLOW_NATIVE"),
            dry_run: env_bool("ARB_DRY_RUN"),
            pancake_router: match std::env::var("ARB_PANCAKE_ROUTER") {
                Ok(s) => s.parse().context("ARB_PANCAKE_ROUTER")?,
                Err(_) => PANCAKE_ROUTER,
            },
            pancake_router_type: env_f64("ARB_PANCAKE_ROUTER_TYPE", 1.0) as u8,
        })
    }
}

/// Gradi swaps[] od Opportunity. Vrakja Err so prichina ako rutata ne e izvrshliva od kontraktot.
fn build_swaps(ctx: &Ctx, pools: &[PoolState], o: &Opportunity, cfg: &Cfg) -> Result<Vec<SwapStep>> {
    let r = ctx.routes.get(o.route_idx).ok_or_else(|| anyhow!("route idx"))?;
    if o.hop_amounts.len() != o.pools.len() {
        return Err(anyhow!("hop_amounts length mismatch"));
    }
    if o.needs_quote {
        return Err(anyhow!("swap-hooks ruta: kontraktot ne poddrzhuva hooks"));
    }
    if (o.unwrap_at_start || o.wrap_at_end) && !cfg.allow_native {
        return Err(anyhow!("native ETH ruta (ARB_ALLOW_NATIVE=0)"));
    }

    let token_addr = |idx: usize| -> Result<Address> {
        ctx.tokens.get(idx).ok_or_else(|| anyhow!("token idx {idx}"))?.addr.parse().context("token addr")
    };

    let mut swaps = Vec::with_capacity(o.pools.len());
    for (i, &pidx) in o.pools.iter().enumerate() {
        let p = pools.get(pidx).ok_or_else(|| anyhow!("pool idx {pidx}"))?;
        let zfo = r.zero_for_one.get(i).copied().unwrap_or(0) == 1;
        let (in_idx, out_idx, in_native, out_native) = if zfo {
            (p.token0_idx, p.token1_idx, p.t0_native, p.t1_native)
        } else {
            (p.token1_idx, p.token0_idx, p.t1_native, p.t0_native)
        };
        let token_in = if in_native { Address::ZERO } else { token_addr(in_idx)? };
        let token_out = if out_native { Address::ZERO } else { token_addr(out_idx)? };
        let min_out = o.hop_amounts[i] * U256::from(cfg.min_out_bps) / U256::from(10_000u64);
        if p.tick_spacing <= 0 {
            return Err(anyhow!("pool {} bez tickSpacing", p.pool_str));
        }
        let ts = I24::try_from(p.tick_spacing).map_err(|_| anyhow!("tickSpacing out of range"))?;

        let step = match p.adapter {
            Adapter::V4PoolManager => {
                if p.hooks != Address::ZERO {
                    return Err(anyhow!("V4 pool {} ima hooks {}, kontraktot ne poddrzhuva", p.pool_str, p.hooks));
                }
                SwapStep {
                    poolType: 1,
                    routerType: 0,
                    router: Address::ZERO,
                    tokenIn: token_in,
                    tokenOut: token_out,
                    fee: U24::from(p.fee_raw), // PoolKey.fee = RAW (so 0x800000 flag kaj dynFee), NE lpFee!
                    tickSpacing: ts,
                    hooks: Address::ZERO,
                    minOut: min_out,
                    sqrtPriceLimitX96: U160::ZERO,
                }
            }
            Adapter::V3 => {
                let (router_type, router) = match p.kind.as_str() {
                    "uni_v3" => (0u8, UNI_ROUTER), // SwapRouter02 na Base: bez deadline
                    "pancake_v3" => (cfg.pancake_router_type, cfg.pancake_router),
                    "slipstream" => (2u8, SLIPSTREAM_ROUTER),
                    k => return Err(anyhow!("no router for kind {k}")),
                };
                let slip = router_type == 2;
                let fee = if slip { 0 } else { p.effective_fee.ok_or_else(|| anyhow!("V3 pool bez fee"))? };
                SwapStep {
                    poolType: 0,
                    routerType: router_type,
                    router,
                    tokenIn: token_in,
                    tokenOut: token_out,
                    fee: U24::from(fee),
                    tickSpacing: if slip { ts } else { I24::ZERO }, // Slipstream router ja koristi tickSpacing namesto fee
                    hooks: Address::ZERO,
                    minOut: min_out,
                    sqrtPriceLimitX96: U160::ZERO,
                }
            }
        };
        swaps.push(step);
    }
    Ok(swaps)
}

fn calldata(o: &Opportunity, swaps: Vec<SwapStep>, cfg: &Cfg) -> Result<Bytes> {
    let expected = o.amount_out.saturating_sub(o.amount_in);
    let min_profit = expected * U256::from(cfg.min_profit_pct) / U256::from(100u64);
    if min_profit == U256::ZERO {
        return Err(anyhow!("expected profit too small"));
    }
    let deadline = U256::from(now_ms() / 1000 + 60);
    Ok(Bytes::from(
        executeArbCall { isFlashLoan: cfg.flash, borrowAmount: o.amount_in, swaps, minProfit: min_profit, deadline }
            .abi_encode(),
    ))
}

pub async fn run(ctx: Arc<Ctx>, mut rx: mpsc::UnboundedReceiver<Opportunity>) -> Result<()> {
    let cfg = Cfg::from_env()?;
    let http_url: alloy::transports::http::reqwest::Url = std::env::var("HTTP_RPC").context("HTTP_RPC")?.parse()?;

    let signer: Option<PrivateKeySigner> = match std::env::var("ARB_PRIVATE_KEY") {
        Ok(k) => Some(k.trim().parse().context("ARB_PRIVATE_KEY")?),
        Err(_) => {
            tracing::warn!("executor: nema ARB_PRIVATE_KEY -> samo logiram prilike (dry-run)");
            None
        }
    };
    let Some(signer) = signer else {
        while let Some(o) = rx.recv().await {
            tracing::info!("[dry] route={} net={:.6} ETH in={:.4}", o.route_idx, o.net_profit_eth, u256_to_f64(o.amount_in) / 1e18);
        }
        return Ok(());
    };
    let from = signer.address();
    let provider = ProviderBuilder::new().wallet(EthereumWallet::from(signer)).on_http(http_url);
    tracing::info!("executor: wallet {from}, contract {}, dry_run={}", cfg.contract, cfg.dry_run);

    while let Some(o) = rx.recv().await {
        // otfrli se shto se nasobralo dodeka traeshe prethodniot tx; zemi ja poslednata (najsvezha)
        let mut o = o;
        while let Ok(n) = rx.try_recv() {
            if n.net_profit_eth > o.net_profit_eth {
                o = n;
            }
        }
        if now_ms().saturating_sub(o.found_at_ms) > cfg.max_age_ms {
            continue;
        }

        let swaps = {
            let g = ctx.pools.read().await;
            match build_swaps(&ctx, g.as_slice(), &o, &cfg) {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!("skip route {}: {e}", o.route_idx);
                    continue;
                }
            }
        };
        let data = match calldata(&o, swaps, &cfg) {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!("skip route {}: {e}", o.route_idx);
                continue;
            }
        };

        let mut tx = TransactionRequest::default()
            .from(from)
            .to(cfg.contract)
            .input(data.into())
            .max_fee_per_gas(cfg.max_fee_wei)
            .max_priority_fee_per_gas(cfg.priority_wei);

        // 1) simulacija = potvrda (revert ako minProfit/minOut ne pominuvaat)
        let gas = match tokio::time::timeout(Duration::from_secs(5), provider.estimate_gas(&tx)).await {
            Ok(Ok(g)) => g,
            Ok(Err(e)) => {
                tracing::info!("SIM FAIL route={} net={:.6}: {}", o.route_idx, o.net_profit_eth, short(&e.to_string()));
                continue;
            }
            Err(_) => {
                tracing::warn!("estimateGas timeout");
                continue;
            }
        };
        let gas_limit = gas * (100 + cfg.gas_buffer_pct) / 100;
        let gas_cost_eth = gas as f64 * cfg.max_fee_wei as f64 / 1e18;
        tracing::info!(
            "SIM OK route={} hops={} in={:.4} ETH gross={:.6} gas~{} ({:.6} ETH)",
            o.route_idx, o.hops, u256_to_f64(o.amount_in) / 1e18, o.gross_profit_eth, gas, gas_cost_eth
        );
        if o.gross_profit_eth - gas_cost_eth <= 0.0 {
            tracing::info!("skip: gas ja jade dobivkata");
            continue;
        }
        if cfg.dry_run {
            continue;
        }

        // 2) prati
        tx = tx.gas_limit(gas_limit);
        let pending = match provider.send_transaction(tx).await {
            Ok(p) => p,
            Err(e) => {
                tracing::error!("send failed: {e}");
                continue;
            }
        };
        let hash = *pending.tx_hash();
        tracing::info!("TX pratena {hash}");
        match tokio::time::timeout(Duration::from_secs(30), pending.get_receipt()).await {
            Ok(Ok(rc)) => {
                if rc.status() {
                    tracing::info!("TX OK {hash} gasUsed={}", rc.gas_used);
                } else {
                    tracing::error!("TX REVERTED on-chain {hash}");
                }
            }
            Ok(Err(e)) => tracing::error!("receipt err {hash}: {e}"),
            Err(_) => tracing::warn!("receipt timeout {hash}"),
        }
    }
    Err(anyhow!("opportunity channel closed"))
}

fn short(s: &str) -> String {
    s.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selector_matches_js_abi() {
        // ethers: id('executeArb(bool,uint256,(uint8,uint8,address,address,address,uint24,int24,address,uint256,uint160)[],uint256,uint256)')
        let sig = "executeArb(bool,uint256,(uint8,uint8,address,address,address,uint24,int24,address,uint256,uint160)[],uint256,uint256)";
        let want = &alloy::primitives::keccak256(sig.as_bytes())[..4];
        assert_eq!(executeArbCall::SELECTOR, want);
    }
}