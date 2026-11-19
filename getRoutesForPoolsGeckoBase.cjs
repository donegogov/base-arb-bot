/**
 * getRoutesForPoolsGeckoBase.cjs
 * -------------------------------
 * Generira SAMO zatvoreni ciklusi WETH -> ... -> WETH (MIN_HOPS..MAX_HOPS).
 * Native ETH (V4, 0x0) i WETH se ist jazol vo grafot; native flagot ostanuva na pool-ot
 * (t0Native / token0Addr) i na rutata (unwrapAtStart / wrapAtEnd).
 *
 * ENV: MAX_HOPS, MIN_HOPS, MAX_ROUTES, MAX_ROUTES_PER_START (0 = bez limit), MIN_TVL_USD
 * CLI: node getRoutesForPoolsGeckoBase.cjs
 */

'use strict';

const fs = require('fs');
const path = require('path');
const { getPoolsGeckoTerminalBaseTopDexes } = require('./getPoolsGeckoTerminalBaseTopDexes.cjs');
const { getPoolsDexScreener } = require('./getPoolsDexScreener.cjs');

const ZERO = '0x0000000000000000000000000000000000000000';
const WETH = '0x4200000000000000000000000000000000000006';

const MAX_HOPS = Math.max(2, Number(process.env.MAX_HOPS || 5));
const MIN_HOPS = Math.max(2, Number(process.env.MIN_HOPS || 2));
const MAX_ROUTES = Number(process.env.MAX_ROUTES || 5_000_000);
const MAX_ROUTES_PER_START = Number(process.env.MAX_ROUTES_PER_START || 0);
const MIN_TVL_USD = Number(process.env.MIN_TVL_USD || 0);

const log = (...a) => console.error('[routes]', ...a);

// ETH i WETH = ist jazol
const canon = (t) => (t === ZERO ? WETH : t);
const num = (x) => (Number.isFinite(Number(x)) ? Number(x) : 0);

// ═══════════════════════════════════════════════════════════════════
// VALIDITY
// ═══════════════════════════════════════════════════════════════════
function isUsable(p) {
  if (!p || !p.token0 || !p.token1) return false;
  if (p.dec0 == null || p.dec1 == null) return false;
  // V3Hybrid: ima sqrtPrice (izveden) + liquidity + rezervi. Treba site.
  if (p.stateChainAdapter === 'v3_hybrid') {
    if (p.sqrtPriceX96 == null || p.liquidity == null) return false;
    try {
      if (BigInt(p.liquidity) <= 0n) return false;
      if (BigInt(p.reserve0 || 0) <= 0n || BigInt(p.reserve1 || 0) <= 0n) return false;
    } catch (_) {
      return false;
    }
    if (!(p.price > 0) || !Number.isFinite(p.price)) return false;
    if (MIN_TVL_USD > 0 && num(p.tvlUsd) < MIN_TVL_USD) return false;
    if (canon(p.token0) === canon(p.token1)) return false;
    return true;
  }
  // V2: namesto sqrtPriceX96/liquidity bara rezervi
  if (p.stateChainAdapter === 'v2') {
    try {
      if (BigInt(p.reserve0 || 0) <= 0n || BigInt(p.reserve1 || 0) <= 0n) return false;
    } catch (_) {
      return false;
    }
    if (!(p.price > 0) || !Number.isFinite(p.price)) return false;
    if (MIN_TVL_USD > 0 && num(p.tvlUsd) < MIN_TVL_USD) return false;
    if (canon(p.token0) === canon(p.token1)) return false;
    return true;
  }
  if (p.sqrtPriceX96 == null || p.liquidity == null) return false;
  try {
    if (BigInt(p.liquidity) <= 0n) return false;
  } catch (_) {
    return false;
  }
  if (!(p.price > 0) || !Number.isFinite(p.price)) return false;
  // static pool mora da ima fee
  if (p.dynFee !== true && (p.fee == null || !Number.isFinite(Number(p.fee)))) return false;
  if (p.tickSpacing == null || !(Number(p.tickSpacing) > 0)) return false;
  if (MIN_TVL_USD > 0 && num(p.tvlUsd) < MIN_TVL_USD) return false;
  // ETH/WETH pool (isti jazol) nema smisla
  if (canon(p.token0) === canon(p.token1)) return false;
  return true;
}

// ═══════════════════════════════════════════════════════════════════
// CLASSIFY
//   static        — cista matematika (ukluchuvajki hooks bez swap callbacks)
//   dynFee        — matematika, ama fee se chita od state (slot0 lpFee / Swap event)
//   hooks         — hook so swap callbacks -> quoter / API povik vo Rust
//   dynFee+hooks  — dvete
// Swap-relevantni bitovi na hook adresata:
//   BEFORE_SWAP 1<<7, AFTER_SWAP 1<<6, BEFORE_SWAP_RETURNS_DELTA 1<<3, AFTER_SWAP_RETURNS_DELTA 1<<2
// ═══════════════════════════════════════════════════════════════════
const SWAP_HOOK_MASK = (1n << 7n) | (1n << 6n) | (1n << 3n) | (1n << 2n);

function hasSwapHooks(p) {
  if (p.hasHooks !== true || !p.hooks) return false;
  try {
    return (BigInt(p.hooks) & SWAP_HOOK_MASK) !== 0n;
  } catch (_) {
    return true; // ne mozham da proverim -> bezbedno kako hooks
  }
}

function classifyPool(p) {
  const dyn = p.dynFee === true;
  const sh = hasSwapHooks(p);
  if (dyn && sh) return 'dynFee+hooks';
  if (dyn) return 'dynFee';
  if (sh) return 'hooks';
  return 'static';
}

const complexityOf = (cls) => (cls === 'static' ? 0 : cls === 'dynFee' ? 1 : 2);

function kindOf(p) {
  if (p.stateChainAdapter === 'v4_poolmanager') return 'uni_v4';
  if (p.stateChainAdapter === 'v2') return `${p.dexId}_v2`;
  if (p.stateChainAdapter === 'v3_hybrid') return `${p.dexId}_v3h`;
  const d = String(p.dexId || '');
  if (d.startsWith('aerodrome-slipstream')) return 'slipstream';
  if (d.startsWith('pancakeswap')) return 'pancake_v3';
  return 'uni_v3';
}

// ═══════════════════════════════════════════════════════════════════
// FEE — denominator 1_000_000 (500 = 0.05%)
// ═══════════════════════════════════════════════════════════════════
const DYN_FEE_FLAG = 0x800000;

function feesFor(p) {
  const dyn = p.dynFee === true;
  const raw = p.feeRaw != null ? Number(p.feeRaw) : Number(p.fee);
  return {
    effectiveFee: dyn ? null : Number(p.fee),       // static: fee; dynFee: null
    staticBaseFee: raw & ~DYN_FEE_FLAG,             // 0 = potpolno dinamichen
    feeRaw: raw,
    lastKnownFee: dyn && p.lpFee != null ? Number(p.lpFee) : null, // od slot0
  };
}

// ═══════════════════════════════════════════════════════════════════
// GRAPH — canonical token -> [pools] (sortirano po volume DESC, edna{sh})
//         toWeth: token -> pools koi go povrzuvaat so WETH (za posledno nivo)
// ═══════════════════════════════════════════════════════════════════
function otherToken(pool, from) {
  const a = canon(pool.token0);
  const b = canon(pool.token1);
  if (a === from) return b;
  if (b === from) return a;
  return null;
}

function buildGraph(pools) {
  const graph = new Map();
  const toWeth = new Map();
  const add = (m, k, p) => {
    let arr = m.get(k);
    if (!arr) m.set(k, (arr = []));
    arr.push(p);
  };

  const sorted = [...pools].sort((a, b) => num(b.volume24h) - num(a.volume24h));
  for (const p of sorted) {
    const a = canon(p.token0);
    const b = canon(p.token1);
    add(graph, a, p);
    add(graph, b, p);
    if (a === WETH) add(toWeth, b, p);
    else if (b === WETH) add(toWeth, a, p);
  }
  return { graph, toWeth };
}

// ═══════════════════════════════════════════════════════════════════
// DFS — site zatvoreni ciklusi WETH -> ... -> WETH
// Na posledno nivo se gledaat samo pool-ovi kon WETH (toWeth).
// ═══════════════════════════════════════════════════════════════════
function generateArbRoutes(pools, maxHops = MAX_HOPS, minHops = MIN_HOPS) {
  const usable = pools.filter(isUsable);
  log(`usable: ${usable.length}/${pools.length}`);

  const byClass = {};
  for (const p of usable) {
    const c = classifyPool(p);
    byClass[c] = (byClass[c] || 0) + 1;
  }
  log('po klasa:', byClass);

  const { graph, toWeth } = buildGraph(usable);
  const routes = [];
  let aborted = false;
  let capped = false;
  let startBase = 0;

  function emit(tokens, poolsPath, closing) {
    routes.push({ tokens: [...tokens, WETH], pools: [...poolsPath, closing] });
    if (routes.length >= MAX_ROUTES) {
      aborted = true;
      log(`!!! MAX_ROUTES (${MAX_ROUTES}) dosegnat`);
    } else if (MAX_ROUTES_PER_START && routes.length - startBase >= MAX_ROUTES_PER_START) {
      capped = true;
    }
  }

  function dfs(tokens, poolsPath, tokenSet, poolSet) {
    const depth = poolsPath.length;
    const last = tokens[tokens.length - 1];
    const lastLevel = depth === maxHops - 1;
    const candidates = lastLevel ? toWeth.get(last) || [] : graph.get(last) || [];

    for (const pool of candidates) {
      if (poolSet.has(pool.pool)) continue;
      const next = otherToken(pool, last);
      if (!next) continue;

      // ── zatvoranje ──
      if (next === WETH) {
        if (depth + 1 >= minHops) {
          emit(tokens, poolsPath, pool);
          if (aborted || capped) return;
        }
        continue;
      }

      if (lastLevel) continue; // (ne se sluchuva: toWeth dava samo WETH)
      if (tokenSet.has(next)) continue;
      // ako sledniot e posledno nivo, mora da ima pool kon WETH
      if (depth + 1 === maxHops - 1 && !toWeth.has(next)) continue;

      tokens.push(next);
      poolsPath.push(pool);
      tokenSet.add(next);
      poolSet.add(pool.pool);

      dfs(tokens, poolsPath, tokenSet, poolSet);

      tokens.pop();
      poolsPath.pop();
      tokenSet.delete(next);
      poolSet.delete(pool.pool);

      if (aborted || capped) return;
    }
  }

  for (const pool of graph.get(WETH) || []) {
    const next = otherToken(pool, WETH);
    if (!next || next === WETH) continue;
    if (maxHops - 1 === 1 && !toWeth.has(next)) continue;

    startBase = routes.length;
    capped = false;
    dfs([WETH, next], [pool], new Set([WETH, next]), new Set([pool.pool]));
    if (aborted) break;
  }

  return routes;
}

// ═══════════════════════════════════════════════════════════════════
// EXPORT — index-based
// ═══════════════════════════════════════════════════════════════════
function exportIndexed(routes, allPools) {
  const tokenIdx = new Map();
  const tokenList = [];
  const poolIdx = new Map();
  const poolList = [];

  const getTokenIdx = (addr) => {
    let i = tokenIdx.get(addr);
    if (i === undefined) {
      i = tokenList.length;
      tokenIdx.set(addr, i);
      tokenList.push(addr);
    }
    return i;
  };
  const getPoolIdx = (p) => {
    let i = poolIdx.get(p.pool);
    if (i === undefined) {
      i = poolList.length;
      poolIdx.set(p.pool, i);
      poolList.push(p);
    }
    return i;
  };

  getTokenIdx(WETH); // WETH_IDX = 0 sekogas

  // token info edna{sh} (O(pools))
  const info = new Map([[WETH, { sym: 'WETH', dec: 18 }]]);
  for (const p of allPools) {
    if (p.token0 !== ZERO && !info.has(p.token0)) info.set(p.token0, { sym: p.sym0 ?? null, dec: p.dec0 });
    if (p.token1 !== ZERO && !info.has(p.token1)) info.set(p.token1, { sym: p.sym1 ?? null, dec: p.dec1 });
  }

  for (const r of routes) {
    for (const t of r.tokens) getTokenIdx(t);
    for (const p of r.pools) getPoolIdx(p);
  }

  const TOKENS = tokenList.map((addr) => {
    const i = info.get(addr) || {};
    return { addr, sym: i.sym ?? null, dec: i.dec ?? null };
  });

  const POOLS = poolList.map((p, idx) => {
    const cls = classifyPool(p);
    const { effectiveFee, staticBaseFee, feeRaw, lastKnownFee } = feesFor(p);
    return {
      idx,
      pool: p.pool,                       // V3: adresa, V4: poolId (bytes32)
      dexId: p.dexId,
      kind: kindOf(p),                    // 'uni_v3' | 'pancake_v3' | 'slipstream' | 'uni_v4'
      stateChainAdapter: p.stateChainAdapter,

      // Tokeni (canonical idx: native ETH -> WETH idx) + raw adresi (V4 PoolKey)
      token0Idx: tokenIdx.get(canon(p.token0)),
      token1Idx: tokenIdx.get(canon(p.token1)),
      token0Addr: p.token0,               // 0x0 = native ETH
      token1Addr: p.token1,
      dec0: p.dec0,
      dec1: p.dec1,
      t0Native: p.token0 === ZERO,
      t1Native: p.token1 === ZERO,

      // Fee
      effectiveFee,                       // null za dynFee; denominator 1e6
      staticBaseFee,
      feeRaw,
      lastKnownFee,                       // dynFee: tekoven lpFee od slot0 (ako go ima)
      protocolFee: p.protocolFee ?? null,
      dynFee: p.dynFee === true,
      hasHooks: p.hasHooks === true,
      swapHooks: hasSwapHooks(p),
      hooksAddress: p.hooks && p.hooks !== ZERO ? p.hooks : null,
      poolClass: cls,

      // State (Rust go azhurira od WS / multicall)
      sqrtPriceX96: p.sqrtPriceX96,
      liquidity: p.liquidity,
      tick: p.tick,
      tickSpacing: p.tickSpacing,
      // V2 / V3Hybrid rezervi (Rust gi azhurira preku getReserves)
      reserve0: p.reserve0 ?? '0',
      reserve1: p.reserve1 ?? '0',

      // Metadata
      tvlUsd: num(p.tvlUsd),
      volume24h: num(p.volume24h),
    };
  });

  const ROUTES = routes
    .map((r) => {
      const tokenPath = r.tokens.map(getTokenIdx);
      const poolPath = r.pools.map(getPoolIdx);
      const hops = r.pools.length;

      // nasoka po hop: 1 = token0 -> token1
      const zeroForOne = r.pools.map((p, i) => (canon(p.token0) === r.tokens[i] ? 1 : 0));

      // native ETH moze samo na pocetok/kraj (intermediate tokeni nikogash ne se WETH)
      const first = r.pools[0];
      const lastP = r.pools[hops - 1];
      const inRaw = zeroForOne[0] ? first.token0 : first.token1;
      const outRaw = zeroForOne[hops - 1] ? lastP.token1 : lastP.token0;
      const unwrapAtStart = inRaw === ZERO;   // WETH -> ETH pred prviot swap
      const wrapAtEnd = outRaw === ZERO;      // ETH -> WETH po posledniot swap

      let complexity = 0;
      let totalVolume = 0;
      let totalTvl = 0;
      let minTvl = Infinity;
      let hasDynFee = false;
      let hasHooks = false;
      for (const p of r.pools) {
        const cls = classifyPool(p);
        complexity = Math.max(complexity, complexityOf(cls));
        if (cls.includes('dynFee')) hasDynFee = true;
        if (cls.includes('hooks')) hasHooks = true;
        const v = num(p.volume24h);
        const t = num(p.tvlUsd);
        totalVolume += v;
        totalTvl += t;
        if (t < minTvl) minTvl = t;
      }

      return {
        tokenPath,
        poolPath,
        zeroForOne,
        hops,
        unwrapAtStart,
        wrapAtEnd,
        complexity,                         // 0 static, 1 dynFee, 2 swap-hooks
        hasDynFee,
        hasHooks,                           // swap-hooks (quoter potreben)
        allStatic: complexity === 0,
        score: 0.8 * totalVolume + 0.2 * totalTvl,
        minTvl: Number.isFinite(minTvl) ? minTvl : 0,
        totalVolume,
        totalTvl,
      };
    })
    .sort((a, b) => (a.complexity !== b.complexity ? a.complexity - b.complexity : b.score - a.score));

  return {
    GENERATED_AT: Math.floor(Date.now() / 1000),
    NETWORK: 'base',
    WETH_IDX: 0,
    MAX_HOPS,
    MIN_HOPS,
    TOKENS,
    POOLS,
    ROUTES,
  };
}

// ═══════════════════════════════════════════════════════════════════
// WRITE — kompakten JSON, ROUTES se pishuva na parcinja (bez golem string)
// ═══════════════════════════════════════════════════════════════════
function writeOutput(out, file) {
  const { ROUTES, ...head } = out;
  const fd = fs.openSync(file, 'w');
  try {
    fs.writeSync(fd, JSON.stringify(head).slice(0, -1) + ',"ROUTES":[');
    const CH = 20000;
    for (let i = 0; i < ROUTES.length; i += CH) {
      const part = ROUTES.slice(i, i + CH).map((r) => JSON.stringify(r)).join(',');
      fs.writeSync(fd, (i ? ',' : '') + part);
    }
    fs.writeSync(fd, ']}');
  } finally {
    fs.closeSync(fd);
  }
}

// ═══════════════════════════════════════════════════════════════════
// OPTIONAL: enrichDynFeesFromRecentSwaps
// slot0 lpFee veke dava pochetna vrednost; ova ja osvezuva od posledniot Swap event.
// ═══════════════════════════════════════════════════════════════════
async function enrichDynFeesFromRecentSwaps(json, opts = {}) {
  const { ethers } = require('ethers');
  const { provider, v4PoolManager, blockRange = 2000, chunk = 50 } = opts;

  if (!provider || !v4PoolManager) {
    log('enrichDynFees: potreben provider i v4PoolManager — skip');
    return json;
  }

  const dynPools = json.POOLS.filter((p) => p.dynFee && p.stateChainAdapter === 'v4_poolmanager');
  if (dynPools.length === 0) return json;
  log(`enrichDynFees: ${dynPools.length} dynFee pools...`);

  const iface = new ethers.Interface([
    'event Swap(bytes32 indexed id, address indexed sender, int128 amount0, int128 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick, uint24 fee)',
  ]);
  const topic = iface.getEvent('Swap').topicHash;

  const latest = await provider.getBlockNumber();
  const fromBlock = Math.max(0, latest - blockRange);

  const feeByPool = new Map();
  for (let i = 0; i < dynPools.length; i += chunk) {
    const ids = dynPools.slice(i, i + chunk).map((p) => p.pool);
    const logs = await provider.getLogs({
      address: v4PoolManager,
      topics: [topic, ids],
      fromBlock,
      toBlock: 'latest',
    });
    for (const ev of logs) {
      try {
        const a = iface.parseLog(ev).args;
        feeByPool.set(a.id.toLowerCase(), Number(a.fee)); // poslednoto pobeduva
      } catch (_) {}
    }
  }

  let enriched = 0;
  for (const p of dynPools) {
    const fee = feeByPool.get(p.pool);
    if (fee != null) {
      p.lastKnownFee = fee;
      enriched++;
    }
  }
  log(`enrichDynFees: ${enriched}/${dynPools.length} dobija lastKnownFee od Swap event`);
  return json;
}

// ═══════════════════════════════════════════════════════════════════
// MAIN
// ═══════════════════════════════════════════════════════════════════
if (require.main === module) {
  (async () => {
    // IZVOR: DexScreener (500+ pool-ovi od 20+ DEX-ovi, 300 req/min = bez 429)
    // PO_DEFAULT: ako DexScreener padne -> GeckoTerminal fallback
    const poolSource = (process.env.POOL_SOURCE || 'dexscreener').toLowerCase();
    let poolsArray;
    if (poolSource === 'geckoterminal') {
      log('izvor: GeckoTerminal');
      poolsArray = await getPoolsGeckoTerminalBaseTopDexes();
    } else {
      log('izvor: DexScreener');
      try {
        poolsArray = await getPoolsDexScreener();
      } catch (e) {
        const msg = e && e.message ? e.message : String(e);
        log(`DexScreener padna (${msg}) -> fallback na GeckoTerminal`);
        poolsArray = await getPoolsGeckoTerminalBaseTopDexes();
      }
    }
    log(`poolovi: ${poolsArray.length}`);

    // V2 pool-ovi (stateChainAdapter='v2') se uste nepoddrzani od arb-bot SKENER-ot
    // dokolku ENABLE_V2 ne e 1. Gi isfrlame od rutite za da NE se generiraat nevazhechki ruti.
    const v2Count = poolsArray.filter((p) => p.stateChainAdapter === 'v2').length;
    const hybridCount = poolsArray.filter((p) => p.stateChainAdapter === 'v3_hybrid').length;
    if (v2Count > 0) {
      if (process.env.ENABLE_V2 === '1') {
        log(`V2 pool-ovi vklucheni: ${v2Count}`);
      } else {
        log(`V2 pool-ovi isfrleni (${v2Count}); stavi ENABLE_V2=1 za da gi vkluchish`);
        poolsArray = poolsArray.filter((p) => p.stateChainAdapter !== 'v2');
      }
    }
    if (hybridCount > 0) {
      if (process.env.ENABLE_V3_HYBRID !== '0') {
        log(`V3Hybrid pool-ovi (Hydrex/Quickswap): ${hybridCount}`);
      } else {
        log(`V3Hybrid isfrleni (${hybridCount}); stavi ENABLE_V3_HYBRID=1 za da gi vkluchish`);
        poolsArray = poolsArray.filter((p) => p.stateChainAdapter !== 'v3_hybrid');
      }
    }

    log(`generiram ruti ${MIN_HOPS}..${MAX_HOPS} hops...`);
    const routes = generateArbRoutes(poolsArray, MAX_HOPS, MIN_HOPS);
    log(`generirani ${routes.length} ruti`);

    const byHops = {};
    for (const r of routes) byHops[r.pools.length] = (byHops[r.pools.length] || 0) + 1;
    log('po hops:', byHops);

    const out = exportIndexed(routes, poolsArray);

    // OPTIONAL dynFee enrich:
    // const { ethers } = require('ethers');
    // const provider = new ethers.JsonRpcProvider(HTTP_RPC);
    // await enrichDynFeesFromRecentSwaps(out, { provider, v4PoolManager: V4_POOL_MANAGER });

    const outFile = path.join(__dirname, 'pools_with_routes.json');
    writeOutput(out, outFile);
    const sizeMb = (fs.statSync(outFile).size / 1048576).toFixed(1);

    const cc = { 0: 0, 1: 0, 2: 0 };
    for (const r of out.ROUTES) cc[r.complexity]++;
    log(`zapisano: ${outFile} (${sizeMb} MB)`);
    log(`  ${out.ROUTES.length} ruti (${cc[0]} static, ${cc[1]} dynFee, ${cc[2]} swap-hooks)`);
    log(`  ${out.POOLS.length} pools, ${out.TOKENS.length} tokens`);
  })().catch((e) => {
    console.error(e);
    process.exit(1);
  });
}

module.exports = {
  generateArbRoutes,
  buildGraph,
  isUsable,
  classifyPool,
  hasSwapHooks,
  exportIndexed,
  writeOutput,
  enrichDynFeesFromRecentSwaps,
  WETH,
  ZERO,
};
