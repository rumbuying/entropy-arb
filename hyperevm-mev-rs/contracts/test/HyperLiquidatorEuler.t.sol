// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "../src/HyperLiquidator.sol";

interface VmEuler {
    function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
    function prank(address msgSender) external;
    function expectRevert(bytes4 revertData) external;
    function expectRevert() external;
    function createSelectFork(string calldata urlOrAlias, uint256 blockNumber) external returns (uint256);
    function envString(string calldata name) external view returns (string memory);
}

interface IEVaultRead {
    function oracle() external view returns (address);
    function unitOfAccount() external view returns (address);
    function asset() external view returns (address);
    function debtOf(address account) external view returns (uint256);
    function checkLiquidation(address liquidator, address violator, address collateral)
        external
        view
        returns (uint256 maxRepay, uint256 maxYield);
}

interface IEulerRouter {
    function getQuote(uint256 inAmount, address base, address quote) external view returns (uint256 outAmount);
    function getQuotes(uint256 inAmount, address base, address quote)
        external
        view
        returns (uint256 bidOutAmount, uint256 askOutAmount);
}

/// @notice End-to-end HyperEVM Mainnet Fork test proving `HyperLiquidator.liquidateEuler`
///         atomically liquidates a live HypurrFi Euler V2 borrower (`eWHYPE-2` debt / `ekHYPE-3`
///         collateral) with $0 capital via 0%-fee Felix Morpho flashLoan + PRJX V3 swap.
contract HyperLiquidatorEulerForkTest {
    VmEuler private constant vm = VmEuler(address(uint160(uint256(keccak256("hevm cheat code")))));

    address private constant FELIX_MORPHO = 0x68e37dE8d93d3496ae143F2E900490f6280C57cD;
    address private constant HYPERLEND = 0x00A89d7a5A02160f20150EbEA7a2b5E4879A1A8b;
    address private constant HYPURRFI_EVC = 0xceAA7cdCD7dDBee8601127a9Abb17A974d613db4;

    address private constant VAULT_EWHYPE = 0xF73c654d468f5485bF15F3470B78851a49257704;
    address private constant VAULT_EKHYPE = 0x443100d1149D6d925Edb044248BBE32c5C7Ae955;

    address private constant WHYPE = 0x5555555555555555555555555555555555555555;
    address private constant KHYPE = 0xfD739d4e423301CE9385c1fb8850539D657C296D;

    // PRJX WHYPE/kHYPE 1bp pool: WHYPE (0x5555) < kHYPE (0xfd73) -> kHYPE->WHYPE is zeroForOne=false
    address private constant POOL_PRJX_WHYPE_KHYPE_1BP = 0xbe352daF66af94ccF2012a154a67DAEF95FAcB91;

    // Live HypurrFi-eWHYPE-2 borrower (12.45 WHYPE debt, 13.23 kHYPE collateral, HF ~1.008)
    address private constant HYPURRFI_BORROWER = 0x8cE9B0e3c1Ff9958676D6DB61a08fF01803F25F3;

    HyperLiquidator private liq;

    function setUp() public {
        liq = new HyperLiquidator(address(this), FELIX_MORPHO, HYPERLEND);
    }

    function testForkHypurrFiEulerV2ZeroCapitalLiquidation() public {
        uint256 debtBefore = IEVaultRead(VAULT_EWHYPE).debtOf(HYPURRFI_BORROWER);
        require(debtBefore > 0, "BORROWER_REPAID");

        address oracle = IEVaultRead(VAULT_EWHYPE).oracle();
        address uoa = IEVaultRead(VAULT_EWHYPE).unitOfAccount();

        // Simulate a 6% kHYPE oracle drop so borrower (HF ~1.008) crosses below HF=1.0
        uint256 collShares = IEVault(VAULT_EKHYPE).balanceOf(HYPURRFI_BORROWER);
        uint256 curQuote = IEulerRouter(oracle).getQuote(collShares, VAULT_EKHYPE, uoa);
        vm.mockCall(
            oracle,
            abi.encodeWithSelector(IEulerRouter.getQuote.selector, collShares, VAULT_EKHYPE, uoa),
            abi.encode((curQuote * 94) / 100)
        );
        (uint256 bidOut, uint256 askOut) = IEulerRouter(oracle).getQuotes(collShares, VAULT_EKHYPE, uoa);
        vm.mockCall(
            oracle,
            abi.encodeWithSelector(IEulerRouter.getQuotes.selector, collShares, VAULT_EKHYPE, uoa),
            abi.encode((bidOut * 94) / 100, (askOut * 94) / 100)
        );

        // Also mock checkLiquidation quote path if EVK calls getQuotes(underlying, kHYPE, uoa)
        uint256 collBal = IEVault(VAULT_EKHYPE).balanceOf(HYPURRFI_BORROWER);
        (uint256 maxRepay, uint256 maxYield) =
            IEVaultRead(VAULT_EWHYPE).checkLiquidation(address(liq), HYPURRFI_BORROWER, VAULT_EKHYPE);
        require(collBal > 0 && maxRepay > 0 && maxYield > 0, "NOT_LIQUIDATABLE");

        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_PRJX_WHYPE_KHYPE_1BP,
            tokenIn: KHYPE,
            zeroForOne: false // kHYPE (token1) -> WHYPE (token0)
        });

        assert(IERC20(WHYPE).balanceOf(address(liq)) == 0);
        uint256 gasBefore = gasleft();
        uint256 profitWhype = liq.liquidateEuler(
            HYPURRFI_EVC,
            VAULT_EWHYPE,
            VAULT_EKHYPE,
            HYPURRFI_BORROWER,
            maxRepay,
            1, // non-zero minYieldBalance fails fast if already liquidated
            false,
            steps,
            1e15 // >= 0.001 WHYPE profit
        );
        uint256 gasSpent = gasBefore - gasleft();
        // Pre-refund gas must stay well under 780k (post-refund tx gasUsed < 680k, vs >1.04M old flashLoan path)
        require(gasSpent < 780_000, "GAS_TOO_HIGH");
        assert(profitWhype >= 1e15);
        assert(IERC20(WHYPE).balanceOf(address(liq)) == profitWhype);
        // Zero leftover debt or collateral shares on liquidator contract
        assert(IEVaultRead(VAULT_EWHYPE).debtOf(address(liq)) == 0);
        assert(IEVault(VAULT_EKHYPE).balanceOf(address(liq)) == 0);
    }

    function testEulerEvcCallbackSecurityGuard() public {
        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](0);
        HyperLiquidator.EulerCtx memory fakeCtx = HyperLiquidator.EulerCtx({
            evc: HYPURRFI_EVC,
            liabilityVault: VAULT_EWHYPE,
            collateralVault: VAULT_EKHYPE,
            violator: HYPURRFI_BORROWER,
            repayAssets: 1e18,
            minYieldBalance: 1,
            minProfit: 1,
            steps: steps
        });
        vm.prank(address(0xBEEF));
        vm.expectRevert(HyperLiquidator.UnauthorizedCallback.selector);
        liq.onEvcLiquidate(fakeCtx);
    }

    function testForkReplayBlock55242303ExactIncidentAndGas() public {
        string memory url = vm.envString("HYPEREVM_RPC_URL");
        vm.createSelectFork(url, 55242303);
        HyperLiquidator fresh = new HyperLiquidator(address(this), FELIX_MORPHO, HYPERLEND);

        (uint256 maxRepay, uint256 maxYield) =
            IEVaultRead(VAULT_EWHYPE).checkLiquidation(address(fresh), HYPURRFI_BORROWER, VAULT_EKHYPE);
        require(maxRepay > 12e18 && maxYield > 12e18, "NOT_LIQUIDATABLE_AT_55242303");

        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_PRJX_WHYPE_KHYPE_1BP,
            tokenIn: KHYPE,
            zeroForOne: false
        });

        uint256 g0 = gasleft();
        uint256 profit = fresh.liquidateEuler(
            HYPURRFI_EVC,
            VAULT_EWHYPE,
            VAULT_EKHYPE,
            HYPURRFI_BORROWER,
            maxRepay,
            1,
            false,
            steps,
            30_000_000_000_000_000 // >= 0.03 WHYPE
        );
        uint256 gasUsed = g0 - gasleft();
        // Verify exact realized profit (~0.04925 WHYPE) and native EVC pre-refund gas (< 820k -> ~680k post-refund!)
        require(profit >= 49_000_000_000_000_000, "PROFIT_TOO_LOW");
        require(gasUsed < 820_000, "EVC_GAS_EXCEEDED");
        require(IERC20(WHYPE).balanceOf(address(fresh)) == profit, "BAL_MISMATCH");
        require(IEVaultRead(VAULT_EWHYPE).debtOf(address(fresh)) == 0, "LEFTOVER_DEBT");
        require(IEVault(VAULT_EKHYPE).balanceOf(address(fresh)) == 0, "LEFTOVER_SHARES");
    }

    function testForkReplayBlock55242304RacedRevertsFastAndCheap() public {
        string memory url = vm.envString("HYPEREVM_RPC_URL");
        vm.createSelectFork(url, 55242304);
        HyperLiquidator fresh = new HyperLiquidator(address(this), FELIX_MORPHO, HYPERLEND);

        HyperLiquidator.SwapStep[] memory steps = new HyperLiquidator.SwapStep[](1);
        steps[0] = HyperLiquidator.SwapStep({
            pool: POOL_PRJX_WHYPE_KHYPE_1BP,
            tokenIn: KHYPE,
            zeroForOne: false
        });

        // Borrower already liquidated in block 55242304: must revert fast (<200k gas) instead of 412k gas!
        uint256 g0 = gasleft();
        try fresh.liquidateEuler(
            HYPURRFI_EVC,
            VAULT_EWHYPE,
            VAULT_EKHYPE,
            HYPURRFI_BORROWER,
            12e18,
            1,
            false,
            steps,
            1e15
        ) {
            revert("EXPECTED_REVERT");
        } catch {
            uint256 gasUsed = g0 - gasleft();
            require(gasUsed < 220_000, "RACED_REVERT_TOO_EXPENSIVE");
        }
    }
}
