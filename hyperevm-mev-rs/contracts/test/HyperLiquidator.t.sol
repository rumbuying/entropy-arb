// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "../src/HyperLiquidator.sol";

interface Vm {
    function prank(address msgSender) external;
    function expectRevert(bytes4 revertData) external;
    function expectRevert() external;
    function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
}

interface IMorphoRead {
    function idToMarketParams(bytes32 id) external view returns (MarketParams memory);
    function position(bytes32 id, address user)
        external
        view
        returns (uint256 supplyShares, uint128 borrowShares, uint128 collateral);
}

interface IOracle {
    function price() external view returns (uint256);
}

interface IAaveOracle {
    function getAssetPrice(address asset) external view returns (uint256);
}

/// @notice End-to-end HyperEVM Mainnet Fork integration + security tests for `HyperLiquidator`.
///         Run with: `forge test --fork-url $HYPEREVM_RPC_URL -vv`
contract HyperLiquidatorForkTest {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    // Verified HyperEVM Mainnet (Chain ID 999) contracts
    address private constant MORPHO = 0x68e37dE8d93d3496ae143F2E900490f6280C57cD;
    address private constant HYPERLEND = 0x00A89d7a5A02160f20150EbEA7a2b5E4879A1A8b;
    address private constant HYPERLEND_ORACLE = 0xC9Fb4fbE842d57EAc1dF3e641a281827493A630e;

    address private constant WHYPE = 0x5555555555555555555555555555555555555555;
    address private constant KHYPE = 0xfD739d4e423301CE9385c1fb8850539D657C296D;
    address private constant USDC = 0xb88339CB7199b77E23DB6E890353E22632Ba630f;

    // ProjectX V3 deep pools (verified in config/shadow.toml)
    // WHYPE (0x5555) < USDC (0xb883): WHYPE is token0, USDC is token1 -> WHYPE->USDC is zeroForOne=true
    address private constant POOL_PRJX_WHYPE_USDC_5BP = 0x6c9A33E3b592C0d65B3Ba59355d5Be0d38259285;
    // WHYPE (0x5555) < kHYPE (0xfd73): WHYPE is token0, kHYPE is token1 -> kHYPE->WHYPE is zeroForOne=false
    address private constant POOL_PRJX_WHYPE_KHYPE_1BP = 0xbe352daF66af94ccF2012a154a67DAEF95FAcB91;

    // HyperSwap V3 deep pool (uses hyperswapV3SwapCallback!)
    // WHYPE (0x5555) < kHYPE (0xfd73): kHYPE->WHYPE is zeroForOne=false
    address private constant POOL_HS_WHYPE_KHYPE_1BP = 0x5Cbe810071DE393de35e574Fb2830E16dA794bab;

    // Real mainnet Felix markets & live near-liquidation borrowers discovered by hyperevm-mev-shadow
    bytes32 private constant MKT_WHYPE_USDC =
        0xd7d38220652d19c87099c3b23de9a70a1893620a050c635d1a94bd947c9c59a8;
    address private constant FELIX_WHYPE_BORROWER = 0x7e02d0443Cba2C31a4f78877B6e56D93E1fb3799;

    bytes32 private constant MKT_KHYPE_USDC =
        0x96c47d3797394dd25e33f814216793a89d2e6edcc54d1dac3ab4c2b2d82a73b9;
    address private constant FELIX_KHYPE_BORROWER = 0x6ADbDAAe3f9fA8761B83AEf4aEb0Bf1352A451Be;

    // Real mainnet HyperLend kHYPE/WHYPE borrower (HF ~ 1.034)
    address private constant HYPERLEND_KHYPE_BORROWER = 0x4F2fF741b9b84512c57C9c9010896aC14DE98EA1;

    HyperLiquidator private liq;

    function setUp() public {
        liq = new HyperLiquidator(address(this), MORPHO, HYPERLEND);
    }

    function testSecurityGuards() public {
        address attacker = address(0xBEEF);

        // 1. Non-owner cannot call withdraw
        vm.prank(attacker);
        vm.expectRevert(HyperLiquidator.OnlyOwner.selector);
        liq.withdraw(USDC, attacker, 1);

        // 2. Unauthorized external caller cannot spoof Morpho callback
        vm.prank(attacker);
        vm.expectRevert(HyperLiquidator.UnauthorizedCallback.selector);
        liq.onMorphoLiquidate(100, "");

        // 3. Unauthorized external caller cannot spoof V3 swap callback
        vm.prank(attacker);
        vm.expectRevert(HyperLiquidator.BadPoolCallback.selector);
        liq.uniswapV3SwapCallback(100, 0, abi.encode(USDC));
    }

    function testForkFelixWhypeUsdcAtomicLiquidationZeroCapital() public {
        MarketParams memory mp = IMorphoRead(MORPHO).idToMarketParams(MKT_WHYPE_USDC);
        if (mp.loanToken == address(0)) return; // Guard if market id differs on fork
        (, uint128 borShares, uint128 coll) = IMorphoRead(MORPHO).position(MKT_WHYPE_USDC, FELIX_WHYPE_BORROWER);
        if (borShares == 0 || coll == 0) return;

        // Simulate a 12% HYPE oracle drop so live borrower (HF ~1.085) becomes liquidatable (HF ~0.955 < 1.0)
        uint256 curPx = IOracle(mp.oracle).price();
        uint256 shockedPx = (curPx * 88) / 100;
        vm.mockCall(mp.oracle, abi.encodeWithSelector(IOracle.price.selector), abi.encode(shockedPx));

        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_PRJX_WHYPE_USDC_5BP,
            tokenIn: WHYPE,
            zeroForOne: true // WHYPE (0x5555) -> USDC (0xb883)
        });

        // Start with $0 USDC in liquidator!
        assert(IERC20(USDC).balanceOf(address(liq)) == 0);

        // Liquidate 50% of borrower's debt shares atomically with 0 starting capital
        uint256 repayHalf = uint256(borShares) / 2;
        uint256 profit = liq.liquidateMorpho(mp, FELIX_WHYPE_BORROWER, 0, repayHalf, steps, 10e6);
        assert(profit >= 10e6);
        assert(IERC20(USDC).balanceOf(address(liq)) == profit);

        // Verify minProfit revert guard protects against unprofitable execution
        uint256 repayRest = uint256(borShares) / 4;
        vm.expectRevert();
        liq.liquidateMorpho(mp, FELIX_WHYPE_BORROWER, 0, repayRest, steps, 1_000_000e6);
    }

    function testForkFelixTwoHopKhypeWhypeUsdcZeroCapital() public {
        MarketParams memory mp = IMorphoRead(MORPHO).idToMarketParams(MKT_KHYPE_USDC);
        require(mp.loanToken == USDC && mp.collateralToken == KHYPE, "MKT_MISMATCH");
        (, uint128 borShares, uint128 coll) = IMorphoRead(MORPHO).position(MKT_KHYPE_USDC, FELIX_KHYPE_BORROWER);
        require(borShares > 0 && coll > 0, "NO_POS");

        // Simulate 16% kHYPE drop so HF (~1.135) drops below 1.0 (~0.95)
        uint256 curPx = IOracle(mp.oracle).price();
        vm.mockCall(mp.oracle, abi.encodeWithSelector(IOracle.price.selector), abi.encode((curPx * 84) / 100));

        // 2-hop atomic swap: kHYPE -> WHYPE (PRJX 1bp) -> USDC (PRJX 5bp)
        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](2);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_PRJX_WHYPE_KHYPE_1BP,
            tokenIn: KHYPE,
            zeroForOne: false
        });
        steps[1] = HyperLiquidator.SwapStep({
            pool: POOL_PRJX_WHYPE_USDC_5BP,
            tokenIn: WHYPE,
            zeroForOne: true
        });

        // Liquidate 100 kHYPE (~$7,200 collateral) atomically with $0 starting capital!
        uint256 profitUsdc = liq.liquidateMorpho(mp, FELIX_KHYPE_BORROWER, 100e18, 0, steps, 100e6);
        assert(profitUsdc >= 100e6);
        assert(IERC20(USDC).balanceOf(address(liq)) == profitUsdc);
    }

    function testForkHyperLendKhypeWhypeWithZeroFeeMorphoFlashLoan() public {
        // Real mainnet HyperLend borrower (kHYPE coll / WHYPE debt, HF ~1.034)
        // Simulate a 6% kHYPE oracle drop so HF drops to ~0.97 < 1.0
        uint256 curKhypePx = IAaveOracle(HYPERLEND_ORACLE).getAssetPrice(KHYPE);
        uint256 shockedKhypePx = (curKhypePx * 94) / 100;
        vm.mockCall(
            HYPERLEND_ORACLE,
            abi.encodeWithSelector(IAaveOracle.getAssetPrice.selector, KHYPE),
            abi.encode(shockedKhypePx)
        );

        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_PRJX_WHYPE_KHYPE_1BP,
            tokenIn: KHYPE,
            zeroForOne: false // kHYPE (0xfd73) -> WHYPE (0x5555)
        });

        assert(IERC20(WHYPE).balanceOf(address(liq)) == 0);

        // Liquidate 100 WHYPE of debt (~$7,000) using Morpho Blue 0%-FEE FLASHLOAN!
        uint256 profitWhype = liq.liquidateAave(
            KHYPE,
            WHYPE,
            HYPERLEND_KHYPE_BORROWER,
            100e18,
            true, // 0%-fee Morpho Blue flashloan!
            steps,
            1e18 // Require >= 1 WHYPE (~$70) net profit!
        );
        assert(profitWhype >= 1e18);
        assert(IERC20(WHYPE).balanceOf(address(liq)) == profitWhype);

        // Owner withdraws profit cleanly
        uint256 ownerBefore = IERC20(WHYPE).balanceOf(address(this));
        liq.withdraw(WHYPE, address(this), type(uint256).max);
        assert(IERC20(WHYPE).balanceOf(address(this)) == ownerBefore + profitWhype);
        assert(IERC20(WHYPE).balanceOf(address(liq)) == 0);
    }

    function testForkHyperLendAaveFlashLoanFallback() public {
        uint256 curKhypePx = IAaveOracle(HYPERLEND_ORACLE).getAssetPrice(KHYPE);
        vm.mockCall(
            HYPERLEND_ORACLE,
            abi.encodeWithSelector(IAaveOracle.getAssetPrice.selector, KHYPE),
            abi.encode((curKhypePx * 94) / 100)
        );
        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_PRJX_WHYPE_KHYPE_1BP,
            tokenIn: KHYPE,
            zeroForOne: false
        });
        // Same liquidation using HyperLend's native 4bp Aave V3 flashLoanSimple fallback!
        uint256 profitWhype = liq.liquidateAave(
            KHYPE,
            WHYPE,
            HYPERLEND_KHYPE_BORROWER,
            50e18,
            false,
            steps,
            5e17 // >= 0.5 WHYPE (~$35) net profit
        );
        assert(profitWhype >= 5e17);
    }

    function testForkHyperSwapV3CallbackLiquidation() public {
        // Proves HyperLiquidator handles HyperSwapV3's `hyperswapV3SwapCallback` on live mainnet fork!
        uint256 curKhypePx = IAaveOracle(HYPERLEND_ORACLE).getAssetPrice(KHYPE);
        vm.mockCall(
            HYPERLEND_ORACLE,
            abi.encodeWithSelector(IAaveOracle.getAssetPrice.selector, KHYPE),
            abi.encode((curKhypePx * 94) / 100)
        );
        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_HS_WHYPE_KHYPE_1BP,
            tokenIn: KHYPE,
            zeroForOne: false
        });
        uint256 profitWhype = liq.liquidateAave(
            KHYPE,
            WHYPE,
            HYPERLEND_KHYPE_BORROWER,
            50e18,
            true,
            steps,
            5e17
        );
        assert(profitWhype >= 5e17);
    }
}
