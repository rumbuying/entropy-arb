// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "../src/HyperLiquidator.sol";

interface VmBase {
    function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
}

interface IMorphoReadBase {
    function idToMarketParams(bytes32 id) external view returns (MarketParams memory);
    function position(bytes32 id, address user)
        external
        view
        returns (uint256 supplyShares, uint128 borrowShares, uint128 collateral);
}

interface IOracleBase {
    function price() external view returns (uint256);
}

interface IAaveOracleBase {
    function getAssetPrice(address asset) external view returns (uint256);
}

/// @notice End-to-end Base Mainnet (Chain ID 8453) Fork tests proving `HyperLiquidator.sol`
///         works out-of-the-box with ZERO Solidity changes on Base Morpho Blue, Base Aave V3,
///         Uniswap V3, and Aerodrome Slipstream!
contract HyperLiquidatorBaseForkTest {
    VmBase private constant vm = VmBase(address(uint160(uint256(keccak256("hevm cheat code")))));

    // Verified Base Mainnet (Chain ID 8453) contracts
    address private constant MORPHO_BASE = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address private constant AAVE_BASE = 0xA238Dd80C259a72e81d7e4664a9801593F98d1c5;
    address private constant AAVE_ORACLE_BASE = 0x2Cc0Fc26eD4563A5ce5e8bdcfe1A2878676Ae156;

    address private constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address private constant WETH = 0x4200000000000000000000000000000000000006;
    address private constant CBBTC = 0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf;

    // Uniswap V3 USDC/cbBTC 5bp: USDC (0x8335) < cbBTC (0xcbb7) -> cbBTC->USDC is zeroForOne=false
    address private constant POOL_UNIV3_USDC_CBBTC_5BP = 0xfBB6Eed8e7aa03B138556eeDaF5D271A5E1e43ef;
    // Aerodrome Slipstream WETH/USDC 1.6bp: WETH (0x4200) < USDC (0x8335) -> WETH->USDC is zeroForOne=true
    address private constant POOL_AERO_WETH_USDC = 0xb2cc224c1c9feE385f8ad6a55b4d94E92359DC59;

    bytes32 private constant MKT_CBBTC_USDC =
        0x9103c3b4e834476c9a62ea009ba2c884ee42e94e6e314a26f04d312434191836;
    address private constant BASE_MORPHO_BORROWER = 0x922678b5e150b99E937EAF14a300f0f6fda5d139;
    address private constant BASE_AAVE_BORROWER = 0xa520E849ea197841D4D45F430Efa47B52918900a;

    HyperLiquidator private liq;

    function setUp() public {
        liq = new HyperLiquidator(address(this), MORPHO_BASE, AAVE_BASE);
    }

    function testForkBaseMorphoCbBtcUsdcZeroCapital() public {
        MarketParams memory mp = IMorphoReadBase(MORPHO_BASE).idToMarketParams(MKT_CBBTC_USDC);
        require(mp.loanToken == USDC && mp.collateralToken == CBBTC, "BASE_MKT_MISMATCH");
        (, uint128 borShares, uint128 coll) =
            IMorphoReadBase(MORPHO_BASE).position(MKT_CBBTC_USDC, BASE_MORPHO_BORROWER);
        require(borShares > 0 && coll > 0, "NO_POS");

        // Simulate sharp cbBTC oracle shock so live borrower becomes liquidatable (HF < 1.0)
        uint256 curPx = IOracleBase(mp.oracle).price();
        vm.mockCall(
            mp.oracle,
            abi.encodeWithSelector(IOracleBase.price.selector),
            abi.encode((curPx * 40) / 100)
        );

        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_UNIV3_USDC_CBBTC_5BP,
            tokenIn: CBBTC,
            zeroForOne: false // cbBTC (token1) -> USDC (token0)
        });

        assert(IERC20(USDC).balanceOf(address(liq)) == 0);
        uint256 profitUsdc = liq.liquidateMorpho(mp, BASE_MORPHO_BORROWER, 0, uint256(borShares) / 2, steps, 10e6);
        assert(profitUsdc >= 10e6);
        assert(IERC20(USDC).balanceOf(address(liq)) == profitUsdc);
    }

    function testForkBaseAaveWethUsdcViaAerodromeAndZeroFeeMorphoFlashLoan() public {
        // Real Base Aave V3 borrower (5.45 aWETH / $14.7k USDC debt, HF ~1.34)
        // Simulate a market-wide crash (WETH -25%, cbBTC/cbETH/weETH -50%) -> HF drops below 1.0
        uint256 curEthPx = IAaveOracleBase(AAVE_ORACLE_BASE).getAssetPrice(WETH);
        vm.mockCall(
            AAVE_ORACLE_BASE,
            abi.encodeWithSelector(IAaveOracleBase.getAssetPrice.selector, WETH),
            abi.encode((curEthPx * 75) / 100)
        );
        address[3] memory otherColls = [
            CBBTC,
            0x2Ae3F1Ec7F1F5012CFEab0185bfc7aa3cf0DEc22, // cbETH
            0x04C0599Ae5A44757c0af6F9eC3b93da8976c150A  // weETH
        ];
        for (uint256 i = 0; i < 3; i++) {
            uint256 p = IAaveOracleBase(AAVE_ORACLE_BASE).getAssetPrice(otherColls[i]);
            vm.mockCall(
                AAVE_ORACLE_BASE,
                abi.encodeWithSelector(IAaveOracleBase.getAssetPrice.selector, otherColls[i]),
                abi.encode((p * 50) / 100)
            );
        }

        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_AERO_WETH_USDC,
            tokenIn: WETH,
            zeroForOne: true // WETH (token0) -> USDC (token1) on Aerodrome Slipstream!
        });

        assert(IERC20(USDC).balanceOf(address(liq)) == 0);
        // Liquidate $2,000 USDC using 0%-fee Base Morpho Blue flashLoan + Aerodrome Slipstream swap!
        uint256 profitUsdc = liq.liquidateAave(
            WETH,
            USDC,
            BASE_AAVE_BORROWER,
            2_000e6,
            true, // 0%-fee Base Morpho Blue flashLoan!
            steps,
            50e6 // >= $50 net profit!
        );
        assert(profitUsdc >= 50e6);
        assert(IERC20(USDC).balanceOf(address(liq)) == profitUsdc);
    }
}
