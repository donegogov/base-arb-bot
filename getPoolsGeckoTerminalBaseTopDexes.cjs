/**
 * getPoolsGeckoTerminalBaseTopDexes.cjs
 * --------------------------------------
 * Vlece poolovi od GeckoTerminal (CoinGecko DEX API) za Base network,
 * SAMO od 5-te izbrani DEX-ovi, paginacija 1..10 strani po 20 poolovi,
 * gi filtrira po MIN_TVL_USD / MIN_VOLUME_24H_USD i gi VERIFICIRA on-chain
 * (token redosled, decimals, sqrtPriceX96, liquidity, tickSpacing, fee, V4 PoolKey).
 *
 * Bara HTTP_RPC (od .env vo istiot folder ili od okolinata).
 */

const { ethers } = require('ethers');
const https = require('https');
const fs = require('fs');
const path = require('path');

try {
  require('dotenv').config({ path: path.join(__dirname, '.env') });
} catch (_) {
  /* dotenv ne e instaliran -> HTTP_RPC mora da e vo okolinata */
}

const HTTP_RPC = (process.env.HTTP_RPC || '').trim();

const BASE_URL = 'https://api.geckoterminal.com/api/v2';
const NETWORK = 'base';

// ── Base mainnet adresi ──
const V4_POOL_MANAGER = '0x498581fF718922c3F8e6A244956aF099B2652b2b';
const V4_STATE_VIEW = '0xA3c0c9b65baD0b08107Aa264b0f3dB444b867A71';
const V4_POSITION_MGR = '0x7C5f5A4bBd8fD63184577525326123B519429bDc';
// Fallback preku Initialize event: samo ako e postaven (inaku getLogs od blok 0 = timeout)
const V4_FROM_BLOCK = process.env.V4_FROM_BLOCK ? Number(process.env.V4_FROM_BLOCK) : null;

// V3 factory po dexId (Slipstream ne odi preku factory — direktni reads)
const FACTORIES = {
  'uniswap-v3-base': '0x33128a8fC17869897dcE68Ed026d694621f6FDfD',
  'pancakeswap-v3-base': '0x0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865',
};

// Site 5 poolovi se V3-style CLAMM, zatoa stateChainAdapter im e 'v3'
// (osven Uniswap V4 koj e singleton PoolManager — posebno od AMM pool).
const DEXES = [
  { dexId: 'aerodrome-slipstream-3', dexName: 'Aerodrome SlipStream 3', chainAdapter: 'v3', compatWith: ['uniswap-v3-base', 'pancakeswap-v3-base'] },
  { dexId: 'aerodrome-slipstream', dexName: 'Aerodrome SlipStream', chainAdapter: 'v3', compatWith: ['uniswap-v3-base', 'pancakeswap-v3-base'] },
  { dexId: 'uniswap-v3-base', dexName: 'Uniswap V3 (Base)', chainAdapter: 'v3', compatWith: ['aerodrome-slipstream-3', 'aerodrome-slipstream', 'pancakeswap-v3-base'] },
  { dexId: 'uniswap-v4-base', dexName: 'Uniswap V4 (Base)', chainAdapter: 'v4_poolmanager', compatWith: [] },
  { dexId: 'pancakeswap-v3-base', dexName: 'PancakeSwap V3 (Base)', chainAdapter: 'v3', compatWith: ['aerodrome-slipstream-3', 'aerodrome-slipstream', 'uniswap-v3-base'] },
];

const MAX_PAGES = 10;
const PAGE_SIZE = 20;
const DELAY_MS = Number(process.env.DELAY_MS || 14000);

const MIN_TVL_USD = Number(process.env.MIN_TVL_USD || 500000);
const MIN_VOLUME_24H_USD = Number(process.env.MIN_VOLUME_24H_USD || 50000);
const MAX_POOLS = Number(process.env.MAX_POOLS || 10000000);

const CACHE_FILE = process.env.CACHE_FILE || path.join(__dirname, 'pools-cache.json');
const CACHE_MAX_AGE_MS = Number(process.env.CACHE_MAX_AGE_MS || 6 * 60 * 60 * 1000); // 6h
const FORCE_REFRESH = process.env.FORCE_REFRESH_POOLS === '1';
const DISABLE_CACHE = process.env.DISABLE_CACHE === '1';

// ── ABI-ja ──
const V4_STATE_VIEW_IFACE = [
  'function getSlot0(bytes32 poolId) view returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee)',
  'function getLiquidity(bytes32 poolId) view returns (uint128 liquidity)',
];
const V4_POSM_IFACE = [
  'function poolKeys(bytes25 poolId) view returns (address currency0, address currency1, uint24 fee, int24 tickSpacing, address hooks)',
];
const ERC20_IFACE_V = ['function decimals() view returns (uint8)', 'function symbol() view returns (string)'];
const V3_FACTORY_IFACE = ['function getPool(address, address, uint24) view returns (address)'];

const log = (...a) => console.error('[gt-base]', ...a);

function fetchJson(url) {
  return new Promise((ok, fail) => {
    https
      .get(url, { headers: { 'User-Agent': 'arb-bot/2.0', Accept: 'application/json' } }, (res) => {
        let d = '';
        res.on('data', (c) => (d += c));
        res.on('end', () => {
          if (res.statusCode === 429) return fail(new Error('rate limit 429 — zgolemi DELAY_MS'));
          try {
            ok(JSON.parse(d));
          } catch (e) {
            fail(e);
          }
        });
      })
      .on('error', fail);
  });
}

function parseFee(name) {
  const m = /([\d.]+)\s*%/.exec(name || '');
  if (m) return Math.round(parseFloat(m[1]) * 10000);
  return 0; // V4/dynamic/unknown
}

function readCache() {
  if (DISABLE_CACHE) return null;
  try {
    if (!fs.existsSync(CACHE_FILE)) return null;
    const raw = fs.readFileSync(CACHE_FILE, 'utf8');
    const data = JSON.parse(raw);
    if (!data.GENERATED_AT || !Array.isArray(data.POOLS)) return null;
    // Kesh bez on-chain podatoci (od stara verzija / neuspeshen verify) ne vazhi
    if (data.POOLS.length === 0 || !data.POOLS.every((p) => p.sqrtPriceX96 != null && p.tickSpacing > 0)) {
      log('cache bez on-chain podatoci — ignoriram');
      return null;
    }
    const ageMs = Date.now() - data.GENERATED_AT * 1000;
    return { data, ageMs };
  } catch (e) {
    log(`cache read error: ${e.message}`);
    return null;
  }
}

function writeCache(pools) {
  if (DISABLE_CACHE) return;
  try {
    const out = {
      GENERATED_AT: Math.floor(Date.now() / 1000),
      POOLS: pools,
    };
    fs.writeFileSync(CACHE_FILE, JSON.stringify(out, null, 2));
    const sizeKb = (fs.statSync(CACHE_FILE).size / 1024).toFixed(1);
    log(`cache saved: ${CACHE_FILE} (${pools.length} pools, ${sizeKb} kB)`);
  } catch (e) {
    log(`cache write error: ${e.message}`);
  }
}

function isConcentrated(dexId) {
  return /v3|v4|slipstream/i.test(dexId);
}

const ZERO = '0x0000000000000000000000000000000000000000';
const ADAPTER_V4 = 'v4_poolmanager';
const DYN_FEE_FLAG = 0x800000;
const Q96 = 2n ** 96n;

// Minimalen ABI: slot0 deklariran so samo 2 izlezi -> raboti za Uni(7), Pancake(7), Slipstream(6)
const MIN_POOL_ABI = [
  'function slot0() view returns (uint160 sqrtPriceX96, int24 tick)',
  'function token0() view returns (address)',
  'function token1() view returns (address)',
  'function fee() view returns (uint24)',
  'function tickSpacing() view returns (int24)',
  'function liquidity() view returns (uint128)',
];
const V4_LIQ_ABI = ['function getLiquidity(bytes32 poolId) view returns (uint128)'];
const V4_INIT_EVENT =
  'event Initialize(bytes32 indexed id, address indexed currency0, address indexed currency1, uint24 fee, int24 tickSpacing, address hooks, uint160 sqrtPriceX96, int24 tick)';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// CALL_EXCEPTION / BAD_DATA = contract/funkcija navistina ne odgovara (definitivno).
// Se drugo (429, timeout, network) = privremeno -> retry.
const isDefinitive = (e) => e && (e.code === 'CALL_EXCEPTION' || e.code === 'BAD_DATA');

async function rpc(fn, tries = 3) {
  for (let a = 0; ; a++) {
    try {
      return await fn();
    } catch (e) {
      if (isDefinitive(e) || a >= tries - 1) throw e;
      await sleep(300 * 2 ** a);
    }
  }
}

const errMsg = (e) => e.shortMessage || e.message;

/**
 * @param http   ethers provider
 * @param pools  lista na pool objekti
 * @param opts   { concurrency, skipHooks, skipDynFee, minLiquidity (bigint) }
 */
async function verifyPoolsOnChain(http, pools, opts = {}) {
  const {
    concurrency = 10,
    skipHooks = false,
    skipDynFee = false,
    minLiquidity = 1n, // 0n = ne filtriraj po likvidnost
  } = opts;

  const verified = [];
  const seen = new Set();
  const decimalsCache = new Map(); // tok -> Promise<number|null>

  const stateView = new ethers.Contract(V4_STATE_VIEW, V4_STATE_VIEW_IFACE, http);
  const stateViewLiq = new ethers.Contract(V4_STATE_VIEW, V4_LIQ_ABI, http);
  const posMgr = new ethers.Contract(V4_POSITION_MGR, V4_POSM_IFACE, http);
  const coder = ethers.AbiCoder.defaultAbiCoder();

  const v4EventFallbackEnabled = V4_FROM_BLOCK != null && V4_FROM_BLOCK > 0;
  if (!v4EventFallbackEnabled) {
    log('INFO V4 event fallback iskluchen (postavi V4_FROM_BLOCK>0 vo .env za da se vkluchi)');
  }

  // ───────────────────────── HELPERS ─────────────────────────

  async function fetchSymbolSafe(tok) {
    if (tok === ZERO) return 'ETH';
    try {
      const tc = new ethers.Contract(tok, ERC20_IFACE_V, http);
      return await rpc(() => tc.symbol());
    } catch (_) {
      return null;
    }
  }

  // Native ETH = 18. Privremena greska NE se kesira kako null.
  function getDecimals(tok) {
    if (tok === ZERO) return Promise.resolve(18);
    if (decimalsCache.has(tok)) return decimalsCache.get(tok);
    const prom = (async () => {
      const tc = new ethers.Contract(tok, ERC20_IFACE_V, http);
      try {
        const d = Number(await rpc(() => tc.decimals()));
        return Number.isFinite(d) ? d : null;
      } catch (e) {
        if (isDefinitive(e)) return null;
        decimalsCache.delete(tok);
        throw e;
      }
    })();
    decimalsCache.set(tok, prom);
    prom.catch(() => decimalsCache.delete(tok));
    return prom;
  }

  // Pri swap na redosled, GT order-dependent polinja se invertiraat.
  function invalidateOrderDependentFields(p) {
    if (p.priceUsdBaseToken != null && p.priceUsdQuoteToken != null) {
      const tmp = p.priceUsdBaseToken;
      p.priceUsdBaseToken = p.priceUsdQuoteToken;
      p.priceUsdQuoteToken = tmp;
    }
    if (p.priceNativeBaseToken != null && p.priceNativeQuoteToken != null) {
      const tmp = p.priceNativeBaseToken;
      p.priceNativeBaseToken = p.priceNativeQuoteToken;
      p.priceNativeQuoteToken = tmp;
    }
    if (p.txBuys24h != null && p.txSells24h != null) {
      const tmp = p.txBuys24h;
      p.txBuys24h = p.txSells24h;
      p.txSells24h = tmp;
    }
  }

  async function resolveTokenOrder(p, onChainT0, onChainT1, tag) {
    const gtT0 = (p.token0 || '').toLowerCase();
    const gtT1 = (p.token1 || '').toLowerCase();

    if (onChainT0 === gtT0 && onChainT1 === gtT1) {
      p.token0 = onChainT0;
      p.token1 = onChainT1;
      return;
    }
    if (onChainT0 === gtT1 && onChainT1 === gtT0) {
      p.token0 = onChainT0;
      p.token1 = onChainT1;
      [p.sym0, p.sym1] = [p.sym1, p.sym0];
      invalidateOrderDependentFields(p);
      p.orderSwapped = true;
      log(`FIXED order ${tag} ${p.pool.slice(0, 10)}: ${p.sym0}/${p.sym1}`);
      return;
    }
    log(
      `WARN ${tag} ${p.pool.slice(0, 10)}: token mismatch ` +
        `GT=${gtT0.slice(0, 8)}/${gtT1.slice(0, 8)} chain=${onChainT0.slice(0, 8)}/${onChainT1.slice(0, 8)}`
    );
    p.token0 = onChainT0;
    p.token1 = onChainT1;
    invalidateOrderDependentFields(p);
    p.orderSwapped = true;
    const [s0, s1] = await Promise.all([fetchSymbolSafe(onChainT0), fetchSymbolSafe(onChainT1)]);
    p.sym0 = s0 ?? onChainT0.slice(0, 8);
    p.sym1 = s1 ?? onChainT1.slice(0, 8);
  }

  // GT fee sanity: ako e procent (0.3) namesto ppm (3000)
  function normalizeFee(f) {
    if (f == null) return null;
    const n = Number(f);
    if (!Number.isFinite(n) || n < 0) return null;
    if (!Number.isInteger(n)) {
      log(`WARN GT fee not integer (${f}) — assuming percent, x10000`);
      return Math.round(n * 10000);
    }
    return n;
  }

  // V3: (GT fee + on-chain fee) x (dvata reda na tokeni)
  async function resolveV3Pool(fc, poolAddr, token0, token1, gtFee) {
    const fees = [];
    const gtFeeN = normalizeFee(gtFee);
    if (gtFeeN) fees.push(gtFeeN);

    try {
      const pc = new ethers.Contract(poolAddr, MIN_POOL_ABI, http);
      const f = Number(await rpc(() => pc.fee()));
      if (f && !fees.includes(f)) fees.push(f);
    } catch (e) {
      if (!isDefinitive(e)) throw e;
    }

    for (const fee of fees) {
      for (const [t0, t1] of [
        [token0, token1],
        [token1, token0],
      ]) {
        try {
          const addr = (await rpc(() => fc.getPool(t0, t1, fee))).toLowerCase();
          if (addr !== ZERO) return { pool: addr, fee };
        } catch (e) {
          if (!isDefinitive(e)) throw e;
        }
      }
    }
    return null;
  }

  const v4PoolId = (key) =>
    ethers
      .keccak256(
        coder.encode(
          ['address', 'address', 'uint24', 'int24', 'address'],
          [key.currency0, key.currency1, key.fee, key.tickSpacing, key.hooks]
        )
      )
      .toLowerCase();

  function isValidKey(key) {
    return (
      key &&
      typeof key.currency0 === 'string' &&
      key.currency0.startsWith('0x') &&
      typeof key.currency1 === 'string' &&
      key.currency1.startsWith('0x') &&
      key.fee != null &&
      key.tickSpacing != null &&
      typeof key.hooks === 'string' &&
      key.hooks.startsWith('0x')
    );
  }

  async function getV4KeyFromEvent(poolId) {
    if (!v4EventFallbackEnabled) return null;
    const iface = new ethers.Interface([V4_INIT_EVENT]);
    let logs;
    try {
      logs = await rpc(() =>
        http.getLogs({
          address: V4_POOL_MANAGER,
          fromBlock: V4_FROM_BLOCK,
          toBlock: 'latest',
          topics: [iface.getEvent('Initialize').topicHash, poolId],
        })
      );
    } catch (e) {
      log(`WARN V4 ${poolId.slice(0, 10)} — getLogs: ${errMsg(e)}`);
      return null;
    }
    if (!logs.length) return null;
    try {
      const a = iface.parseLog(logs[0]).args;
      const key = {
        currency0: a.currency0,
        currency1: a.currency1,
        fee: a.fee,
        tickSpacing: a.tickSpacing,
        hooks: a.hooks,
      };
      if (isValidKey(key) && v4PoolId(key) === poolId) return key;
    } catch (e) {
      log(`WARN V4 ${poolId.slice(0, 10)} — parseLog: ${errMsg(e)}`);
    }
    return null;
  }

  async function getV4Key(poolId) {
    // 1) PositionManager
    try {
      const k = await rpc(() => posMgr.poolKeys(poolId.slice(0, 52)));
      const key = {
        currency0: k.currency0,
        currency1: k.currency1,
        fee: k.fee,
        tickSpacing: k.tickSpacing,
        hooks: k.hooks,
      };
      if (
        isValidKey(key) &&
        (key.currency0.toLowerCase() !== ZERO || key.currency1.toLowerCase() !== ZERO) &&
        v4PoolId(key) === poolId
      ) {
        return key;
      }
    } catch (e) {
      if (!isDefinitive(e)) throw e;
    }

    // 2) Initialize event fallback (pool kreiran direktno preku PoolManager)
    return getV4KeyFromEvent(poolId);
  }

  // Zaednicki zavrsetok: redosled-assert, decimals, cena, likvidnost
  async function finalize(p, tag, sqrtPriceX96, tick, liquidity) {
    if (!p.token0 || !p.token1) {
      log(`SKIP ${tag} ${p.pool.slice(0, 10)} — missing tokens`);
      return null;
    }
    if (BigInt(p.token0) >= BigInt(p.token1)) {
      log(`SKIP ${tag} ${p.pool.slice(0, 10)} — bad token order`);
      return null;
    }

    const [d0, d1] = await Promise.all([getDecimals(p.token0), getDecimals(p.token1)]);
    if (d0 == null || d1 == null) {
      log(`SKIP ${tag} ${p.pool.slice(0, 10)} — no decimals`);
      return null;
    }
    p.dec0 = d0;
    p.dec1 = d1;

    if (liquidity != null) {
      p.liquidity = liquidity.toString();
      if (minLiquidity > 0n && liquidity < minLiquidity) {
        log(`SKIP ${tag} ${p.pool.slice(0, 10)} — liquidity=0`);
        return null;
      }
    }

    // Cena token1 per token0 (human units). BigInt so 1e36 skala PRED delenjeto,
    // za da ne se izgubi decimalniot del (cena < 1 bi stanala 0 i pool-ot bi otpadnal).
    const SCALE = 10n ** 36n;
    const scaled =
      (BigInt(sqrtPriceX96) * BigInt(sqrtPriceX96) * 10n ** BigInt(d0) * SCALE) / (Q96 * Q96 * 10n ** BigInt(d1));
    p.price = Number(scaled) / 1e36;
    p.priceDirection = 'token1_per_token0';
    if (!(p.price > 0) || !Number.isFinite(p.price)) {
      log(`SKIP ${tag} ${p.pool.slice(0, 10)} — price=${p.price}`);
      return null;
    }
    p.sqrtPriceX96 = sqrtPriceX96.toString();
    p.tick = Number(tick);

    return p;
  }

  // ───────────────────────── PER-POOL ─────────────────────────

  async function verifyOne(p, i) {
    if (!p || !p.pool || typeof p.pool !== 'string' || !p.pool.startsWith('0x')) {
      log(`SKIP idx=${i} — invalid pool address`);
      return null;
    }
    p.pool = p.pool.toLowerCase();

    // ─── V4 ───
    if (p.stateChainAdapter === ADAPTER_V4) {
      if (p.pool.length !== 66) {
        log(`SKIP V4 ${p.pool.slice(0, 10)} — poolId must be 32 bytes`);
        return null;
      }

      const key = await getV4Key(p.pool);
      if (!key) {
        log(`SKIP V4 ${p.pool.slice(0, 10)} — no PoolKey / poolId mismatch`);
        return null;
      }

      let slot, liq;
      try {
        slot = await rpc(() => stateView.getSlot0(p.pool));
        liq = BigInt(await rpc(() => stateViewLiq.getLiquidity(p.pool)));
      } catch (e) {
        log(`SKIP V4 ${p.pool.slice(0, 10)} — state: ${errMsg(e)}`);
        return null;
      }
      if (slot[0] === 0n) {
        log(`SKIP V4 ${p.pool.slice(0, 10)} — sqrtPrice=0 (not initialized)`);
        return null;
      }

      const feeRaw = Number(key.fee);
      const dynFee = (feeRaw & DYN_FEE_FLAG) !== 0;
      const hooks = key.hooks.toLowerCase();
      const hasHooks = hooks !== ZERO;

      if (skipHooks && hasHooks) {
        log(`SKIP V4 ${p.pool.slice(0, 10)} — hooks ${hooks.slice(0, 10)}`);
        return null;
      }
      if (skipDynFee && dynFee) {
        log(`SKIP V4 ${p.pool.slice(0, 10)} — dynamic fee`);
        return null;
      }

      await resolveTokenOrder(p, key.currency0.toLowerCase(), key.currency1.toLowerCase(), 'V4');
      p.feeRaw = feeRaw;
      p.fee = feeRaw; // raw (so flag kaj dynFee); generatorot gleda p.dynFee
      p.effectiveFee = dynFee ? null : feeRaw;
      p.dynFee = dynFee;
      p.protocolFee = Number(slot[2]);
      p.lpFee = Number(slot[3]); // tekoven LP fee (za dynFee -> lastKnownFee)
      p.tickSpacing = Number(key.tickSpacing);
      p.hooks = hooks;
      p.hasHooks = hasHooks;
      p.t0Native = p.token0 === ZERO;
      p.t1Native = p.token1 === ZERO;

      return finalize(p, 'V4', slot[0], slot[1], liq);
    }

    // ─── V3 / Slipstream ───
    const isSlip = (p.dexId || '').startsWith('aerodrome-slipstream');
    let poolAddr = p.pool;

    if (!isSlip) {
      const factoryAddr = FACTORIES[p.dexId];
      if (!factoryAddr) {
        log(`SKIP ${p.pool.slice(0, 10)} — no factory for ${p.dexId}`);
        return null;
      }
      if (!p.token0 || !p.token1) {
        log(`SKIP ${p.pool.slice(0, 10)} — missing GT tokens`);
        return null;
      }
      const fc = new ethers.Contract(factoryAddr, V3_FACTORY_IFACE, http);
      const resolved = await resolveV3Pool(fc, p.pool, p.token0, p.token1, p.fee);
      if (!resolved) {
        log(`SKIP ${p.pool.slice(0, 10)} — not in factory (${p.dexId})`);
        return null;
      }
      p.fee = resolved.fee;
      if (resolved.pool !== p.pool) {
        log(`FIXED addr ${p.pool.slice(0, 10)} → ${resolved.pool.slice(0, 10)} (${p.dexId})`);
        p.pool = resolved.pool;
      }
      poolAddr = resolved.pool;
    }

    const tag = isSlip ? 'SLIP' : 'V3';
    const c = new ethers.Contract(poolAddr, MIN_POOL_ABI, http);

    let slot, t0, t1, liq, tsOnChain;
    try {
      slot = await rpc(() => c.slot0());
      if (slot[0] === 0n) {
        log(`SKIP ${tag} ${poolAddr.slice(0, 10)} — sqrtPrice=0`);
        return null;
      }
      [t0, t1, liq, tsOnChain] = await Promise.all([
        rpc(() => c.token0()),
        rpc(() => c.token1()),
        rpc(() => c.liquidity()),
        rpc(() => c.tickSpacing()),
      ]);
    } catch (e) {
      log(`SKIP ${tag} ${poolAddr.slice(0, 10)} — reads: ${errMsg(e)}`);
      return null;
    }

    // tickSpacing e zadolzhitelen (bez nego Rust go preskoknuva pool-ot)
    p.tickSpacing = Number(tsOnChain);
    if (!Number.isInteger(p.tickSpacing) || p.tickSpacing <= 0) {
      log(`SKIP ${tag} ${poolAddr.slice(0, 10)} — tickSpacing=${tsOnChain}`);
      return null;
    }

    if (isSlip) {
      // Slipstream: fee od on-chain (fallback na GT)
      try {
        p.fee = Number(await rpc(() => c.fee()));
      } catch (e) {
        if (p.fee == null || p.fee === 0) {
          log(`SKIP SLIP ${poolAddr.slice(0, 10)} — no fee and no GT fallback`);
          return null;
        }
        log(`WARN SLIP ${poolAddr.slice(0, 10)} — using GT fee ${p.fee}`);
      }
    }

    await resolveTokenOrder(p, t0.toLowerCase(), t1.toLowerCase(), tag);
    return finalize(p, tag, slot[0], slot[1], BigInt(liq));
  }

  // ───────────────────────── MAIN (batches) ─────────────────────────

  for (let i = 0; i < pools.length; i += concurrency) {
    const batch = pools.slice(i, i + concurrency);
    const results = await Promise.all(
      batch.map(async (p, j) => {
        try {
          return await verifyOne(p, i + j);
        } catch (e) {
          log(`ERR idx=${i + j} ${(p && p.pool ? p.pool : '?').slice(0, 10)} — ${errMsg(e)}`);
          return null;
        }
      })
    );
    for (const r of results) {
      if (!r || seen.has(r.pool)) continue;
      seen.add(r.pool);
      verified.push(r);
    }
    log(`verify ${Math.min(i + concurrency, pools.length)}/${pools.length} (${verified.length} alive)`);
  }

  log(`VERIFIED: ${verified.length}/${pools.length} (removed ${pools.length - verified.length} dead)`);
  return verified;
}

async function fetchDexPools(dexInfo, poolsByAddr) {
  const { dexId, dexName, chainAdapter, compatWith } = dexInfo;
  for (let page = 1; page <= MAX_PAGES; page++) {
    const url = `${BASE_URL}/networks/${NETWORK}/dexes/${dexId}/pools?page=${page}&sort=h24_volume_usd_desc`;
    let j;
    try {
      j = await fetchJson(url);
    } catch (e) {
      log(`${dexId} page ${page}: ${e.message} — zastanuvam`);
      break;
    }
    const rows = j.data || [];
    if (rows.length === 0) break;

    for (const r of rows) {
      const a = r.attributes || {};
      const rel = r.relationships || {};
      const t0 = (rel.base_token?.data?.id || '').replace('base_', '');
      const t1 = (rel.quote_token?.data?.id || '').replace('base_', '');
      if (!t0 || !t1) continue;

      const poolAddr = (a.address || '').toLowerCase();
      const name = a.name || '';
      const parts = name.split(' / ');
      const sym0 = (parts[0] || '?').trim();
      const sym1 = (parts[1] || '?').replace(/[\d.]+\s*%/, '').trim();
      const vol24h = Number(a.volume_usd?.h24 || 0);

      const existing = poolsByAddr.get(poolAddr);
      if (existing && existing.volume24h >= vol24h) continue;

      poolsByAddr.set(poolAddr, {
        pool: poolAddr,
        dexId: dexId,
        dexName: dexName,
        compatWith,
        stateChainAdapter: chainAdapter, // 'v3' => slot0()+liquidity(); 'v4_poolmanager' => id+stateView
        name,
        fee: parseFee(name),
        isConcentrated: isConcentrated(dexId),
        token0: t0.toLowerCase(),
        token1: t1.toLowerCase(),
        sym0,
        sym1,
        tvlUsd: Number(a.reserve_in_usd || 0),
        volume24h: vol24h,
        volume1h: Number(a.volume_usd?.h1 || 0),
        volume6h: Number(a.volume_usd?.h6 || 0),
        volume30m: Number(a.volume_usd?.m30 || 0),
        priceUsdBaseToken: Number(a.base_token_price_usd || 0),
        priceUsdQuoteToken: Number(a.quote_token_price_usd || 0),
        priceNativeBaseToken: Number(a.base_token_price_native_currency || 0),
        priceNativeQuoteToken: Number(a.quote_token_price_native_currency || 0),
        priceChange1h: Number(a.price_change_percentage?.h1 || 0),
        priceChange24h: Number(a.price_change_percentage?.h24 || 0),
        txBuys24h: Number(a.transactions?.h24?.buys || 0),
        txSells24h: Number(a.transactions?.h24?.sells || 0),
        createdAt: a.pool_created_at || null,
        gtPoolUrl: `https://www.geckoterminal.com/${NETWORK}/pools/${poolAddr}`,
        state: null,
      });
    }
    log(`${dexId} page ${page}: vkupno unikatni ${poolsByAddr.size}`);
    await sleep(DELAY_MS);
  }
}

async function getPoolsGeckoTerminalBaseTopDexes() {
  // 1) Probaj kesh (samo ako e verificiran)
  const cache = readCache();

  if (!FORCE_REFRESH && cache && cache.ageMs < CACHE_MAX_AGE_MS) {
    const hoursOld = (cache.ageMs / 3600000).toFixed(2);
    log(
      `✅ using cache (${hoursOld}h old, ${cache.data.POOLS.length} pools, expires in ${(
        (CACHE_MAX_AGE_MS - cache.ageMs) /
        3600000
      ).toFixed(2)}h)`
    );
    return cache.data.POOLS;
  }

  if (FORCE_REFRESH) {
    log(`FORCE_REFRESH_POOLS=1 — ignoring cache, fetching fresh`);
  } else if (cache) {
    const hoursOld = (cache.ageMs / 3600000).toFixed(2);
    log(`cache expired (${hoursOld}h old > ${CACHE_MAX_AGE_MS / 3600000}h) — fetching fresh`);
  } else {
    log(`no cache — fetching fresh from GeckoTerminal`);
  }

  if (!HTTP_RPC) {
    throw new Error('HTTP_RPC ne e postaven (.env vo istiot folder ili okolina) — bez nego nema on-chain verify');
  }

  // 2) Fetch od GT
  const poolsByAddr = new Map();
  for (const dexInfo of DEXES) {
    await fetchDexPools(dexInfo, poolsByAddr);
    await sleep(DELAY_MS);
  }

  const filtered = [...poolsByAddr.values()]
    .filter((p) => p.tvlUsd >= MIN_TVL_USD && p.volume24h >= MIN_VOLUME_24H_USD)
    .map((p) => ({ ...p, score: 0.8 * p.volume24h + 0.2 * p.tvlUsd }))
    .sort((a, b) => b.score - a.score)
    .slice(0, MAX_POOLS);

  log(`po filtriranje (TVL>=$${MIN_TVL_USD}, vol>=$${MIN_VOLUME_24H_USD}): ${filtered.length}`);

  // 3) On-chain verify — ako padne, NE zapishuvaj kesh i NE vrakjaj neproverni pool-ovi
  log(`verifying ${filtered.length} pools on-chain...`);
  const http = new ethers.JsonRpcProvider(HTTP_RPC, 8453, { staticNetwork: true });
  const verified = await verifyPoolsOnChain(http, filtered, {
    concurrency: Number(process.env.VERIFY_CONCURRENCY || 10),
  });
  if (verified.length === 0) {
    throw new Error('verify: 0 validni pool-ovi — proveri HTTP_RPC');
  }
  writeCache(verified);
  return verified;
}

if (require.main === module) {
  (async () => {
    const pools = await getPoolsGeckoTerminalBaseTopDexes();
    console.log(
      JSON.stringify(
        {
          GENERATED_AT: Math.floor(Date.now() / 1000),
          POOLS: pools,
        },
        null,
        2
      )
    );
  })().catch((e) => {
    console.error(e);
    process.exit(1);
  });
}

module.exports = { getPoolsGeckoTerminalBaseTopDexes, verifyPoolsOnChain };
