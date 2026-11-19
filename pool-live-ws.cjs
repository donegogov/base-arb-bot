/**
 * pool-live-ws.cjs  (v4 — final, verifikuvan protiv otvoreni izvori)
 * -------------------------------------------------------------------
 * Verificirano:
 *   - Alchemy WS: address = string | array of strings, 1000 subscriptions/conn ✅
 *   - V4 Swap fee = uint24 (Etherscan + BaseScan) ✅
 *   - B20 tokens: decimals 6-18 (Base docs) ✅
 *   - GT V4 pool = 66 chars (PoolId bytes32) ✅
 *   - GT V3 pool = 41 chars (address) ✅
 *
 * Env: WS_RPC (Alchemy), HTTP_RPC (Alchemy), MULTICALL_REFRESH_MS
 */

const { ethers } = require('ethers');
const { getPoolsGeckoTerminalBaseTopDexes } = require('./getPoolsGeckoTerminalBaseTopDexes.cjs');
const { scanArb, initWallet, refreshPoolsMap, setRoutes, buildTokenIndex } = require('./arb-scanner.cjs');

const { generateArbRoutes, WETH: WETH_FROM_ROUTES } = require('./getRoutesForPoolsGeckoBase.cjs');
const MAX_HOPS = Number(process.env.MAX_HOPS || 5);
const MIN_HOPS = Number(process.env.MIN_HOPS || 2);

// Alchemy URLs — zameni so tvoj API KEY
const WS_RPC   = (process.env.WS_RPC   || 'wss://base-mainnet.g.alchemy.com/v2/YOUR_API_KEY').trim();
const HTTP_RPC = (process.env.HTTP_RPC || 'https://base-mainnet.g.alchemy.com/v2/YOUR_API_KEY').trim();

const MULTICALL_REFRESH_MS = Number(process.env.MULTICALL_REFRESH_MS || 60000);
const LOG_THROTTLE_MS      = Number(process.env.LOG_THROTTLE_MS      || 30000);
const WS_RECONNECT_MS      = Number(process.env.WS_RECONNECT_MS      || 3000);
const STATUS_EVERY_MS      = Number(process.env.STATUS_EVERY_MS      || 30000);

const MULTICALL3_ADDR  = '0xcA11bde05977b3631167028862bE2a173976CA11';
const V4_POOL_MANAGER  = '0x498581fF718922c3F8e6A244956aF099B2652b2b';
const V4_STATE_VIEW    = '0xA3c0c9b65baD0b08107Aa264b0f3dB444b867A71';

// V4 standard fee (ppm) → tickSpacing
const V4_FEE_TO_TICK_SPACING = {
  100:   1,    // 0.01%
  500:   10,   // 0.05%
  3000:  60,   // 0.30%
  10000: 200,  // 1.00%
};

const V3_IFACE = new ethers.Interface([
  'event Swap(address indexed sender, address indexed recipient, int256 amount0, int256 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick)',
  'function slot0() view returns (uint160 sqrtPriceX96, int24 tick, uint16, uint16, uint16, uint8, bool)',
  'function liquidity() view returns (uint128)',
  'function fee() view returns (uint24)',
  'function token0() view returns (address)',
  'function token1() view returns (address)',
]);
// V4 Swap fee e uint24 — potvrdeno na Etherscan/BaseScan
const V4_IFACE = new ethers.Interface([
  'event Swap(bytes32 indexed id, address indexed sender, int128 amount0, int128 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick, uint24 fee)',
  'function getSlot0(bytes32 poolId) view returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee)',
  'function getLiquidity(bytes32 poolId) view returns (uint128)',
]);
const ERC20_IFACE = new ethers.Interface([
  'function decimals() view returns (uint8)',
]);
const MULTICALL_ABI = [
  'function aggregate3(tuple(address target, bool allowFailure, bytes callData)[] calls) view returns (tuple(bool success, bytes returnData)[])',
];

const V3_SWAP_TOPIC = V3_IFACE.getEvent('Swap').topicHash;
const V4_SWAP_TOPIC = V4_IFACE.getEvent('Swap').topicHash;
const Q192 = 1n << 192n;

const ZERO_ADDR = '0x0000000000000000000000000000000000000000';

const POSITION_MANAGER = '0x7C5f5A4bBd8fD63184577525326123B519429bDc';

const V4_POSM_IFACE = new ethers.Interface([
  'function poolKeys(bytes25 poolId) view returns (address currency0, address currency1, uint24 fee, int24 tickSpacing, address hooks)',
]);

// Aerodrome Slipstream: slot0() БЕЗ feeProtocol (6 полиња)
const SLIPSTREAM_IFACE = new ethers.Interface([
  'function slot0() view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, bool unlocked)',
  'function liquidity() view returns (uint128)',
  'function tickSpacing() view returns (int24)',
]);

// PancakeSwap V3 — uint32 feeProtocol (НЕ uint8 како Uniswap V3!)
const PANCAKE_IFACE = new ethers.Interface([
  'function slot0() view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, uint32 feeProtocol, bool unlocked)',
  'function liquidity() view returns (uint128)',
]);

function getPoolIface(pool) {
  if (typeof pool.dexId === 'string') {
    if (pool.dexId.startsWith('aerodrome-slipstream')) return SLIPSTREAM_IFACE;
    if (pool.dexId.startsWith('pancake'))              return PANCAKE_IFACE;
  }
  return V3_IFACE;
}

const log = (...a) => console.error('[ws]', ...a);

process.on('unhandledRejection', e => log('unhandledRejection:', e && e.message ? e.message : e));

// ---------------------------------------------------------------------
// BigInt-precise price
// ---------------------------------------------------------------------
function priceFromSqrt(sqrtStr, dec0, dec1) {
  if (dec0 == null || dec1 == null) return null;
  const sqrt = BigInt(sqrtStr);
  const shift = dec0 - dec1;
  if (shift >= 0) {
    const num = (sqrt * sqrt * 10n ** BigInt(18 + shift)) / Q192;
    return Number(num) / 1e18;
  } else {
    const num = (sqrt * sqrt * 10n ** 18n) / Q192;
    return Number(num) / (1e18 * Math.pow(10, -shift));
  }
}

const lastLogTime = new Map();
function throttledLog(key, ...args) {
  const now = Date.now();
  if (now - (lastLogTime.get(key) || 0) < LOG_THROTTLE_MS) return;
  lastLogTime.set(key, now);
  log(...args);
}

function isSlipstream(pool) {
  return typeof pool.dexId === 'string' && pool.dexId.startsWith('aerodrome-slipstream');
}

// ---------------------------------------------------------------------
// BOOTSTRAP METADATA: decimals + fee + token0/token1 verify
// Vrakja { valid, invalid } — invalid poolovi se isfrleni
// ---------------------------------------------------------------------
async function bootstrapMetadata(http, allPools) {
  const mc = new ethers.Contract(MULTICALL3_ADDR, MULTICALL_ABI, http);
  const CHUNK = 100;

  // 1) decimals za sekoj unikaten token
  const tokenSet = new Set();
  for (const p of allPools) {
    tokenSet.add(p.token0.toLowerCase());
    tokenSet.add(p.token1.toLowerCase());
  }
  const tokenList = [...tokenSet];
  const decimals = new Map();

  for (let i = 0; i < tokenList.length; i += CHUNK) {
    const slice = tokenList.slice(i, i + CHUNK);
    const calls = slice.map(t => ({
      target: t, allowFailure: true,
      callData: ERC20_IFACE.encodeFunctionData('decimals'),
    }));
    try {
      const res = await mc.aggregate3(calls);
      res.forEach((r, k) => {
        if (!r.success) return;
        try {
          decimals.set(slice[k], Number(ERC20_IFACE.decodeFunctionResult('decimals', r.returnData)[0]));
        } catch (_) {}
      });
    } catch (e) { log('decimals batch err:', e.message); }
  }
  log(`decimals: dobieni za ${decimals.size}/${tokenList.length} tokeni`);

  // Fallback
  const missing = tokenList.filter(t => !decimals.has(t));
  if (missing.length > 0) {
    log(`fallback: ${missing.length} tokeni bez decimals — obiduvam direktno...`);
    for (const t of missing) {
      try {
        const c = new ethers.Contract(t, ERC20_IFACE, http);
        const d = await c.decimals();
        decimals.set(t, Number(d));
      } catch (_) {}
    }
    log(`posle fallback: ${decimals.size}/${tokenList.length} tokeni`);
  }

  // 2) Filtriraj poolovi po decimals
  const valid = [];
  const invalid = [];
  for (const p of allPools) {
    p.dec0 = decimals.get(p.token0.toLowerCase());
    p.dec1 = decimals.get(p.token1.toLowerCase());
    if (p.dec0 == null || p.dec1 == null) {
      invalid.push(p);
      log(`SKIP ${p.sym0}/${p.sym1} (${p.pool}) — nema decimals`);
    } else {
      valid.push(p);
    }
  }
  log(`validni poolovi: ${valid.length}/${allPools.length} (isfrleni: ${invalid.length})`);

  // 3) V4: валидација на poolId + полнење на fee/tickSpacing/hooks
  let v4Valid = valid.filter(p => p.stateChainAdapter === 'v4_poolmanager');
  for (let i = 0; i < v4Valid.length; i += CHUNK) {
    const slice = v4Valid.slice(i, i + CHUNK);
    const calls = slice.map(p => ({
      target: V4_STATE_VIEW,
      allowFailure: true,
      callData: V4_IFACE.encodeFunctionData('getSlot0', [p.pool]),
    }));
    try {
      const res = await mc.aggregate3(calls);
      res.forEach((r, k) => {
        const p = slice[k];
        if (!r.success) { p.__invalid = true; return; }
        try {
          const slot = V4_IFACE.decodeFunctionResult('getSlot0', r.returnData);
          p.fee = Number(slot.lpFee);
          p.tickSpacing = V4_FEE_TO_TICK_SPACING[p.fee] ?? 60;
          p.hooks = ZERO_ADDR;
        } catch (_) { p.__invalid = true; }
      });
    } catch (e) { log('v4 init batch err:', e.message); }
  }
  // отстрани невалидни V4
  for (let i = valid.length - 1; i >= 0; i--) {
    if (valid[i].__invalid) {
      log(`SKIP V4 ${valid[i].sym0}/${valid[i].sym1} (${valid[i].pool}) — getSlot0 failed`);
      delete valid[i].__invalid;
      valid.splice(i, 1);
    }
  }

  // 4) V3: fee + token0/token1 verify
  const v3Valid = valid.filter(p => p.stateChainAdapter !== 'v4_poolmanager');
  for (let i = 0; i < v3Valid.length; i += CHUNK) {
    const slice = v3Valid.slice(i, i + CHUNK);
    const calls = slice.flatMap(p => [
      { target: p.pool, allowFailure: true, callData: V3_IFACE.encodeFunctionData('fee') },
      { target: p.pool, allowFailure: true, callData: V3_IFACE.encodeFunctionData('token0') },
      { target: p.pool, allowFailure: true, callData: V3_IFACE.encodeFunctionData('token1') },
    ]);
    try {
      const res = await mc.aggregate3(calls);
      slice.forEach((p, k) => {
        const rFee = res[k * 3], rT0 = res[k * 3 + 1], rT1 = res[k * 3 + 2];
        if (rFee?.success) {
          try { p.fee = Number(V3_IFACE.decodeFunctionResult('fee', rFee.returnData)[0]); } catch (_) {}
        }
        if (rT0?.success && rT1?.success) {
          try {
            const onChainT0 = V3_IFACE.decodeFunctionResult('token0', rT0.returnData)[0].toLowerCase();
            const onChainT1 = V3_IFACE.decodeFunctionResult('token1', rT1.returnData)[0].toLowerCase();

            // On-chain е авторитет. GeckoTerminal base/quote не мора да се совпаѓа со token0/token1.
            if (onChainT0 !== p.token0.toLowerCase()) {
              [p.token0, p.token1] = [onChainT0, onChainT1];
              [p.sym0,   p.sym1]   = [p.sym1, p.sym0];
              [p.dec0,   p.dec1]   = [p.dec1, p.dec0];
              log(`FIXED order ${p.pool}: on-chain ${p.sym0}/${p.sym1}`);
            }
          } catch (_) {}
        }
      });
    } catch (e) { log('v3 meta batch err:', e.message); }
  }

    // ═══ 4.4) V3: провери slot0() (отстрани неиницијализирани pool-ови) ═══
  const v3ForInitCheck = valid.filter(p => p.stateChainAdapter !== 'v4_poolmanager');
  for (let i = 0; i < v3ForInitCheck.length; i += CHUNK) {
    const slice = v3ForInitCheck.slice(i, i + CHUNK);
    const calls = slice.map(p => {
      const iface = getPoolIface(p);
      return {
        target: p.pool,
        allowFailure: true,
        callData: iface.encodeFunctionData('slot0'),
      };
    });
    try {
      const res = await mc.aggregate3(calls);
      res.forEach((r, k) => {
        if (!r.success) {
          const p = slice[k];
          p.__invalid = true;
          log(`SKIP ${p.sym0}/${p.sym1} (${p.dexId}) — slot0 reverts`);
        }
      });
    } catch (e) { log('v3 init check err:', e.message); }
  }
  // Избриши ги неиницијализираните
  for (let i = valid.length - 1; i >= 0; i--) {
    if (valid[i].__invalid) {
      delete valid[i].__invalid;
      valid.splice(i, 1);
    }
  }
  log(`validni poolovi po slot0 check: ${valid.length}`);

  // ═══ 4.5) Slipstream: read tickSpacing (потребно за router) ═══
  const slipstreamPools = valid.filter(p =>
    p.stateChainAdapter !== 'v4_poolmanager' &&
    typeof p.dexId === 'string' &&
    p.dexId.startsWith('aerodrome-slipstream')
  );
  for (let i = 0; i < slipstreamPools.length; i += CHUNK) {
    const slice = slipstreamPools.slice(i, i + CHUNK);
    const calls = slice.map(p => ({
      target: p.pool,
      allowFailure: true,
      callData: SLIPSTREAM_IFACE.encodeFunctionData('tickSpacing'),
    }));
    try {
      const res = await mc.aggregate3(calls);
      res.forEach((r, k) => {
        const p = slice[k];
        if (r.success) {
          try {
            p.tickSpacing = Number(SLIPSTREAM_IFACE.decodeFunctionResult('tickSpacing', r.returnData)[0]);
          } catch (_) {}
        }
      });
    } catch (e) { log('slipstream ts batch err:', e.message); }
  }
  log(`Slipstream tickSpacing read: ${slipstreamPools.filter(p => p.tickSpacing != null).length}/${slipstreamPools.length}`);

  // 5) V4: verify poolId e bytes32
  v4Valid = valid.filter(p => p.stateChainAdapter === 'v4_poolmanager');
  let v4Ok = 0, v4Bad = 0;
  for (const p of v4Valid) {
    if (/^0x[0-9a-fA-F]{64}$/.test(p.pool)) v4Ok++;
    else { v4Bad++; log(`WARN V4 pool ${p.pool} (${p.sym0}/${p.sym1}) ne e bytes32 poolId`); }
  }
  if (v4Valid.length > 0) log(`V4 poolId verify: ${v4Ok} ok, ${v4Bad} losi`);

  return { valid, invalid };
}

async function resolveV4PoolKeys(http, v4Pools) {
  if (v4Pools.length === 0) return;
  const mc = new ethers.Contract(MULTICALL3_ADDR, MULTICALL_ABI, http);

  // poolId се сече на 25 бајти (првите 50 hex знаци по 0x)
  const calls = v4Pools.map(p => {
    const poolId25 = p.pool.slice(0, 52); // 0x + 50 hex = 52
    return {
      target: POSITION_MANAGER,
      allowFailure: true,
      callData: V4_POSM_IFACE.encodeFunctionData('poolKeys', [poolId25]),
    };
  });

  const res = await mc.aggregate3(calls);
  for (let i = 0; i < v4Pools.length; i++) {
    const p = v4Pools[i];
    const r = res[i];
    if (!r.success) {
      p.__invalid = true;
      log(`SKIP V4 ${p.pool} — poolKeys() failed`);
      continue;
    }
    const key = V4_POSM_IFACE.decodeFunctionResult('poolKeys', r.returnData);
    p.token0 = key.currency0.toLowerCase();
    p.token1 = key.currency1.toLowerCase();
    p.fee = Number(key.fee);
    p.tickSpacing = Number(key.tickSpacing);
    p.hooks = key.hooks.toLowerCase();

    if (p.token0 === ZERO_ADDR || p.token1 === ZERO_ADDR) {
      p.__invalid = true;
      log(`SKIP V4 ${p.pool.slice(0,10)}... — empty PoolKey`);
      continue;
    }
    if (p.fee === 0) {
      p.__invalid = true;
      log(`SKIP V4 ${p.pool.slice(0,10)}... — fee=0 (invalid)`);
      continue;
    }

    // Секогаш on-chain е авторитет — презапиши ги GT симболите
    // (ако GT ги дал обратно, ова автоматски ќе го поправи)
    if (p.hooks !== ZERO_ADDR) {
      log(`V4 ${p.pool} ima hooks ${p.hooks} — ke se skenira, no izvrshuvanjeto mozhe da bara poddrska`);
    }
    log(`V4 key resolved: ${p.pool.slice(0,10)}... → ${p.token0.slice(0,6)}/${p.token1.slice(0,6)} fee=${p.fee} ts=${p.tickSpacing}`);
  }
}

// ---------------------------------------------------------------------
// Multicall refresh
// ---------------------------------------------------------------------
async function refreshAllViaMulticall(http, poolsV3, poolsV4) {
  const failByDex = {};
  const failByReason = {};
  const mc = new ethers.Contract(MULTICALL3_ADDR, MULTICALL_ABI, http);
  const CHUNK = 25;
  const t0 = Date.now();
  let refreshed = 0, failed = 0, skipped = 0;

  const jobs = [];
  for (const p of poolsV3) {
    //const iface = isSlipstream(p) ? SLIPSTREAM_IFACE : V3_IFACE;
    let iface;
    if (isSlipstream(p)) {
      iface = SLIPSTREAM_IFACE;
    } else {
      iface = V3_IFACE;
    }
    jobs.push({
      pool: p,
      isV4: false,
      isSlipstream: isSlipstream(p),
      iface,
      dataSlot: iface.encodeFunctionData('slot0'),
      dataLiq:  iface.encodeFunctionData('liquidity'),
      target:   p.pool,
    });
  }
  for (const p of poolsV4) {
    jobs.push({ pool: p, isV4: true,
      dataSlot: V4_IFACE.encodeFunctionData('getSlot0', [p.pool]),
      dataLiq:  V4_IFACE.encodeFunctionData('getLiquidity', [p.pool]),
      target:   V4_STATE_VIEW });
  }

  const apply = (job, slotSlotRes, slotLiqRes) => {
    if (!slotSlotRes?.[0] || !slotLiqRes?.[0]) {
      if (failed < 10) log(`FAIL ${job.pool.pool.slice(0,10)}... slot0ok=${slotSlotRes?.[0]} liqok=${slotLiqRes?.[0]}`);
      failed++;
      return;
    }
    const p = job.pool;
    if (p.state?.updatedAt && p.state.updatedAt > t0) { skipped++; return; }

    let slot, liq;
    try {
      if (job.isV4) {
        slot = V4_IFACE.decodeFunctionResult('getSlot0', slotSlotRes[1]);
        liq  = V4_IFACE.decodeFunctionResult('getLiquidity', slotLiqRes[1]);
      } else {
        // ---- ДЕКОДИРАЊЕ ПО ДОЛЖИНА ----
        const slotBytes   = (slotSlotRes[1].length - 2) / 2;
        const fieldCount  = slotBytes / 32;

        if (fieldCount === 6) {
          // Slipstream / Aerodrome
          slot = SLIPSTREAM_IFACE.decodeFunctionResult('slot0', slotSlotRes[1]);
        } else if (fieldCount === 7) {
          // Uniswap V3 (uint8 feeProtocol) или Pancake (uint32 feeProtocol)
          try {
            slot = V3_IFACE.decodeFunctionResult('slot0', slotSlotRes[1]);
          } catch (_) {
            slot = PANCAKE_IFACE.decodeFunctionResult('slot0', slotSlotRes[1]);
          }
        } else {
          throw new Error(`unknown slot0 fieldCount=${fieldCount} dex=${p.dexId}`);
        }

        // liquidity() е uint128 кај сите — V3_IFACE е безбеден
        liq = V3_IFACE.decodeFunctionResult('liquidity', slotLiqRes[1]);
      }
    } catch (e) {
      if (failed < 10) log(`DECODE FAIL ${p.pool.slice(0,10)} dex=${p.dexId} bytes=${(slotSlotRes[1].length-2)/2} — ${e.message}`);
      failed++;
      failByDex[p.dexId] = (failByDex[p.dexId] || 0) + 1;

      return;
    }

    if (slot.sqrtPriceX96 == null) {
      if (failed < 10) log(`NULL SQRT ${p.pool.slice(0,10)} dex=${p.dexId} adapter=${job.isV4 ? 'v4' : 'v3'}`);
      failByDex[p.dexId] = (failByDex[p.dexId] || 0) + 1;
      failed++;
      return;
    }
    const sqrt = BigInt(slot.sqrtPriceX96);

    if (job.isV4) {
      p.fee = Number(slot.lpFee);
      if (p.tickSpacing == null) p.tickSpacing = V4_FEE_TO_TICK_SPACING[p.fee] ?? 60;
      if (p.hooks == null) p.hooks = ZERO_ADDR;
    }

    p.state = {
      ...(p.state || {}),
      adapter: job.isV4 ? 'v4_poolmanager' : 'v3',
      sqrtPriceX96: sqrt.toString(),
      tick: Number(slot.tick),
      liquidity: BigInt(liq).toString(),
      updatedAt: Date.now(),
      updates: p.state?.updates || 0,
      lastMulticallRefresh: Date.now(),
      ...(job.isV4 ? { protocolFee: Number(slot.protocolFee), lpFee: Number(slot.lpFee) } : {}),
    };
    p.state.price1per0 = priceFromSqrt(p.state.sqrtPriceX96, p.dec0, p.dec1);
    refreshed++;
  };

  for (let i = 0; i < jobs.length; i += CHUNK) {
    const slice = jobs.slice(i, i + CHUNK);
    const calls = slice.flatMap(j => [
      { target: j.target, allowFailure: true, callData: j.dataSlot },
      { target: j.target, allowFailure: true, callData: j.dataLiq },
    ]);
    let res;
    try { res = await mc.aggregate3(calls); }
    catch (e) { log('multicall batch ERR:', e.message); failed += slice.length; continue; }
    slice.forEach((j, k) => apply(j, res[k * 2], res[k * 2 + 1]));
  }
  if (failed > 0) {
    log(`failByDex: ${JSON.stringify(failByDex)}`);
  }
  return { refreshed, failed, skipped, total: jobs.length };
}

// ---------------------------------------------------------------------
// WS swap handler
// ---------------------------------------------------------------------
function updatePoolFromSwap(pool, decoded, ev) {
  const a = decoded.args;                      // ← НОВО
  if (a.sqrtPriceX96 == null) return pool.state;
  const sqrt = BigInt(a.sqrtPriceX96);
  pool.state = {
    adapter:      pool.stateChainAdapter || 'v3',
    sqrtPriceX96: sqrt.toString(),
    tick:         Number(a.tick),
    liquidity:    BigInt(a.liquidity).toString(),
    amount0:      a.amount0 !== undefined ? BigInt(a.amount0).toString() : undefined,
    amount1:      a.amount1 !== undefined ? BigInt(a.amount1).toString() : undefined,
    blockNumber:  ev.blockNumber,
    txHash:       ev.transactionHash,
    updatedAt:    Date.now(),
    updates:      (pool.state?.updates || 0) + 1,
  };
  pool.state.price1per0 = priceFromSqrt(pool.state.sqrtPriceX96, pool.dec0, pool.dec1);
  return pool.state;
}



// ---------------------------------------------------------------------
// MAIN
// ---------------------------------------------------------------------
async function main() {
  const ALL_POOLS = await getPoolsGeckoTerminalBaseTopDexes();
  log(`poolovi od GT: ${ALL_POOLS.length}`);

  const http = new ethers.JsonRpcProvider(HTTP_RPC);
  initWallet(http);

  // BOOTSTRAP METADATA so strikten filter
  const { valid: POOLS } = await bootstrapMetadata(http, ALL_POOLS);
  if (POOLS.length === 0) {
    log('GRESKA: nema validni poolovi so decimals. Proveri RPC.');
    process.exit(1);
  }
  // Резолвирај V4 PoolKey пред рутите
  const v4Pools = POOLS.filter(p => p.stateChainAdapter === 'v4_poolmanager');
  await resolveV4PoolKeys(http, v4Pools);

  // Отстрани ги V4 што не можеа да се резолвираат
  const finalPools = POOLS.filter(p => !p.__invalid);

  const ALL_ROUTES = generateArbRoutes(finalPools);
  setRoutes(ALL_ROUTES);
  buildTokenIndex(ALL_ROUTES);   // ← додади го ова
  console.log(`ALL_ROUTES: ${ALL_ROUTES.length} ruti`);
  const byHops = {};
  for (const r of ALL_ROUTES) byHops[r.hops] = (byHops[r.hops] || 0) + 1;
  log(`routes by hops: ${JSON.stringify(byHops)}`);

  // ← ОД ОВДЕ: користи finalPools секаде
  const v3 = finalPools.filter(p => p.stateChainAdapter !== 'v4_poolmanager');
  const v4 = finalPools.filter(p => p.stateChainAdapter === 'v4_poolmanager');
  const v3ByAddr = new Map(v3.map(p => [p.pool.toLowerCase(), p]));
  const v4ById   = new Map(v4.map(p => [p.pool.toLowerCase(), p]));
  const v3Addrs  = [...v3ByAddr.keys()];
  log(`v3: ${v3.length}, v4: ${v4.length}`);

  {
    const t0 = Date.now();
    const r = await refreshAllViaMulticall(http, v3, v4);
    log(`BOOTSTRAP state: refreshed=${r.refreshed}/${r.total}, failed=${r.failed} (${Date.now() - t0}ms)`);
  }

  refreshPoolsMap(finalPools);   // ← finalPools, не POOLS
  // ===== WS BINDING =====
  let currentProvider = null;
  let reconnectTimer = null;
  let shuttingDown = false;
  let reconnecting = false;
  let lastWsEventTime = Date.now();   // ← НОВО
 
  function scheduleReconnect() {
    if (shuttingDown || reconnectTimer) return;
    reconnectTimer = setTimeout(() => { reconnectTimer = null; connectWS(); }, WS_RECONNECT_MS);
  }

  const onV3Log = (ev) => {
    lastWsEventTime = Date.now();   // ← НОВО
    const pool = v3ByAddr.get(ev.address.toLowerCase());
    if (!pool) return;
    let decoded;
    try { decoded = V3_IFACE.parseLog(ev); } catch (_) { return; }
    const st = updatePoolFromSwap(pool, decoded, ev);
    if (st) throttledLog(pool.pool, `[v3] ${pool.sym0}/${pool.sym1} @ ${pool.dexId} | tick=${st.tick} liq=${st.liquidity} p=${st.price1per0}`);
    scanArb(finalPools, [pool.token0, pool.token1]);
  };
  const onV4Log = (ev) => {
    lastWsEventTime = Date.now();   // ← НОВО
    let decoded;
    try { decoded = V4_IFACE.parseLog(ev); } catch (_) { return; }
    const pool = v4ById.get(String(decoded.args.id).toLowerCase());
    if (!pool) return;
    const st = updatePoolFromSwap(pool, decoded, ev);
    if (st) throttledLog(pool.pool, `[v4] ${pool.sym0}/${pool.sym1} @ ${pool.dexId} | tick=${st.tick} p=${st.price1per0}`);
    scanArb(finalPools, [pool.token0, pool.token1]);
  };

  function bindAll(p) {
    // Alchemy: address moze da e array od strings (verificirano)
    if (v3Addrs.length > 0) {
      p.on({ address: v3Addrs, topics: [V3_SWAP_TOPIC] }, onV3Log);
    }
    if (v4ById.size > 0) {
      p.on({ address: V4_POOL_MANAGER, topics: [V4_SWAP_TOPIC] }, onV4Log);
    }
  }

  async function forceReconnect() {
    if (shuttingDown || reconnecting) return;
    reconnecting = true;
    log('force WS reconnect...');
    try {
      if (currentProvider) {
        try { currentProvider.removeAllListeners(); } catch (_) {}
        try {
          if (currentProvider.websocket) {
            currentProvider.websocket.onclose = null;
            currentProvider.websocket.onopen  = null;
            currentProvider.websocket.onerror = null;
            currentProvider.websocket.terminate?.();
          }
        } catch (_) {}
        try { await currentProvider.destroy(); } catch (_) {}
        currentProvider = null;
      }
    } finally {
      reconnecting = false;
    }
    lastWsEventTime = Date.now();   // grace period за новата конекција
    await connectWS();
  }

  async function connectWS() {
    if (shuttingDown) return;
    if (currentProvider) {
      try { await currentProvider.destroy(); } catch (_) {}
      currentProvider = null;
    }
    let p;
    try {
      p = new ethers.WebSocketProvider(WS_RPC);
    } catch (e) {
      log('ws create err:', e.message);
      scheduleReconnect();
      return;
    }
    currentProvider = p;
    p.on('error', e => log('ws error:', e.message));

    // addEventListener е адитивен — не ги прегазува ethers-овите внатрешни handlers
    p.websocket.addEventListener('open', () => {
      log('ws otvoren (Alchemy)'); 
      lastWsEventTime = Date.now();   // ← НОВО — ресетирај watchdog
    });
    p.websocket.addEventListener('close', (ev) => {
      if (shuttingDown) return;
      log(`ws zatvoren (code=${ev.code}), reconnect za ${WS_RECONNECT_MS}ms`);
      scheduleReconnect();
    });

    bindAll(p);
    log(`bind: ${v3Addrs.length} V3 (1 filter), 1 V4 filter (${v4ById.size} id-a)`);
  }

  await connectWS();

  // Позадинско освежување на секои 6 часа
  setInterval(async () => {
    try {
      log('background: refreshing pools cache...');
      // привремено избери да не користи кеш
      const oldForce = process.env.FORCE_REFRESH_POOLS;
      process.env.FORCE_REFRESH_POOLS = '1';
      const fresh = await getPoolsGeckoTerminalBaseTopDexes();
      if (oldForce === undefined) delete process.env.FORCE_REFRESH_POOLS;
      else process.env.FORCE_REFRESH_POOLS = oldForce;
      log(`background: cache refreshed with ${fresh.length} pools`);
      // ВНИМАНИЕ: POOLS array во main() е референца - не можеш само да ја замениш
      // Треба да ги ажурираш pool.state полетата или да рестартираш целосно
    } catch (e) {
      log('background refresh error:', e.message);
    }
  }, 6 * 60 * 60 * 1000);

  // ===== Periodic Multicall refresh =====
  setInterval(async () => {
    if (shuttingDown) return;
      const t0 = Date.now();
      const r = await refreshAllViaMulticall(http, v3, v4);
      log(`multicall refresh: refreshed=${r.refreshed}/${r.total} skipped=${r.skipped} failed=${r.failed} (${Date.now() - t0}ms)`);

      // Fallback: скенирај дури и без WS event (кога WS е мртов или тивок)
      if (r.refreshed > 0) {
        try {
          await scanArb(finalPools);
        } catch (e) {
          log('fallback scanArb err:', e.message);
        }
      }
  }, MULTICALL_REFRESH_MS);
  log(`multicall refresh na sekoj ${MULTICALL_REFRESH_MS}ms`);

  // ===== Status =====
  setInterval(() => {
    if (shuttingDown) return;
    const active = finalPools.filter(p => (p.state?.updates || 0) > 0).length;
    const total  = finalPools.reduce((s, p) => s + (p.state?.updates || 0), 0);
    const withPrice = finalPools.filter(p => p.state?.price1per0 != null).length;
    log(`status: ${active}/${finalPools.length} aktivni; vkupno WS eventi: ${total}; so realna cena: ${withPrice}`);
  }, STATUS_EVERY_MS);

  // ===== WS watchdog =====
  const WS_IDLE_TIMEOUT_MS = Number(process.env.WS_IDLE_TIMEOUT_MS || 120000); // 2 min
  setInterval(async () => {
    if (shuttingDown || !currentProvider) return;
    const idleMs = Date.now() - lastWsEventTime;
    if (idleMs > WS_IDLE_TIMEOUT_MS) {
      log(`WS IDLE ${(idleMs / 1000).toFixed(0)}s — nema eventi, forcing reconnect`);
      await forceReconnect();
    }
  }, 30000);
  log(`WS watchdog: reconnect ako nema eventi ${WS_IDLE_TIMEOUT_MS / 1000}s`);

  // ===== Graceful shutdown =====
  process.on('SIGINT', async () => {
    log('gasim...');
    shuttingDown = true;
    if (reconnectTimer) clearTimeout(reconnectTimer);
    if (currentProvider) { try { await currentProvider.destroy(); } catch (_) {} }
    process.exit(0);
  });
}

main().catch(e => { console.error(e); process.exit(1); });