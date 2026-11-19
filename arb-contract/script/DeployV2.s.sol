// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import {Script, console} from "forge-std/Script.sol";
import {FlashArbBaseV2} from "../src/FlashArbBaseV2.sol";

/// Deploy na FlashArbBaseV2 (so V2/Solidly poddrshka, poolType 3).
///
/// Baranja vo .env:
///   PRIVATE_KEY   — deployer wallet (MORA da bide 0xa28DeDf45f332E6656155914d49020E9B2e4667E!)
///
/// Startuvaj:
///   forge script script/DeployV2.s.sol \
///     --rpc-url https://restless-lively-market.base-mainnet.quiknode.pro/1648d9a066dc8b1a964a02ea5163547caace1fb8 \
///     --broadcast --verify --etherscan-api-key $BASESCAN_API_KEY
contract DeployV2 is Script {
    address constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address constant POOL_MANAGER  = 0x498581fF718922c3f8e6A244956aF099B2652b2b;
    address constant WETH          = 0x4200000000000000000000000000000000000006;

    function run() external returns (FlashArbBaseV2 arb) {
        uint256 pk = vm.envUint("PRIVATE_KEY");
        address deployerAddr = vm.addr(pk);
        console.log("Deployer:", deployerAddr);
        console.log("Balance:", deployerAddr.balance);

        vm.startBroadcast(pk);
        arb = new FlashArbBaseV2(BALANCER_VAULT, POOL_MANAGER, WETH);
        vm.stopBroadcast();

        console.log("FlashArbBaseV2 deployed at:", address(arb));
        console.log("Owner (must be your wallet):", arb.owner());
        console.log("");
        console.log("SMENI vo .env:");
        console.log("  ARB_CONTRACT=%s", address(arb));
    }
}
