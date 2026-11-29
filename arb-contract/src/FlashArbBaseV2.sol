// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/*
 * FlashArbBaseV2 — WETH -> ... -> WETH ciklusi preku:
 *   Uniswap V3, PancakeSwap V3, Aerodrome Slipstream, Slipstream-3,
 *   Uniswap V4, I SITE V2/Solidly-klonovi (Aerodrome V2, Sushi, Baseswap...).
 *
 * ADITIVNO od FlashArbBase (v1): novi poolType 3 = V2 constant product.
 *
 * Swap struct (redosledot MORA da se sovpagja so executor.rs):
 *   (uint8 poolType, uint8 routerType, address router, address tokenIn, address tokenOut,
 *    uint24 fee, int24 tickSpacing, address hooks, uint256 minOut, uint160 sqrtPriceLimitX96)
 *
 * poolType:
 *   0 = V3-stil preku router (Uniswap SwapRouter02 / Pancake / Slipstream router)
 *   1 = Uniswap V4 PoolManager (singleton, unlock/settle/take)
 *   2 = V3-stil DIREKTNO vo pool (Uni V3, Pancake V3, Slipstream, Hydrex CLAMM...)
 *   3 = V2 / Solidly constant-product DIREKTNO vo pool (router = adresa na pool-ot)
 *       SUVESTIE: za V2 pool fee-ot e vgraden vo pool-ot (Uni V2 = 0.30%, Sushi = 0.30%,
 *       Aerodrome V2 volilni pool-ovi = dinamicen fee). Ne se prakja fee; pool-ot go znae.
 *
 * Proverki (isti kako v1, PLUS V2):
 *   1. SEKOJ hop: out >= swap.minOut
 *   2. Na kraj: profit >= minProfit (wei WETH)
 *
 * V4: tokenIn/tokenOut = address(0) = native ETH; kontraktot pravi unwrap/wrap so WETH.
 *
 * ─── V2 / Solidly interface ─────────────────────────────────────────────────
 * Uni V2 / Sushi / Baseswap:  token0(), token1(), getReserves(), swap(amt0,amt1,to,data)
 * Solidly (Aerodrome V2):     token0(), token1(), getReserves(), swap(amt0,amt1,to,data)
 *   — ISTA signatura kako Uni V2 za base pool; volilnite (stable) pool-ovi imaat
 *     istiot swap ABI (ne treba posebna implementacija; cenata ja nosi getReserves).
 *
 * Bezbednost:
 *   - onlyOwner na executeArb
 *   - nonReentrant
 *   - _pendingFlash hash za V4/Balancer flash
 *   - V3: _activePool + _activeMaxIn (samo aktivniot pool smee da povika callback)
 *   - V2: ne ni treba callback! V2 swap-ot e push model — pool-ot prv transfer-ira
 *     izlezot i potoa povikuva transferFrom za vlezot. Zatoa V2 pool-ot MORA da ima
 *     approve od ovoj kontrakt, i MORA da ima dovolno tokeni.
 *     Zatoa pri V2 hop: _safeApprove(tokenIn, pool, amt) PRED swap.
 */

type BalanceDelta is int256;

library BalanceDeltaLibrary {
  function amount0(BalanceDelta delta) internal pure returns (int128) {
    return int128(int256(BalanceDelta.unwrap(delta)) >> 128);
  }
  function amount1(BalanceDelta delta) internal pure returns (int128) {
    return int128(int256(BalanceDelta.unwrap(delta)));
  }
}

interface IERC20 {
  function transfer(address to, uint256 value) external returns (bool);
  function approve(address spender, uint256 value) external returns (bool);
  function balanceOf(address account) external view returns (uint256);
}

interface IWETH is IERC20 {
  function withdraw(uint256 amount) external;
  function deposit() external payable;
}

/// Uniswap SwapRouter02 i PancakeSwap SmartRouter (bez deadline vo struct-ot)
interface ISwapRouter02 {
  struct ExactInputSingleParams {
    address tokenIn;
    address tokenOut;
    uint24 fee;
    address recipient;
    uint256 amountIn;
    uint256 amountOutMinimum;
    uint160 sqrtPriceLimitX96;
  }
  function exactInputSingle(ExactInputSingleParams calldata) external payable returns (uint256);
}

/// Klasichen Uniswap V3 SwapRouter i negovi forkovi (so deadline)
interface ISwapRouterWithDeadline {
  struct ExactInputSingleParams {
    address tokenIn;
    address tokenOut;
    uint24 fee;
    address recipient;
    uint256 deadline;
    uint256 amountIn;
    uint256 amountOutMinimum;
    uint160 sqrtPriceLimitX96;
  }
  function exactInputSingle(ExactInputSingleParams calldata) external payable returns (uint256);
}

/// Aerodrome Slipstream SwapRouter (tickSpacing namesto fee, ima deadline)
interface ISlipstreamRouter {
  struct ExactInputSingleParams {
    address tokenIn;
    address tokenOut;
    int24 tickSpacing;
    address recipient;
    uint256 deadline;
    uint256 amountIn;
    uint256 amountOutMinimum;
    uint160 sqrtPriceLimitX96;
  }
  function exactInputSingle(ExactInputSingleParams calldata) external payable returns (uint256);
}

/// Uniswap V3 / Pancake V3 / Aerodrome Slipstream pool (ist CLAMM interfejs)
interface IV3Pool {
  function swap(
    address recipient,
    bool zeroForOne,
    int256 amountSpecified,
    uint160 sqrtPriceLimitX96,
    bytes calldata data
  ) external returns (int256 amount0, int256 amount1);
}

/// Uniswap V2 / Sushi / Baseswap / Aerodrome V2 (ISIT swap ABI)
interface IV2Pool {
  function token0() external view returns (address);
  function token1() external view returns (address);
  function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
  function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
  function fee() external view returns (uint256); // ne e sekogash prisuten; opcionalno
  /// Solidly / Aerodrome V2: vistinskata izlez kalkulacija (go znae fee-ot, ukl. dinamichen)
  function getAmountOut(uint256 amountIn, address tokenIn) external view returns (uint256);
}

interface IBalancerVault {
  function flashLoan(
    address recipient,
    address[] memory tokens,
    uint256[] memory amounts,
    bytes memory userData
  ) external;
}

struct PoolKey {
  address currency0;
  address currency1;
  uint24 fee;
  int24 tickSpacing;
  address hooks;
}

interface IPoolManager {
  struct SwapParams {
    bool zeroForOne;
    int256 amountSpecified;
    uint160 sqrtPriceLimitX96;
  }
  function unlock(bytes calldata data) external returns (bytes memory);
  function swap(PoolKey memory key, SwapParams memory params, bytes calldata hookData) external returns (int256);
  function sync(address currency) external;
  function settle() external payable returns (uint256);
  function take(address currency, address to, uint256 amount) external;
}

contract FlashArbBaseV2 {
  using BalanceDeltaLibrary for BalanceDelta;

  address public immutable owner;
  address public immutable balancerVault;
  address public immutable poolManager;
  address public immutable weth;

  uint160 constant MIN_SQRT_PRICE = 4295128739;
  uint160 constant MAX_SQRT_PRICE = 1461446703485210103287273052203988822378723970342;

  uint256 private _locked = 1;
  bool private _unlockActive;
  bytes32 private _pendingFlash;
  address private _activePool;
  uint256 private _activeMaxIn;
  /// Posleden profit (wei) — za executeArb da go vrati (flash granka).
  uint256 private _lastProfit;

  modifier nonReentrant() {
    require(_locked == 1, "reentrant");
    _locked = 2;
    _;
    _locked = 1;
  }
  modifier onlyOwner() {
    require(msg.sender == owner, "not owner");
    _;
  }

  struct Swap {
    uint8 poolType;      // 0=V3 router, 1=V4, 2=V3 direct, 3=V2 direct
    uint8 routerType;    // 0=Uni02, 1=classic, 2=Slipstream
    address router;      // pool adresa za poolType 2 i 3
    address tokenIn;
    address tokenOut;
    uint24 fee;
    int24 tickSpacing;
    address hooks;
    uint256 minOut;
    uint160 sqrtPriceLimitX96;
  }

  struct ArbParams {
    Swap[] swaps;
    uint256 deadline;
    uint256 minProfit;
  }

  event ArbExecuted(uint256 profit, uint256 borrowAmount, uint256 swapsCount, bool flash);

  constructor(address _balancerVault, address _poolManager, address _weth) {
    owner = msg.sender;
    balancerVault = _balancerVault;
    poolManager = _poolManager;
    weth = _weth;
  }

  // ───────────────────────── ENTRY ─────────────────────────

  function executeArb(
    bool isFlashLoan,
    uint256 borrowAmount,
    uint256 minProfit,
    Swap[] calldata swaps,
    uint256 deadline
  ) external onlyOwner nonReentrant returns (uint256) {
    require(block.timestamp <= deadline, "expired");
    require(swaps.length >= 2, "need >= 2 hops");
    require(_isWethLike(swaps[0].tokenIn, swaps[0].poolType), "first tokenIn != WETH");
    require(_isWethLike(swaps[swaps.length - 1].tokenOut, swaps[swaps.length - 1].poolType), "last tokenOut != WETH");

    ArbParams memory params = ArbParams({ swaps: swaps, deadline: deadline, minProfit: minProfit });

    if (isFlashLoan) {
      address[] memory tokens = new address[](1);
      uint256[] memory amounts = new uint256[](1);
      tokens[0] = weth;
      amounts[0] = borrowAmount;
      bytes memory data = abi.encode(params, borrowAmount);
      _pendingFlash = keccak256(data);
      IBalancerVault(balancerVault).flashLoan(address(this), tokens, amounts, data);
      require(_pendingFlash == bytes32(0), "flash not executed");
      return _lastProfit;
    } else {
      uint256 before = IERC20(weth).balanceOf(address(this));
      require(before >= borrowAmount, "not enough balance");
      uint256 rest = before - borrowAmount;
      _runArb(params, borrowAmount);
      uint256 out = IERC20(weth).balanceOf(address(this)) - rest;
      require(out > borrowAmount, "no profit"); // samo flash vrakjanje + bilo kakva razlika
      // BEZ minProfit — botot odlucuva (kontraktot prifaka i 0.1 centi)
      emit ArbExecuted(out - borrowAmount, borrowAmount, swaps.length, false);
      return out - borrowAmount;
    }
  }

  function receiveFlashLoan(
    address[] memory,
    uint256[] memory amounts,
    uint256[] memory feeAmounts,
    bytes memory userData
  ) external {
    require(msg.sender == balancerVault, "not vault");
    require(_locked == 2, "not via executeArb");
    require(_pendingFlash != bytes32(0) && keccak256(userData) == _pendingFlash, "unexpected flash");
    _pendingFlash = bytes32(0);

    (ArbParams memory params, uint256 borrowAmount) = abi.decode(userData, (ArbParams, uint256));
    require(amounts.length == 1 && amounts[0] == borrowAmount, "bad amount");
    require(block.timestamp <= params.deadline, "expired");

    uint256 before = IERC20(weth).balanceOf(address(this)) - borrowAmount;
    _runArb(params, borrowAmount);
    uint256 out = IERC20(weth).balanceOf(address(this)) - before;

    uint256 repay = borrowAmount + feeAmounts[0];
    require(out > repay, "no profit"); // samo flash vrakjanje + bilo kakva razlika
    // BEZ minProfit — botot odlucuva

    _safeTransfer(weth, balancerVault, repay);
    _lastProfit = out - repay;
    emit ArbExecuted(out - repay, borrowAmount, params.swaps.length, true);
  }

  // ───────────────────────── SWAPS ─────────────────────────

  function _runArb(ArbParams memory params, uint256 firstAmount) internal {
    uint256 amt = firstAmount;
    uint256 n = params.swaps.length;

    for (uint256 i = 0; i < n; i++) {
      Swap memory s = params.swaps[i];
      uint256 out;

      if (s.poolType == 0) {
        require(s.tokenIn != address(0) && s.tokenOut != address(0), "native only on V4");
        _safeApprove(s.tokenIn, s.router, amt);
        if (s.routerType == 2) {
          out = ISlipstreamRouter(s.router).exactInputSingle(
            ISlipstreamRouter.ExactInputSingleParams({
              tokenIn: s.tokenIn,
              tokenOut: s.tokenOut,
              tickSpacing: s.tickSpacing,
              recipient: address(this),
              deadline: params.deadline,
              amountIn: amt,
              amountOutMinimum: s.minOut,
              sqrtPriceLimitX96: s.sqrtPriceLimitX96
            })
          );
        } else if (s.routerType == 1) {
          out = ISwapRouterWithDeadline(s.router).exactInputSingle(
            ISwapRouterWithDeadline.ExactInputSingleParams({
              tokenIn: s.tokenIn,
              tokenOut: s.tokenOut,
              fee: s.fee,
              recipient: address(this),
              deadline: params.deadline,
              amountIn: amt,
              amountOutMinimum: s.minOut,
              sqrtPriceLimitX96: s.sqrtPriceLimitX96
            })
          );
        } else {
          require(s.routerType == 0, "bad routerType");
          out = ISwapRouter02(s.router).exactInputSingle(
            ISwapRouter02.ExactInputSingleParams({
              tokenIn: s.tokenIn,
              tokenOut: s.tokenOut,
              fee: s.fee,
              recipient: address(this),
              amountIn: amt,
              amountOutMinimum: s.minOut,
              sqrtPriceLimitX96: s.sqrtPriceLimitX96
            })
          );
        }
      } else if (s.poolType == 2) {
        require(s.tokenIn != address(0) && s.tokenOut != address(0), "native only on V4");
        require(amt <= uint256(type(int256).max), "amountIn too large");
        bool zfo = s.tokenIn < s.tokenOut;
        uint160 lim = s.sqrtPriceLimitX96 != 0
          ? s.sqrtPriceLimitX96
          : (zfo ? MIN_SQRT_PRICE + 1 : MAX_SQRT_PRICE - 1);
        _activePool = s.router;
        _activeMaxIn = amt;
        (int256 a0, int256 a1) = IV3Pool(s.router).swap(address(this), zfo, int256(amt), lim, abi.encode(s.tokenIn));
        _activePool = address(0);
        _activeMaxIn = 0;
        int256 o = zfo ? a1 : a0;
        require(o < 0, "v3 no out");
        out = uint256(-o);
        require(out >= s.minOut, "minOut");
      } else if (s.poolType == 3) {
        out = _swapV2(s, amt);
      } else {
        require(s.poolType == 1, "bad poolType");
        require(amt <= uint256(type(int256).max), "amountIn too large");
        _unlockActive = true;
        bytes memory res = IPoolManager(poolManager).unlock(abi.encode(s, amt));
        _unlockActive = false;
        out = abi.decode(res, (uint256));
      }

      amt = out;
    }
  }

  /// V2 / Solidly constant-product swap (PUSH model).
  /// Izvlecheno vo posebna funkcija poradi "stack too deep" vo _runArb.
  function _swapV2(Swap memory s, uint256 amt) private returns (uint256) {
    require(s.tokenIn != address(0) && s.tokenOut != address(0), "native only on V4");
    IV2Pool pool = IV2Pool(s.router);
    // 1) proveri deka tokenIn/tokenOut se naistina vo pool-ot (sprecuva pogresna ruta)
    address p0 = pool.token0();
    address p1 = pool.token1();
    bool zeroForOne = (s.tokenIn == p0);
    require(zeroForOne ? (s.tokenOut == p1) : (s.tokenOut == p0), "v2 token mismatch");

    // 2) Izlez.
    //    PRVO probaj getAmountOut(amountIn, tokenIn) — Aerodrome/Solidly pool-ovi go imaat
    //    i go znaat vistinskiot fee (vk. dinamichen). Ako ne postoi (Uni V2), koristi
    //    klasichnata 0.30% formula.
    //    VAZHNO: pool.swap() SAM proveruva K (invarijanta) i ke revertira ako outAmt e
    //    pregoolem. Zatoa outAmt MORA da e <= vistinskiot izlez.
    uint256 outAmt;
    (bool okOut, bytes memory retOut) =
      address(pool).staticcall(abi.encodeWithSelector(IV2Pool.getAmountOut.selector, amt, s.tokenIn));
    if (okOut && retOut.length >= 32) {
      outAmt = abi.decode(retOut, (uint256));
    }
    if (outAmt == 0) {
      (uint112 r0, uint112 r1, ) = pool.getReserves();
      uint256 rIn = zeroForOne ? uint256(r0) : uint256(r1);
      uint256 rOut = zeroForOne ? uint256(r1) : uint256(r0);
      require(rIn > 0 && rOut > 0, "v2 empty pool");
      uint256 amtWithFee = amt * 997;
      outAmt = (rOut * amtWithFee) / (rIn * 1000 + amtWithFee);
    }
    require(outAmt > 0, "v2 zero out");
    require(outAmt < uint256(type(uint112).max), "v2 out too big");
    require(outAmt >= s.minOut, "minOut");
    // Bezbednosna margina: pool.swap() proveruva K; 1 wei pomalku = pomalku rizik.
    if (outAmt > 1) outAmt -= 1;

    // 3) Uni V2 / Sushi / Baseswap SWAP MODEL:
    //    pool.swap() NE pravi transferFrom! Prvo ni isplakja izlez, potoa proveruva
    //    "balance0 >= reserve0 + amountIn - amountOut" i reverteara so
    //    INSUFFICIENT_INPUT_AMOUNT ako vlezot vekje ne e PRENESEN.
    //    Zatoa: TRANSFER tokenIn -> pool PRV, pa swap().
    //    (Solidly/Aerodrome V2 isto: push model, isto prethodno prenesuvanje.)
    _safeTransfer(s.tokenIn, s.router, amt);

    // 4) izvrshi: pool-ot ni isplakja PRV, potoa vleche vlezot
    if (zeroForOne) {
      pool.swap(0, outAmt, address(this), new bytes(0));
    } else {
      pool.swap(outAmt, 0, address(this), new bytes(0));
    }
    return outAmt;
  }

  function unlockCallback(bytes calldata data) external returns (bytes memory) {
    require(msg.sender == poolManager, "not poolManager");
    require(_unlockActive, "unexpected callback");

    (Swap memory s, uint256 amountIn) = abi.decode(data, (Swap, uint256));

    (address c0, address c1) = s.tokenIn < s.tokenOut ? (s.tokenIn, s.tokenOut) : (s.tokenOut, s.tokenIn);
    bool zeroForOne = s.tokenIn == c0;

    uint160 limit = s.sqrtPriceLimitX96 != 0
      ? s.sqrtPriceLimitX96
      : (zeroForOne ? MIN_SQRT_PRICE + 1 : MAX_SQRT_PRICE - 1);

    BalanceDelta delta = BalanceDelta.wrap(
      IPoolManager(poolManager).swap(
        PoolKey(c0, c1, s.fee, s.tickSpacing, s.hooks),
        IPoolManager.SwapParams({ zeroForOne: zeroForOne, amountSpecified: -int256(amountIn), sqrtPriceLimitX96: limit }),
        ""
      )
    );

    int128 inI = zeroForOne ? delta.amount0() : delta.amount1();
    int128 outI = zeroForOne ? delta.amount1() : delta.amount0();
    require(inI < 0 && outI > 0, "v4 bad delta");
    uint256 pay = uint256(uint128(-inI));
    uint256 out = uint256(uint128(outI));
    require(out >= s.minOut, "minOut");

    if (s.tokenIn == address(0)) {
      IWETH(weth).withdraw(pay);
      IPoolManager(poolManager).settle{ value: pay }();
    } else {
      IPoolManager(poolManager).sync(s.tokenIn);
      _safeTransfer(s.tokenIn, poolManager, pay);
      IPoolManager(poolManager).settle();
    }

    IPoolManager(poolManager).take(s.tokenOut, address(this), out);
    if (s.tokenOut == address(0)) {
      IWETH(weth).deposit{ value: out }();
    }

    return abi.encode(out);
  }

  // ───────────────────────── V3 CALLBACKS ─────────────────────────

  function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
    _v3Callback(amount0Delta, amount1Delta, data);
  }

  function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
    _v3Callback(amount0Delta, amount1Delta, data);
  }

  function _v3Callback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) private {
    require(msg.sender == _activePool && msg.sender != address(0), "bad callback");
    address tokenIn = abi.decode(data, (address));
    uint256 owed = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);
    require(owed > 0 && owed <= _activeMaxIn, "bad owed");
    _safeTransfer(tokenIn, msg.sender, owed);
  }

  // ───────────────────────── HELPERS ─────────────────────────

  function _isWethLike(address t, uint8 poolType) private view returns (bool) {
    return t == weth || (poolType == 1 && t == address(0));
  }

  function _safeApprove(address token, address spender, uint256 amount) private {
    (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(IERC20.approve.selector, spender, amount));
    if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) {
      (ok, ret) = token.call(abi.encodeWithSelector(IERC20.approve.selector, spender, 0));
      require(ok && (ret.length == 0 || abi.decode(ret, (bool))), "approve0 failed");
      (ok, ret) = token.call(abi.encodeWithSelector(IERC20.approve.selector, spender, amount));
      require(ok && (ret.length == 0 || abi.decode(ret, (bool))), "approve failed");
    }
  }

  function _safeTransfer(address token, address to, uint256 amount) private {
    (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(IERC20.transfer.selector, to, amount));
    require(ok && (ret.length == 0 || abi.decode(ret, (bool))), "transfer failed");
  }

  // ───────────────────────── OWNER ─────────────────────────

  function withdrawAll() external onlyOwner nonReentrant {
    uint256 wethBal = IERC20(weth).balanceOf(address(this));
    if (wethBal > 0) IWETH(weth).withdraw(wethBal);
    _sendEth(address(this).balance);
  }

  function withdraw(uint256 amount) external onlyOwner nonReentrant {
    uint256 ethBal = address(this).balance;
    if (ethBal < amount) {
      uint256 need = amount - ethBal;
      require(IERC20(weth).balanceOf(address(this)) >= need, "not enough");
      IWETH(weth).withdraw(need);
    }
    _sendEth(amount);
  }

  function _sendEth(uint256 amount) private {
    if (amount == 0) return;
    (bool ok, ) = owner.call{ value: amount }("");
    require(ok, "eth send failed");
  }

  receive() external payable {}
}
