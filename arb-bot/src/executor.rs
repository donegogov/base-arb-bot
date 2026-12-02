//! executor.rs — port na arb-executor.cjs.
//! Prima Opportunity od scan_arb (mpsc), gradi `executeArb(...)` calldata za tvojot kontrakt,
//! i ja PRAKJA VEDNASH. Edinstvena proverka e vo kontraktot: na kraj WETH > vlez (+ flash loan).
//! Nonce se vodi lokalno (bez RPC povik po tx); receipt-ot se chita vo pozadina.
//!
//! ENV:
//!   ARB_PRIVATE_KEY      (zadolzhitelno; bez nego executor-ot samo logira = dry-run)
//!   ARB_CONTRACT         (default kako vo JS)
//!   ARB_FLASH=1          isFlashLoan
//!   ARB_MAX_FEE_GWEI     0.1 / ARB_PRIORITY_GWEI 0.01
//!   ARB_ALLOW_NATIVE=1   dozvoli ruti so native ETH na V4 (kontraktot MORA da znae da wrap/unwrap!)
//!   ARB_DRY_RUN=1        simuliraj (estimateGas), ne prakjaj
//!   ARB_PANCAKE_ROUTER_TYPE 1 (klasichen SwapRouter so deadline) ili 0 (SmartRouter, bez deadline)
//!   ARB_PANCAKE_ROUTER   adresa na Pancake router (default 0x1b81...)
//!   ARB_V3_DIRECT        1 (default) = V3/Pancake/Slipstream swap direktno vo pool-ot (poolType 2), 0 = preku router
//!   ARB_GAS_LIMIT_BASE / ARB_GAS_LIMIT_PER_HOP  300000 / 200000 (na Base se plakja iskoristeniot gas, ne limitot)
//!   ARB_CHAIN_ID         8453
//!   ARB_MIN_OUT_BPS      9000 (slippage po hop shto mu se prakja na kontraktot; kontraktot go FORCIRA na sekoj hop)
//!   ARB_MIN_PROFIT_ETH   0.00005 (minProfit vo ETH shto kontraktot go bara posle vrakjanje na flash; >= ~2x gas)
//!   ARB_BATCH_MAX          100  (kolku prilike najmnogu se SIM-iraat paralelno od ednas)
//!   ARB_BATCH_SEND_MAX     100  (kolku TX najmnogu se prakjaat od eden batch; SITE so SIM OK se prakjaat)
//!   ARB_TX_BATCH_GAP_MS    50   (pauza megu dve posledovatelni pratanja vnatre vo batch)
//!   ARB_BATCH_SKIP_SHARED_POOLS  0 (1 = preskokni ruti cii pool-ovi vekje gi zafatil prethoden TX vo batchot)
//!   ARB_NET_MIN_USD / ARB_NET_MAX_USD  0.09 / 1.0 (samo SIM OK ruti so net vo ovoj range odat na pratanje)
//! IZBOR od SIM OK: top 10 vo range (5 najmali + 5 najgolemi), od niv NAJMNogu 3 vo redosled
//!   najmala -> najgolema -> sredna; 2 -> najmala+najgolema; 1 -> samo taa.
//! ZABELESHKA: batch SIM NE odi preku Multicall3.aggregate3 — executeArb e onlyOwner, a preku
//! multicall msg.sender = multicall-ot. Zatoa: paralelni eth_call povici (ista brzina, ~100-300 ms vkupno).

use std::{collections::HashSet, sync::Arc, time::Duration};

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
    function executeArb(bool isFlashLoan, uint256 borrowAmount, uint256 minProfit, SwapStep[] swaps, uint256 deadline) returns (uint256);
}

const UNI_ROUTER: Address = address!("2626664c2603336E57B271c5C0b26F421741e481");
const PANCAKE_ROUTER: Address = address!("1b81D678ffb9C0263b24A97847620C99d213eB14");
const SLIPSTREAM_ROUTER: Address = address!("BE6D8f0d05cC4be24d5167a3eF062215bE6D18a5");
const DEFAULT_CONTRACT: Address = address!("A94aE7a727a136b93EC7aFef6A898D9C147c4f38");

fn env_f64(k: &str, d: f64) -> f64 {
    std::env::var(k)
        .ok()
        .map(|v| {
            // BAG FIX: inline komentar posle vrednost (KLUCH=1   # ...) ne smee da vleze vo brojot.
            let cut = v.find('#').map(|p| &v[..p]).unwrap_or(&v);
            cut.trim().to_string()
        })
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
}
fn env_bool(k: &str) -> bool {
    matches!(std::env::var(k).as_deref(), Ok("1") | Ok("true"))
}

/// Brojach na POSLEDOVATELNI reverta (se resetira na sekoja pobeda).
static CONSEC_REVERTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Koga ke se dostigne ARB_MAX_REVERTS, prekinuvame so pratanje.
static HALTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct Cfg {
    contract: Address,
    flash: bool,
    max_fee_wei: u128,
    priority_wei: u128,
    allow_native: bool,
    dry_run: bool,
    pancake_router: Address,
    pancake_router_type: u8,
    v3_direct: bool,
    min_out_bps: u64,
    min_profit_wei: U256,
    /// Min profit vo USD (ARB_MIN_PROFIT_USD) — pretvoreno vo ETH po ZHIVA cena.
    pub min_profit_usd: f64,
    /// Kolku najgolemi kandidati odat na SIM (estimateGas) — ARB_SIM_TOP_N.
    pub sim_top_n: usize,
    /// SIM odat samo kandidati so scanner-net >= ova (USD) — ARB_SIM_MIN_USD.
    pub sim_min_usd: f64,
    tx_cooldown_ms: u64,
    pub route_quoter: bool,
    gas_limit_base: u64,
    gas_limit_per_hop: u64,
    batch_max: usize,      // ARB_BATCH_MAX: kolku prilike najmnogu se SIM-iraat od ednas
    batch_send_max: usize, // ARB_BATCH_SEND_MAX: kolku TX najmnogu se prakjaat od eden batch
    batch_gap_ms: u64,     // ARB_TX_BATCH_GAP_MS: pauza megu dve posledovatelni pratanja
    max_reverts: u32,      // ARB_MAX_REVERTS: kolku POSLEDOVATELNI reverta pred da zastaneme (0 = bez limit)
    skip_shared_pools: bool, // ARB_BATCH_SKIP_SHARED_POOLS=1: skipni ruti so pool od prethoden TX vo batchot
    net_min_usd: f64,  // ARB_NET_MIN_USD: dolna granica na ocekuvan net (default 0.09 USD)
    net_max_usd: f64,  // ARB_NET_MAX_USD: gorna granica na ocekuvan net (default 1.0 USD)
    eth_price_usd: f64, // ETH_PRICE_USD: za konverzija ETH->USD vo izborot
    /// ARB_TIP_SHARE: del od TOCNIOT profit shto se dava kako priority fee (0.0..0.95).
    tip_share: f64,
    /// ARB_MAX_PRIORITY_GWEI: gornja granica na priority fee.
    max_priority_wei: u128,
    /// ARB_SIM_MODE: "call" (1 eth_call) ili "estimate" (estimateGas + call).
    sim_estimate: bool,
    /// ARB_GAS_EST_*: ocenka na iskoristen gas koga nema estimateGas.
    gas_est_base: u64,
    gas_est_per_hop: u64,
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
            max_fee_wei: (env_f64("ARB_MAX_FEE_GWEI", 0.05) * 1e9) as u128,
            priority_wei: (env_f64("ARB_PRIORITY_GWEI", 0.01) * 1e9) as u128,
            allow_native: env_bool("ARB_ALLOW_NATIVE"),
            dry_run: env_bool("ARB_DRY_RUN"),
            pancake_router: match std::env::var("ARB_PANCAKE_ROUTER") {
                Ok(s) => s.parse().context("ARB_PANCAKE_ROUTER")?,
                Err(_) => PANCAKE_ROUTER,
            },
            pancake_router_type: env_f64("ARB_PANCAKE_ROUTER_TYPE", 1.0) as u8,
            v3_direct: !matches!(std::env::var("ARB_V3_DIRECT").as_deref(), Ok("0") | Ok("false")),
            // slippage po hop za minOut shto kontraktot go forcira (9000 = 90% od kvotata;
            // krajniot pod go chuva minProfit, pa minOut na hop ne treba da e tesno)
            min_out_bps: env_f64("ARB_MIN_OUT_BPS", 9000.0) as u64,
            // minProfit vo wei WETH shto kontraktot go bara na kraj (dovolno da go pokrie gas-ot)
            min_profit_wei: f64_to_u256(env_f64("ARB_MIN_PROFIT_ETH", 0.00005) * 1e18),
            min_profit_usd: env_f64("ARB_MIN_PROFIT_USD", 0.09),
            sim_top_n: env_f64("ARB_SIM_TOP_N", 5.0).max(1.0) as usize,
            sim_min_usd: env_f64("ARB_SIM_MIN_USD", 0.10),
            tx_cooldown_ms: env_f64("ARB_TX_COOLDOWN_MS", 10000.0) as u64,
            route_quoter: std::env::var("ARB_ROUTE_QUOTER").map(|v| v.trim() == "1").unwrap_or(true),
            gas_limit_base: env_f64("ARB_GAS_LIMIT_BASE", 300000.0) as u64,
            gas_limit_per_hop: env_f64("ARB_GAS_LIMIT_PER_HOP", 200000.0) as u64,
            batch_max: env_f64("ARB_BATCH_MAX", 100.0) as usize,
            batch_send_max: env_f64("ARB_BATCH_SEND_MAX", 100.0) as usize,
            batch_gap_ms: env_f64("ARB_TX_BATCH_GAP_MS", 50.0) as u64,
            max_reverts: env_f64("ARB_MAX_REVERTS", 0.0) as u32,
            skip_shared_pools: env_bool("ARB_BATCH_SKIP_SHARED_POOLS"),
            net_min_usd: env_f64("ARB_NET_MIN_USD", 0.09),
            net_max_usd: env_f64("ARB_NET_MAX_USD", 1.0),
            eth_price_usd: env_f64("ETH_PRICE_USD", 2700.0),
            tip_share: env_f64("ARB_TIP_SHARE", 0.3).clamp(0.0, 0.95),
            max_priority_wei: (env_f64("ARB_MAX_PRIORITY_GWEI", 50.0) * 1e9) as u128,
            sim_estimate: matches!(std::env::var("ARB_SIM_MODE").as_deref().map(str::trim), Ok("estimate")),
            gas_est_base: env_f64("ARB_GAS_EST_BASE", 150000.0) as u64,
            gas_est_per_hop: env_f64("ARB_GAS_EST_PER_HOP", 110000.0) as u64,
        })
    }
}

/// Gradi swaps[] od Opportunity. Vrakja Err so prichina ako rutata ne e izvrshliva od kontraktot.
fn build_swaps(ctx: &Ctx, pools: &[PoolState], o: &Opportunity, cfg: &Cfg) -> Result<Vec<SwapStep>> {
    let r = ctx.routes.get(o.route_idx).ok_or_else(|| anyhow!("route idx"))?;
    if o.hop_amounts.len() != o.pools.len() {
        return Err(anyhow!("hop_amounts length mismatch"));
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
        let ts = I24::try_from(p.tick_spacing).map_err(|_| anyhow!("tickSpacing out of range"))?;

        let step = match p.adapter {
            Adapter::V4PoolManager => {
                // Swap-hooks (beforeSwap/afterSwap) gi isfrla skenerot (ARB_ALLOW_HOOKS=0);
                // ostanatite hooks ne go menuvaat swap-ot i se prakjaat normalno.
                SwapStep {
                    poolType: 1,
                    routerType: 0,
                    router: Address::ZERO,
                    tokenIn: token_in,
                    tokenOut: token_out,
                    fee: U24::from(p.fee_raw), // PoolKey.fee = RAW (so 0x800000 flag kaj dynFee), NE lpFee!
                    tickSpacing: ts,
                    hooks: p.hooks, // mora da e tochniot hook, inaku PoolKey e drug pool
                    minOut: min_out,
                    sqrtPriceLimitX96: U160::ZERO,
                }
            }
            Adapter::V2 => SwapStep {
                // V2 / Solidly constant product. router = adresa na pool-ot.
                // Kontraktot (FlashArbBaseV2, poolType 3) sam gi chita rezervite i
                // pravi transfer PRED swap (Uni V2 ne koristi transferFrom).
                poolType: 3,
                routerType: 0,
                router: p.pool_addr,
                tokenIn: token_in,
                tokenOut: token_out,
                fee: U24::from(0),      // V2: fee-ot e vgraden vo pool-ot
                tickSpacing: I24::ZERO, // V2: nema tickSpacing
                hooks: Address::ZERO,
                minOut: min_out,
                sqrtPriceLimitX96: U160::ZERO,
            },
            Adapter::V3Hybrid => SwapStep {
                // HIBRID: V3 swap ABI vo V2-style pool. Kontraktot go koristi
                // istiot poolType=2 pat (IV3Pool.swap) — pool-ot go poddrzhuva.
                poolType: 2,
                routerType: 0,
                router: p.pool_addr,
                tokenIn: token_in,
                tokenOut: token_out,
                fee: U24::from(p.effective_fee.unwrap_or(0)),
                tickSpacing: ts,
                hooks: Address::ZERO,
                minOut: min_out,
                sqrtPriceLimitX96: U160::ZERO,
            },
            Adapter::V3 if cfg.v3_direct => SwapStep {
                // direktno vo pool-ot: nema router -> nema greshka "router odi vo drug pool"
                poolType: 2,
                routerType: 0,
                router: p.pool_addr,
                tokenIn: token_in,
                tokenOut: token_out,
                fee: U24::from(p.effective_fee.unwrap_or(0)),
                tickSpacing: ts,
                hooks: Address::ZERO,
                minOut: min_out,
                sqrtPriceLimitX96: U160::ZERO,
            },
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

fn f64_to_u256(value: f64) -> U256 {
    if !value.is_finite() || value <= 0.0 {
        return U256::ZERO;
    }
    // BAG FIX: (value as u128) saturira na u128::MAX za >~3.4e38, a U256 poddrzhu povekje.
    if value < 3.0e38 {
        return U256::from(value as u128);
    }
    let exponent = value.log2().floor() as i32 - 52;
    let mantissa = (value / 2f64.powi(exponent)) as u64;
    U256::from(mantissa) << (exponent as usize)
}

fn calldata(o: &Opportunity, swaps: Vec<SwapStep>, cfg: &Cfg, min_profit: U256) -> Bytes {
    let deadline = U256::from(now_ms() / 1000 + 60);
    Bytes::from(
        executeArbCall {
            isFlashLoan: cfg.flash,
            borrowAmount: o.amount_in,
            minProfit: min_profit,
            swaps,
            deadline,
        }
        .abi_encode(),
    )
}

pub async fn run_once(ctx: Arc<Ctx>, rx: &mut mpsc::UnboundedReceiver<Opportunity>) -> Result<()> {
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
    // SIM / nonce / receipt -> HTTP_RPC (tvojot lokalen nod).
    let provider = ProviderBuilder::new().wallet(EthereumWallet::from(signer.clone())).on_http(http_url.clone());
    // PRATANJE -> SEND_RPC (default: direktno Base sequencer; nema mempool).
    let send_url: alloy::transports::http::reqwest::Url = std::env::var("SEND_RPC")
        .unwrap_or_else(|_| "https://mainnet-sequencer.base.org".into())
        .trim()
        .parse()
        .context("SEND_RPC")?;
    let send_provider = ProviderBuilder::new().wallet(EthereumWallet::from(signer)).on_http(send_url.clone());
    tracing::info!(
        "executor: wallet {from}, contract {}, dry_run={}, v3_direct={}, send={}, tip_share={}, sim={}",
        cfg.contract, cfg.dry_run, cfg.v3_direct, send_url, cfg.tip_share,
        if cfg.sim_estimate { "estimate" } else { "call" }
    );
    // Base fee kesh (osvezhuva na 1s od lokalniot nod) - realna cena na gas.
    let base_fee_wei = Arc::new(std::sync::atomic::AtomicU64::new(10_000_000));
    {
        let bf = base_fee_wei.clone();
        let p = provider.clone();
        tokio::spawn(async move {
            loop {
                if let Ok(Some(b)) = p.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest, false.into()).await {
                    if let Some(fee) = b.header.base_fee_per_gas {
                        bf.store(fee, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            }
        });
    }
    tracing::info!(
        "executor: wallet {from}, contract {}, dry_run={}, v3_direct={}",
        cfg.contract, cfg.dry_run, cfg.v3_direct
    );
    let chain_id = env_f64("ARB_CHAIN_ID", 8453.0) as u64;
    // BAG FIX: povtori chitanje na nonce; RPC (osobeno public) znae da vrati 429/tranzientno.
    // Porano ova beshe fatal -> izvrsuvachot umirashe i botot ostanuvashe gluv.
    let mut nonce: u64 = {
        let mut last_err: Option<String> = None;
        let mut got: Option<u64> = None;
        for attempt in 0..5u32 {
            match provider.get_transaction_count(from).pending().await {
                Ok(n) => {
                    got = Some(n);
                    break;
                }
                Err(e) => {
                    last_err = Some(short(&e.to_string()));
                    tracing::warn!(
                        "nonce chitanje neuspeshno (pokusaj {}/5): {}",
                        attempt + 1,
                        last_err.as_deref().unwrap_or_default()
                    );
                    tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
                }
            }
        }
        match got {
            Some(n) => n,
            None => return Err(anyhow!("pochetno chitanje na nonce: {}", last_err.unwrap_or_default())),
        }
    };
    tracing::info!("executor: nonce={nonce}, chain_id={chain_id}");

    let mut last_tx_ms: u64 = 0;
    let mut seen_routes: HashSet<usize> = HashSet::new();
    while let Some(o) = rx.recv().await {
        // cooldown vazhi za BATCH (vnatre vo batch TX se prakjaat back-to-back so gap)
        if now_ms().saturating_sub(last_tx_ms) < cfg.tx_cooldown_ms {
            continue;
        }

        // soberi burst: prvata prilika + site shto vekje chekaat vo kanalot (dedup po route)
        seen_routes.clear();
        seen_routes.insert(o.route_idx);
        let mut batch = vec![o];
        while batch.len() < cfg.batch_max {
            match rx.try_recv() {
                Ok(x) => {
                    if seen_routes.insert(x.route_idx) {
                        batch.push(x);
                    }
                }
                Err(_) => break,
            }
        }
        batch.sort_by(|a, b| b.net_profit_eth.partial_cmp(&a.net_profit_eth).unwrap_or(std::cmp::Ordering::Equal));

        // gradi calldata za site (eden read lock za site)
        struct Prepared {
            o: Opportunity,
            swaps: Vec<SwapStep>,
            /// Calldata za PRATANJE (so realen minProfit).
            data: Bytes,
            /// Calldata za SIM (minProfit=0 — za da ja dobieme TOCNATA profit brojka).
            sim_data: Bytes,
            /// Gas od eth_estimateGas na pending sostojba (0 = ne e estimirano).
            gas: u64,
            /// TOCEN profit od eth_call na executeArb (kontraktot go vraka).
            exact_profit_eth: f64,
            /// Priority fee po gas (wei), presmetan od profit * ARB_TIP_SHARE / gas.
            prio_wei: u128,
        }
        // MIN PROFIT vo ETH od ZIVATA ETH cena (main.rs ja azurira na 30s):
        // 9 centi = ARB_MIN_PROFIT_USD / eth_price. Floor: ARB_MIN_PROFIT_ETH.
        let live_cents = ctx.eth_price_cents.load(std::sync::atomic::Ordering::Relaxed);
        let eth_price_now = if live_cents > 0 { live_cents as f64 / 100.0 } else { cfg.eth_price_usd };
        let min_profit_wei = f64_to_u256((cfg.min_profit_usd / eth_price_now).max(u256_to_f64(cfg.min_profit_wei) / 1e18) * 1e18);
        tracing::info!(
            "minProfit: {:.6} ETH (${:.2} @ ETH=${:.0})",
            u256_to_f64(min_profit_wei) / 1e18, cfg.min_profit_usd, eth_price_now
        );
        let mut prepared: Vec<Prepared> = Vec::with_capacity(batch.len());
        {
            let g = ctx.pools.read().await;
            for o in batch {
                match build_swaps(&ctx, g.as_slice(), &o, &cfg) {
                    Ok(s) => prepared.push(Prepared {
                        data: calldata(&o, s.clone(), &cfg, min_profit_wei),
                        sim_data: calldata(&o, s.clone(), &cfg, U256::ZERO),
                        swaps: s,
                        o,
                        gas: 0,
                        exact_profit_eth: 0.0,
                        prio_wei: 0,
                    }),
                    Err(e) => tracing::debug!("skip route {}: {e}", o.route_idx),
                }
            }
        }
        if prepared.is_empty() {
            continue;
        }

        // ===== 1) QUOTER: SAMO TOP N (najgolemi po skener-net) na SIM =====
        // Ne SIM-iraj gi site (81 kandidati = 100ms+ i pratile na najslabite).
        // Sortiraj opagjachki po scanner-net, zemi top N (ARB_SIM_TOP_N).
        // SAMO kandidati so scanner-net >= ARB_SIM_MIN_USD (10 centi), pa top N.
        let live_cents = ctx.eth_price_cents.load(std::sync::atomic::Ordering::Relaxed);
        let eth_price_now = if live_cents > 0 { live_cents as f64 / 100.0 } else { cfg.eth_price_usd };
        let sim_min_eth = cfg.sim_min_usd / eth_price_now;
        prepared.retain(|p| p.o.net_profit_eth >= sim_min_eth);
        // NAJMALI 5 nad pragot (rastecki) — najmali se najverojatno vistinski;
        // golemite skener-brojki se cesto lazhni (stara sostojba).
        // NAJGOLEMI N po skener-net. SIM ja potvrduva vistinskata brojka.
        prepared.sort_by(|a, b| b.o.net_profit_eth.partial_cmp(&a.o.net_profit_eth).unwrap_or(std::cmp::Ordering::Equal));
        if prepared.len() > cfg.sim_top_n {
            prepared.truncate(cfg.sim_top_n);
        }
        tracing::info!("SIM pool: {} kandidati (>= ${:.2} scanner-net, najmali {})", prepared.len(), cfg.sim_min_usd, cfg.sim_top_n);
        let mut winners: Vec<Prepared> = Vec::new();
        // Ako sme zastanale poradi mnogu reverta, ne prakajme (no prodolzhuvame da skenirame)
        if HALTED.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::debug!("HALTED: preskoknuvam pratanje (mnogu reverta)");
            continue;
        }
        if cfg.route_quoter {
            // eth_estimateGas = isto kako eth_call (1 RPC povik), no vrakja i TOCHEN gas.
            // Zatoa estimacijata NE odzema dopolnitelno vreme — ja zamenuvame SIM-ot.
            let sims = futures_util::future::join_all(prepared.into_iter().map(|p| {
                // SIM: golеm gas limit -> estimateGas go vrakja TOCHNIOT gas.
                // PARALELNO: eth_call na executeArb (minProfit=0) -> kontraktot go vraka
                // TOCNIOT profit (uint256). from=owner za onlyOwner proverkata.
                let tx = build_tx_gas(&cfg, from, p.sim_data.clone(), None, chain_id, p.o.hops, 3_000_000);
                let profit_tx = TransactionRequest::default()
                    .from(from)
                    .to(cfg.contract)
                    .input(alloy::rpc::types::TransactionInput::new(p.sim_data.clone()))
                    .gas_limit(3_000_000);
                let provider = &provider;
                let sim_estimate = cfg.sim_estimate;
                let gas_guess = cfg.gas_est_base + cfg.gas_est_per_hop * p.o.hops as u64;
                async move {
                    if sim_estimate {
                        let res = provider.estimate_gas(&tx).block(alloy::eips::BlockId::pending()).await;
                        let profit = provider
                            .call(&profit_tx)
                            .await
                            .ok()
                            .and_then(|out| executeArbCall::abi_decode_returns(&out, true).ok())
                            .map(|r| u256_to_f64(r._0) / 1e18)
                            .unwrap_or(0.0);
                        return (res.map_err(|e| anyhow!(e.to_string())), p, profit);
                    }
                    // BRZ pat: SAMO eden eth_call. Revert = nema prilika -> FAIL.
                    let _ = &tx;
                    match provider.call(&profit_tx).await {
                        Ok(out) => {
                            let profit = executeArbCall::abi_decode_returns(&out, true)
                                .map(|r| u256_to_f64(r._0) / 1e18)
                                .unwrap_or(0.0);
                            if profit > 0.0 {
                                (Ok(gas_guess), p, profit)
                            } else {
                                (Err(anyhow!("profit=0")), p, profit)
                            }
                        }
                        Err(e) => (Err(anyhow!(e.to_string())), p, 0.0),
                    }
                }
            }))
            .await;
            let total = sims.len();
            let mut ok_log: Vec<String> = Vec::new();
            for (res, mut p, profit) in sims {
                match res {
                    Ok(gas) => {
                        p.gas = gas;
                        p.exact_profit_eth = profit;
                        tracing::info!(
                            "SIM OK route={} EXACT_PROFIT={:.8} ETH (${:.3}) scanner={:.8} gas={}",
                            p.o.route_idx, p.exact_profit_eth, p.exact_profit_eth * eth_price_now,
                            p.o.net_profit_eth, gas
                        );
                        ok_log.push(format!(
                            "{},route={},in={:.6},exact_profit={:.8},scanner={:.8},gas={}",
                            now_ms(), p.o.route_idx, u256_to_f64(p.o.amount_in) / 1e18, p.exact_profit_eth, p.o.net_profit_eth, gas
                        ));
                        winners.push(p);
                    }
                    Err(e) => tracing::info!("SIM FAIL route={}: {}", p.o.route_idx, short(&e.to_string())),
                }
            }
            tracing::info!("SIM batch: {}/{} OK", winners.len(), total);
            // ── ASINHRON ZAPIS vo txt (ne go koci botot) ──
            if !ok_log.is_empty() {
                let lines = ok_log.join("\n") + "\n";
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    if let Ok(mut f) = tokio::fs::OpenOptions::new().create(true).append(true).open("/opt/arb-bot/sim_ok.log").await {
                        let _ = f.write_all(lines.as_bytes()).await;
                    }
                });
            }
        } else {
            winners = prepared;
        }

        // ===== 2) DRY RUN =====
        if cfg.dry_run {
            for p in &winners {
                tracing::info!("[dry] BI PRATILA route={} net={:.6} ETH", p.o.route_idx, p.o.net_profit_eth);
            }
            continue;
        }

        // ===== 2.5) IZBOR: top 10 so net vo [ARB_NET_MIN_USD..ARB_NET_MAX_USD] ->
        //      NAJMNogu 3, vo redosled: najmala -> najgolema -> sredna.
        //      2 prilike -> najmala + najgolema; 1 -> samo taa.
        // BAG FIX: koristi JA VISTINSKATA cena na ETH (osvezuvana na 30s od main.rs),
        // ne statichniot ETH_PRICE_USD od .env. Inaku 9 centi != 9 centi po prava cena.
        let live_cents = ctx.eth_price_cents.load(std::sync::atomic::Ordering::Relaxed);
        let eth_price = if live_cents > 0 {
            live_cents as f64 / 100.0
        } else {
            cfg.eth_price_usd
        };
        let lo_eth = cfg.net_min_usd / eth_price;
        let hi_eth = cfg.net_max_usd / eth_price;
        // ── CHIST PROFIT: TOCEN profit - tip - base fee * gas ──
        // Tip = ARB_TIP_SHARE od tocniot profit, rasporeden po gas (Base podreduva po priority fee).
        let base_fee = base_fee_wei.load(std::sync::atomic::Ordering::Relaxed) as f64;
        let min_profit_eth = u256_to_f64(min_profit_wei) / 1e18;
        let mut in_range: Vec<(f64, Prepared)> = winners
            .into_iter()
            .filter_map(|mut p| {
                let gas = if p.gas > 0 { p.gas } else { cfg.gas_est_base + cfg.gas_est_per_hop * p.o.hops as u64 };
                let tip_total_wei = p.exact_profit_eth * cfg.tip_share * 1e18;
                let prio = ((tip_total_wei / gas as f64) as u128)
                    .max(cfg.priority_wei)
                    .min(cfg.max_priority_wei);
                p.prio_wei = prio;
                let cost_eth = gas as f64 * (base_fee + prio as f64) * 1e-18;
                let clean_eth = p.exact_profit_eth - cost_eth;
                let clean_usd = clean_eth * eth_price;
                if p.exact_profit_eth >= min_profit_eth && clean_eth >= lo_eth && clean_eth <= hi_eth {
                    Some((clean_usd, p))
                } else {
                    tracing::debug!("skip route {}: clean ${:.3}", p.o.route_idx, clean_usd);
                    None
                }
            })
            .collect();
        // NAJGOLEM chist profit prv (SIM vekje ja potvrdi brojkata).
        in_range.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let n = in_range.len();
        let mut selected: Vec<Prepared> = Vec::with_capacity(1);
        if let Some((clean_usd, best)) = in_range.into_iter().next() {
            tracing::info!(
                "CHIST PROFIT: ${:.3} (exact ${:.3}, tip {:.4} gwei, base {:.4} gwei)",
                clean_usd,
                best.exact_profit_eth * eth_price,
                best.prio_wei as f64 / 1e9,
                base_fee / 1e9
            );
            selected.push(best);
        }
        if selected.is_empty() {
            tracing::info!("IZBOR: {} SIM OK vo range [${:.2}..${:.2}] -> nisto ne se prakja", n, cfg.net_min_usd, cfg.net_max_usd);
            continue;
        }
        tracing::info!(
            "IZBOR: {} SIM OK vo range [${:.2}..${:.2}] -> prakjam {}: [{}]",
            n, cfg.net_min_usd, cfg.net_max_usd, selected.len(),
            selected.iter().map(|p| format!("r{}({:.6})", p.o.route_idx, p.o.net_profit_eth)).collect::<Vec<_>>().join(", ")
        );

        // ===== 3) PRATANJE: edna po edna, readoreden nonce + gap; nikogash paket od ednas =====
        let mut used_pools: HashSet<usize> = HashSet::new();
        let mut sent = 0usize;
        for p in selected {
            if sent >= cfg.batch_send_max {
                break;
            }
            // opcija (off po default): ruti so zajednicki pool obicno gorat samo gas,
            // zatoa SHTO nashata prethodna TX ja pomestila cenata; praktikata pokazhala obratno - prakjaj site
            if cfg.skip_shared_pools && p.o.pools.iter().any(|x| used_pools.contains(x)) {
                tracing::info!("skip route {} (pool vekje iskoristen vo ovoj batch)", p.o.route_idx);
                continue;
            }
            // gas = estimacija + 15% buffer (nikogash pod limitot od cfg)
            let limit_default = cfg.gas_limit_base + cfg.gas_limit_per_hop * p.o.hops as u64;
            // So estimate: tochen gas + 15%. So call-mode p.gas e samo ocenka -> golemiot limit.
            let gas = if cfg.sim_estimate && p.gas > 0 { p.gas * 115 / 100 } else { limit_default };
            let prio = if p.prio_wei > 0 { p.prio_wei } else { cfg.priority_wei };
            let tx = build_tx_gas(&cfg, from, p.data, Some(nonce), chain_id, p.o.hops, gas)
                .max_priority_fee_per_gas(prio)
                .max_fee_per_gas(prio + cfg.max_fee_wei);
            match send_provider.send_transaction(tx).await {
                Ok(pending) => {
                    nonce += 1;
                    last_tx_ms = now_ms();
                    sent += 1;
                    for &x in &p.o.pools {
                        used_pools.insert(x);
                    }
                    let hash = *pending.tx_hash();
                    tracing::info!(
                        "TX pratena {hash} route={} hops={} in={:.4} ETH net={:.6} ETH  https://basescan.org/tx/{hash}",
                        p.o.route_idx, p.o.hops, u256_to_f64(p.o.amount_in) / 1e18, p.o.net_profit_eth
                    );
                    // receipt vo pozadina, za da ne blokira slednota pratanje
                    // BAG FIX: alloy's PendingTransaction::get_receipt() pravi povik shto
                    // publicnode go smeta za "archive request" -> HTTP 403, pa nikogash
                    // ne doznavavme dali TX-ot uspeal. Zatoa: direktno poll-ame
                    // eth_getTransactionReceipt i gi ignoriraeme privremenite greshki.
                    drop(pending);
                    let provider_rc = provider.clone();
                    let max_rev = cfg.max_reverts;
                    tokio::spawn(async move {
                        let deadline = now_ms() + 180_000; // 3 min
                        loop {
                            let res = provider_rc
                                .raw_request::<_, Option<alloy::rpc::types::TransactionReceipt>>(
                                    "eth_getTransactionReceipt".into(),
                                    (hash,),
                                )
                                .await;
                            match res {
                                Ok(Some(rc)) => {
                                    use std::sync::atomic::Ordering as O;
                                    if rc.status() {
                                        CONSEC_REVERTS.store(0, O::Relaxed);
                                        tracing::info!("TX OK {hash} gasUsed={} (reset brojach na reverta)", rc.gas_used);
                                    } else {
                                        let n = CONSEC_REVERTS.fetch_add(1, O::Relaxed) + 1;
                                        tracing::warn!("TX REVERTED {hash} gasUsed={} [posledovatelni: {}]", rc.gas_used, n);
                                        if max_rev > 0 && n >= max_rev {
                                            HALTED.store(true, O::Relaxed);
                                            tracing::error!(
                                                "STOP: {} posledovatelni reverta (limit ARB_MAX_REVERTS={}). Prekinuvam so pratanje. Restartiraj za nov obid.",
                                                n, max_rev
                                            );
                                        }
                                    }
                                    break;
                                }
                                Ok(None) => {}
                                Err(e) => tracing::debug!("receipt poll {hash}: {}", short(&e.to_string())),
                            }
                            if now_ms() > deadline {
                                tracing::warn!("receipt timeout {hash} (>3min)");
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(700)).await;
                        }
                    });
                    tokio::time::sleep(Duration::from_millis(cfg.batch_gap_ms)).await;
                }
                Err(e) => {
                    let msg = e.to_string();
                    tracing::error!("send failed: {}", short(&msg));
                    // nonce desinhroniziran (na pr. tx od MetaMask) -> povtorno chitanje
                    if msg.to_lowercase().contains("nonce") {
                        match provider.get_transaction_count(from).pending().await {
                            Ok(n) => {
                                tracing::warn!("nonce resync {nonce} -> {n}");
                                nonce = n;
                            }
                            Err(e) => tracing::error!("nonce resync failed: {e}"),
                        }
                    }
                }
            }
        }
    }
    // Kanalot e zatvoren = nema povekje priliki; ne e greshka (main ke go svrti vo Ok).
    Err(anyhow!("opportunity channel closed"))
}

/// Kompletna EIP-1559 tx (chain_id, gas, fees). nonce = Some(n) za pratanje; None za SIM (eth_call).
fn build_tx(cfg: &Cfg, from: Address, data: Bytes, nonce: Option<u64>, chain_id: u64, hops: usize) -> TransactionRequest {
    build_tx_gas(cfg, from, data, nonce, chain_id, hops, cfg.gas_limit_base + cfg.gas_limit_per_hop * hops as u64)
}

/// Istoto kako build_tx, no so EKSPLICITEN gas limit (od eth_estimateGas + buffer).
fn build_tx_gas(cfg: &Cfg, from: Address, data: Bytes, nonce: Option<u64>, chain_id: u64, hops: usize, gas: u64) -> TransactionRequest {
    let _ = hops;
    let mut tx = TransactionRequest::default()
        .from(from)
        .to(cfg.contract)
        .input(data.into())
        .gas_limit(gas)
        .max_fee_per_gas(cfg.max_fee_wei)
        .max_priority_fee_per_gas(cfg.priority_wei);
    if let Some(n) = nonce {
        tx = tx.nonce(n);
    }
    tx.chain_id = Some(chain_id);
    tx
}

fn short(s: &str) -> String {
    s.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selector_matches_contract() {
        // FlashArbBase.sol v2: executeArb(bool,uint256 borrowAmount,uint256 minProfit,Swap[],uint256 deadline)
        let sig = "executeArb(bool,uint256,uint256,(uint8,uint8,address,address,address,uint24,int24,address,uint256,uint160)[],uint256)";
        let want = &alloy::primitives::keccak256(sig.as_bytes())[..4];
        assert_eq!(executeArbCall::SELECTOR, want);
    }

    /// Regresija za "missing properties: nonce": tx mora da se potpishe lokalno bez RPC.
    #[tokio::test]
    async fn tx_signs_without_missing_fields() {
        use alloy::network::TransactionBuilder;
        std::env::remove_var("ARB_CONTRACT");
        let cfg = Cfg::from_env().unwrap();
        let signer = PrivateKeySigner::random();
        let wallet = EthereumWallet::from(signer.clone());
        let tx = build_tx(&cfg, signer.address(), Bytes::from(vec![0xfd, 0x2d, 0x4e, 0x97]), Some(7), 8453, 3);
        let env = tx.build(&wallet).await.expect("tx mora da se potpishe");
        use alloy::consensus::Transaction as _;
        assert_eq!(env.nonce(), 7);
        assert_eq!(env.chain_id(), Some(8453));
        assert_eq!(env.gas_limit(), 300_000 + 3 * 200_000);
    }
}