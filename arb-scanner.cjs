// arb-scanner.cjs
require('dotenv').config();
const { ethers } = require('ethers');
const { scanRoutes } = require('./arb-router');
const { tryExecute } = require('./arb-executor.cjs');

//const ALL_ROUTES = require('./pools_with_routes.json').ROUTES;

const WETH = '0x4200000000000000000000000000000000000006'.toLowerCase();
const ETH_PRICE_USD       = Number(process.env.ETH_PRICE_USD || 2500);
const MIN_PROFIT_USD      = Number(process.env.MIN_PROFIT_USD || 0.10);
const MAX_AMOUNT_OUT_WETH = (10n ** 18n).toString();  // 0.15 ETH ≈ $360

// ============================================================
// initWallet — ja inicijalizira wallet-ot EDNASH
//   httpProvider — ethers.JsonRpcProvider kon Base
//   Vrakja: Wallet objekt ili null
// ============================================================
let wallet = null;

// arb-scanner.cjs
let ALL_ROUTES = null;
function setRoutes(routes) { ALL_ROUTES = routes; }

function initWallet(httpProvider) {
  if (!process.env.PRIVATE_KEY) {
    console.error('[arb] GRESKA: PRIVATE_KEY ne e postaven vo .env');
    return null;
  }
  if (!httpProvider) {
    console.error('[arb] GRESKA: httpProvider ne e podaden');
    return null;
  }
  try {
    wallet = new ethers.Wallet(process.env.PRIVATE_KEY, httpProvider);
    console.error(`[arb] wallet inicijaliziran: ${wallet.address}`);
    return wallet;
  } catch (e) {
    console.error('[arb] GRESKA pri initWallet:', e.message);
    return null;
  }
}

// ============================================================
// refreshPoolsMap — gradi Map od POOLS za brz lookup
// ============================================================
let POOLS_MAP = null;

function refreshPoolsMap(POOLS) {
  POOLS_MAP = new Map(POOLS.map(p => [p.pool.toLowerCase(), p]));
  return POOLS_MAP;
}

// Изгради индекс: token → индекси на рути што го содржат
let TOKEN_TO_ROUTES = null;

function buildTokenIndex(routes) {
  TOKEN_TO_ROUTES = new Map();
  routes.forEach((r, idx) => {
    for (const t of r.tokens) {
      const tl = t.toLowerCase();
      if (!TOKEN_TO_ROUTES.has(tl)) TOKEN_TO_ROUTES.set(tl, new Set());
      TOKEN_TO_ROUTES.get(tl).add(idx);
    }
  });
}

// ============================================================
// scanArb — glavna funkcija, se povikuva pri sekoj swap event
// ============================================================
let executing = false;
let lastExecutionTime = 0;

// ═══ Конфигурација ═══
const EXECUTION_COOLDOWN_MS = Number(process.env.EXECUTION_COOLDOWN_MS || 30000);  // 30s
const MAX_ARBS_PER_BATCH    = Number(process.env.MAX_ARBS_PER_BATCH    || 5);      // max 5 po batch
const DELAY_BETWEEN_TXS_MS  = Number(process.env.DELAY_BETWEEN_TXS_MS  || 10);   // 1s megu tx

async function scanArb(POOLS, changedTokens) {
  if (!POOLS_MAP) refreshPoolsMap(POOLS);

  let routesToScan = ALL_ROUTES;
  if (changedTokens && TOKEN_TO_ROUTES) {
    const list = Array.isArray(changedTokens) ? changedTokens : [changedTokens];
    const idxSet = new Set();
    for (const t of list) {
      const s = TOKEN_TO_ROUTES.get(t.toLowerCase());
      if (s) for (const i of s) idxSet.add(i);
    }
    if (idxSet.size === 0) return [];
    routesToScan = [...idxSet].map(i => ALL_ROUTES[i]);
  }

  // 1) Povik do Rust — samo matematika
  const arbs = scanRoutes(
    routesToScan.map(r => ({ pools: r.pools.map(x => x.pool), tokens: r.tokens })),
    POOLS.filter(p =>
      p.state?.sqrtPriceX96 &&
      p.state?.liquidity &&
      p.dec0 != null &&
      p.dec1 != null
    ).map(p => ({
      pool: p.pool,
      dexId: p.dexId,
      fee: p.fee,
      sqrtPriceX96: p.state.sqrtPriceX96,
      liquidity: p.state.liquidity,
      dec0: p.dec0,
      dec1: p.dec1,
      token0: p.token0,
      token1: p.token1,
      isConcentrated: p.isConcentrated,
    })),
    WETH,
    ETH_PRICE_USD,
    MIN_PROFIT_USD,
    MAX_AMOUNT_OUT_WETH,
  );

  if (arbs.length === 0) return arbs;

  // 2) Log — TOP N (N = min(10, arbs.length))
  const N = Math.min(5, arbs.length);
  const topN = arbs.slice(0, N);
  console.error(`\n════════ [arb] ${arbs.length} prilika — top ${N} (najmal → najgolem) ════════`);
  for (let i = 0; i < topN.length; i++) {
    const a = topN[i];
    const route = a.tokens.map(t => t.slice(0, 6)).join('→');
    console.error(
      `  #${i + 1}  $${a.profitUsd.toFixed(4)}  (${a.profitPct.toFixed(3)}%)  ` +
      `in=$${a.amountInUsd.toFixed(2)}  hops=${a.pools.length}  ${route}`
    );
  }
  console.error(`══════════════════════════════════════════════════════════════════════════\n`);

  //if (arbs.length === 0) return arbs;
  const top = arbs[0];
  let lastMalformedLog = 0;
  if (typeof top?.profitUsd !== 'number' || typeof top?.profitPct !== 'number') {
     if (Date.now() - lastMalformedLog > 30000) {
      lastMalformedLog = Date.now();
      console.error('[arb] MALFORMED from Rust:', JSON.stringify(top));
    }
    return arbs;
  }
  console.error(`[arb] ${arbs.length} prilika | top $${top.profitUsd.toFixed(4)} (${top.profitPct.toFixed(3)}%) hops=${top.pools.length}`);
  // ═══ GUARDS ═══
  if (!wallet) return arbs;
  if (executing) return arbs;

  // Cooldown check
  const now = Date.now();
  const timeSinceLast = now - lastExecutionTime;
  if (timeSinceLast < EXECUTION_COOLDOWN_MS) {
    const remaining = Math.ceil((EXECUTION_COOLDOWN_MS - timeSinceLast) / 1000);
    console.error(`[arb] cooldown active: ${remaining}s left, skipping`);
    return arbs;
  }

  // ═══ Избери ги најпрофитабилните (max N) ═══
  const sorted = arbs
    .filter(a => a.profitUsd >= MIN_PROFIT_USD)
    .sort((a, b) => b.profitUsd - a.profitUsd);   // DESC = најголем прв

  const batch = sorted.slice(0, MAX_ARBS_PER_BATCH);
  if (batch.length === 0) return arbs;

  console.error(`\n[arb] ═══ BATCH START: ${batch.length} arbs (od ${arbs.length} vkupno) ═══`);

  executing = true;
  lastExecutionTime = Date.now();

  let okCount = 0;
  let failCount = 0;
  let totalProfitUsd = 0;

  try {
    for (let i = 0; i < batch.length; i++) {
      const arb = batch[i];
      console.error(
        `[arb] batch ${i + 1}/${batch.length}: $${arb.profitUsd.toFixed(4)} ` +
        `in=$${arb.amountInUsd.toFixed(2)} hops=${arb.pools.length}`
      );

      try {
        const result = await tryExecute(arb, POOLS_MAP, wallet);
        if (result.ok) {
          okCount++;
          totalProfitUsd += arb.profitUsd;
          console.error(`[arb] ✅ EXEC OK ${result.txHash} gas=${result.gasUsed}`);
        } else {
          failCount++;
          console.error(`[arb] ❌ EXEC FAIL: ${result.reason}`);
        }
      } catch (e) {
        failCount++;
        console.error(`[arb] ❌ EXEC ERROR: ${e.message}`);
      }

      // Чекај 1s помеѓу трансакции (за да се ажурираат цените преку WS)
      if (i < batch.length - 1) {
        await new Promise(r => setTimeout(r, DELAY_BETWEEN_TXS_MS));
      }
    }
  } finally {
    executing = false;
  }

  console.error(
    `[arb] ═══ BATCH DONE: ${okCount} OK, ${failCount} FAIL, ` +
    `profit ~$${totalProfitUsd.toFixed(4)} | next batch za ${EXECUTION_COOLDOWN_MS/1000}s ═══\n`
  );

  return arbs;
}

module.exports = { scanArb, initWallet, refreshPoolsMap, setRoutes, buildTokenIndex };