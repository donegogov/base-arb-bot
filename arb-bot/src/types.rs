use std::collections::HashMap;
use std::sync::{atomic::AtomicU64, Arc};

use alloy::primitives::{Address, B256, U256};
use serde::Deserialize;
use tokio::sync::{mpsc, RwLock};

pub type HttpProvider =
    alloy::providers::RootProvider<alloy::transports::http::Http<alloy::transports::http::Client>>;
pub type WsProvider = alloy::providers::RootProvider<alloy::pubsub::PubSubFrontend>;

/// WS_PENDING_LOGS=1 (default): Flashblocks `pendingLogs` (~200 ms, pred blokot da se zatvori).
/// WS_PENDING_LOGS=0: standarden `logs` (duri posle blok, ~2 s).
pub fn pending_logs_enabled() -> bool {
    !matches!(std::env::var("WS_PENDING_LOGS").as_deref(), Ok("0") | Ok("false"))
}

pub async fn subscribe_swaps(
    ws: &WsProvider,
    filter: &alloy::rpc::types::Filter,
) -> anyhow::Result<alloy::pubsub::Subscription<alloy::rpc::types::Log>> {
    use alloy::providers::Provider;
    if pending_logs_enabled() {
        // BAG FIX: javnite node-ovi (publicnode, 1rpc...) NE poddrzhuvaat Alchemy-specificniot
        // "pendingLogs". Porano toa frlashe greshka -> WS supervisor-ot beshe mrtov.
        // Sega: probaj pendingLogs, pa avtomatski padni na standardniot "logs" (po blok, ~2 s).
        match ws.subscribe(("pendingLogs", filter.clone())).await {
            Ok(sub) => {
                tracing::info!("WS: pendingLogs (Flashblocks) aktiviran", );
                Ok(sub)
            }
            Err(e) => {
                tracing::warn!(
                    "WS: pendingLogs ne e poddrzhan ({}); prefrlam na standardni 'logs' (po blok, ~2s)",
                    e.to_string().chars().take(120).collect::<String>()
                );
                Ok(ws.subscribe_logs(filter).await?)
            }
        }
    } else {
        Ok(ws.subscribe_logs(filter).await?)
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ─────────────────────────── JSON (pools_with_routes.json) ───────────────────────────
// JSON kluchevite se camelCase -> rename_all. Polinja koi mozhe da fali/null = Option.

fn zero_str() -> String {
    "0".to_string()
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TokenJson {
    pub addr: String,
    pub sym: Option<String>,
    pub dec: Option<u8>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PoolJson {
    pub idx: usize,
    pub pool: String, // V3: adresa (42 znaci), V4: poolId bytes32 (66 znaci)
    pub dex_id: String,
    pub kind: String, // uni_v3 | pancake_v3 | slipstream | uni_v4
    pub state_chain_adapter: String,

    pub token0_idx: usize, // canonical (native ETH -> WETH idx)
    pub token1_idx: usize,
    pub token0_addr: String, // raw (0x0 = native ETH) — za V4 PoolKey
    pub token1_addr: String,
    pub dec0: u8,
    pub dec1: u8,
    pub t0_native: bool,
    pub t1_native: bool,

    pub effective_fee: Option<u32>, // null za dynFee
    pub static_base_fee: u32,
    pub fee_raw: u32,
    pub last_known_fee: Option<u32>,
    pub protocol_fee: Option<u32>,
    pub dyn_fee: bool,
    pub has_hooks: bool,
    pub swap_hooks: bool,
    pub hooks_address: Option<String>,
    pub pool_class: String,

    pub sqrt_price_x96: String,
    pub liquidity: String,
    pub tick: i32,
    pub tick_spacing: Option<i32>,
    /// V2 / V3Hybrid rezervi (string wei). Fali kaj V3/V4 -> default "0".
    #[serde(default = "zero_str")]
    pub reserve0: String,
    #[serde(default = "zero_str")]
    pub reserve1: String,

    pub tvl_usd: f64,
    pub volume24h: f64,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RouteJson {
    pub token_path: Vec<usize>,
    pub pool_path: Vec<usize>,
    pub zero_for_one: Vec<u8>, // 1 = token0 -> token1 (JSON dava 0/1, ne bool)
    pub hops: u8,
    pub unwrap_at_start: bool,
    pub wrap_at_end: bool,
    pub complexity: u8, // 0 static, 1 dynFee, 2 swap-hooks
    pub has_dyn_fee: bool,
    pub has_hooks: bool, // swap-hooks: matematika ne e dovolna, treba quoter
    pub all_static: bool,
    pub score: f64,
    pub min_tvl: f64,
    pub total_volume: f64,
    pub total_tvl: f64,
}

#[derive(Debug, Deserialize)]
pub struct DataJson {
    #[serde(rename = "TOKENS")]
    pub tokens: Vec<TokenJson>,
    #[serde(rename = "POOLS")]
    pub pools: Vec<PoolJson>,
    #[serde(rename = "ROUTES")]
    pub routes: Vec<RouteJson>,
    #[serde(rename = "WETH_IDX")]
    pub weth_idx: usize,
    #[serde(rename = "MAX_HOPS")]
    pub max_hops: u8,
    #[serde(rename = "MIN_HOPS")]
    pub min_hops: u8,
}

// ─────────────────────────── Runtime ───────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adapter {
    V3,
    V4PoolManager,
    /// V2 / Solidly constant product (Uni V2, Sushi, Baseswap, Aerodrome V2, ...).
    /// State = reserve0/reserve1 (od getReserves()), NEMA sqrtPrice/liquidity/tick.
    V2,
    /// HIBRID: V3-swap ABI (swap(address,bool,int256,uint160,bytes)) + V2-style state
    /// (getReserves() namesto slot0()). Primer: Hydrex CLAMM, Quickswap V3.
    /// State: reserve0/reserve1 + liquidity (CLAMM L) + fee + tickSpacing.
    V3Hybrid,
}

#[derive(Debug, Clone)]
pub struct PoolState {
    pub idx: usize, // MORA da e ednakov na pozicijata vo Vec<PoolState> (pool_path indeksira direktno)
    pub pool_addr: Address, // V3; za V4 = Address::ZERO
    pub pool_id: B256,      // V4; za V3 = B256::ZERO
    pub pool_str: String,   // lowercase (adresa ili poolId)
    pub adapter: Adapter,
    pub kind: String,
    pub token0_idx: usize,
    pub token1_idx: usize,
    pub dec0: u8,
    pub dec1: u8,
    pub fee_raw: u32,
    pub effective_fee: Option<u32>,
    pub static_base_fee: u32,
    pub dyn_fee: bool,
    pub has_hooks: bool,
    pub swap_hooks: bool,
    pub hooks: Address, // V4 hook adresa (ZERO = nema)
    pub t0_native: bool,
    pub t1_native: bool,
    pub tick_spacing: i32, // 0 = nepoznat -> pool-ot se preskoknuva vo scan_arb
    // live:
    pub sqrt_price_x96: U256,
    pub liquidity: U256,
    pub tick: i32,
    pub last_known_fee: Option<u32>,
    pub protocol_fee: Option<u32>, // V4: dva 12-bitni dela (dolnite 12 = zeroForOne, gornite 12 = oneForZero)
    // V2 (constant product): rezervi vo najmalite edinici na token0/token1
    pub reserve0: U256,
    pub reserve1: U256,
    /// Statichka dlabochina (od generatorot, USD) — za dinamichen max vlez.
    pub tvl_usd: f64,
    pub updated_at: u64, // unix ms; 0 = nikogash osvezen
}

impl PoolState {
    /// LP fee vo ppm: static -> effective_fee, dyn -> last_known_fee.
    pub fn fee_ppm(&self) -> Option<u32> {
        let f = if self.dyn_fee { self.last_known_fee } else { self.effective_fee };
        f.filter(|&x| x < 1_000_000)
    }

    /// Vkupen swap fee vo ppm za dadena nasoka. V4: protocol fee se zema od vlezot DOPOLNITELNO
    /// na LP fee (total = pf + lp - pf*lp/1e6); V3/Slipstream: protocol fee e del od LP fee.
    pub fn swap_fee_ppm(&self, zero_for_one: bool) -> Option<u32> {
        let lp = self.fee_ppm()? as u64;
        if self.adapter != Adapter::V4PoolManager {
            return Some(lp as u32);
        }
        let pf_raw = self.protocol_fee.unwrap_or(0) as u64;
        let pf = if zero_for_one { pf_raw & 0xfff } else { (pf_raw >> 12) & 0xfff }; // ppm (max 1000 = 0.1%)
        let total = pf + lp - pf * lp / 1_000_000;
        if total < 1_000_000 { Some(total as u32) } else { None }
    }

    /// Fee kako frakcija (za logovi / status).
    pub fn fee_for_math(&self) -> Option<f64> {
        self.fee_ppm().map(|f| f as f64 / 1_000_000.0)
    }

    /// Cena token1 per token0 (human units).
    pub fn price_1_per_0(&self) -> Option<f64> {
        let sqrt_f = u256_to_f64(self.sqrt_price_x96);
        let ratio = sqrt_f / 2f64.powi(96);
        let p = ratio * ratio * 10f64.powi(self.dec0 as i32 - self.dec1 as i32);
        if p.is_finite() && p > 0.0 { Some(p) } else { None }
    }
}

/// U256 -> f64 bez panika (gubi tochnost posle 53 bita, shto e ok za filter).
pub fn u256_to_f64(v: U256) -> f64 {
    let bits = v.bit_len();
    if bits <= 53 {
        v.to::<u64>() as f64
    } else {
        let shift = bits - 53;
        let high = (v >> shift).to::<u64>() as f64;
        high * 2f64.powi(shift as i32)
    }
}

/// Zaednichki podatoci za site tasks (main, ws_v3, ws_v4, multicall).
pub struct Ctx {
    pub pools: Arc<RwLock<Vec<PoolState>>>,
    pub routes: Arc<Vec<RouteJson>>,
    pub tokens: Arc<Vec<TokenJson>>,
    pub weth_idx: usize,
    pub addr_to_idx: HashMap<Address, usize>, // V3 / Slipstream / Pancake
    pub id_to_idx: HashMap<B256, usize>,      // V4 poolId
    pub reverse: Vec<Vec<u32>>,               // pool idx -> indeksi na ruti shto go sodrzhat
    pub last_event_ms: AtomicU64,             // za WS watchdog
    pub opp_tx: mpsc::UnboundedSender<crate::scan_arb::Opportunity>,
    /// HTTP provider — go koristime za "pre-scan refresh" na pool-ovite vo rutite
    /// shto gi zafatil WS event-ot (inaku skenirame so sostojba stara do 30s -> lazni arb).
    pub http: HttpProvider,
    /// Throttle za pre-scan refresh (ms). 0 = isklucheno.
    pub prescan_refresh_ms: u64,
    /// Posleden pre-scan refresh (unix ms) — sprecuva prechsta RPC povici.
    pub last_prescan_ms: AtomicU64,
    /// ADAPTIVEN skener target (wei): 1 centi baza, kachuva se po 1 centi ako
    /// SIM-ot (estimateGas) e preoptovaren, spushta se koga e relaksiran.
    pub sim_target_wei: AtomicU64,
    /// Vistinska cena na ETH vo centi (x100), osvezuvana na sekoi 30s.
    /// Se koristi za konverzija na ARB_NET_MIN_USD/MAX_USD vo ETH.
    pub eth_price_cents: AtomicU64,
}