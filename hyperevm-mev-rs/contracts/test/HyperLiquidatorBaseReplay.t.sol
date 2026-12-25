// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "../src/HyperLiquidator.sol";

interface VmReplay {
    function createSelectFork(string calldata urlOrAlias, bytes32 txHash) external returns (uint256);
    function envOr(string calldata name, string calldata defaultValue) external returns (string memory);
    function expectRevert() external;
}

interface IMorphoReadReplay {
    function idToMarketParams(bytes32 id) external view returns (MarketParams memory);
    function position(bytes32 id, address user)
        external
        view
        returns (uint256 supplyShares, uint128 borrowShares, uint128 collateral);
}

/// @notice Authentic historical Base Mainnet (Chain ID 8453) exact pre-tx fork replay tests
///         with ZERO oracle mocking (`vm.mockCall` is NEVER used!).
///         Uses `vm.createSelectFork(rpcUrl, txHash)` to execute all prior transactions in the
///         target block (including the real Chainlink OCR price update) and pause immediately
///         before the historical liquidation tx, verifying real Morpho Blue liquidation, real
///         DEX swap (Aerodrome Slipstream / Uniswap V3), real gas used, net profit, and atomic
///         revert protection on sub-threshold dust liquidations.
contract HyperLiquidatorBaseReplayTest {
    VmReplay private constant vm = VmReplay(address(uint160(uint256(keccak256("hevm cheat code")))));

    address private constant MORPHO_BASE = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address private constant AAVE_BASE = 0xA238Dd80C259a72e81d7e4664a9801593F98d1c5;
    address private constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address private constant WETH = 0x4200000000000000000000000000000000000006;
    address private constant CBBTC = 0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf;
    address private constant POOL_AERO_WETH_USDC = 0xb2cc224c1c9feE385f8ad6a55b4d94E92359DC59;
    address private constant POOL_UNIV3_USDC_CBBTC_5BP = 0xfBB6Eed8e7aa03B138556eeDaF5D271A5E1e43ef;

    // 1. Auditor-cited Dec 25 max allowlisted Base liquidation:
    //    tx 0x4047d4cfee969f87c8ebf77018a074b7a431a49d6dba3e84196cf5d451afbc83 (block 75002827, txIdx 2)
    //    WETH/USDC 86% LLTV, debt ~$21.50 USDC, gross bonus ~$0.94 (< $2.00 prod minProfit floor)
    bytes32 private constant TX_WETH_4047 =
        0x4047d4cfee969f87c8ebf77018a074b7a431a49d6dba3e84196cf5d451afbc83;
    bytes32 private constant MKT_WETH_USDC_86 =
        0x8793cf302b8ffd655ab97bd1c695dbd967807e8367a65cb2f4edaf1380ba1bda;
    address private constant BORROWER_TX_4047 = 0x73Fa303E4760196995bedaEB577F78e2C50755a1;

    // 2. Real historical Base cbBTC/USDC 86% LLTV liquidation:
    //    tx 0xb8de5d8847fcfe66491458087d48823ddeeefc862ba11a2c6846347462de983b (block 74331262)
    //    cbBTC/USDC 86% LLTV, debt ~$6.02 USDC -> tests Uniswap V3 cbBTC->USDC real swap path
    bytes32 private constant TX_CBBTC_B8DE =
        0xb8de5d8847fcfe66491458087d48823ddeeefc862ba11a2c6846347462de983b;
    bytes32 private constant MKT_CBBTC_USDC_86 =
        0x9103c3b4e834476c9a62ea009ba2c884ee42e94e6e314a26f04d312434191836;
    address private constant BORROWER_TX_B8DE = 0x68DA2A0B4CFd79c1708aa4B2bE6fd01795752646;

    event ReplayMetrics(string label, uint256 blockNum, uint256 gasUsed, uint256 profitUsdcRaw);

    function _rpcUrl() internal returns (string memory) {
        return vm.envOr("BASE_FORK_RPC_URL", "https://base-rpc.publicnode.com");
    }

    function _wethToUsdcAeroStep() internal pure returns (HyperLiquidator.SwapStep[] memory steps) {
        steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_AERO_WETH_USDC,
            tokenIn: WETH,
            zeroForOne: true // WETH (0x4200) < USDC (0x8335)
        });
    }

    function _cbBtcToUsdcUniV3Step() internal pure returns (HyperLiquidator.SwapStep[] memory steps) {
        steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_UNIV3_USDC_CBBTC_5BP,
            tokenIn: CBBTC,
            zeroForOne: false // USDC (0x8335) < cbBTC (0xcbb7)
        });
    }

    /// @notice Replays real tx 0x4047d4cf... (block 75002827, immediately after Chainlink update
    ///         at txIdx 1) with ZERO oracle mocks. Measures exact gas & real swap net profit.
    function testReplayRealTx0x4047PreTxNoMock() public {
        vm.createSelectFork(_rpcUrl(), TX_WETH_4047);
        HyperLiquidator liq = new HyperLiquidator(address(this), MORPHO_BASE, AAVE_BASE);

        MarketParams memory mp = IMorphoReadReplay(MORPHO_BASE).idToMarketParams(MKT_WETH_USDC_86);
        (, uint128 borShares, uint128 coll) =
            IMorphoReadReplay(MORPHO_BASE).position(MKT_WETH_USDC_86, BORROWER_TX_4047);
        require(borShares > 0 && coll > 0, "PRETX_POS_MISSING");

        uint256 g0 = gasleft();
        uint256 profitUsdc = liq.liquidateMorpho(
            mp,
            BORROWER_TX_4047,
            0,
            uint256(borShares),
            _wethToUsdcAeroStep(),
            500_000 // $0.50 floor to measure exact realized net profit on $21.50 debt
        );
        uint256 gasUsed = g0 - gasleft();
        emit ReplayMetrics("tx_0x4047_WETH_USDC_86_real_no_mock", block.number, gasUsed, profitUsdc);

        // Verified against audit: ~$0.94 gross bonus minus Aerodrome swap -> ~$0.75-$1.20 USDC
        assert(profitUsdc >= 700_000 && profitUsdc < 2_000_000);
        assert(IERC20(USDC).balanceOf(address(liq)) == profitUsdc);
        assert(gasUsed < 700_000); // Strictly within production config gas_limit_morpho = 700,000
    }

    /// @notice Verifies that our production $2.00 minProfit guardrail REVERTS atomically on the
    ///         real $21.50 dust liquidation (0x4047d4cf...) so zero gas is wasted in production!
    function testReplayRealTx0x4047ProdMinProfitGuardrailReverts() public {
        vm.createSelectFork(_rpcUrl(), TX_WETH_4047);
        HyperLiquidator liq = new HyperLiquidator(address(this), MORPHO_BASE, AAVE_BASE);

        MarketParams memory mp = IMorphoReadReplay(MORPHO_BASE).idToMarketParams(MKT_WETH_USDC_86);
        (, uint128 borShares,) =
            IMorphoReadReplay(MORPHO_BASE).position(MKT_WETH_USDC_86, BORROWER_TX_4047);

        vm.expectRevert();
        liq.liquidateMorpho(
            mp,
            BORROWER_TX_4047,
            0,
            uint256(borShares),
            _wethToUsdcAeroStep(),
            2_000_000 // Production $2.00 floor MUST reject ~$0.90 dust profit!
        );
    }

    /// @notice Replays real cbBTC/USDC liquidation tx 0xb8de5d88... (block 74331262) with ZERO
    ///         oracle mocks, verifying real Uniswap V3 cbBTC->USDC swap + gas + net profit!
    function testReplayRealCbBtcTx0xb8dePreTxNoMock() public {
        vm.createSelectFork(_rpcUrl(), TX_CBBTC_B8DE);
        HyperLiquidator liq = new HyperLiquidator(address(this), MORPHO_BASE, AAVE_BASE);

        MarketParams memory mp = IMorphoReadReplay(MORPHO_BASE).idToMarketParams(MKT_CBBTC_USDC_86);
        (, uint128 borShares, uint128 coll) =
            IMorphoReadReplay(MORPHO_BASE).position(MKT_CBBTC_USDC_86, BORROWER_TX_B8DE);
        require(borShares > 0 && coll > 0, "PRETX_POS_MISSING");

        uint256 g0 = gasleft();
        uint256 profitUsdc = liq.liquidateMorpho(
            mp,
            BORROWER_TX_B8DE,
            0,
            uint256(borShares),
            _cbBtcToUsdcUniV3Step(),
            100_000 // $0.10 floor to verify real swap profit on $6.02 debt (~$0.25 USDC)
        );
        uint256 gasUsed = g0 - gasleft();
        emit ReplayMetrics("tx_0xb8de_cbBTC_USDC_86_real_no_mock", block.number, gasUsed, profitUsdc);

        assert(profitUsdc >= 150_000 && profitUsdc < 1_000_000);
        assert(IERC20(USDC).balanceOf(address(liq)) == profitUsdc);
        assert(gasUsed < 700_000); // Strictly within production config gas_limit_morpho = 700,000
    }
}
