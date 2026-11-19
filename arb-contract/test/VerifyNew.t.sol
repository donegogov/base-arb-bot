// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;
import {Test} from "forge-std/Test.sol";
interface IArb {
    struct Swap { uint8 poolType; uint8 routerType; address router; address tokenIn; address tokenOut; uint24 fee; int24 tickSpacing; address hooks; uint256 minOut; uint160 sqrtPriceLimitX96; }
    function executeArb(bool isFlashLoan, uint256 borrowAmount, uint256 minProfit, Swap[] calldata swaps, uint256 deadline) external;
    function owner() external view returns (address);
}
contract VerifyNew is Test {
    address constant ARB = 0xe8cd6aC98A272dC1E708AB875EaDFd094Ca853Dd;
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant CBBTC = 0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf;
    address constant UNI_V2 = 0x88A43bbDF9D098eEC7bCEda4e2494615dfD9bB9C;
    address constant AERO_V2 = 0x2578365B3dfA7FfE60108e181EFb79FeDdec2319;
    address constant OWNER = 0xa28DeDf45f332E6656155914d49020E9B2e4667E;

    function testOwner() public view { assertEq(IArb(ARB).owner(), OWNER); }

    function testUniV2Works() public {
        IArb.Swap[] memory s = new IArb.Swap[](2);
        s[0] = IArb.Swap(3,0,UNI_V2,WETH,0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913,0,0,address(0),1,0);
        s[1] = IArb.Swap(3,0,UNI_V2,0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913,WETH,0,0,address(0),1,0);
        vm.prank(OWNER);
        vm.expectRevert(bytes("no profit"));
        IArb(ARB).executeArb(true, 0.01 ether, 0, s, block.timestamp + 60);
    }

    /// KLUCHNO: Aerodrome V2 mora da pomine (getAmountOut fix)
    function testAerodromeV2Works() public {
        IArb.Swap[] memory s = new IArb.Swap[](2);
        s[0] = IArb.Swap(3,0,AERO_V2,WETH,CBBTC,0,0,address(0),1,0);
        s[1] = IArb.Swap(3,0,AERO_V2,CBBTC,WETH,0,0,address(0),1,0);
        vm.prank(OWNER);
        vm.expectRevert(bytes("no profit"));
        IArb(ARB).executeArb(true, 0.01 ether, 0, s, block.timestamp + 60);
    }
}
