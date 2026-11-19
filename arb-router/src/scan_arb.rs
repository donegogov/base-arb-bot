//! scan_arb.rs — brz scanner za zatvoreni ciklusi WETH -> ... -> WETH
//!
//! Kako raboti (2 fazi):
//!  1. FILTER (f64, ~desetici ns po ruta): sekoj hop (V3/Slipstream/Pancake/V4) vo tekovniot tick-opseg e
//!     constant-product so "virtuelni rezervi" (r0 = L/sqrtP, r1 = L*sqrtP) i fee. Takvi hop-ovi se
//!     komponiraat vo Mobius oblik  out(x) = a*x / (b + c*x), pa optimalniot vlez ima zatvorena formula:
//!         x* = ( sqrt(a*b/(1+phi)) - b ) / c        (phi = flash fee)
//!     Ako a/b <= 1+phi nema profit -> ruta otpadnuva bez nikakov loop.
//!  2. EKZAKTNO (U256/U512, samo za kandidati): se simulira swap hop po hop (Uniswap V3 formuli za swap
//!     vo ramkite na eden tick-opseg). Ako nekoj hop bi izlegol od opsegot (nema tick podatoci!), vlezot
//!     se namaluva (bisekcija) do najgolem izvodliv iznos.
//!
//! OGRANICUVANJE: opsegot e [floor(tick/ts)*ts, +ts] — bezbedno (likvidnosta e konstantna vnatre), no
//! potcenuva profit koga optimumot bara preminuvanje na tick-ovi. Rezultatot e PRE-FILTER: pred
//! isprakjanje sekogash potvrdi so quoter / eth_call. Hook-pool-ovi (swap hooks) se preskoknuvaat.

use std::sync::{Arc, OnceLock};

use alloy::primitives::{Uint, U256};
use tokio::sync::RwLock;

use crate::types::*;

type U512 = Uint<512, 8>;

const Q96_F: f64 = 79_228_162_514_264_337_593_543_950_336.0; // 2^96
const PPM: u64 = 1_000_000;

// ═══════════════════════════ CONFIG (env) ═══════════════════════════

#[derive(Debug, Clone)]
pub struct Config {
    /// Minimalen NETO profit (vo ETH) po gas i flash fee. ARB_MIN_PROFIT_ETH
    pub min_profit_eth: f64,
    /// Opseg na vlezen iznos (vo ETH). ARB_MIN_IN_ETH / ARB_MAX_IN_ETH
    pub min_in_eth: f64,
    pub max_in_eth: f64,
    /// Flash fee vo ppm (Balancer = 0, Aave ~ 500, flash swap = fee na pool). ARB_FLASH_FEE_PPM
    pub flash_fee_ppm: u32,
    /// Gas: cena i potrosuvacka. ARB_GAS_PRICE_GWEI, ARB_GAS_UNITS_BASE/PER_HOP/WRAP
    pub gas_price_gwei: f64,
    pub gas_units_base: f64,
    pub gas_units_per_hop: f64,
    pub gas_units_wrap: f64,
    /// Relativna margina vnatre od tick-opsegot (sqrt skala). ARB_RANGE_SAFETY
    pub range_safety: f64,
    /// Dozvoli rutи so swap-hooks (se oznacuvaat needs_quote=true). ARB_ALLOW_HOOKS=1
    pub allow_hooks: bool,
    /// Preskoknuvaj pool-ovi cij state e postar od ova (ms); 0 = iskluceno. ARB_MAX_STALE_MS
    pub max_stale_ms: u64,
    /// Kolku najdobri da se logiraat. ARB_TOP_N
    pub top_n: usize,
    /// Samo za prikaz na USD. ETH_PRICE_USD
    pub eth_price_usd: f64,
}

fn env_f64(k: &str, d: f64) -> f64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

impl Config {
    pub fn from_env() -> Self {
        Config {
            min_profit_eth: env_f64("ARB_MIN_PROFIT_ETH", 0.0001),
            min_in_eth: env_f64("ARB_MIN_IN_ETH", 0.001),
            max_in_eth: env_f64("ARB_MAX_IN_ETH", 50.0),
            flash_fee_ppm: env_f64("ARB_FLASH_FEE_PPM", 0.0) as u32,
            gas_price_gwei: env_f64("ARB_GAS_PRICE_GWEI", 0.02),
            gas_units_base: env_f64("ARB_GAS_UNITS_BASE", 150_000.0),
            gas_units_per_hop: env_f64("ARB_GAS_UNITS_PER_HOP", 130_000.0),
            gas_units_wrap: env_f64("ARB_GAS_UNITS_WRAP", 30_000.0),
            range_safety: env_f64("ARB_RANGE_SAFETY", 1e-6),
            allow_hooks: env_f64("ARB_ALLOW_HOOKS", 0.0) != 0.0,
            max_stale_ms: env_f64("ARB_MAX_STALE_MS", 0.0) as u64,
            top_n: env_f64("ARB_TOP_N", 5.0) as usize,
            eth_price_usd: env_f64("ETH_PRICE_USD", 0.0),
        }
    }
}

pub fn cfg() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(Config::from_env)
}

// ═══════════════════════════ OUTPUT ═══════════════════════════

#[derive(Debug, Clone)]
pub struct Opportunity {
    pub route_idx: usize,
    pub pools: Vec<usize>, // PoolState.idx po redosled
    pub hops: usize,
    pub amount_in: U256,  // wei WETH
    pub amount_out: U256, // wei WETH
    pub hop_amounts: Vec<U256>,
    pub gross_profit_eth: f64, // out - in - flash fee
    pub gas_cost_eth: f64,
    pub net_profit_eth: f64,
    pub net_profit_usd: f64,
    pub needs_quote: bool, // ruta ima swap-hooks -> obvezno quoter
    pub has_dyn_fee: bool,
    pub unwrap_at_start: bool,
    pub wrap_at_end: bool,
    pub found_at_ms: u64,
}

// ═══════════════════════════ ARITMETIKA ═══════════════════════════

fn widen(a: U256) -> U512 {
    let l = a.as_limbs();
    U512::from_limbs([l[0], l[1], l[2], l[3], 0, 0, 0, 0])
}

fn narrow(v: U512) -> Option<U256> {
    let l = v.as_limbs();
    if l[4] | l[5] | l[6] | l[7] != 0 {
        None
    } else {
        Some(U256::from_limbs([l[0], l[1], l[2], l[3]]))
    }
}

fn mul_div(a: U256, b: U256, d: U256) -> Option<U256> {
    if d == U256::ZERO {
        return None;
    }
    narrow(widen(a) * widen(b) / widen(d))
}

fn f64_to_u256(x: f64) -> U256 {
    if !x.is_finite() || x <= 0.0 {
        return U256::ZERO;
    }
    if x < 3.0e38 {
        return U256::from(x as u128);
    }
    let e = x.log2().floor() as i32 - 52;
    let m = (x / 2f64.powi(e)) as u64;
    U256::from(m) << (e as usize)
}

/// sqrt(1.0001^tick) * 2^96 vo f64 (greska ~1e-15 relativno — bezvazna sprema range_safety)
fn tick_sqrt_f64(tick: i32) -> f64 {
    1.0001f64.powf(tick as f64 / 2.0) * Q96_F
}

/// Bezbeden opseg [lo, hi] (sqrtPriceX96) vo koj likvidnosta e konstantna.
fn range_bounds(p: &PoolState, safety: f64) -> (U256, U256) {
    let ts = p.tick_spacing.max(1);
    let lower = p.tick.div_euclid(ts) * ts;
    let upper = lower + ts;
    let lo = tick_sqrt_f64(lower) * (1.0 + safety);
    let hi = tick_sqrt_f64(upper) * (1.0 - safety);
    (f64_to_u256(lo), f64_to_u256(hi))
}

/// Exact-in swap vnatre od tick-opseg (Uniswap V3 SwapMath, bez preminuvanje tick).
fn swap_exact_in(p: &PoolState, zfo: bool, fee_ppm: u32, amt_in: U256, lo: U256, hi: U256) -> Option<U256> {
    let l = p.liquidity;
    let s = p.sqrt_price_x96;
    if l == U256::ZERO || s == U256::ZERO || amt_in == U256::ZERO || fee_ppm as u64 >= PPM {
        return None;
    }
    let in_net = mul_div(amt_in, U256::from(PPM - fee_ppm as u64), U256::from(PPM))?;
    if in_net == U256::ZERO {
        return None;
    }
    let q96 = U256::from(1u8) << 96;

    if zfo {
        // token0 -> token1: sqrtP opagja
        // s_new = ceil( L*Q96*s / (L*Q96 + in_net*s) )
        let num1 = widen(l) << 96;
        let n = num1 * widen(s);
        let den = num1 + widen(in_net) * widen(s);
        let q = n / den;
        let s_new = narrow(if (n % den) == U512::ZERO { q } else { q + U512::from(1u8) })?;
        if s_new < lo || s_new >= s {
            return None;
        }
        mul_div(l, s - s_new, q96) // amount1 = L * (s - s_new) / Q96
    } else {
        // token1 -> token0: sqrtP raste
        let delta = mul_div(in_net, q96, l)?;
        let s_new = s.checked_add(delta)?;
        if s_new > hi || s_new <= s {
            return None;
        }
        // amount0 = L*Q96*(s_new - s) / (s_new*s)
        let n = (widen(l) << 96) * widen(s_new - s);
        let d = widen(s_new) * widen(s);
        narrow(n / d)
    }
}

// ═══════════════════════════ F64 MODEL (Mobius) ═══════════════════════════

type Mob = (f64, f64, f64); // out(x) = a*x / (b + c*x)

fn hop_model(p: &PoolState, zfo: bool, fee_ppm: u32) -> Option<Mob> {
    let l = u256_to_f64(p.liquidity);
    let s = u256_to_f64(p.sqrt_price_x96) / Q96_F;
    if !(l > 0.0) || !(s > 0.0) || fee_ppm as u64 >= PPM {
        return None;
    }
    let gamma = (PPM - fee_ppm as u64) as f64 / PPM as f64;
    let (r_in, r_out) = if zfo { (l / s, l * s) } else { (l * s, l / s) };
    Some((gamma * r_out, r_in, gamma))
}

fn compose(f: Mob, g: Mob) -> Mob {
    // g(f(x))
    let (a, b, c) = f;
    let (a2, b2, c2) = g;
    (a2 * a, b2 * b, b2 * c + c2 * a)
}

// ═══════════════════════════ ROUTE LOGIKA ═══════════════════════════

/// Proveri pool + nasoka. Vrakja (zfo, fee_ppm) ili None ako pool-ot ne e upotrebliv.
fn hop_inputs(p: &PoolState, t_in: usize, t_out: usize, now: u64, c: &Config) -> Option<(bool, u32)> {
    if p.updated_at == 0 || p.liquidity == U256::ZERO || p.sqrt_price_x96 == U256::ZERO || p.tick_spacing <= 0 {
        return None;
    }
    if c.max_stale_ms > 0 && now.saturating_sub(p.updated_at) > c.max_stale_ms {
        return None;
    }
    let zfo = if p.token0_idx == t_in && p.token1_idx == t_out {
        true
    } else if p.token1_idx == t_in && p.token0_idx == t_out {
        false
    } else {
        return None;
    };
    Some((zfo, p.swap_fee_ppm(zfo)?))
}

struct ExactHop<'a> {
    p: &'a PoolState,
    zfo: bool,
    fee: u32,
    lo: U256,
    hi: U256,
}

fn simulate(hops: &[ExactHop], x: U256) -> Option<(U256, Vec<U256>)> {
    let mut cur = x;
    let mut v = Vec::with_capacity(hops.len());
    for h in hops {
        cur = swap_exact_in(h.p, h.zfo, h.fee, cur, h.lo, h.hi)?;
        v.push(cur);
    }
    Some((cur, v))
}

fn simulate_ok(hops: &[ExactHop], x: U256) -> bool {
    let mut cur = x;
    for h in hops {
        match swap_exact_in(h.p, h.zfo, h.fee, cur, h.lo, h.hi) {
            Some(o) => cur = o,
            None => return false,
        }
    }
    true
}

/// Najgolem x vo [lo, hi] za koj site hop-ovi ostanuvaat vo tick-opsegot (izvodlivosta e monotona).
fn max_feasible(hops: &[ExactHop], mut lo: U256, mut hi: U256) -> Option<U256> {
    if !simulate_ok(hops, lo) {
        return None;
    }
    for _ in 0..96 {
        if hi <= lo + U256::from(1u8) {
            break;
        }
        let mid = (lo + hi) >> 1;
        if simulate_ok(hops, mid) {
            lo = mid;
        } else {
            hi = mid;
        }
        if (hi - lo) * U256::from(1_000_000u32) < hi {
            break;
        }
    }
    Some(lo)
}

pub fn scan_sync(
    pools: &[PoolState],
    routes: &[RouteJson],
    affected: &[u32],
    weth_idx: usize,
    now: u64,
    c: &Config,
) -> Vec<Opportunity> {
    let mut out: Vec<Opportunity> = Vec::new();
    let phi = c.flash_fee_ppm as f64 / PPM as f64;
    let min_in = c.min_in_eth * 1e18;
    let max_in = (c.max_in_eth * 1e18).max(min_in);
    let gas_price_eth = c.gas_price_gwei * 1e-9;

    for &ri in affected {
        let ri = ri as usize;
        let Some(r) = routes.get(ri) else { continue };
        let n = r.pool_path.len();
        if n < 2 || r.token_path.len() != n + 1 || r.token_path[0] != weth_idx || r.token_path[n] != weth_idx {
            continue;
        }
        if r.has_hooks && !c.allow_hooks {
            continue;
        }

        // ── FAZA 1: f64 Mobius filter ──
        let mut model: Option<Mob> = None;
        let mut ok = true;
        for i in 0..n {
            let Some(p) = pools.get(r.pool_path[i]) else { ok = false; break };
            let Some((zfo, fee)) = hop_inputs(p, r.token_path[i], r.token_path[i + 1], now, c) else { ok = false; break };
            let Some(m) = hop_model(p, zfo, fee) else { ok = false; break };
            model = Some(match model {
                None => m,
                Some(prev) => compose(prev, m),
            });
        }
        if !ok {
            continue;
        }
        let Some((a, b, cc)) = model else { continue };
        if !(a.is_finite() && b.is_finite() && cc.is_finite()) || b <= 0.0 || cc <= 0.0 {
            continue;
        }
        if a / b <= 1.0 + phi {
            continue; // spot proizvod posle fee <= 1 -> nema arbitraza
        }
        let x_star = (a.sqrt() * b.sqrt() / (1.0 + phi).sqrt() - b) / cc;
        let x = x_star.clamp(min_in, max_in);
        if !(x >= 1.0) {
            continue;
        }

        let wrap_extra = if r.unwrap_at_start || r.wrap_at_end { c.gas_units_wrap } else { 0.0 };
        let gas_eth = (c.gas_units_base + c.gas_units_per_hop * n as f64 + wrap_extra) * gas_price_eth;
        let model_profit_eth = (a * x / (b + cc * x) - x * (1.0 + phi)) / 1e18;
        if model_profit_eth - gas_eth < c.min_profit_eth {
            continue; // f64 modelot e gorna granica (bez tick-limit) -> bezbedno otpaganje
        }

        // ── FAZA 2: ekzaktna simulacija ──
        let mut hops: Vec<ExactHop> = Vec::with_capacity(n);
        for i in 0..n {
            let p = &pools[r.pool_path[i]];
            let (zfo, fee) = match hop_inputs(p, r.token_path[i], r.token_path[i + 1], now, c) {
                Some(v) => v,
                None => {
                    hops.clear();
                    break;
                }
            };
            let (lo, hi) = range_bounds(p, c.range_safety);
            hops.push(ExactHop { p, zfo, fee, lo, hi });
        }
        if hops.len() != n {
            continue;
        }

        let x_u = f64_to_u256(x);
        let x_fin = if simulate_ok(&hops, x_u) {
            x_u
        } else {
            match max_feasible(&hops, f64_to_u256(min_in).max(U256::from(1u8)), x_u) {
                Some(v) => v,
                None => continue,
            }
        };
        let Some((amt_out, hop_amounts)) = simulate(&hops, x_fin) else { continue };

        let flash_fee = x_fin * U256::from(c.flash_fee_ppm) / U256::from(PPM);
        let cost = x_fin + flash_fee;
        if amt_out <= cost {
            continue;
        }
        let gross_eth = u256_to_f64(amt_out - cost) / 1e18;
        let net_eth = gross_eth - gas_eth;
        if net_eth < c.min_profit_eth {
            continue;
        }

        out.push(Opportunity {
            route_idx: ri,
            pools: r.pool_path.iter().map(|&i| pools[i].idx).collect(),
            hops: n,
            amount_in: x_fin,
            amount_out: amt_out,
            hop_amounts,
            gross_profit_eth: gross_eth,
            gas_cost_eth: gas_eth,
            net_profit_eth: net_eth,
            net_profit_usd: net_eth * c.eth_price_usd,
            needs_quote: r.has_hooks,
            has_dyn_fee: r.has_dyn_fee,
            unwrap_at_start: r.unwrap_at_start,
            wrap_at_end: r.wrap_at_end,
            found_at_ms: now,
        });
    }

    out.sort_by(|x, y| y.net_profit_eth.partial_cmp(&x.net_profit_eth).unwrap_or(std::cmp::Ordering::Equal));
    out
}

// ═══════════════════════════ ASYNC API (za ws_v3 / ws_v4 / main) ═══════════════════════════

fn log_top(found: &[Opportunity], c: &Config) {
    for o in found.iter().take(c.top_n) {
        tracing::info!(
            "ARB route={} hops={} in={:.6} ETH net={:.6} ETH (${:.2}) quote={} dynFee={} pools={:?}",
            o.route_idx,
            o.hops,
            u256_to_f64(o.amount_in) / 1e18,
            o.net_profit_eth,
            o.net_profit_usd,
            o.needs_quote,
            o.has_dyn_fee,
            o.pools
        );
    }
}

/// Povikuvaj po sekoj Swap event so `affected` = rutite koi go dopiraat toj pool.
pub async fn scan_arb(
    pools: &Arc<RwLock<Vec<PoolState>>>,
    routes: &Arc<Vec<RouteJson>>,
    _tokens: &Arc<Vec<TokenJson>>,
    affected: &[u32],
    weth_idx: usize,
) -> Vec<Opportunity> {
    let c = cfg();
    let found = {
        let g = pools.read().await;
        scan_sync(g.as_slice(), routes.as_slice(), affected, weth_idx, now_ms(), c)
    };
    log_top(&found, c);
    found
}

/// Skenira SITE ruti (posle multicall refresh / kako fallback koga WS e tivok).
pub async fn scan_all(
    pools: &Arc<RwLock<Vec<PoolState>>>,
    routes: &Arc<Vec<RouteJson>>,
    weth_idx: usize,
) -> Vec<Opportunity> {
    let c = cfg();
    let all: Vec<u32> = (0..routes.len() as u32).collect();
    let found = {
        let g = pools.read().await;
        scan_sync(g.as_slice(), routes.as_slice(), &all, weth_idx, now_ms(), c)
    };
    log_top(&found, c);
    found
}

/// Povikaj po update na pool: skenira samo rutite shto go dopiraat i go isprakja najdobriot kon `opp_tx`.
pub async fn scan_pool(ctx: &Ctx, pool_idx: usize) {
    let Some(affected) = ctx.reverse.get(pool_idx) else { return };
    if affected.is_empty() {
        return;
    }
    let found = scan_arb(&ctx.pools, &ctx.routes, &ctx.tokens, affected, ctx.weth_idx).await;
    if let Some(best) = found.into_iter().next() {
        let _ = ctx.opp_tx.send(best);
    }
}

// ═══════════════════════════ TESTOVI ═══════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, B256};

    fn pool(idx: usize, price_raw: f64, l: f64, fee: u32, ts: i32) -> PoolState {
        let tick = (price_raw.ln() / 1.0001f64.ln()).floor() as i32;
        PoolState {
            idx,
            pool_addr: Address::ZERO,
            pool_id: B256::ZERO,
            pool_str: format!("0x{idx}"),
            adapter: Adapter::V3,
            kind: "uni_v3".into(),
            token0_idx: 0,
            token1_idx: 1,
            dec0: 18,
            dec1: 6,
            fee_raw: fee,
            effective_fee: Some(fee),
            static_base_fee: fee,
            dyn_fee: false,
            has_hooks: false,
            swap_hooks: false,
            hooks: Address::ZERO,
            t0_native: false,
            t1_native: false,
            tick_spacing: ts,
            sqrt_price_x96: f64_to_u256(price_raw.sqrt() * Q96_F),
            liquidity: f64_to_u256(l),
            tick,
            last_known_fee: None,
            protocol_fee: None,
            updated_at: 1,
        }
    }

    fn route() -> RouteJson {
        RouteJson {
            token_path: vec![0, 1, 0],
            pool_path: vec![1, 0], // WETH->USDC na skapiot pool (idx1), USDC->WETH na evtiniot (idx0)
            zero_for_one: vec![1, 0],
            hops: 2,
            unwrap_at_start: false,
            wrap_at_end: false,
            complexity: 0,
            has_dyn_fee: false,
            has_hooks: false,
            all_static: true,
            score: 0.0,
            min_tvl: 0.0,
            total_volume: 0.0,
            total_tvl: 0.0,
        }
    }

    fn test_cfg() -> Config {
        Config {
            min_profit_eth: 0.0,
            min_in_eth: 0.001,
            max_in_eth: 100.0,
            flash_fee_ppm: 0,
            gas_price_gwei: 0.0,
            gas_units_base: 0.0,
            gas_units_per_hop: 0.0,
            gas_units_wrap: 0.0,
            range_safety: 1e-6,
            allow_hooks: false,
            max_stale_ms: 0,
            top_n: 5,
            eth_price_usd: 3000.0,
        }
    }

    // 3000 vs 3030 USDC/WETH; L ~ 1000 WETH virtualna rezerva
    fn two_pools(ts: i32) -> Vec<PoolState> {
        let l = 5.477e16;
        vec![pool(0, 3000e6 / 1e18, l, 500, ts), pool(1, 3030e6 / 1e18, l, 500, ts)]
    }

    #[test]
    fn finds_profit_wide_range() {
        let pools = two_pools(2000);
        let routes = vec![route()];
        let found = scan_sync(&pools, &routes, &[0], 0, 0, &test_cfg());
        assert_eq!(found.len(), 1, "treba da najde ruta");
        let o = &found[0];
        assert!(o.amount_out > o.amount_in);
        assert_eq!(o.hop_amounts.len(), 2);
        assert!(o.net_profit_eth > 0.0);
        // teorija: gap ~0.9% (1% minus 2x0.05% fee), rezervi ~1000 ETH -> x ~ R*gap/4 ~ 2.25 ETH,
        // profit ~ x*gap/2 ~ 0.010 ETH
        assert!(o.net_profit_eth > 0.008 && o.net_profit_eth < 0.0115, "net={}", o.net_profit_eth);
        let in_eth = u256_to_f64(o.amount_in) / 1e18;
        assert!(in_eth > 1.8 && in_eth < 2.7, "in={in_eth}");
    }

    #[test]
    fn narrow_range_caps_trade() {
        let wide = scan_sync(&two_pools(2000), &[route()], &[0], 0, 0, &test_cfg());
        let narrow = scan_sync(&two_pools(10), &[route()], &[0], 0, 0, &test_cfg());
        assert_eq!(wide.len(), 1);
        if let Some(n) = narrow.first() {
            assert!(n.amount_in < wide[0].amount_in, "uzok opseg mora da go ogranici vlezot");
        }
    }

    #[test]
    fn no_profit_when_prices_equal() {
        let l = 5.477e16;
        let pools = vec![pool(0, 3000e6 / 1e18, l, 500, 2000), pool(1, 3000e6 / 1e18, l, 500, 2000)];
        assert!(scan_sync(&pools, &[route()], &[0], 0, 0, &test_cfg()).is_empty());
    }

    #[test]
    fn skips_hooks_and_missing_dyn_fee() {
        let mut r = route();
        r.has_hooks = true;
        assert!(scan_sync(&two_pools(2000), &[r], &[0], 0, 0, &test_cfg()).is_empty());

        let mut pools = two_pools(2000);
        pools[0].dyn_fee = true; // last_known_fee = None
        assert!(scan_sync(&pools, &[route()], &[0], 0, 0, &test_cfg()).is_empty());
    }

    #[test]
    fn exact_matches_model_for_small_trade() {
        let pools = two_pools(2000);
        let (lo, hi) = range_bounds(&pools[1], 1e-6);
        let x = U256::from(10u64).pow(U256::from(18u64)); // 1 ETH (izlezot e ~3e9 raw USDC -> zaokruzuvanje < 1e-9)
        let out = swap_exact_in(&pools[1], true, 500, x, lo, hi).unwrap();
        let (a, b, c) = hop_model(&pools[1], true, 500).unwrap();
        let model = a * 1e18 / (b + c * 1e18);
        let rel = (u256_to_f64(out) - model).abs() / model;
        assert!(rel < 1e-8, "rel={rel}");
    }

    #[test]
    fn v4_protocol_fee_adds_to_lp_fee() {
        let mut p = pool(0, 3000e6 / 1e18, 1e18, 3000, 60);
        p.adapter = Adapter::V4PoolManager;
        p.protocol_fee = Some((500 << 12) | 1000); // dolni 12 = zfo 0.1%, gorni 12 = ofz 0.05%
        assert_eq!(p.swap_fee_ppm(true), Some(1000 + 3000 - 3));
        assert_eq!(p.swap_fee_ppm(false), Some(500 + 3000 - 1));
        p.adapter = Adapter::V3;
        assert_eq!(p.swap_fee_ppm(true), Some(3000));
    }

    #[test]
    fn helpers() {
        assert_eq!(f64_to_u256(2f64.powi(100)), U256::from(1u8) << 100);
        assert_eq!(mul_div(U256::from(10u8), U256::from(3u8), U256::from(4u8)), Some(U256::from(7u8)));
        assert_eq!(mul_div(U256::MAX, U256::MAX, U256::from(1u8)), None);
    }
}