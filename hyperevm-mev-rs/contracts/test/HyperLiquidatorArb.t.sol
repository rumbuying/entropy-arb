// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "../src/HyperLiquidator.sol";

interface VmArb {
    function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
}

interface IAaveOracleArb {
    function getAssetPrice(address asset) external view returns (uint256);
}

/// @notice End-to-end Arbitrum One (Chain ID 42161) Fork test proving `HyperLiquidator.sol`
///         executes zero-capital Aave V3 liquidations funded by 0%-fee Arbitrum Morpho Blue
///         flashLoans + direct Uniswap V3 swaps.
contract HyperLiquidatorArbForkTest {
    VmArb private constant vm = VmArb(address(uint160(uint256(keccak256("hevm cheat code")))));

    // Verified Arbitrum One (Chain ID 42161) contracts
    address private constant MORPHO_ARB = 0x6c247b1F6182318877311737BaC0844bAa518F5e;
    address private constant AAVE_ARB = 0x794a61358D6845594F94dc1DB02A252b5b4814aD;
    address private constant AAVE_ORACLE_ARB = 0xb56c2F0B653B2e0b10C9b928C8580Ac5Df02C7C7;

    address private constant WETH = 0x82aF49447D8a07e3bd95BD0d56f35241523fBab1;
    address private constant USDC = 0xaf88d065e77c8cC2239327C5EDb3A432268e5831;
    address private constant WBTC = 0x2f2a2543B76A4166549F7aaB2e75Bef0aefC5B0f;
    address private constant WSTETH = 0x5979D7b546E38E414F7E9822514be443A4800529;

    // Uniswap V3 WETH/USDC 5bp: WETH (0x82af) < USDC (0xaf88) -> WETH->USDC is zeroForOne=true
    address private constant POOL_UNIV3_WETH_USDC_5BP = 0xC6962004f452bE9203591991D15f6b388e09E8D0;

    // Live Arbitrum Aave V3 borrower (9.2 aWETH collateral, $17.9k USDC debt, HF ~1.09)
    address private constant ARB_AAVE_BORROWER = 0xB9973f2a0DEe11f603994c9CCbfd3027bCA175EB;

    HyperLiquidator private liq;

    function setUp() public {
        liq = new HyperLiquidator(address(this), MORPHO_ARB, AAVE_ARB);
    }

    function testForkArbAaveWethUsdcViaZeroFeeMorphoFlashLoan() public {
        // Simulate sharp ETH/BTC/wstETH drawdown (-25%) so live borrower crosses below HF=1.0
        address[3] memory colls = [WETH, WBTC, WSTETH];
        for (uint256 i = 0; i < 3; i++) {
            uint256 p = IAaveOracleArb(AAVE_ORACLE_ARB).getAssetPrice(colls[i]);
            vm.mockCall(
                AAVE_ORACLE_ARB,
                abi.encodeWithSelector(IAaveOracleArb.getAssetPrice.selector, colls[i]),
                abi.encode((p * 75) / 100)
            );
        }

        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_UNIV3_WETH_USDC_5BP,
            tokenIn: WETH,
            zeroForOne: true // WETH (token0) -> USDC (token1)
        });

        assert(IERC20(USDC).balanceOf(address(liq)) == 0);
        uint256 profitUsdc = liq.liquidateAave(
            WETH,
            USDC,
            ARB_AAVE_BORROWER,
            2_500e6,
            true, // 0%-fee Arbitrum Morpho Blue flashLoan!
            steps,
            50e6 // >= $50 net profit!
        );
        assert(profitUsdc >= 50e6);
        assert(IERC20(USDC).balanceOf(address(liq)) == profitUsdc);
    }
}
