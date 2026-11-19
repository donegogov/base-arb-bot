// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;
import {Test, console} from "forge-std/Test.sol";
interface IArb {
    struct Swap { uint8 poolType; uint8 routerType; address router; address tokenIn; address tokenOut; uint24 fee; int24 tickSpacing; address hooks; uint256 minOut; uint160 sqrtPriceLimitX96; }
    function executeArb(bool isFlashLoan, uint256 borrowAmount, uint256 minProfit, Swap[] calldata swaps, uint256 deadline) external;
    function owner() external view returns (address);
}
contract TestDeployed is Test {
    address constant ARB = 0xB56A2fA145BA7dfe5A5E0b6a52c4f060047D2734;
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address constant UNI_V2 = 0x88A43bbDF9D098eEC7bCEda4e2494615dfD9bB9C;

    function testOwnerIsWallet() public view {
        assertEq(IArb(ARB).owner(), 0xa28DeDf45f332E6656155914d49020E9B2e4667E);
    }

    function testV2MinOutEnforced() public {
        IArb.Swap[] memory s = new IArb.Swap[](2);
        s[0] = IArb.Swap(3,0,UNI_V2,WETH,USDC,0,0,address(0),1e24,0); // nemozhen
        s[1] = IArb.Swap(3,0,UNI_V2,USDC,WETH,0,0,address(0),1,0);
        vm.prank(0xa28DeDf45f332E6656155914d49020E9B2e4667E);
        vm.expectRevert(bytes("minOut"));
        IArb(ARB).executeArb(true, 0.01 ether, 0, s, block.timestamp + 60);
    }

    function testBadPoolTypeReverts() public {
        IArb.Swap[] memory s = new IArb.Swap[](2);
        s[0] = IArb.Swap(99,0,UNI_V2,WETH,USDC,0,0,address(0),1,0);
        s[1] = IArb.Swap(3,0,UNI_V2,USDC,WETH,0,0,address(0),1,0);
        vm.prank(0xa28DeDf45f332E6656155914d49020E9B2e4667E);
        vm.expectRevert(bytes("bad poolType"));
        IArb(ARB).executeArb(true, 0.01 ether, 0, s, block.timestamp + 60);
    }

    function testOnlyOwner() public {
        IArb.Swap[] memory s = new IArb.Swap[](2);
        s[0] = IArb.Swap(3,0,UNI_V2,WETH,USDC,0,0,address(0),1,0);
        s[1] = IArb.Swap(3,0,UNI_V2,USDC,WETH,0,0,address(0),1,0);
        vm.prank(address(0xBAD));
        vm.expectRevert(bytes("not owner"));
        IArb(ARB).executeArb(true, 0.01 ether, 0, s, block.timestamp + 60);
    }
}
