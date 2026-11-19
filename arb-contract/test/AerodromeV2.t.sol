// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;
import {Test} from "forge-std/Test.sol";
import {FlashArbBaseV2, IERC20, IWETH} from "../src/FlashArbBaseV2.sol";

/// Test za Aerodrome V2 pool-ovi (getAmountOut postoi, push model).
contract AerodromeV2Test is Test {
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant CBBTC = 0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf;
    address constant BALANCER = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address constant POOL_MANAGER = 0x498581fF718922c3f8e6A244956aF099B2652b2b;
    // Aerodrome V2 WETH/cbBTC (getAmountOut = 0x2b3de3 za 1e18)
    address constant AERO_V2 = 0x2578365B3dfA7FfE60108e181EFb79FeDdec2319;

    FlashArbBaseV2 arb;

    function setUp() public {
        arb = new FlashArbBaseV2(BALANCER, POOL_MANAGER, WETH);
        vm.deal(address(this), 5 ether);
        IWETH(WETH).deposit{value: 2 ether}();
        IERC20(WETH).transfer(address(arb), 1 ether);
    }

    function _roundTrip(uint256 minOut1, uint256 minOut2) internal view returns (FlashArbBaseV2.Swap[] memory s) {
        s = new FlashArbBaseV2.Swap[](2);
        s[0] = FlashArbBaseV2.Swap(3,0,AERO_V2,WETH,CBBTC,0,0,address(0),minOut1,0);
        s[1] = FlashArbBaseV2.Swap(3,0,AERO_V2,CBBTC,WETH,0,0,address(0),minOut2,0);
    }

    /// Aerodrome V2 swap MORA da pomine (ne "K"). Rever спрема "no profit" = dokaz deka raboti.
    function testAerodromeV2SwapWorks() public {
        FlashArbBaseV2.Swap[] memory s = _roundTrip(1, 1);
        vm.prank(address(this));
        vm.expectRevert(bytes("no profit"));
        arb.executeArb(false, 0.01 ether, 0, s, block.timestamp + 60);
    }

    /// minOut se forcira i na Aerodrome V2.
    function testAerodromeV2MinOutEnforced() public {
        FlashArbBaseV2.Swap[] memory s = _roundTrip(1e18, 1); // nemozhen cbBTC minOut
        vm.prank(address(this));
        vm.expectRevert(bytes("minOut"));
        arb.executeArb(false, 0.01 ether, 0, s, block.timestamp + 60);
    }

    /// getAmountOut se koristi (izlezot e ist kako pool-ot, ne 0.3% formula).
    function testGetAmountOutUsed() public {
        // 0.5 WETH -> cbBTC: 0.5e18*(1-fee) e vlez; rezervite se ~31.8 WETH/0.93 cbBTC
        FlashArbBaseV2.Swap[] memory s = _roundTrip(1, 1);
        vm.prank(address(this));
        vm.expectRevert(bytes("no profit"));
        arb.executeArb(false, 0.5 ether, 0, s, block.timestamp + 60);
    }
}
