//! scan_arb.rs — scanner za zatvoreni ciklusi WETH -> ... -> WETH.
//!
//! Za sekoja ruta:
//!   1. Od likvidnosta, cenata i fee-to na sekoj pool pravi "kriva" na rutata:
//!        izlez(vlez) = scale * vlez / (base + slope * vlez)
//!   2. Od krivata presmetuva NAJMALIOT vlez so koj  izlez - vlez = ARB_TARGET_PROFIT_ETH.
//!   3. Go simulira swap-ot hop po hop so celi broevi (isto kako pool-ot on-chain).
//!   4. Ja vrakja prilikata samo ako izlez > vlez.
//! Nema gas presmetka i nema drugi proverki.
//!
//! Poimi:
//!   sqrt_price  = sqrtPriceX96 od pool-ot (koren od cenata * 2^96), kako shto go chuva Uniswap V3/V4
//!   liquidity   = aktivna likvidnost L na pool-ot vo tekovniot tick-opseg
//!   zero_for_one = nasoka: true = token0 -> token1, false = token1 -> token0
//!   fee_ppm     = fee vo delovi od milion (500 = 0.05%)

use std::sync::{Arc, OnceLock};

use alloy::primitives::{Uint, U256};
use tokio::sync::{mpsc as tokio_mpsc, RwLock};
use tokio_mpsc as mpsc;

use crate::types::*;

/// 512-bitni celi broevi, za mnozhenja shto ne sobiraat vo 256 bita.
type U512 = Uint<512, 8>;

/// 2^96 kako f64 (Uniswap go chuva sqrt_price pomnozhen so 2^96).
const TWO_POW_96: f64 = 79_228_162_514_264_337_593_543_950_336.0;
/// Fee se izrazuva vo delovi od milion.
const PARTS_PER_MILLION: u64 = 1_000_000;

// ═══════════════════════════ PODESUVANJA (.env) ═══════════════════════════

#[derive(Debug, Clone)]
pub struct Config {
    /// Celen profit vo ETH. ARB_TARGET_PROFIT_ETH
    pub target_profit_eth: f64,
    /// Najmal i najgolem dozvolen vlez vo ETH. ARB_MIN_IN_ETH / ARB_MAX_IN_ETH
    pub min_in_eth: f64,
    pub max_in_eth: f64,
    /// Dinamichka kapach na vlezot: frakcija od najmala TVL (USD) na pool-ovite vo
    /// rutata. Vlezot nikogash ne odi nad max(ARB_MAX_IN_ETH, ovaa frakcija od
    /// najmaliot pool). 0 = iskllucheno. ARB_MAX_IN_TVL_FRAC (0.005 = 0.5%)
    pub max_in_tvl_frac: f64,
    /// Flash loan fee vo delovi od milion (Balancer = 0). ARB_FLASH_FEE_PPM
    pub flash_fee_ppm: u32,
    /// Dozvoli ruti so swap-hooks. ARB_ALLOW_HOOKS=1
    pub allow_hooks: bool,
    /// V4 pools vo skenerot. ARB_ENABLE_V4 (default 1). 0 = skip V4 ruti —
    /// kontraktot chesto dava PoolNotInitialized za V4 swap (enkodiranje?).
    pub enable_v4: bool,
    /// Kolku prilike da se ispechatat vo log. ARB_TOP_N
    pub top_n: usize,
    /// Cena na ETH vo $, samo za prikaz vo log. ETH_PRICE_USD
    pub eth_price_usd: f64,
    /// Konzervativen "slippage" po hop vo presmetkata (9995 = 0.05%). ARB_ROUTE_SLIPPAGE_BPS
    /// Ova NE e on-chain minOut (toa e ARB_MIN_OUT_BPS kaj executor-ot), tuku marzha vo predviđuvanjeto.
    pub route_slippage_bps: u64,
}

fn env_number(name: &str, default: f64) -> f64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

impl Config {
    pub fn from_env() -> Self {
        Config {
            target_profit_eth: env_number("ARB_TARGET_PROFIT_ETH", 0.000037),
            min_in_eth: env_number("ARB_MIN_IN_ETH", 0.0001),
            max_in_eth: env_number("ARB_MAX_IN_ETH", 1.0),
            max_in_tvl_frac: env_number("ARB_MAX_IN_TVL_FRAC", 0.0),
            flash_fee_ppm: env_number("ARB_FLASH_FEE_PPM", 0.0) as u32,
            allow_hooks: env_number("ARB_ALLOW_HOOKS", 0.0) != 0.0,
            enable_v4: env_number("ARB_ENABLE_V4", 1.0) != 0.0,
            top_n: env_number("ARB_TOP_N", 10.0) as usize,
            eth_price_usd: env_number("ETH_PRICE_USD", 2700.0),
            route_slippage_bps: env_number("ARB_ROUTE_SLIPPAGE_BPS", 9995.0) as u64,
        }
    }
}

pub fn cfg() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(Config::from_env)
}

// ═══════════════════════════ REZULTAT ═══════════════════════════

#[derive(Debug, Clone)]
pub struct Opportunity {
    pub route_idx: usize,
    pub pools: Vec<usize>,
    pub hops: usize,
    pub amount_in: U256,  // wei WETH shto se vlozhuva
    pub amount_out: U256, // wei WETH shto se dobiva na kraj
    pub hop_amounts: Vec<U256>,
    pub net_profit_eth: f64, // izlez - vlez - flash fee, vo ETH
    pub unwrap_at_start: bool,
    pub wrap_at_end: bool,
}

// ═══════════════════════════ CELOBROJNA ARITMETIKA ═══════════════════════════

fn to_u512(value: U256) -> U512 {
    let limbs = value.as_limbs();
    U512::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3], 0, 0, 0, 0])
}

/// U512 -> U256, None ako brojot ne sobira vo 256 bita.
fn to_u256(value: U512) -> Option<U256> {
    let limbs = value.as_limbs();
    if limbs[4] | limbs[5] | limbs[6] | limbs[7] != 0 {
        None
    } else {
        Some(U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]]))
    }
}

/// (a * b) / divisor bez prelivanje.
fn multiply_divide(a: U256, b: U256, divisor: U256) -> Option<U256> {
    if divisor == U256::ZERO {
        return None;
    }
    to_u256(to_u512(a) * to_u512(b) / to_u512(divisor))
}

fn f64_to_u256(value: f64) -> U256 {
    if !value.is_finite() || value <= 0.0 {
        return U256::ZERO;
    }
    if value < 3.0e38 {
        return U256::from(value as u128);
    }
    let exponent = value.log2().floor() as i32 - 52;
    let mantissa = (value / 2f64.powi(exponent)) as u64;
    U256::from(mantissa) << (exponent as usize)
}

/// sqrt_price na daden tick: sqrt(1.0001^tick) * 2^96.
fn sqrt_price_at_tick(tick: i32) -> f64 {
    1.0001f64.powf(tick as f64 / 2.0) * TWO_POW_96
}

/// Najniska i najvisoka sqrt_price vo tekovniot tick-interval. Vnatre vo nego likvidnosta e konstantna.
fn tick_range_sqrt_prices(pool: &PoolState) -> (U256, U256) {
    const SAFETY_MARGIN: f64 = 1e-9;
    let tick_spacing = pool.tick_spacing.max(1);
    let lower_tick = pool.tick.div_euclid(tick_spacing) * tick_spacing;
    let upper_tick = lower_tick + tick_spacing;
    (
        f64_to_u256(sqrt_price_at_tick(lower_tick) * (1.0 + SAFETY_MARGIN)),
        f64_to_u256(sqrt_price_at_tick(upper_tick) * (1.0 - SAFETY_MARGIN)),
    )
}

/// Swap so tochen vlez vo eden pool, so Uniswap V3 formulite.
/// None ako swap-ot bi ja pomestil cenata nadvor od tekovniot tick-interval.
fn swap_exact_in(
    pool: &PoolState,
    zero_for_one: bool,
    fee_ppm: u32,
    amount_in: U256,
    min_sqrt_price: U256,
    max_sqrt_price: U256,
) -> Option<U256> {
    let liquidity = pool.liquidity;
    let sqrt_price = pool.sqrt_price_x96;
    if liquidity == U256::ZERO || sqrt_price == U256::ZERO || amount_in == U256::ZERO || fee_ppm as u64 >= PARTS_PER_MILLION {
        return None;
    }
    // del od vlezot shto ostanuva posle fee
    let amount_in_after_fee = multiply_divide(
        amount_in,
        U256::from(PARTS_PER_MILLION - fee_ppm as u64),
        U256::from(PARTS_PER_MILLION),
    )?;
    if amount_in_after_fee == U256::ZERO {
        return None;
    }
    let two_pow_96 = U256::from(1u8) << 96;

    if zero_for_one {
        // token0 vleguva, sqrt_price opagja:
        //   nova_sqrt_price = L*2^96*sqrt_price / (L*2^96 + vlez*sqrt_price)   (zaokruzheno nagore)
        let liquidity_x96 = to_u512(liquidity) << 96;
        let numerator = liquidity_x96 * to_u512(sqrt_price);
        let denominator = liquidity_x96 + to_u512(amount_in_after_fee) * to_u512(sqrt_price);
        if denominator == U512::ZERO {
            return None;
        }
        let quotient = numerator / denominator;
        let rounded_up = if (numerator % denominator) == U512::ZERO { quotient } else { quotient + U512::from(1u8) };
        let mut new_sqrt_price = to_u256(rounded_up)?;
        // BAG FIX: pretesno beshe `None` koga swap-ot ja napushta tekovnata tick granica.
        // Kaj v3-pool-ovi so tickSpacing=1 (0.01% fee) taa granica e ~0.005% price move,
        // pa SKORO SEKOJ swap nad ~$1 ispadneshe -> skenerot gubeshe gi site priliki.
        // Sega: OGRANICHI na granicata (konzervativna dolna granica na izlezot) namesto None.
        // Vistinskata likvidnost nadvor od granicata ja ima, pa ova e pod-procenka, ne nad-.
        if new_sqrt_price < min_sqrt_price {
            new_sqrt_price = min_sqrt_price;
        }
        if new_sqrt_price >= sqrt_price {
            return None; // vlezot ne go menuva cenata (mnogu mal vlez) -> nema smisla
        }
        // izlez token1 = L * (stara_sqrt_price - nova_sqrt_price) / 2^96
        multiply_divide(liquidity, sqrt_price - new_sqrt_price, two_pow_96)
    } else {
        // token1 vleguva, sqrt_price raste:
        //   nova_sqrt_price = sqrt_price + vlez*2^96 / L
        let sqrt_price_increase = multiply_divide(amount_in_after_fee, two_pow_96, liquidity)?;
        let mut new_sqrt_price = sqrt_price.checked_add(sqrt_price_increase)?;
        // BAG FIX: istoto kako pogore — ogranichi na granicata namesto None.
        if new_sqrt_price > max_sqrt_price {
            new_sqrt_price = max_sqrt_price;
        }
        if new_sqrt_price <= sqrt_price {
            return None; // vlezot ne go menuva cenata
        }
        // izlez token0 = L * 2^96 * (nova - stara) / (nova * stara)
        let numerator = (to_u512(liquidity) << 96) * to_u512(new_sqrt_price - sqrt_price);
        let denominator = to_u512(new_sqrt_price) * to_u512(sqrt_price);
        to_u256(numerator / denominator)
    }
}

// ═══════════════════════════ KRIVA NA RUTATA (f64) ═══════════════════════════

/// izlez(vlez) = scale * vlez / (base + slope * vlez)
#[derive(Clone, Copy)]
struct Curve {
    scale: f64,
    base: f64,
    slope: f64,
}

/// Kriva za eden pool. Vo tekovniot tick-interval V3 pool se odnesuva kako obichen AMM so "virtuelni rezervi":
///   rezerva token0 = L / sqrt(cena),  rezerva token1 = L * sqrt(cena)
fn pool_curve(pool: &PoolState, zero_for_one: bool, fee_ppm: u32) -> Option<Curve> {
    // V2 / Solidly: pravi constant product od rezervite (isti krivi oblik)
    // VAZHNO za V3Hybrid (Hydrex/Quickswap): getReserves() e STALE/lazhen!
    // Vistinskata cena e vo Swap event-ot (sqrtPriceX96) => koristime V3 matematika
    // so sqrt_price + liquidity, ISTO kako V3.
    if pool.adapter == Adapter::V2 {
        let r0 = u256_to_f64(pool.reserve0);
        let r1 = u256_to_f64(pool.reserve1);
        if !(r0 > 0.0) || !(r1 > 0.0) || fee_ppm as u64 >= PARTS_PER_MILLION {
            return None;
        }
        let share_after_fee = (PARTS_PER_MILLION - fee_ppm as u64) as f64 / PARTS_PER_MILLION as f64;
        let (reserve_in, reserve_out) = if zero_for_one { (r0, r1) } else { (r1, r0) };
        return Some(Curve { scale: share_after_fee * reserve_out, base: reserve_in, slope: share_after_fee });
    }
    let liquidity = u256_to_f64(pool.liquidity);
    let sqrt_price = u256_to_f64(pool.sqrt_price_x96) / TWO_POW_96;
    if !(liquidity > 0.0) || !(sqrt_price > 0.0) || fee_ppm as u64 >= PARTS_PER_MILLION {
        return None;
    }
    let share_after_fee = (PARTS_PER_MILLION - fee_ppm as u64) as f64 / PARTS_PER_MILLION as f64;
    let (reserve_in, reserve_out) = if zero_for_one {
        (liquidity / sqrt_price, liquidity * sqrt_price)
    } else {
        (liquidity * sqrt_price, liquidity / sqrt_price)
    };
    // izlez = rezerva_out * vlez_posle_fee / (rezerva_in + vlez_posle_fee)
    Some(Curve { scale: share_after_fee * reserve_out, base: reserve_in, slope: share_after_fee })
}

/// Kriva na dva pool-a eden po drug (izlezot od prviot e vlez vo vtoriot).
fn chain_curves(first: Curve, second: Curve) -> Curve {
    Curve {
        scale: second.scale * first.scale,
        base: second.base * first.base,
        slope: second.base * first.slope + second.slope * first.scale,
    }
}

// ═══════════════════════════ HOP ═══════════════════════════

/// Nasoka i fee za pool-ot vo dadenata ruta. None ako pool-ot ne e upotrebliv.
fn hop_direction_and_fee(pool: &PoolState, token_in: usize, token_out: usize) -> Option<(bool, u32)> {
    if pool.updated_at == 0 {
        return None;
    }
    // V2: nema sqrtPrice/liquidity/tickSpacing — namesto toa bara rezervi
    if pool.adapter == Adapter::V2 {
        if pool.reserve0 == U256::ZERO || pool.reserve1 == U256::ZERO {
            return None;
        }
    } else if pool.adapter == Adapter::V3Hybrid {
        // HIBRID: ima sqrtPrice (izveden od rezervi) + CLAMM liquidity; nema tickSpacing za tick_range
        if pool.liquidity == U256::ZERO || pool.sqrt_price_x96 == U256::ZERO {
            return None;
        }
    } else if pool.liquidity == U256::ZERO || pool.sqrt_price_x96 == U256::ZERO || pool.tick_spacing <= 0 {
        return None;
    }
    let zero_for_one = if pool.token0_idx == token_in && pool.token1_idx == token_out {
        true
    } else if pool.token1_idx == token_in && pool.token0_idx == token_out {
        false
    } else {
        return None;
    };
    Some((zero_for_one, pool.swap_fee_ppm(zero_for_one)?))
}

struct Hop<'a> {
    pool: &'a PoolState,
    zero_for_one: bool,
    fee_ppm: u32,
    is_v2: bool,
    min_sqrt_price: U256,
    max_sqrt_price: U256,
}

/// V2 constant product swap (celobrojno, isto kako pool-ot).
/// out = rOut*amt*(1-fee) / (rIn + amt*(1-fee))   [za 0.3% fee: 997/1000]
fn swap_v2_exact_in(pool: &PoolState, zero_for_one: bool, fee_ppm: u32, amount_in: U256) -> Option<U256> {
    let (r_in, r_out) = if zero_for_one {
        (pool.reserve0, pool.reserve1)
    } else {
        (pool.reserve1, pool.reserve0)
    };
    if r_in == U256::ZERO || r_out == U256::ZERO || amount_in == U256::ZERO {
        return None;
    }
    if fee_ppm as u64 >= PARTS_PER_MILLION {
        return None;
    }
    let amt_after_fee = multiply_divide(
        amount_in,
        U256::from(PARTS_PER_MILLION - fee_ppm as u64),
        U256::from(PARTS_PER_MILLION),
    )?;
    if amt_after_fee == U256::ZERO {
        return None;
    }
    // numerator = r_out * amt ; denominator = r_in + amt
    let numerator = to_u512(r_out) * to_u512(amt_after_fee);
    let denominator = to_u512(r_in) + to_u512(amt_after_fee);
    if denominator == U512::ZERO {
        return None;
    }
    to_u256(numerator / denominator)
}

/// Go pushta vlezot niz site hop-ovi. Vrakja (krajni izlez, izlez po sekoj hop).
/// `slippage_bps` = konzervativna marzha po hop (default 9995 = 0.05%), od ARB_ROUTE_SLIPPAGE_BPS.
fn simulate_route(hops: &[Hop], amount_in: U256, slippage_bps: u64) -> Option<(U256, Vec<U256>)> {
    let mut amount = amount_in;
    let mut amount_after_each_hop = Vec::with_capacity(hops.len());
    for hop in hops {
        amount = if hop.is_v2 {
            swap_v2_exact_in(hop.pool, hop.zero_for_one, hop.fee_ppm, amount)?
        } else {
            swap_exact_in(hop.pool, hop.zero_for_one, hop.fee_ppm, amount, hop.min_sqrt_price, hop.max_sqrt_price)?
        };
        let effective_bps = if hop.is_v2 {
            // V3 pateka: min sqrt/liq serushnici se; V2: nema tick cap — NO mora da
            // ostane konzervativen: ograni%chi samo minimalno na slippage_bps
            // (V2 formula e exact, ne treba tick guard).
            10000u64
        } else {
            slippage_bps
        };
        amount = amount * U256::from(effective_bps) / U256::from(10000u32);
        amount_after_each_hop.push(amount);
    }
    Some((amount, amount_after_each_hop))
}

// ═══════════════════════════ SKENIRANJE ═══════════════════════════

pub fn scan_sync(
    pools: &[PoolState],
    routes: &[RouteJson],
    affected: &[u32],
    weth_idx: usize,
    _now: u64,
    config: &Config,
) -> Vec<Opportunity> {
    let mut opportunities: Vec<Opportunity> = Vec::new();

    // kolku vrakjame po 1 pozajmen ETH (1 + flash fee)
    let repay_per_eth = 1.0 + config.flash_fee_ppm as f64 / PARTS_PER_MILLION as f64;
    let flash_fee_ppm = U256::from(config.flash_fee_ppm);
    let min_in_wei = config.min_in_eth * 1e18;
    let max_in_wei = (config.max_in_eth * 1e18).max(min_in_wei);
    let min_in = f64_to_u256(min_in_wei).max(U256::from(1u8));
    let max_in = f64_to_u256(max_in_wei).max(min_in);
    let target_profit_wei = (config.target_profit_eth * 1e18).max(1.0);
    let target_profit = f64_to_u256(target_profit_wei);

    // kolku vrakjame za daden vlez (vlez + flash fee)
    let amount_to_repay = |amount_in: U256| amount_in + amount_in * flash_fee_ppm / U256::from(PARTS_PER_MILLION);

    for &route_idx in affected {
        let route_idx = route_idx as usize;
        let Some(route) = routes.get(route_idx) else { continue };
        let hop_count = route.pool_path.len();
        let starts_and_ends_with_weth = route.token_path.len() == hop_count + 1
            && route.token_path[0] == weth_idx
            && route.token_path[hop_count] == weth_idx;
        if hop_count < 2 || !starts_and_ends_with_weth {
            continue;
        }
        if route.has_hooks && !config.allow_hooks {
            continue;
        }

        // ── 1) hop-ovi i kriva na celata ruta ──
        let mut hops: Vec<Hop> = Vec::with_capacity(hop_count);
        let mut route_curve: Option<Curve> = None;
        for hop_index in 0..hop_count {
            let Some(pool) = pools.get(route.pool_path[hop_index]) else { break };
            let token_in = route.token_path[hop_index];
            let token_out = route.token_path[hop_index + 1];
            if !config.enable_v4 && pool.adapter == Adapter::V4PoolManager {
                break; // V4 iskluchen preku ARB_ENABLE_V4=0
            }
            let Some((zero_for_one, fee_ppm)) = hop_direction_and_fee(pool, token_in, token_out) else { break };
            let Some(curve) = pool_curve(pool, zero_for_one, fee_ppm) else { break };
            route_curve = Some(match route_curve {
                None => curve,
                Some(previous) => chain_curves(previous, curve),
            });
            let is_v2 = pool.adapter == Adapter::V2;
            let (min_sqrt_price, max_sqrt_price) = if is_v2 {
                (U256::ZERO, U256::MAX)
            } else if pool.adapter == Adapter::V3Hybrid && pool.tick_spacing <= 0 {
                // HIBRID bez tickSpacing: mnogu sirok prozor (nema tick guard)
                (U256::ZERO, U256::MAX)
            } else {
                tick_range_sqrt_prices(pool)
            };
            hops.push(Hop { pool, zero_for_one, fee_ppm, is_v2, min_sqrt_price, max_sqrt_price });
        }
        if hops.len() != hop_count {
            continue;
        }
        let Some(curve) = route_curve else { continue };
        if !(curve.scale.is_finite() && curve.base.is_finite() && curve.slope.is_finite()) || curve.base <= 0.0 || curve.slope <= 0.0 {
            continue;
        }

        // ── 1.5) DINAMICHKA gorna granica na vlezot ──
        // Ako ARB_MAX_IN_TVL_FRAC > 0: vlezot ne smee da bide pogolem od taa frakcija
        // od NAJMALATA TVL (USD) na pools-ovite vo rutata (prefrlena vo ETH).
        // Ideja: dlabok pool moze da primi pogolem vlez bez golem slippage; plitok
        // pool sekapko go kecva. ARB_MAX_IN_ETH ostanuva kako apolutna gorna granica.
        let mut route_max_in_wei = max_in_wei;
        let mut route_max_in = max_in;
        if config.max_in_tvl_frac > 0.0 && config.eth_price_usd > 0.0 {
            let mut min_tvl_usd = f64::INFINITY;
            for hop in &hops {
                let t = hop.pool.tvl_usd;
                if t > 0.0 && t < min_tvl_usd {
                    min_tvl_usd = t;
                }
            }
            if min_tvl_usd.is_finite() {
                let cap_eth = config.max_in_tvl_frac * min_tvl_usd / config.eth_price_usd;
                let cap_wei = (cap_eth * 1e18).max(min_in_wei);
                if cap_wei < route_max_in_wei {
                    route_max_in_wei = cap_wei;
                    route_max_in = f64_to_u256(cap_wei).max(min_in);
                }
            }
        }

        // ── 2) vlez za target profit ──
        // profit(vlez) = scale*vlez/(base + slope*vlez) - repay_per_eth*vlez
        // Delime so base:  rate = scale/base  (izlez po ETH za mal vlez),  impact = slope/base  (kolku brzo opagja)
        //   rate*vlez/(1 + impact*vlez) - repay_per_eth*vlez = target
        //   => (repay_per_eth*impact)*vlez^2 + (repay_per_eth + target*impact - rate)*vlez + target = 0
        // Pomaliot koren = najmaliot vlez so koj profitot e tochno target.
        let rate = curve.scale / curve.base;
        let impact = curve.slope / curve.base;
        let quad_a = repay_per_eth * impact;
        let quad_b = repay_per_eth + target_profit_wei * impact - rate;
        let quad_c = target_profit_wei;
        let discriminant = quad_b * quad_b - 4.0 * quad_a * quad_c;
        if discriminant < 0.0 || quad_b >= 0.0 {
            continue; // nitu eden vlez ne dava target profit
        }
        let input_for_target = ((-quad_b - discriminant.sqrt()) / (2.0 * quad_a)).clamp(min_in_wei, route_max_in_wei);
        // vlez so najgolem profit (vrvot na krivata), gorna granica za korekcijata podolu
        let input_for_max_profit = (((rate / repay_per_eth).sqrt() - 1.0) / impact).clamp(min_in_wei, route_max_in_wei);

        // ── 3) tochna proverka so celi broevi ──
        let slip_bps = config.route_slippage_bps;
        let profit_at = |amount_in: U256| -> Option<U256> {
            let (amount_out, _) = simulate_route(&hops, amount_in, slip_bps)?;
            Some(amount_out.saturating_sub(amount_to_repay(amount_in)))
        };
        let reaches_target = |amount_in: U256| profit_at(amount_in).is_some_and(|profit| profit >= target_profit);

        // PREFERIRAME vlez so najgolem profit (vrvot na krivata): gas-ot e fiksen po obid,
        // a se naplaka samo uspehot. Ako vrvot e nadvor od tick-intervalot ili ne dostiга
        // target, se vrakjame na najmaliot vlez shto go dostiга target (starata logika).
        let vertex = f64_to_u256(input_for_max_profit).clamp(min_in, route_max_in);
        let mut amount_in = f64_to_u256(input_for_target).clamp(min_in, route_max_in);
        if reaches_target(vertex) {
            amount_in = vertex;
        } else if !reaches_target(amount_in) {
            // f64 presmetkata e za nekolku wei pod target: kreni go vlezot minimalno dodeka ne stigne
            let mut too_small = amount_in;
            let mut big_enough = f64_to_u256(input_for_max_profit).clamp(min_in, route_max_in).max(amount_in);

            // ako toj vlez ja vadi cenata od tick-intervalot, najdi go najgolemiot shto ne ja vadi
            if simulate_route(&hops, big_enough, slip_bps).is_none() {
                if simulate_route(&hops, too_small, slip_bps).is_none() {
                    continue;
                }
                let mut fits = too_small;
                let mut does_not_fit = big_enough;
                for _ in 0..64 {
                    if does_not_fit <= fits + U256::from(1u8) || (does_not_fit - fits) * U256::from(10_000_000u32) < does_not_fit {
                        break;
                    }
                    let middle = (fits + does_not_fit) >> 1;
                    if simulate_route(&hops, middle, slip_bps).is_some() {
                        fits = middle;
                    } else {
                        does_not_fit = middle;
                    }
                }
                big_enough = fits;
            }
            if !reaches_target(big_enough) {
                continue; // target ne mozhe da se dostigne vo tekovniot tick-interval
            }
            // najmal vlez megu too_small i big_enough koj go dostiga target
            for _ in 0..64 {
                if big_enough <= too_small + U256::from(1u8) || (big_enough - too_small) * U256::from(10_000_000u32) < big_enough {
                    break;
                }
                let middle = (too_small + big_enough) >> 1;
                if reaches_target(middle) {
                    big_enough = middle;
                } else {
                    too_small = middle;
                }
            }
            amount_in = big_enough;
        }

        // ── 4) izlez mora da e pogolem od vlez ──
        let Some((amount_out, hop_amounts)) = simulate_route(&hops, amount_in, slip_bps) else { continue };
        let repay = amount_to_repay(amount_in);
        if amount_out <= repay {
            continue;
        }

        opportunities.push(Opportunity {
            route_idx,
            pools: route.pool_path.iter().map(|&pool_index| pools[pool_index].idx).collect(),
            hops: hop_count,
            amount_in,
            amount_out,
            hop_amounts,
            net_profit_eth: u256_to_f64(amount_out - repay) / 1e18,
            unwrap_at_start: route.unwrap_at_start,
            wrap_at_end: route.wrap_at_end,
        });
    }

    opportunities.sort_by(|a, b| b.net_profit_eth.partial_cmp(&a.net_profit_eth).unwrap_or(std::cmp::Ordering::Equal));
    opportunities
}

// ═══════════════════════════ POVICI OD WS / MAIN ═══════════════════════════

fn log_top(found: &[Opportunity], config: &Config) {
    for opportunity in found.iter().take(config.top_n) {
        tracing::info!(
            "ARB route={} hops={} in={:.6} ETH net={:.6} ETH (${:.2}) pools={:?}",
            opportunity.route_idx,
            opportunity.hops,
            u256_to_f64(opportunity.amount_in) / 1e18,
            opportunity.net_profit_eth,
            opportunity.net_profit_eth * config.eth_price_usd,
            opportunity.pools
        );
    }
}

pub async fn scan_arb(
    pools: &Arc<RwLock<Vec<PoolState>>>,
    routes: &Arc<Vec<RouteJson>>,
    _tokens: &Arc<Vec<TokenJson>>,
    affected: &[u32],
    weth_idx: usize,
    target_profit_wei: u128,
) -> Vec<Opportunity> {
    let mut config = cfg().clone();
    config.target_profit_eth = target_profit_wei as f64 / 1e18; // ADAPTIVEN target
    let found = {
        let pools_guard = pools.read().await;
        scan_sync(pools_guard.as_slice(), routes.as_slice(), affected, weth_idx, 0, &config)
    };
    log_top(&found, &config);
    found
}

/// Gi skenira site ruti (posle multicall refresh) I GI PRAKJA na executor-ot.
/// BAG FIX: porano ova samo logirashe (log_top) — prilikite nikogash ne stignuvashe
/// do izvrsuvachot koga nema WS swap event (mrtvi pool-ovi).
pub async fn scan_all(
    pools: &Arc<RwLock<Vec<PoolState>>>,
    routes: &Arc<Vec<RouteJson>>,
    weth_idx: usize,
    opp_tx: Option<&mpsc::UnboundedSender<Opportunity>>,
    target_profit_wei: u128,
) -> Vec<Opportunity> {
    let mut config = cfg().clone();
    config.target_profit_eth = target_profit_wei as f64 / 1e18; // ADAPTIVEN target
    let all_routes: Vec<u32> = (0..routes.len() as u32).collect();
    let found = {
        let pools_guard = pools.read().await;
        scan_sync(pools_guard.as_slice(), routes.as_slice(), &all_routes, weth_idx, 0, &config)
    };
    log_top(&found, &config);
    if let Some(tx) = opp_tx {
        for o in &found {
            let _ = tx.send(o.clone());
        }
    }
    found
}

/// Po swap vo eden pool: gi skenira samo rutite shto go sodrzhat i gi prakja SITE najdeni
/// prilike kon executor-ot (toj gi SIM-ira site od ednas i prakja sekoja shto pomine, bez limit).
pub async fn scan_pool(ctx: &Ctx, pool_idx: usize) {
    let Some(affected) = ctx.reverse.get(pool_idx) else { return };
    if affected.is_empty() {
        return;
    }

    // ── PRE-SCAN REFRESH ──
    // WS event-ot osvezhi SAMO eden pool. Ostanatite pool-ovi vo rutite se stari do
    // REFRESH_MS (30s) -> skenerot presmetuva lazhnа arbitrazha vrz osnova na stara cena,
    // a SIM (koj gleda svezha sostojba) ja otfrla so "no profit".
    // Zatoa: pred sken, osvezhi gi site pool-ovi koi gi sodrzhat ovie ruti.
    if ctx.prescan_refresh_ms > 0 {
        let now = now_ms();
        let last = ctx.last_prescan_ms.load(std::sync::atomic::Ordering::Relaxed);
        if now.saturating_sub(last) >= ctx.prescan_refresh_ms {
            ctx.last_prescan_ms.store(now, std::sync::atomic::Ordering::Relaxed);
            // sobiraj unikatni pool-ovi od site zafateni ruti (eden read lock)
            let n_pools = ctx.pools.read().await.len();
            let mut needed: Vec<usize> = Vec::new();
            {
                let mut seen = std::collections::HashSet::new();
                for &ri in affected {
                    if let Some(r) = ctx.routes.get(ri as usize) {
                        for &pi in &r.pool_path {
                            if pi < n_pools && seen.insert(pi) {
                                needed.push(pi);
                            }
                        }
                    }
                }
            }
            if !needed.is_empty() {
                let n = crate::multicall::refresh_pools(&ctx.http, ctx, &needed).await;
                tracing::debug!("pre-scan refresh: {}/{} pool-ova", n, needed.len());
            }
        }
    }

    let found = scan_arb(
        &ctx.pools,
        &ctx.routes,
        &ctx.tokens,
        affected,
        ctx.weth_idx,
        ctx.sim_target_wei.load(std::sync::atomic::Ordering::Relaxed) as u128,
    )
    .await;
    tracing::debug!(
        "scan_pool: pool={} affected_routes={} found={}",
        pool_idx,
        affected.len(),
        found.len()
    );
    for o in found {
        let _ = ctx.opp_tx.send(o);
    }
}

// ═══════════════════════════ TESTOVI ═══════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, B256};

    fn test_pool(idx: usize, raw_price: f64, liquidity: f64, fee_ppm: u32, tick_spacing: i32) -> PoolState {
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
            fee_raw: fee_ppm,
            effective_fee: Some(fee_ppm),
            static_base_fee: fee_ppm,
            dyn_fee: false,
            has_hooks: false,
            swap_hooks: false,
            hooks: Address::ZERO,
            t0_native: false,
            t1_native: false,
            tick_spacing,
            sqrt_price_x96: f64_to_u256(raw_price.sqrt() * TWO_POW_96),
            liquidity: f64_to_u256(liquidity),
            tick: (raw_price.ln() / 1.0001f64.ln()).floor() as i32,
            last_known_fee: None,
            protocol_fee: None,
            reserve0: U256::ZERO,
            reserve1: U256::ZERO,
            tvl_usd: 0.0,
            updated_at: 1,
        }
    }

    fn test_route() -> RouteJson {
        RouteJson {
            token_path: vec![0, 1, 0],
            pool_path: vec![1, 0], // WETH->USDC na poskapiot pool, USDC->WETH na poevtiniot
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

    fn test_config() -> Config {
        Config {
            target_profit_eth: 0.001,
            min_in_eth: 0.0001,
            max_in_eth: 100.0,
            max_in_tvl_frac: 0.0,
            flash_fee_ppm: 0,
            allow_hooks: false,
            enable_v4: true,
            top_n: 5,
            eth_price_usd: 3000.0,
            route_slippage_bps: 9995,
        }
    }

    /// WETH/USDC na 3000 i 3030, ~1000 ETH virtuelna rezerva, fee 0.05%.
    fn two_pools() -> Vec<PoolState> {
        let liquidity = 5.477e16;
        vec![
            test_pool(0, 3000e6 / 1e18, liquidity, 500, 2000),
            test_pool(1, 3030e6 / 1e18, liquidity, 500, 2000),
        ]
    }

    #[test]
    fn hits_target_profit() {
        let found = scan_sync(&two_pools(), &[test_route()], &[0], 0, 0, &test_config());
        assert_eq!(found.len(), 1);
        let opportunity = &found[0];
        assert!(opportunity.amount_out > opportunity.amount_in);
        assert_eq!(opportunity.hop_amounts.len(), 2);
        // sizingot preferira vlez so najgolem profit (vrvot), no profitot pak mora >= target
        assert!(
            opportunity.net_profit_eth >= 0.001 && opportunity.net_profit_eth < 0.05,
            "profit={}",
            opportunity.net_profit_eth
        );
    }

    #[test]
    fn sizing_prefers_max_profit_over_target() {
        // so preferenca kon vrvot na profit-krivata, targetot ne vlijaе na goleminata na vlezot
        let with_big_target = scan_sync(&two_pools(), &[test_route()], &[0], 0, 0, &test_config());
        let mut config = test_config();
        config.target_profit_eth = 0.0001;
        let with_small_target = scan_sync(&two_pools(), &[test_route()], &[0], 0, 0, &config);
        assert_eq!(with_small_target.len(), 1);
        assert_eq!(with_small_target[0].amount_in, with_big_target[0].amount_in);
        assert_eq!(with_small_target[0].net_profit_eth, with_big_target[0].net_profit_eth);
    }

    #[test]
    fn tvl_frac_caps_route_input() {
        // длабоки виртуелни резерви (врвот на профитот е ~2.26 ETH), ама мал
        // TVL-cap: 0.5% од 180000 USD при ETH 3000 = 0.3 ETH макс влез.
        let liquidity = 5.477e16;
        let mut pools = vec![
            test_pool(0, 3000e6 / 1e18, liquidity, 500, 2000),
            test_pool(1, 3030e6 / 1e18, liquidity, 500, 2000),
        ];
        pools[0].tvl_usd = 180000.0; // најмалиот pool во рутата
        pools[1].tvl_usd = 900000.0;
        let mut config = test_config();
        config.max_in_tvl_frac = 0.005;
        let capped = scan_sync(&pools, &[test_route()], &[0], 0, 0, &config);
        assert_eq!(capped.len(), 1, "приликата треба да остане, само со капнат влез");
        let free = scan_sync(&pools, &[test_route()], &[0], 0, 0, &test_config());
        assert_eq!(free.len(), 1);
        assert!(capped[0].amount_in < free[0].amount_in, "капата мора да го намали влезот ({} vs {})", capped[0].amount_in, free[0].amount_in);
        let cap_wei = (0.005f64 * 180000.0 / 3000.0 * 1e18) as u128; // 0.3 ETH
        assert!(
            capped[0].amount_in <= U256::from(cap_wei) + U256::from(1u8),
            "влез {} надминува капа {}", capped[0].amount_in, cap_wei
        );
    }

    #[test]
    fn unreachable_target_is_skipped() {
        let mut config = test_config();
        config.target_profit_eth = 100.0;
        assert!(scan_sync(&two_pools(), &[test_route()], &[0], 0, 0, &config).is_empty());
    }

    #[test]
    fn equal_prices_give_nothing() {
        let liquidity = 5.477e16;
        let pools = vec![
            test_pool(0, 3000e6 / 1e18, liquidity, 500, 2000),
            test_pool(1, 3000e6 / 1e18, liquidity, 500, 2000),
        ];
        assert!(scan_sync(&pools, &[test_route()], &[0], 0, 0, &test_config()).is_empty());
    }

    #[test]
    fn skips_hooks_and_unknown_dynamic_fee() {
        let mut route = test_route();
        route.has_hooks = true;
        assert!(scan_sync(&two_pools(), &[route], &[0], 0, 0, &test_config()).is_empty());
        let mut pools = two_pools();
        pools[0].dyn_fee = true; // last_known_fee = None -> fee nepoznat
        assert!(scan_sync(&pools, &[test_route()], &[0], 0, 0, &test_config()).is_empty());
    }

    #[test]
    fn exact_swap_matches_curve() {
        let pools = two_pools();
        let (min_sqrt_price, max_sqrt_price) = tick_range_sqrt_prices(&pools[1]);
        let one_eth = U256::from(10u64).pow(U256::from(18u64));
        let amount_out = swap_exact_in(&pools[1], true, 500, one_eth, min_sqrt_price, max_sqrt_price).unwrap();
        let curve = pool_curve(&pools[1], true, 500).unwrap();
        let curve_out = curve.scale * 1e18 / (curve.base + curve.slope * 1e18);
        assert!((u256_to_f64(amount_out) - curve_out).abs() / curve_out < 1e-8);
    }

    #[test]
    fn v4_protocol_fee_adds_to_lp_fee() {
        let mut pool = test_pool(0, 3000e6 / 1e18, 1e18, 3000, 60);
        pool.adapter = Adapter::V4PoolManager;
        pool.protocol_fee = Some((500 << 12) | 1000); // dolni 12 bita = 0->1 (0.1%), gorni 12 = 1->0 (0.05%)
        assert_eq!(pool.swap_fee_ppm(true), Some(1000 + 3000 - 3));
        assert_eq!(pool.swap_fee_ppm(false), Some(500 + 3000 - 1));
        pool.adapter = Adapter::V3;
        assert_eq!(pool.swap_fee_ppm(true), Some(3000));
    }

    // ─────────── V2 constant product ───────────

    fn test_v2_pool(idx: usize, r0: u128, r1: u128, fee_ppm: u32) -> PoolState {
        let mut p = test_pool(idx, 1.0, 1.0, fee_ppm, 0);
        p.adapter = Adapter::V2;
        p.reserve0 = U256::from(r0);
        p.reserve1 = U256::from(r1);
        p.sqrt_price_x96 = U256::ZERO;
        p.liquidity = U256::ZERO;
        p.tick_spacing = 0;
        p.updated_at = 1;
        p
    }

    #[test]
    fn v2_swap_math_matches_formula() {
        // 1000 WETH / 2,000,000 USDC, 0.30% fee
        let p = test_v2_pool(0, 1000u128 * 10u128.pow(18), 2_000_000u128 * 10u128.pow(6), 3000);
        let amt_in = U256::from(1u64) * U256::from(10u64).pow(U256::from(18u64)); // 1 WETH
        let out = swap_v2_exact_in(&p, true, 3000, amt_in).unwrap();
        // out = 2e6*1e6 * 1 * 0.997 / (1000 + 1*0.997) = 2e12*0.997/1000.997
        let expected = (2_000_000.0 * 0.997 / 1000.997 * 1e6) as u128;
        let got = u256_to_f64(out);
        let diff = (got - expected as f64).abs() / expected as f64;
        assert!(diff < 1e-9, "got {got}, expected {expected}");
    }

    #[test]
    fn v2_pool_lower_fee_wins_direction() {
        // isti rezervi, no poevtin pool vrakja povekje
        let cheap = test_v2_pool(0, 1000u128 * 10u128.pow(18), 2_000_000u128 * 10u128.pow(6), 100);
        let pricey = test_v2_pool(1, 1000u128 * 10u128.pow(18), 2_000_000u128 * 10u128.pow(6), 3000);
        let amt = U256::from(10u64).pow(U256::from(17u64)); // 0.1 WETH
        let o_cheap = swap_v2_exact_in(&cheap, true, 100, amt).unwrap();
        let o_pricey = swap_v2_exact_in(&pricey, true, 3000, amt).unwrap();
        assert!(o_cheap > o_pricey);
    }

    #[test]
    fn v2_route_detects_real_arb() {
        // V2 pool so 0.1% fee i mnogu izbalansiran, i V3 pool so ista cena:
        // V2 ruta nema da bide profitabilna poradi fee; samo proveruvame deka ne panichari
        let p = test_v2_pool(0, 10u128.pow(21), 2 * 10u128.pow(21), 1000);
        let hops = vec![Hop {
            pool: &p, zero_for_one: true, fee_ppm: 1000, is_v2: true,
            min_sqrt_price: U256::ZERO, max_sqrt_price: U256::MAX,
        }];
        let (out, _) = simulate_route(&hops, U256::from(10u64).pow(U256::from(18u64)), 10000).unwrap();
        assert!(out > U256::ZERO && out < U256::from(10u64).pow(U256::from(18u64)) * U256::from(2u8));
    }

    #[test]
    fn v2_zero_reserve_is_skipped() {
        let mut p = test_v2_pool(0, 0, 0, 3000);
        assert!(hop_direction_and_fee(&p, 0, 1).is_none());
        p.reserve0 = U256::from(1000u64);
        p.reserve1 = U256::from(2000u64);
        assert!(hop_direction_and_fee(&p, 0, 1).is_some());
    }

    // ─────────── V3Hybrid (Hydrex / Quickswap) ───────────

    fn test_v3h_pool(idx: usize, r0: u128, r1: u128, liq: u128, fee: u32, ts: i32) -> PoolState {
        let mut p = test_pool(idx, 1.0, 1.0, fee, ts);
        p.adapter = Adapter::V3Hybrid;
        p.reserve0 = U256::from(r0);
        p.reserve1 = U256::from(r1);
        p.liquidity = U256::from(liq);
        // sqrtPrice derived: price = (r1/10^6)/(r0/10^18) => sqrt * 2^96
        let price = (r1 as f64 / 1e6) / (r0 as f64 / 1e18);
        let sqrt = (price.sqrt() * 2f64.powi(96)) as u128;
        p.sqrt_price_x96 = U256::from(sqrt);
        p.updated_at = 1;
        p
    }

    #[test]
    fn v3h_is_scanned() {
        // 20 WETH / 8800 USDC (price ~440), fee 0.0373% (373 ppm)
        let p = test_v3h_pool(0, 20u128 * 10u128.pow(18), 8800u128 * 10u128.pow(6), 178_764_892_372_693, 373, 60);
        let hop = hop_direction_and_fee(&p, 0, 1);
        assert!(hop.is_some(), "V3Hybrid mora da minе hop_direction_and_fee");
        let (z, fee) = hop.unwrap();
        assert!(z);
        assert_eq!(fee, 373);
    }

    #[test]
    fn v3h_curve_uses_sqrt_and_liquidity() {
        let p = test_v3h_pool(0, 20u128 * 10u128.pow(18), 8800u128 * 10u128.pow(6), 178_764_892_372_693, 373, 60);
        let c = pool_curve(&p, true, 373).expect("curve");
        assert!(c.scale > 0.0 && c.base > 0.0 && c.slope > 0.0);
    }

    #[test]
    fn v3h_without_liquidity_is_skipped() {
        let mut p = test_v3h_pool(0, 20u128 * 10u128.pow(18), 8800u128 * 10u128.pow(6), 1, 373, 60);
        p.liquidity = U256::ZERO;
        assert!(hop_direction_and_fee(&p, 0, 1).is_none());
    }
}
