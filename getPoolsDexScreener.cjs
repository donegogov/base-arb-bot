/**
 * getPoolsDexScreener.cjs
 * ------------------------
 * Vlece poolovi od DexScreener za Base network, od SITE DEX-ovi,
 * gi filtrira po vkupna likvidnost (MIN_TVL_USD) i 24h volume (MIN_VOLUME_24H_USD),
 * i gi VERIFICIRA on-chain (token redosled, decimals, sqrtPriceX96/liq, tickSpacing, fee, V2 reserves).
 *
 * Zoshto DexScreener namesto GeckoTerminal:
 *   - 300 req/min (GT: 30/min) -> nema 429
 *   - `labels` poljeto ni kazuva v3/v4/v2 -> ne treba da gledame sto e CLAMM
 *   - `liquidity.usd` e direktno vkupna likvidnost na pool-ot
 *   - Ne treba paginacija po DEX
 *
 * KAKO RABOTI:
 *   1. Za sekoj token od TOKENS listata: GET /token-pairs/v1/base/{address}
 *      -> do 30 najdobri pool-ovi vo koj e toj token
 *   2. Dedup po pairAddress
 *   3. Filtriraj po liq >= MIN_TVL_USD && vol24h >= MIN_VOLUME_24H_USD
 *   4. Klasificiraj: V3 (labels v3/V3/CLAMM), V4 (labels v4), V2 (labels v2, ili getReserves on-chain)
 *   5. On-chain verify (token0/token1, state, fee)
 *
 * ENV:
 *   HTTP_RPC               (zadolzhitelno) Base RPC
 *   MIN_TVL_USD            default 100000  — VKUPNA likvidnost na pool-ot
 *   MIN_VOLUME_24H_USD     default 20000
 *   MAX_TOKENS             default 100     — kolku tokeni da se probaat
 *   DS_CONCURRENCY         default 4       — paralelni DexScreener povici
 */

const { ethers } = require('ethers');
const fs = require('fs');
const path = require('path');

try {
  require('dotenv').config({ path: path.join(__dirname, '.env') });
} catch (_) {}

const HTTP_RPC = (process.env.HTTP_RPC || '').trim();
const DS_BASE = 'https://api.dexscreener.com';
const NETWORK = 'base';

const MIN_TVL_USD = Number(process.env.MIN_TVL_USD || 100000);
const MIN_VOLUME_24H_USD = Number(process.env.MIN_VOLUME_24H_USD || 20000);
const MAX_TOKENS = Number(process.env.MAX_TOKENS || 100);
const DS_CONCURRENCY = Number(process.env.DS_CONCURRENCY || 4);
const VERIFY_CONCURRENCY = Number(process.env.VERIFY_CONCURRENCY || 10);

const CACHE_FILE = process.env.CACHE_FILE || path.join(__dirname, 'pools-cache.json');
const CACHE_MAX_AGE_MS = Number(process.env.CACHE_MAX_AGE_MS || 6 * 60 * 60 * 1000);
const FORCE_REFRESH = process.env.FORCE_REFRESH_POOLS === '1';
const DISABLE_CACHE = process.env.DISABLE_CACHE === '1';

// ── Base mainnet adresi ──
const V4_POOL_MANAGER = '0x498581fF718922c3F8e6A244956aF099B2652b2b';
const V4_STATE_VIEW = '0xA3c0c9b65baD0b08107Aa264b0f3dB444b867A71';
const ZERO = '0x0000000000000000000000000000000000000000';
const MULTICALL3 = '0xcA11bde05977b3631167028862bE2a173976CA11';

// ── Klisifikacija na DEX po label / dexId ──
// V2 = constant product. Na Base ova se retki; povekjeto se Slipstream/V3 kloonovi
// (imaat slot0). Zatoa sekogash verifikuvame on-chain.
const V2_DEX_IDS = new Set([
  'uniswap', // SAMO ako labels v2
  'sushiswap', // SAMO ako getReserves uspe
  'baseswap', // SAMO ako getReserves uspe
  'aerodrome', // SAMO ako getReserves uspe (V2 pool)
  'aero',
  'swapbased',
  'solidlycom',
  'equalizer',
  'shark-swap',
  'synthswap',
  'candy-swap',
  'moonbase',
  'basex',
  'rocketswap',
  'windswap',
  'deltaswap',
  'iziswap',
  'balancer', // not V2, skip (different math)
  'infusion', // not V2
]);

const ABIS = {
  V3_SLOT0: ['function slot0() view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, uint32 feeProtocol, bool unlocked)'],
  V3_LIQUIDITY: ['function liquidity() view returns (uint128)'],
  V3_FEE: ['function fee() view returns (uint24)'],
  V3_TICK_SPACING: ['function tickSpacing() view returns (int24)'],
  V2_RESERVES: ['function getReserves() view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast)'],
  V2_FEE: ['function fee() view returns (uint256)'],
  ERC20: [
    'function symbol() view returns (string)',
    'function decimals() view returns (uint8)',
  ],
  TOKENS: ['function token0() view returns (address)', 'function token1() view returns (address)'],
  V4_STATE: ['function getSlot0(bytes32 poolId) view returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee)'],
  V4_LIQ: ['function getLiquidity(bytes32 poolId) view returns (uint128)'],
};

function log(...a) {
  // STDERR: stdout e rezerviran za JSON (require.main pishuva JSON na stdout)
  console.error(new Date().toISOString().slice(11, 19), ...a);
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function fetchJson(url, tries = 3) {
  let lastErr;
  for (let i = 0; i < tries; i++) {
    try {
      const res = await fetch(url, {
        headers: { 'User-Agent': 'arb-bot/1.0', Accept: 'application/json' },
      });
      if (res.status === 429) {
        const wait = 3000 * (i + 1);
        log(`429 rate limit, chekam ${wait}ms`);
        await sleep(wait);
        lastErr = new Error(`HTTP 429 (rate limit) za ${url.slice(0, 60)}`);
        continue;
      }
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      return await res.json();
    } catch (e) {
      lastErr = e instanceof Error ? e : new Error(String(e));
      if (i < tries - 1) await sleep(1000 * (i + 1));
    }
  }
  throw lastErr instanceof Error ? lastErr : new Error(`fetchJson failed: ${String(lastErr)}`);
}

// ═══════════════════════════ TOKEN LISTA ═══════════════════════════
// Top Base tokens po likvidnost/volume. Redot ne e vazhen (dedup po pairAddress).
// Kljuchno: sekogash VKLUCHI WETH + USDC + golemite stablecoin/tBTC parovi
// zatoa sto nivnite pool-ovi se najlikvidni i najchesto pravat arbitrazha.
const TOKENS = [
  '0x4200000000000000000000000000000000000006', '0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913', '0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf',
  '0x940181a94A35A4569E4529A3CDfB74e38FD98631', '0x0b3e328455c4059EEb9e3f84b5543F74E24e7E1b', '0x4ed4E862860beD51a9570b96d89aF5E1B0Efefed',
  '0x532f27101965dd16442E59d40670FaF5eBB142E4', '0xAC1Bd2486aAf3B5C0fc3Fd868558b082a531B2B4', '0xfde4C96c8593536E31F229EA8f37b2ADa2699bb2',
  '0xc1CBa3fCea344f92D9239c08C0568f6F2F0ee452', '0x2Ae3F1Ec7F1F5012CFEab0185bfc7aa3cf0DEc22', '0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b',
  '0xBAa5CC21fd487B8Fcc2F632f3F4E8D37262a0842', '0xacfE6019Ed1A7Dc6f7B508C02d1b04ec88cC21bf', '0x4F9Fd6Be4a90f2620860d680c0d4d5Fb53d1A825',
  '0xA88594D404727625A9437C3f886C7643872296AE', '0x60a3E35Cc302bFA44Cb288Bc5a4F316Fdb1adb42', '0x50c5725949A6F0c72E6C4a641F24049A917DB0Cb',
  '0xB6fe221Fe9EeF5aBa221c348bA20A1Bf5e73624c', '0x27d2DECb4bFC9C76F0309b8e88dec3a601Fe25a8', '0x2416092f143378750bb29b79eD961ab195CcEea5',
  '0x04C0599Ae5A44757c0af6F9eC3b93da8976c150A', '0xfA980cEd6895AC314E7dE34Ef1bFAE90a5AdD21b', '0x2Da56AcB9Ea78330f947bD57C54119Debda7AF71',
  '0x0578d8A44db98B23BF096A382e016e29a5Ce0ffe', '0x7F12d13B34F5F4f0a9449c16Bcd0B9d07Ea91e07', '0x9a26F5433671751C3276a065f57e5a02D2817973',
  '0xF6e932Ca12afa26665dC4dDE7e27be02A7c02e50', '0xE3086852A4B125803C815a158249ae468A3254Ca', '0x0d97F261b1e88845184f678e2d6e7a98D9FD38dE',
  '0x6985884C4392D348587B19cb9eAAf157F13271cd', '0xcb585250f852C6c6bf90434AB21A00f02833a4af', '0xC720078b43083B0962467fde30B6517AC00F770f',
  '0x3f5bF3EdAc59d650D8fDf9657a71F2f904A3a4Ee', '0x50dA645f148798F68EF2d7dB7C1CB22A6819bb2C', '0x0BA5ED329d073A847Ec3D54aC767f7E099c29bb2',
  '0x30c1D9b1cbD5590D6dA01069a331E110482a8a91', '0x0C5142BC58f9A61AB8C3D2085DD2F4e550c5cE0B', '0x768BE13e1680b5ebE0024C42c896E3dB59ec0149',
  '0xc73dC7aE7A4fa40517aAfa941AE1ee436B91a12c', '0x6921B130D297cc43754afba22e5EAc0FBf8Db75b', '0x1bc0c42215582d5A085795f4baDbaC3ff36d1Bcb',
  '0xcA5c7a459bECAAC1f2b5eE28bB8A29875B1a37A6', '0xebbf4c3A447dbcC1e1f59076Aed36B0B0c10EFAF', '0x6668D4A6605a27e5Ee51edA040581155EddC6666',
  '0x4798F71719c2eC8e405610f0F886692F97Ef8453', '0xf028d09E71E436b3d6187b0299562E0cC5E1d331', '0xFC9C0963528b5715B7a611071226cEa925daE018',
  '0x779a248BA71143f17E9Dc8964c7D89303d927f28', '0x2B999ad6BE65606020F68f0128Ff0188A1E9aFFC', '0x01F6ecdF63Df2EaDF84BbF7b649c89Eb1BC74927',
  '0x3ec2156D4c0A9CBdAB4a016633b7BcF6a8d68Ea2', '0xB1a03EdA10342529bBF8EB700a06C60441fEf25d', '0xEb6d78148F001F3aA2f588997c5E102E489Ad341',
  '0x1111111111166b7FE7bd91427724B487980aFc69', '0xbf1aeA8670D2528E08334083616dD9C5F3B087aE', '0xB200000000000000000000eaF40b03741bB4c801',
  '0x1543C40C665813a7Df31240F78aaC6C585441501',
];

// ═══════════════════════════ CLASSIFY ═══════════════════════════

function classifyFromLabels(pair) {
  const lb = (pair.labels || []).map((x) => String(x).toLowerCase());
  const dex = String(pair.dexId || '').toLowerCase();
  if (lb.includes('v4')) return 'v4';
  if (lb.includes('v3') || lb.includes('clamm')) return 'v3';
  if (lb.includes('v2')) return 'v2';
  // Bez label: ne znaeme, ke proverime on-chain
  return 'unknown';
}

/**
 * Surovo chitaj slot0() so 5-8 zborovi (Uniswap V3 = 7, Slipstream = 6, CLAMM = 5).
 * Zbor 0 = sqrtPriceX96, zbor 1 = tick (int24).
 * NE koristime ABI decode zatoa sto razlichnite fork-ovi imaat razlichen broj polinja
 * i ABI decoder-ot frla "could not decode result data".
 */
function decodeSlot0Raw(raw) {
  if (!raw || raw === '0x') return null;
  const b = raw.slice(2);
  if (b.length < 128) return null;
  const w0 = BigInt('0x' + b.slice(0, 64));
  const w1 = BigInt('0x' + b.slice(64, 128));
  if (w0 === 0n) return null;
  const tickU32 = Number(BigInt.asUintN(32, w1));
  const tick = Number(BigInt.asIntN(32, BigInt(tickU32)));
  return { sqrtPriceX96: w0, tick };
}

/**
 * KLASIFIKACIJA na DEX pool — avtomatska, on-chain.
 *
 * Tipovi (videni na Base):
 *   'v3'        — slot0() postoi (Uni V3, Slipstream, Alien, Sushi, Solidly, ...)
 *   'v2'        — getReserves() postoi, NEMA slot0, IMAA V2 swap(uint,uint,address,bytes)
 *   'v3_hybrid' — NEMA slot0, IMA getReserves() + liquidity() + V3 swap(address,bool,int256,uint160,bytes)
 *                 (Hydrex CLAMM, Quickswap V3)
 *   'v4'        — 32-bajten poolId (PoolManager)
 *
 * @returns {kind, sqrtPriceX96?, tick?, liquidity?, fee?, tickSpacing?}
 */
async function classifyOnChain(http, addr) {
  if (/^0x[0-9a-f]{64}$/i.test(addr)) {
    return { kind: 'v4', isV4: true };
  }
  const code = await http.getCode(addr).catch(() => '0x');
  if (!code || code === '0x') return null;

  const tryCall = async (sel) => {
    try {
      const r = await http.call({ to: addr, data: sel });
      return r && r !== '0x' ? r : null;
    } catch (_) {
      return null;
    }
  };
  // Custom error = funkcijata POSTOI (parametrite se loshi)
  const fnExists = async (sel) => {
    try {
      await http.call({ to: addr, data: sel + '0'.repeat(384) });
      return true;
    } catch (e) {
      const d = e?.data || e?.info?.error?.data || '';
      return typeof d === 'string' && /^0x[0-9a-f]{8}/i.test(d);
    }
  };

  // ── 1) Klasicen CLAMM: slot0() postoi ──
  const slot0 = await tryCall('0x3850c7bd');
  if (slot0 && decodeSlot0Raw(slot0)) {
    return { kind: 'v3' };
  }

  // ── 2) Nema slot0 → vidi dali ima getReserves ──
  const res = await tryCall('0x0902f1ac');
  if (res && res.length - 2 >= 128) {
    const b = res.slice(2);
    const r0 = BigInt('0x' + b.slice(0, 64));
    const r1 = BigInt('0x' + b.slice(64, 128));
    if (r0 === 0n || r1 === 0n) return null;
    // Ima li V3 swap ABI? (Hydrex/Quickswap)
    const v3swap = await fnExists('0x128acb08'); // swap(address,bool,int256,uint160,bytes)
    if (v3swap) {
      // Hybrid: treba liquidity() za CLAMM matematika
      const liq = await tryCall('0x1a686502');
      if (!liq || liq.length - 2 < 64) return null;
      return { kind: 'v3_hybrid' };
    }
    return { kind: 'v2' };
  }

  return null;
}

// ═══════════════════════════ FETCH POOLS ═══════════════════════════

async function fetchPoolsForToken(token) {
  const url = `${DS_BASE}/token-pairs/v1/${NETWORK}/${token}`;
  try {
    const d = await fetchJson(url);
    return Array.isArray(d) ? d : [];
  } catch (e) {
    const msg = e && e.message ? e.message : String(e);
    log(`DS fetch err za ${token.slice(0, 10)}: ${msg}`);
    return [];
  }
}

/** Paralelen fetch so ogranicen concurrency. */
async function mapLimit(items, limit, fn) {
  const out = new Array(items.length);
  let i = 0;
  const workers = Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (true) {
      const idx = i++;
      if (idx >= items.length) return;
      out[idx] = await fn(items[idx], idx);
    }
  });
  await Promise.all(workers);
  return out;
}

// ═══════════════════════════ VERIFY (on-chain) ═══════════════════════════

async function rpcRetry(fn, tries = 3) {
  let last;
  for (let i = 0; i < tries; i++) {
    try {
      return await fn();
    } catch (e) {
      last = e;
      await sleep(300 * (i + 1));
    }
  }
  throw last;
}

/**
 * Verifikuvaj pool on-chain. Vrakja PoolJson ili null.
 * PoolJson format e ISTIOT kako od getPoolsGeckoTerminal (za kompatibilnost so node generator).
 */
async function verifyOne(http, pair, kindHint) {
  const addr = pair.pairAddress;
  if (!addr) return null;

  // ── 1) Klasifikacija ──
  let cls = await classifyOnChain(http, addr);
  if (!cls) return null;
  const kind = cls.kind;
  if (kind === 'v2' && V2_SKIP) return null; // V2 isklucheno so ENABLE_V2=0

  const baseTok = pair.baseToken?.address;
  const quoteTok = pair.quoteToken?.address;
  if (!baseTok || !quoteTok) return null;

  // ── 2) Token redosled + decimals ──
  // VAZHNO: redosledot MORA da e od on-chain token0()/token1(), NE od DexScreener
  // (DexScreener baseToken/quoteToken ne sekogash se poklopuvaat so on-chain redosledot
  //  i toa dava pogreshna cena -> lazni arbitrazhi od stotici ETH).
  let token0, token1, dec0, dec1;
  try {
    if (kind === 'v4') {
      // V4: currency0 < currency1 po adresa (spored PoolKey pravilo)
      const bt = baseTok.toLowerCase();
      const qt = quoteTok.toLowerCase();
      token0 = bt < qt ? bt : qt;
      token1 = bt < qt ? qt : bt;
    } else {
      const tc = new ethers.Contract(addr, ABIS.TOKENS, http);
      token0 = (await rpcRetry(() => tc.token0())).toLowerCase();
      token1 = (await rpcRetry(() => tc.token1())).toLowerCase();
      // Sanity: on-chain token0/token1 MORAA da bidat istite dva tokena kako vo pair
      const pairSet = new Set([baseTok.toLowerCase(), quoteTok.toLowerCase()]);
      if (!pairSet.has(token0) || !pairSet.has(token1)) {
        // Pool-ot ne e za ovoj pair — odfrli (sprecuva megushan redosled)
        return null;
      }
      if (token0 === token1) return null;
    }
    const erc = new ethers.Contract(token0, ABIS.ERC20, http);
    dec0 = Number(await rpcRetry(() => erc.decimals()));
    const erc1 = new ethers.Contract(token1, ABIS.ERC20, http);
    dec1 = Number(await rpcRetry(() => erc1.decimals()));
  } catch (e) {
    return null;
  }
  if (!Number.isFinite(dec0) || !Number.isFinite(dec1)) return null;

  // ── 3) State ──
  let sqrtPriceX96 = 0n;
  let liquidity = 0n;
  let tick = 0;
  let tickSpacing = 0;
  let fee = 0;
  let effectiveFee = null;
  let dynFee = false;
  let protocolFee = null;
  let lastKnownFee = null;
  let v2Reserve0 = 0n;
  let v2Reserve1 = 0n;

  if (kind === 'v3') {
    try {
      // Surovo: ne koristime ABI (razlichen layout megju Uni V3 / Slipstream / CLAMM)
      const raw = await rpcRetry(() => http.call({ to: addr, data: '0x3850c7bd' }));
      const s = decodeSlot0Raw(raw);
      if (!s) return null;
      sqrtPriceX96 = s.sqrtPriceX96;
      tick = s.tick;

      // liquidity() = 0x1a686502
      const rawLiq = await rpcRetry(() => http.call({ to: addr, data: '0x1a686502' })).catch(() => null);
      if (rawLiq && rawLiq !== '0x' && rawLiq.length - 2 >= 64) {
        liquidity = BigInt('0x' + rawLiq.slice(2, 2 + 64));
      }

      // tickSpacing() = 0xd0c93a7c
      const rawTs = await http.call({ to: addr, data: '0xd0c93a7c' }).catch(() => null);
      if (rawTs && rawTs !== '0x' && rawTs.length - 2 >= 64) {
        // int24 response: posledni 4 bajti od 32B zborot
        const w = BigInt('0x' + rawTs.slice(2, 2 + 64));
        const v = Number(BigInt.asIntN(32, BigInt.asUintN(32, w)));
        if (Number.isFinite(v) && v !== 0) tickSpacing = v;
      }

      // fee() = 0xddca3f43 (Slipstream vrakja uint256; Uni V3 uint24)
      const rawFee = await http.call({ to: addr, data: '0xddca3f43' }).catch(() => null);
      if (rawFee && rawFee !== '0x' && rawFee.length - 2 >= 64) {
        const f = Number(BigInt('0x' + rawFee.slice(2, 2 + 64)));
        if (f > 0 && f < 1000000) {
          effectiveFee = f;
          fee = f;
          lastKnownFee = f;
        } else {
          dynFee = true;
        }
      } else {
        dynFee = true;
      }
      // V3 pool bez fee (fee() ne vrati validna vrednost): matematikata so 0 fee
      // precentuva dobivka -> mrtvi kandidati. Skip.
      if (dynFee) return null;
    } catch (e) {
      return null;
    }
  } else if (kind === 'v2') {
    try {
      const v2 = new ethers.Contract(addr, ABIS.V2_RESERVES, http);
      const r = await rpcRetry(() => v2.getReserves());
      v2Reserve0 = r.reserve0;
      v2Reserve1 = r.reserve1;
      // V2 nema sqrtPrice. Uniswap V3 definira sqrtPriceX96 = sqrt(RAW price) * 2^96,
      // kade RAW price = reserve1_raw / reserve0_raw (BEZ decimal adjustment).
      // (Porano koristevme HUMAN price -> 10^(d0-d1) greshka = lazni arbitrazhi.)
      if (r.reserve0 > 0n) {
        const rawPrice = Number(r.reserve1) / Number(r.reserve0);
        sqrtPriceX96 = BigInt(Math.floor(Math.sqrt(rawPrice) * 2 ** 96));
      }
      // V2 nema "liquidity" (L). Za isUsable (BigInt>0) stavame geometric mean
      // na rezervite — toa e smislena "L" ekvivalent za constant product.
      const g = r.reserve0 < r.reserve1 ? r.reserve0 : r.reserve1;
      liquidity = g > 0n ? g : r.reserve0;

      // ── BAG FIX: V2 fee-ot N E sekogash 0.30%! ──
      // Aerodrome V2 (volatile AMM) ima DINAMICHEN fee (vidovme 1.00% na WETH/AERO).
      // Ako pretpostavime 0.3% a vistinskiot e 1%, skenerot PREOCENUVA izlez ~0.7%
      // -> lazhni arbitrazhi koi SIM gi otfrla ("no profit").
      // Zatoa: go probame pool-ot preku getAmountOut() i go izveduvame vistinskiot fee.
      let probedFee = 3000;
      try {
        const probe = r.reserve0 / 10000n; // 0.01% od rezervata
        if (probe > 0n) {
          const cd = '0xf140a35a'
            + probe.toString(16).padStart(64, '0')
            + token0.slice(2).padStart(64, '0');
          const out = await http.call({ to: addr, data: cd });
          if (out && out !== '0x' && out.length - 2 >= 64) {
            const outAmt = BigInt(out.slice(0, 66));
            const rIn = r.reserve0;
            const rOut = r.reserve1;
            if (outAmt > 0n && outAmt < rOut) {
              // out = rOut*x/(rIn+x)  =>  x = out*rIn/(rOut-out);  fee = 1 - x/probe
              const x = (outAmt * rIn) / (rOut - outAmt);
              if (x > 0n && x < probe) {
                const f = Number(probe - x) / Number(probe);
                if (f > 0 && f < 0.1) probedFee = Math.round(f * 1e6);
              }
            }
          }
        }
      } catch (_) {}

      fee = probedFee;
      effectiveFee = probedFee;
      tickSpacing = 60;
    } catch (e) {
      return null;
    }
  } else if (kind === 'v3_hybrid') {
    try {
      // VAZHNO: getReserves() e STALE (Hydrex go vrakja istoto so denovi).
      // Vistinskata cena e vo posledniot Swap event (sqrtPriceX96).
      // Swap topic na Hydrex: 0x121cb44e... (UniV3 e c42079f9)
      const HY = '0x121cb44ee54098b1a04743c487e7460d8dd429b27f88b1f4d4767396e1a59f79';
      const UNI = '0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67';
      let found = false;
      for (const topic of [HY, UNI]) {
        try {
          const cur = await http.getBlockNumber();
          const logs = await http.getLogs({
            address: addr,
            fromBlock: cur - 45000,
            toBlock: 'latest',
            topics: [topic],
          });
          if (logs.length > 0) {
            const last = logs[logs.length - 1];
            const d = last.data.slice(2);
            // Uni V3 Swap: (sender, recipient) indexed + (amount0, amount1, sqrtPriceX96, liquidity, tick)
            // Hydrex Swap:  (sender, recipient) indexed + (amount0, amount1, sqrtPriceX96, liquidity, tick, fee)
            sqrtPriceX96 = BigInt('0x' + d.slice(128, 192));
            liquidity = BigInt('0x' + d.slice(192, 256));
            if (sqrtPriceX96 > 0n) {
              found = true;
              log(`  hybrid ${addr.slice(0, 10)}: sqrt od Swap event (${topic.slice(0, 10)})`);
            }
            break;
          }
        } catch (_) {}
      }
      if (!found) {
        // Fallback: getReserves (stale, no barem blisku)
        log(`  hybrid ${addr.slice(0, 10)}: NEMA Swap log -> getReserves fallback`);
        const rawRes = await rpcRetry(() => http.call({ to: addr, data: '0x0902f1ac' }));
        if (!rawRes || rawRes.length - 2 < 128) return null;
        const b = rawRes.slice(2);
        v2Reserve0 = BigInt('0x' + b.slice(0, 64));
        v2Reserve1 = BigInt('0x' + b.slice(64, 128));
        if (v2Reserve0 > 0n) {
          const rawPrice = Number(v2Reserve1) / Number(v2Reserve0);
          sqrtPriceX96 = BigInt(Math.floor(Math.sqrt(rawPrice) * 2 ** 96));
        }
        const rawLiq = await rpcRetry(() => http.call({ to: addr, data: '0x1a686502' }));
        if (rawLiq && rawLiq.length - 2 >= 64) liquidity = BigInt('0x' + rawLiq.slice(2, 2 + 64));
      }
      // Reservite gi zemame za evidencija (ne za cena)
      const rawRes2 = await rpcRetry(() => http.call({ to: addr, data: '0x0902f1ac' })).catch(() => null);
      if (rawRes2 && rawRes2.length - 2 >= 128) {
        const b2 = rawRes2.slice(2);
        v2Reserve0 = BigInt('0x' + b2.slice(0, 64));
        v2Reserve1 = BigInt('0x' + b2.slice(64, 128));
      }
      if (sqrtPriceX96 === 0n || liquidity === 0n) return null;

      // fee + tickSpacing
      const rawFee = await http.call({ to: addr, data: '0xddca3f43' }).catch(() => null);
      if (rawFee && rawFee !== '0x' && rawFee.length - 2 >= 64) {
        const f = Number(BigInt('0x' + rawFee.slice(2, 2 + 64)));
        if (f > 0 && f < 1000000) { effectiveFee = f; fee = f; lastKnownFee = f; }
        else dynFee = true;
      } else dynFee = true;
      // Hybrid pool bez fee -> istiot problem (0 fee matematika). Skip.
      if (dynFee) return null;
      const rawTs = await http.call({ to: addr, data: '0xd0c93a7c' }).catch(() => null);
      if (rawTs && rawTs !== '0x' && rawTs.length - 2 >= 64) {
        const v = Number(BigInt.asIntN(32, BigInt.asUintN(32, BigInt('0x' + rawTs.slice(2, 66)))));
        if (Number.isFinite(v) && v > 0) tickSpacing = v;
      }
    } catch (e) {
      return null;
    }
  } else if (kind === 'v4') {
    const poolId = addr;
    try {
      const sv = new ethers.Contract(V4_STATE_VIEW, ABIS.V4_STATE, http);
      const s = await rpcRetry(() => sv.getSlot0(poolId)).catch(() => null);
      if (!s) return null; // poolId od DexScreener ne postoi on-chain -> drop (bez guess!)
      sqrtPriceX96 = s.sqrtPriceX96;
      tick = Number(s.tick);
      protocolFee = Number(s.protocolFee);
      const lp = Number(s.lpFee);
      effectiveFee = lp;
      lastKnownFee = lp;
      const liq = new ethers.Contract(V4_STATE_VIEW, ABIS.V4_LIQ, http);
      liquidity = await rpcRetry(() => liq.getLiquidity(poolId));
      // VRATI go ISTINSKIOT PoolKey: deriviraj komponenti i proveri keccak == poolId.
      // fee MORA da e RAW PoolKey.fee (0x800000 za dynamic), NE tekovniot lpFee!
      const WETH = '0x4200000000000000000000000000000000000006';
      const coder = ethers.AbiCoder.defaultAbiCoder();
      const t0 = token0.toLowerCase(), t1 = token1.toLowerCase();
      const prs = new Set([t0 + '|' + t1]);
      if (t0 === WETH || t1 === WETH) prs.add((t0 === WETH ? ZERO : t0) + '|' + (t1 === WETH ? ZERO : t1));
      const feeCands = [...new Set([lp, 0x800000, 100, 500, 2500, 3000, 10000])].filter((f) => f >= 0 && f <= 0xffffff);
      const tsCands = [1, 2, 5, 10, 20, 30, 60, 100, 200];
      let matched = null;
      for (const pr of prs) {
        let [c0, c1] = pr.split('|');
        if (c0 > c1) [c0, c1] = [c1, c0]; // currency0 < currency1
        for (const f of feeCands) {
          for (const ts of tsCands) {
            const h = ethers.keccak256(coder.encode(
              ['address', 'address', 'uint24', 'int24', 'address'],
              [c0, c1, f, ts, ZERO]));
            if (h.toLowerCase() === poolId.toLowerCase()) { matched = { f, ts }; break; }
          }
          if (matched) break;
        }
        if (matched) break;
      }
      if (!matched) {
        // hooks != 0 ili exotichen fee/ts — komponentite se nepoznati bez Initialize
        // event; swap so vishka komponenti ke revertnue -> drop za sigurnost.
        return null;
      }
      fee = matched.f;          // RAW PoolKey.fee
      tickSpacing = matched.ts; // istinska tickSpacing (bez guess)
    } catch (e) {
      return null;
    }
  }

  if (sqrtPriceX96 === 0n) return null;
  // Fallback za tickSpacing: ako e 0 (nekoi fork-ovi ne go izlozhуваат), zemi od fees:
  // 100ppm -> 1, 500 -> 10, 3000 -> 60, 10000 -> 200
  if (tickSpacing === 0) {
    const f = effectiveFee || 3000;
    tickSpacing = f <= 100 ? 1 : f <= 500 ? 10 : f <= 3000 ? 60 : 200;
  }

  // ── 4) Filtriraj po likvidnost (minimalna) ──
  // V3/V4: L > 0. V2: sekogash OK ako sme stignale dovde.
  if (kind !== 'v2' && liquidity === 0n) return null;

  const tvlUsd = Number(pair.liquidity?.usd || 0);
  const volume24h = Number(pair.volume?.h24 || 0);

  // Cena token1/token0 (human units) — bara getRoutesForPoolsGeckoBase (isUsable)
  const sqrtF = Number(sqrtPriceX96) / 2 ** 96;
  const price = sqrtF * sqrtF * 10 ** (dec0 - dec1); // token1 per token0
  if (!(price > 0) || !Number.isFinite(price)) return null;

  return {
    pool: addr,
    kind: `${pair.dexId}_${kind}`,
    dexId: pair.dexId,
    stateChainAdapter:
      kind === 'v4' ? 'v4_poolmanager' : kind === 'v2' ? 'v2' : kind === 'v3_hybrid' ? 'v3_hybrid' : 'v3',
    poolClass: kind,
    // ── iminja KOI GI BARA getRoutesForPoolsGeckoBase.cjs ──
    token0: token0,
    token1: token1,
    fee: fee,
    price: price,
    // ── originalni polinja (kompatibilnost) ──
    token0Addr: token0,
    token1Addr: token1,
    dec0,
    dec1,
    sqrtPriceX96: sqrtPriceX96.toString(),
    liquidity: liquidity.toString(),
    tick,
    tickSpacing,
    feeRaw: fee,
    effectiveFee,
    lastKnownFee,
    dynFee,
    protocolFee,
    staticBaseFee: fee,
    hasHooks: false,
    swapHooks: false,
    hooksAddress: null,
    t0Native: token0 === ZERO,
    t1Native: token1 === ZERO,
    tvlUsd,
    volume24h,
    reserve0: v2Reserve0.toString(),
    reserve1: v2Reserve1.toString(),
    _labels: pair.labels || [],
  };
}

// V2 = isklucheno po default (kontraktot go ima, no node generatorot/scan-ot
// uste ne go poddrzuvaat). Vkluchi so ENABLE_V2=1 koga ke bide gotov.
const V2_SKIP = process.env.ENABLE_V2 !== '1';

function readCache() {
  if (DISABLE_CACHE) return null;
  try {
    const raw = fs.readFileSync(CACHE_FILE, 'utf8');
    const d = JSON.parse(raw);
    const ageMs = Date.now() - new Date(d.GENERATED_AT).getTime();
    return { ageMs, data: d };
  } catch (_) {
    return null;
  }
}

function writeCache(pools) {
  const data = { GENERATED_AT: new Date().toISOString(), POOLS: pools };
  try {
    fs.writeFileSync(CACHE_FILE, JSON.stringify(data, null, 2));
  } catch (e) {
    log(`cache write err: ${e.message}`);
  }
}

// ═══════════════════════════ MAIN ═══════════════════════════

async function getPoolsDexScreener() {
  if (!HTTP_RPC) {
    throw new Error('HTTP_RPC ne e postaven (.env) — bez nego nema on-chain verify');
  }

  const cache = readCache();
  if (!FORCE_REFRESH && cache && cache.ageMs < CACHE_MAX_AGE_MS) {
    const h = (cache.ageMs / 3600000).toFixed(2);
    log(`✅ cache (${h}h, ${cache.data.POOLS.length} pools)`);
    return cache.data.POOLS;
  }

  const http = new ethers.JsonRpcProvider(HTTP_RPC, 8453, { staticNetwork: true });

  // ── 1) Fetch od DexScreener za sekoj token ──
  // ── 1) ITERATIVNO SIRENJE NA TOKENI ──
  // DexScreener vrakja max ~30 para PO TOKEN, zatoa brojot na pool-ovi e ogranichen
  // od brojot na tokeni shto gi barame. Zatoa: od sekoj najden par gi zemame
  // baseToken/quoteToken i gi barame i niv (round 2, 3...).
  const expandRounds = Math.max(1, Number(process.env.TOKEN_EXPAND_ROUNDS || 3));
  const maxTokens = Number(process.env.MAX_TOKENS || 600);
  const ZERO_ADDR = '0x0000000000000000000000000000000000000000';

  const byAddr = new Map();
  const queried = new Set();
  let frontier = TOKENS.map((t) => t.toLowerCase()).slice(0, maxTokens);
  let dup = 0;

  for (let round = 1; round <= expandRounds; round++) {
    const todo = frontier.filter((t) => !queried.has(t) && t !== ZERO_ADDR);
    if (todo.length === 0) break;
    log(`round ${round}: fetching ${todo.length} tokens (conc=${DS_CONCURRENCY})`);
    const perToken = await mapLimit(todo, DS_CONCURRENCY, async (t, idx) => {
      queried.add(t);
      const pairs = await fetchPoolsForToken(t);
      if ((idx + 1) % 25 === 0) log(`  ${idx + 1}/${todo.length}`);
      return pairs;
    });

    const newTokens = new Set();
    for (const pairs of perToken) {
      for (const p of pairs) {
        const a = (p.pairAddress || '').toLowerCase();
        if (!a) continue;
        if (byAddr.has(a)) {
          dup++;
        } else {
          byAddr.set(a, p);
        }
        for (const side of ['baseToken', 'quoteToken']) {
          const addr = (p[side] && p[side].address ? p[side].address : '').toLowerCase();
          if (addr && addr !== ZERO_ADDR && !queried.has(addr)) newTokens.add(addr);
        }
      }
    }
    log(`round ${round}: unique pairs=${byAddr.size}, novi tokeni=${newTokens.size}`);
    frontier = [...newTokens].slice(0, Math.max(0, maxTokens - queried.size));
    if (queried.size >= maxTokens) break;
  }
  log(`unique pairs: ${byAddr.size} (duplikati: ${dup}), queried tokens: ${queried.size}`);

  // ── 3) Filtriraj po likvidnost/volume ──
  const all = [...byAddr.values()];
  const passing = all.filter((p) => {
    const liq = Number(p.liquidity?.usd || 0);
    const vol = Number(p.volume?.h24 || 0);
    return liq >= MIN_TVL_USD && vol >= MIN_VOLUME_24H_USD;
  });
  log(`po filter (liq>=$${MIN_TVL_USD.toLocaleString()} && vol>=$${MIN_VOLUME_24H_USD.toLocaleString()}): ${passing.length}`);

  // ── 4) On-chain klasifikacija + verify ──
  log(`verifying ${passing.length} pools on-chain (conc=${VERIFY_CONCURRENCY})...`);
  let checked = 0;
  let okCount = 0;
  const verifiedRaw = await mapLimit(passing, VERIFY_CONCURRENCY, async (p) => {
    const hint = classifyFromLabels(p);
    const v = await verifyOne(http, p, hint);
    checked++;
    if (v) okCount++;
    if (checked % 25 === 0) log(`  verified ${checked}/${passing.length} (${okCount} OK)`);
    return v;
  });

  const verified = verifiedRaw.filter(Boolean);

  // ── 4.5) Dedup po realen poolId (2 DexScreener zapisa moze da se istiot V4 pool) ──
  const seenPid = new Set();
  const deduped = [];
  for (const p of verified) {
    const pid = (p.pool || '').toLowerCase();
    if (seenPid.has(pid)) continue;
    seenPid.add(pid);
    deduped.push(p);
  }
  if (deduped.length !== verified.length) log(`  dedup po poolId: ${verified.length} -> ${deduped.length}`);

  // ── 5) Sortiraj po score ──
  const scored = deduped
    .map((p) => ({ ...p, score: 0.8 * p.volume24h + 0.2 * p.tvlUsd }))
    .sort((a, b) => b.score - a.score);

  log(`✅ verified: ${scored.length} pools`);
  const byKind = {};
  for (const p of scored) byKind[p.stateChainAdapter] = (byKind[p.stateChainAdapter] || 0) + 1;
  log(`  by adapter: ${JSON.stringify(byKind)}`);
  const byDex = {};
  for (const p of scored) byDex[p.dexId] = (byDex[p.dexId] || 0) + 1;
  log(`  by DEX: ${JSON.stringify(byDex)}`);

  if (scored.length === 0) throw new Error('0 validni pool-ovi — proveri HTTP_RPC / filters');

  writeCache(scored);
  return scored;
}

if (require.main === module) {
  (async () => {
    const pools = await getPoolsDexScreener();
    console.log(
      JSON.stringify(
        { GENERATED_AT: Math.floor(Date.now() / 1000), POOLS: pools },
        null,
        2
      )
    );
  })().catch((e) => {
    console.error(e);
    process.exit(1);
  });
}

module.exports = { getPoolsDexScreener };
