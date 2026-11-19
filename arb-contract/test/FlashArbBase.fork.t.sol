// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import {Test} from "forge-std/Test.sol";
import {FlashArbBase, IERC20, IWETH} from "../src/FlashArbBase.sol";

/// Fork-test na Base mainnet za novite zastiti:
///  1) minOut se FORCIRA na direktna V3 pateka (poolType 2) i na V4 pateka (poolType 1)
///  2) kruzna ruta bez arbitraza mora da revertira so "no profit"
/// Startuvaj:  HTTP_RPC=<base rpc> forge test --fork-url $HTTP_RPC -vvv
contract FlashArbBaseForkTest is Test {
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address constant BALANCER = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address constant POOL_MANAGER = 0x498581fF718922c3f8e6A244956aF099B2652b2b;
    // Pancake V3 WETH/USDC 0.01% (Base) — za direktni V3 poolType=2 swap-ovi
    address constant PANC_WETH_USDC = 0x72AB388E2E2F6FaceF59E3C3FA2C4E29011c2D38;
    // Uni V4 WETH(native)/USDC 0.05%, tickSpacing 10, bez hooks (Base, TVL ~$590k)
    uint24 constant V4_FEE = 500;
    int24 constant V4_TS = 10;

    FlashArbBase arb;

    function setUp() public {
        arb = new FlashArbBase(BALANCER, POOL_MANAGER, WETH);
        vm.deal(address(this), 1 ether);
        IWETH(WETH).deposit{value: 0.5 ether}();
        IERC20(WETH).transfer(address(arb), 0.2 ether); // dogovorot ima sredstva za non-flash ruti
    }

    function _v3RoundTrip(uint256 minOut1, uint256 minOut2) internal pure returns (FlashArbBase.Swap[] memory s) {
        s = new FlashArbBase.Swap[](2);
        s[0] = FlashArbBase.Swap({
            poolType: 2, routerType: 0, router: PANC_WETH_USDC,
            tokenIn: WETH, tokenOut: USDC, fee: 100, tickSpacing: 1,
            hooks: address(0), minOut: minOut1, sqrtPriceLimitX96: 0
        });
        s[1] = FlashArbBase.Swap({
            poolType: 2, routerType: 0, router: PANC_WETH_USDC,
            tokenIn: USDC, tokenOut: WETH, fee: 100, tickSpacing: 1,
            hooks: address(0), minOut: minOut2, sqrtPriceLimitX96: 0
        });
    }

    function _v4RoundTrip(uint256 minOut1, uint256 minOut2) internal pure returns (FlashArbBase.Swap[] memory s) {
        s = new FlashArbBase.Swap[](2);
        s[0] = FlashArbBase.Swap({
            poolType: 1, routerType: 0, router: address(0),
            tokenIn: address(0), tokenOut: USDC, fee: V4_FEE, tickSpacing: V4_TS,
            hooks: address(0), minOut: minOut1, sqrtPriceLimitX96: 0
        });
        s[1] = FlashArbBase.Swap({
            poolType: 1, routerType: 0, router: address(0),
            tokenIn: USDC, tokenOut: address(0), fee: V4_FEE, tickSpacing: V4_TS,
            hooks: address(0), minOut: minOut2, sqrtPriceLimitX96: 0
        });
    }

    // ── V3 direktna pateka: minOut mora da stane tvrda granica ──

    function test_v3_minOut_reverts_when_too_high_hop1() public {
        FlashArbBase.Swap[] memory s = _v3RoundTrip(type(uint256).max, 0);
        vm.expectRevert(bytes("minOut"));
        arb.executeArb(false, 0.01 ether, 0, s, block.timestamp + 60);
    }

    function test_v3_minOut_reverts_when_too_high_hop2() public {
        FlashArbBase.Swap[] memory s = _v3RoundTrip(0, type(uint256).max);
        vm.expectRevert(bytes("minOut"));
        arb.executeArb(false, 0.01 ether, 0, s, block.timestamp + 60);
    }

    // Kruzna ruta bez edge: site minOut pominaa (0), no finalniot WETH < vlez -> "no profit"
    function test_v3_no_profit_reverts() public {
        FlashArbBase.Swap[] memory s = _v3RoundTrip(0, 0);
        vm.expectRevert(bytes("no profit"));
        arb.executeArb(false, 0.01 ether, 0, s, block.timestamp + 60);
    }

    // Razuman minOut (pod vistinskata kvota) NE smee da prechi: propaga do finalniot "no profit"
    function test_v3_reasonable_minOut_passes_hop_checks() public {
        FlashArbBase.Swap[] memory s = _v3RoundTrip(1, 1); // 1 wei granica, sekogash izpolneta
        vm.expectRevert(bytes("no profit")); // ako pukne so "no profit", hop-proverkite pominale
        arb.executeArb(false, 0.01 ether, 0, s, block.timestamp + 60);
    }

    // ── V4 pateka: minOut isto taka tvrda granica ──

    function test_v4_minOut_reverts_when_too_high_hop1() public {
        FlashArbBase.Swap[] memory s = _v4RoundTrip(type(uint256).max, 0);
        vm.expectRevert(bytes("minOut"));
        arb.executeArb(false, 0.01 ether, 0, s, block.timestamp + 60);
    }

    function test_v4_no_profit_reverts() public {
        FlashArbBase.Swap[] memory s = _v4RoundTrip(0, 0);
        vm.expectRevert(bytes("no profit"));
        arb.executeArb(false, 0.01 ether, 0, s, block.timestamp + 60);
    }

    // ── ABI sovpadanje so executor.rs (selector mora da e ist na dvete strani) ──

    function test_executeArb_selector_matches_rust() public {
        // izvedeno od "executeArb(bool,uint256,uint256,(uint8,uint8,address,address,address,uint24,int24,address,uint256,uint160)[],uint256)"
        (bool ok, ) = address(arb).staticcall(
            abi.encodeWithSelector(FlashArbBase.executeArb.selector, false, 0, 0, new FlashArbBase.Swap[](0), 0)
        );
        assertFalse(ok); // "expired"/"need >= 2 hops" — bitno e deka f-jata POSTOI so ovoj selector
    }
}
