// arb-executor.cjs
const { ethers } = require('ethers');

const ARB_CONTRACT = process.env.ARB_CONTRACT || '0xA94aE7a727a136b93EC7aFef6A898D9C147c4f38';
const ZERO_ADDR = '0x0000000000000000000000000000000000000000';

// ═══════════════════════════════════════════════════════════════
// ABI со 9 полиња (poolType, tickSpacing, hooks)
// ═══════════════════════════════════════════════════════════════
const ARB_ABI = [
  'function executeArb(bool isFlashLoan, uint256 borrowAmount, uint256 minProfit, tuple(uint8 poolType, uint8 routerType, address router, address tokenIn, address tokenOut, uint24 fee, int24 tickSpacing, address hooks, uint256 minOut, uint160 sqrtPriceLimitX96)[] swaps, uint256 deadline)',
  'function withdrawAll()',
  'function owner() view returns (address)',
  'event ArbExecuted(uint256 profit, uint256 borrowAmount, uint256 swapsCount)',
];

// arb-executor.cjs
const ROUTERS = {
  'uniswap-v3-base':       '0x2626664c2603336E57B271c5C0b26F421741e481', // official Uniswap deployments
  'pancakeswap-v3-base':   '0x1b81D678ffb9C0263b24A97847620C99d213eB14', // official PancakeSwap docs, Base chain
  'aerodrome-slipstream':  '0xBE6D8f0d05cC4be24d5167a3eF062215bE6D18a5', // official Aerodrome docs: Slipstream SwapRouter
  'aerodrome-slipstream-3':'0xBE6D8f0d05cC4be24d5167a3eF062215bE6D18a5', // Slipstream v2 = ist router, qua oficialnih docs
  'uniswap-v4-base':       '0x0000000000000000000000000000000000000000', // V4 NEMA SwapRouter — idea uzima PoolManager direkno
};

const ROUTER_TYPE = {
  'uniswap-v3-base':       0,
  'pancakeswap-v3-base':   1,
  'aerodrome-slipstream':  2,   // ← Slipstream
  'aerodrome-slipstream-3':2,   // ← Slipstream
  'uniswap-v4-base':       0,   // не се користи (V4 = poolType: 1)
};
async function tryExecute(arb, POOLS_MAP, wallet) {
  const contract = new ethers.Contract(ARB_CONTRACT, ARB_ABI, wallet);

  const MIN_OUT_BPS = 9500n; // 50%
  const BPS_DENOM = 10000n;

  const swaps = [];
  for (let i = 0; i < arb.pools.length; i++) {
    const poolAddr = arb.pools[i].toLowerCase();
    const pool = POOLS_MAP.get(poolAddr);
    if (!pool) return { ok: false, reason: `pool ${poolAddr} not found` };

    const tokenIn  = arb.tokens[i];
    const tokenOut = arb.tokens[i + 1];
    const expectedOut = BigInt(arb.hopAmounts[i]);
    const minOut = expectedOut * MIN_OUT_BPS / BPS_DENOM;

    if (pool.stateChainAdapter === 'v4_poolmanager') {
      // ═══ V4 — PoolManager директен ═══
      if (pool.tickSpacing == null) {
        return { ok: false, reason: `V4 pool ${poolAddr} nema tickSpacing` };
      }
      if (pool.hooks && pool.hooks !== ZERO_ADDR) {
        return { ok: false, reason: `V4 pool ${poolAddr} ima hooks, ne e poddrzhan` };
      }
      swaps.push({
        poolType: 1,
        routerType: 0,              // ← ДОДАДЕНО (не се користи за V4)
        router: ZERO_ADDR,
        tokenIn,
        tokenOut,
        fee: pool.fee,
        tickSpacing: pool.tickSpacing,
        hooks: ZERO_ADDR,
        minOut,
        sqrtPriceLimitX96: 0n,
      });
    } else {
      // ═══ V3-style (Uni / Pancake / Slipstream) ═══
      const router = ROUTERS[pool.dexId];
      if (!router) return { ok: false, reason: `no router for ${pool.dexId}` };

      const routerType = ROUTER_TYPE[pool.dexId] ?? 0;
      const isSlipstream = routerType === 2;

      // За Slipstream: мора да има tickSpacing од on-chain
      if (isSlipstream && (pool.tickSpacing == null || pool.tickSpacing === 0)) {
        return { ok: false, reason: `Slipstream pool ${poolAddr} nema tickSpacing (read from chain first)` };
      }

      swaps.push({
        poolType: 0,
        routerType,
        router,
        tokenIn,
        tokenOut,
        fee: isSlipstream ? 0 : pool.fee,                              // ← Slipstream: 0
        tickSpacing: isSlipstream ? pool.tickSpacing : 0,              // ← Slipstream: pool.tickSpacing
        hooks: ZERO_ADDR,
        minOut,
        sqrtPriceLimitX96: 0n,
      });
    }
  }

   // ═══════════════════════════════════════════════════════════
  // ДИЈАГНОСТИКА — открива кој swap има null/undefined
  // ═══════════════════════════════════════════════════════════
  if (!arb.hopAmounts || !Array.isArray(arb.hopAmounts)) {
    console.error('[exec] ❌ arb.hopAmounts НЕ Е Array:', arb.hopAmounts);
    return { ok: false, reason: 'hopAmounts missing or not array' };
  }
  if (arb.hopAmounts.length !== arb.pools.length) {
    console.error(`[exec] ❌ hopAmounts length mismatch: ${arb.hopAmounts.length} vs ${arb.pools.length}`);
    return { ok: false, reason: 'hopAmounts length mismatch' };
  }

  for (let i = 0; i < swaps.length; i++) {
    const s = swaps[i];
    const problems = [];
    if (typeof s.poolType !== 'number') problems.push(`poolType=${s.poolType}`);
    if (typeof s.routerType !== 'number') problems.push(`routerType=${s.routerType} (${typeof s.routerType})`);
    if (typeof s.fee !== 'number' || !Number.isFinite(s.fee)) problems.push(`fee=${s.fee} (${typeof s.fee})`);
    if (typeof s.tickSpacing !== 'number' || !Number.isFinite(s.tickSpacing)) problems.push(`tickSpacing=${s.tickSpacing} (${typeof s.tickSpacing})`);
    if (s.minOut === undefined || s.minOut === null) problems.push(`minOut=${s.minOut}`);
    if (!s.router || typeof s.router !== 'string') problems.push(`router=${s.router}`);
    if (!s.tokenIn) problems.push(`tokenIn=${s.tokenIn}`);
    if (!s.tokenOut) problems.push(`tokenOut=${s.tokenOut}`);

    // Slipstream специфична проверка
    if (s.routerType === 2 && s.tickSpacing === 0) {
      problems.push(`Slipstream with tickSpacing=0 — invalid`);
    }

    if (problems.length > 0) {
      console.error(`[exec] ❌ SWAP[${i}] има проблеми:`, problems.join(', '));
      return { ok: false, reason: `swap[${i}]: ${problems.join(', ')}` };
    }
  }

  // Логирај ги сите swaps за debugging
  console.error('[exec] ✅ Swaps OK, encoding...', JSON.stringify(swaps.map(s => ({
    poolType: s.poolType,
    routerType: s.routerType,     // ← НОВО
    fee: s.fee,
    ts: s.tickSpacing,
    minOut: s.minOut.toString().slice(0, 20),
    in: s.tokenIn.slice(0, 10),
    out: s.tokenOut.slice(0, 10),
  }))));

  const deadline = Math.floor(Date.now() / 1000) + 60;
  const borrowAmount = BigInt(arb.amountInWei);
  const amountOut = BigInt(arb.amountOutWei);
  const amountIn  = BigInt(arb.amountInWei);
  //const minProfitWei = amountOut > amountIn ? amountOut - amountIn : 0n;
  const expectedProfit = amountOut > amountIn ? amountOut - amountIn : 0n;
  // Барај 70% од очекуваниот профит (толеранција за latency/slippage)
  const minProfitWei = expectedProfit * 70n / 100n;

  if (minProfitWei === 0n) {
    return { ok: false, reason: 'expected profit too small after buffer' };
  }

  const balance = await wallet.provider.getBalance(wallet.address);
  if (balance < ethers.parseEther('0.0001')) {
    return { ok: false, reason: 'low ETH for gas' };
  }
  // Во arb-executor.cjs, во tryExecute:

  // Пресметај приближен гас според hop-ови
  const hopCount = arb.pools.length + 2;
  const gas = BigInt(100_000 + hopCount * 250_000);  // 2 hops=300k, 6 hops=700k
  const estimatedGas = (gas * 130n) / 100n;
  // 1) Енкодирај ја функцијата рачно (редослед = FlashArbBase.sol v2: minProfit PRED swaps)
  const data = contract.interface.encodeFunctionData('executeArb', [
    true,
    borrowAmount,
    minProfitWei,
    swaps,
    deadline,
  ]);

  try {
    // 2) Прати директно преку wallet (без ethers contract wrapper)
    const tx = await wallet.sendTransaction({
      to: ARB_CONTRACT,
      data,
      gasLimit: estimatedGas,        // ← експлицитен лимит, без estimation
      maxFeePerGas: ethers.parseUnits('0.1', 'gwei'),      // Base е евтин
      maxPriorityFeePerGas: ethers.parseUnits('0.01', 'gwei'),
    });
    console.log(`[exec] TX пратена: ${tx.hash}`);
    const rcpt = await tx.wait();
    if (rcpt.status === 0) {
      console.error(`[exec] TX REVERTED on-chain: ${tx.hash}`);
      return { ok: false, reason: `reverted on-chain: ${tx.hash}` };
    }
    return { ok: true, txHash: rcpt.hash, gasUsed: rcpt.gasUsed.toString() };
  } catch (e) {
    return { ok: false, reason: e.shortMessage || e.message };
  }
  /*
  try {
    const tx = await contract.executeArb(true, borrowAmount, swaps, minProfitWei, deadline);
    const rcpt = await tx.wait();
    return { ok: true, txHash: rcpt.hash, gasUsed: rcpt.gasUsed.toString() };
  } catch (e) {
    return { ok: false, reason: e.shortMessage || e.message };
  }
  */
}



module.exports = { tryExecute };