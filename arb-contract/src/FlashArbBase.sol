// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/*
 * FlashArbBase — WETH -> ... -> WETH ciklusi preku Uniswap V3, PancakeSwap V3, Aerodrome Slipstream i Uniswap V4.
 *
 * Swap struct (redosledot MORA da se sovpagja so executor.rs / arb-executor.cjs):
 *   (uint8 poolType, uint8 routerType, address router, address tokenIn, address tokenOut,
 *    uint24 fee, int24 tickSpacing, address hooks, uint256 minOut, uint160 sqrtPriceLimitX96)
 *
 * Dve proverki:
 *   1. SEKOJ hop: out >= swap.minOut (istot e i na direktna poolType=2 i na V4 poolType=1 pateka,
 *      ne samo preku router). Bez ova pool-ot smeeshe da dade 0.1 USDC za 1 ETH.
 *   2. Na kraj: profit >= minProfit (wei WETH), podeseno od botot (ARB_MIN_PROFIT_ETH),
 *      barem tolku kolku gas-ot na transakcijata. "no profit" (out > repay) ostanuva i poinaku.
 * Profitot ostanuva vo kontraktot; se podiga so withdrawAll() ili withdraw(amount).
 *
 *   poolType   0 = V3-stil preku router, 1 = V4 PoolManager,
 *              2 = V3-stil DIREKTNO vo pool (router = adresa na pool-ot; raboti za Uniswap V3, Pancake V3
 *                  i SITE Slipstream factory-ja, bez zavisnost od toa koj router na koj factory pripagja)
 *   routerType 0 = SwapRouter02-stil (7 polinja, bez deadline): Uniswap SwapRouter02, Pancake SmartRouter
 *              1 = klasichen SwapRouter (8 polinja, so deadline): Uniswap V3 SwapRouter, Pancake V3 SwapRouter
 *              2 = Aerodrome Slipstream SwapRouter (tickSpacing + deadline namesto fee)
 *   V4: tokenIn/tokenOut = address(0) znachi native ETH; kontraktot pravi unwrap/wrap so WETH,
 *       pa nadvor od V4 hop-ot iznosot e sekogash vo WETH.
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

/// Uniswap V3 / Pancake V3 / Aerodrome Slipstream pool (ist swap interfejs)
interface IV3Pool {
  function swap(
    address recipient,
    bool zeroForOne,
    int256 amountSpecified,
    uint160 sqrtPriceLimitX96,
    bytes calldata data
  ) external returns (int256 amount0, int256 amount1);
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

contract FlashArbBase {
  using BalanceDeltaLibrary for BalanceDelta;

  address public immutable owner;
  address public immutable balancerVault;
  address public immutable poolManager;
  address public immutable weth;

  uint160 constant MIN_SQRT_PRICE = 4295128739;
  uint160 constant MAX_SQRT_PRICE = 1461446703485210103287273052203988822378723970342;

  uint256 private _locked = 1;
  bool private _unlockActive;
  // Hash na userData od flash loan-ot shto GO INICIRAL ovoj kontrakt.
  // Bez ova, bilo koj moze da povika vault.flashLoan(recipient = ovoj kontrakt, userData = svoi swaps)
  // so router = negov kontrakt i da gi ukrade WETH-ovite (approve kon proizvolen router).
  bytes32 private _pendingFlash;
  // Direkten V3 swap: koj pool smee da povika callback i najmnogu kolku smee da naplati.
  address private _activePool;
  uint256 private _activeMaxIn;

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
    uint8 poolType;
    uint8 routerType;
    address router;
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
    uint256 minProfit; // najmal profit vo wei WETH posle vrakjanje na flash loan
  }

  event ArbExecuted(uint256 profit, uint256 borrowAmount, uint256 swapsCount);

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
  ) external onlyOwner nonReentrant {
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
    } else {
      uint256 before = IERC20(weth).balanceOf(address(this));
      require(before >= borrowAmount, "not enough balance");
      uint256 rest = before - borrowAmount;
      _runArb(params, borrowAmount);
      uint256 out = IERC20(weth).balanceOf(address(this)) - rest;
      require(out > borrowAmount, "no profit"); // out mora da e pogolem od vlozhenoto
      require(out - borrowAmount >= minProfit, "min profit");
      emit ArbExecuted(out - borrowAmount, borrowAmount, swaps.length);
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

    // WETH shto vekje bil vo kontraktot (profit od prethodni arbitrazhi) ne se broi kako "out"
    uint256 before = IERC20(weth).balanceOf(address(this)) - borrowAmount;
    _runArb(params, borrowAmount);
    uint256 out = IERC20(weth).balanceOf(address(this)) - before; // kolku WETH dade arbitrazhata

    uint256 repay = borrowAmount + feeAmounts[0]; // Balancer fee = 0
    require(out > repay, "no profit");            // out mora da e pogolem od flash loan-ot
    require(out - repay >= params.minProfit, "min profit");

    _safeTransfer(weth, balancerVault, repay);    // vrati flash loan; ostatokot ostanuva vo kontraktot
    emit ArbExecuted(out - repay, borrowAmount, params.swaps.length);
  }

  // ───────────────────────── SWAPS ─────────────────────────

  // _runArb ne e nonReentrant: executeArb e zakluchen, receiveFlashLoan bara _locked == 2 + hash.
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
        require(out >= s.minOut, "minOut"); // ISTO kako kaj router: pool-ot mora da dade barem minOut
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

  function unlockCallback(bytes calldata data) external returns (bytes memory) {
    require(msg.sender == poolManager, "not poolManager");
    require(_unlockActive, "unexpected callback");

    (Swap memory s, uint256 amountIn) = abi.decode(data, (Swap, uint256));
    // Hooks se dozvoleni: PoolKey go nosi hook-ot, a delta od PoolManager go vkluchuva negoviot efekt.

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

    int128 inI = zeroForOne ? delta.amount0() : delta.amount1(); // negativno = dolzhime
    int128 outI = zeroForOne ? delta.amount1() : delta.amount0();
    require(inI < 0 && outI > 0, "v4 bad delta");
    uint256 pay = uint256(uint128(-inI)); // tochno kolku iskoristil pool-ot (moze < amountIn pri price limit)
    uint256 out = uint256(uint128(outI));
    require(out >= s.minOut, "minOut"); // ISTO kako kaj router: PoolManager mora da dade barem minOut

    // plati vlez
    if (s.tokenIn == address(0)) {
      IWETH(weth).withdraw(pay);
      IPoolManager(poolManager).settle{ value: pay }();
    } else {
      IPoolManager(poolManager).sync(s.tokenIn);
      _safeTransfer(s.tokenIn, poolManager, pay);
      IPoolManager(poolManager).settle();
    }

    // zemi izlez
    IPoolManager(poolManager).take(s.tokenOut, address(this), out);
    if (s.tokenOut == address(0)) {
      IWETH(weth).deposit{ value: out }();
    }

    return abi.encode(out);
  }

  // ───────────────────────── V3 CALLBACKS ─────────────────────────
  // Uniswap V3 i Aerodrome Slipstream povikuvaat uniswapV3SwapCallback, Pancake V3 pancakeV3SwapCallback.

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

  // Tolerira tokeni bez bool return (USDT-stil) i tokeni shto baraat approve(0) pred nov approve.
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

  /// Go podiga celiot profit (WETH -> ETH) na owner.
  function withdrawAll() external onlyOwner nonReentrant {
    uint256 wethBal = IERC20(weth).balanceOf(address(this));
    if (wethBal > 0) IWETH(weth).withdraw(wethBal);
    _sendEth(address(this).balance);
  }

  /// Podiga `amount` wei (WETH -> ETH) na owner.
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
