// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

interface IERC20 {
    function balanceOf(address account) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
    function approve(address spender, uint256 amount) external returns (bool);
    function transfer(address to, uint256 amount) external returns (bool);
}

struct MarketParams {
    address loanToken;
    address collateralToken;
    address oracle;
    address irm;
    uint256 lltv;
}

interface IMorpho {
    function liquidate(
        MarketParams memory marketParams,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes memory data
    ) external returns (uint256, uint256);

    function flashLoan(address token, uint256 assets, bytes calldata data) external;
}

interface IAavePool {
    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        bool receiveAToken
    ) external;

    function flashLoanSimple(
        address receiverAddress,
        address asset,
        uint256 amount,
        bytes calldata params,
        uint16 referralCode
    ) external;
}

interface IUniswapV3Pool {
    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160 sqrtPriceLimitX96,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1);
}

interface IEVC {
    function enableController(address account, address vault) external;
    function call(address targetContract, address onBehalfOfAccount, uint256 value, bytes calldata data)
        external
        payable
        returns (bytes memory result);
}

interface IEVault {
    function asset() external view returns (address);
    function liquidate(address violator, address collateral, uint256 repayAssets, uint256 minYieldBalance) external;
    function repay(uint256 amount, address receiver) external returns (uint256);
    function redeem(uint256 shares, address receiver, address owner) external returns (uint256);
    function disableController() external;
    function balanceOf(address account) external view returns (uint256);
    function debtOf(address account) external view returns (uint256);
}

/// @title HyperLiquidator
/// @notice Minimal, atomic, zero-capital flash-liquidation executor for HyperEVM Mainnet:
///         - Felix (Morpho Blue `0x68e37de8...`): native 0%-fee `onMorphoLiquidate` callback.
///         - HyperLend (Aave V3 `0x00A89d7a...`): funded via 0%-fee Morpho `flashLoan` (with
///           Aave `flashLoanSimple` fallback when Morpho lacks liquidity for an asset).
///         - HypurrFi (Euler V2 EVK): native 0%-fee EVC deferred-liquidity callback (no external
///           flashLoan, no collateral enable/disable overhead).
///         - Direct multi-hop Uniswap V3 / ProjectX / HyperSwap / Algebra pool swaps (-50k gas,
///           zero external router dependency, off-chain route flexibility).
///         - Hard atomic profitability assertion (`profit >= minProfit`) reverts the entire tx
///           if slippage or race conditions eliminate net profit.
contract HyperLiquidator {
    address public immutable owner;
    address public immutable morpho;
    address public immutable hyperlend;

    uint8 private constant CB_NONE = 0;
    uint8 private constant CB_MORPHO_LIQ = 1;
    uint8 private constant CB_MORPHO_FL = 2;
    uint8 private constant CB_AAVE_FL = 3;
    uint8 private constant CB_EULER_EVC = 4;

    // Standard Uniswap V3 sqrtPriceX96 bounds (+1 / -1)
    uint160 private constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 private constant MAX_SQRT_RATIO_MINUS_ONE =
        1461446703485210103287273052203988822378723970341;

    // EIP-1153 transient storage slots (100 gas per read/write vs 22,100 gas cold SSTORE)
    uint256 private constant TSLOT_CALLBACK = 1;
    uint256 private constant TSLOT_V3_POOL = 2;
    uint256 private constant TSLOT_EVC = 3;
    uint256 private constant TSLOT_PROFIT = 4;

    function _tstore(uint256 slot, uint256 val) private {
        assembly {
            tstore(slot, val)
        }
    }

    function _tload(uint256 slot) private view returns (uint256 val) {
        assembly {
            val := tload(slot)
        }
    }

    struct SwapStep {
        address pool;
        address tokenIn;
        bool zeroForOne;
    }

    struct CallbackCtx {
        address borrower;
        address collateralToken;
        address debtToken;
        uint256 collBefore;
        uint256 balBefore;
        uint256 minProfit;
        SwapStep[] steps;
    }

    struct EulerCtx {
        address evc;
        address liabilityVault;
        address collateralVault;
        address violator;
        uint256 repayAssets;
        uint256 minYieldBalance;
        uint256 minProfit;
        SwapStep[] steps;
    }

    event LiquidationExecuted(
        uint8 indexed protocolKind,
        address indexed borrower,
        address collateralToken,
        address debtToken,
        uint256 seizedCollateral,
        uint256 repaidDebt,
        uint256 profit
    );

    error OnlyOwner();
    error UnauthorizedCallback();
    error BadPoolCallback();
    error InsufficientProfit(uint256 actual, uint256 required);
    error ZeroAmount();
    error TokenCallFailed();

    modifier onlyOwner() {
        if (msg.sender != owner) revert OnlyOwner();
        _;
    }

    constructor(address _owner, address _morpho, address _hyperlend) {
        require(_owner != address(0) && _hyperlend != address(0), "ZERO_ADDR");
        owner = _owner;
        morpho = _morpho;
        hyperlend = _hyperlend;
    }

    receive() external payable {}

    /// @notice Atomically liquidates a Felix (Morpho Blue) borrower via 0%-fee `onMorphoLiquidate`.
    ///         Pass either `seizedAssets > 0` OR `repaidShares > 0` (the other must be 0).
    /// @return profit Exact net profit in `mp.loanToken` retained in this contract.
    function liquidateMorpho(
        MarketParams calldata mp,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        SwapStep[] calldata steps,
        uint256 minProfit
    ) external onlyOwner returns (uint256 profit) {
        if (morpho == address(0)) revert UnauthorizedCallback();
        if (seizedAssets == 0 && repaidShares == 0) revert ZeroAmount();
        uint256 balBefore = IERC20(mp.loanToken).balanceOf(address(this));
        uint256 collBefore = IERC20(mp.collateralToken).balanceOf(address(this));

        _tstore(TSLOT_PROFIT, 0);
        _tstore(TSLOT_CALLBACK, CB_MORPHO_LIQ);
        bytes memory data = abi.encode(
            CallbackCtx({
                borrower: borrower,
                collateralToken: mp.collateralToken,
                debtToken: mp.loanToken,
                collBefore: collBefore,
                balBefore: balBefore,
                minProfit: minProfit,
                steps: steps
            })
        );
        IMorpho(morpho).liquidate(mp, borrower, seizedAssets, repaidShares, data);
        _tstore(TSLOT_CALLBACK, CB_NONE);
        profit = _tload(TSLOT_PROFIT);
    }

    /// @notice Atomically liquidates a HyperLend (Aave V3) borrower funded by either 0%-fee
    ///         Morpho Blue flashLoan (`useMorphoFlashLoan = true`) or HyperLend `flashLoanSimple`.
    /// @return profit Exact net profit in `debtAsset` retained in this contract.
    function liquidateAave(
        address collateralAsset,
        address debtAsset,
        address borrower,
        uint256 debtToCover,
        bool useMorphoFlashLoan,
        SwapStep[] calldata steps,
        uint256 minProfit
    ) external onlyOwner returns (uint256 profit) {
        if (debtToCover == 0) revert ZeroAmount();
        uint256 balBefore = IERC20(debtAsset).balanceOf(address(this));
        bytes memory payload = abi.encode(
            CallbackCtx({
                borrower: borrower,
                collateralToken: collateralAsset,
                debtToken: debtAsset,
                collBefore: 0,
                balBefore: balBefore,
                minProfit: minProfit,
                steps: steps
            })
        );

        _tstore(TSLOT_PROFIT, 0);
        if (useMorphoFlashLoan) {
            if (morpho == address(0)) revert UnauthorizedCallback();
            _tstore(TSLOT_CALLBACK, CB_MORPHO_FL);
            IMorpho(morpho).flashLoan(debtAsset, debtToCover, payload);
        } else {
            _tstore(TSLOT_CALLBACK, CB_AAVE_FL);
            IAavePool(hyperlend).flashLoanSimple(address(this), debtAsset, debtToCover, payload, 0);
        }
        _tstore(TSLOT_CALLBACK, CB_NONE);
        profit = _tload(TSLOT_PROFIT);
    }

    /// @notice Atomically liquidates an Euler V2 (EVK, e.g. HypurrFi) violator using EVC's native
    ///         deferred liquidity checks (0%-fee, zero external flashLoan, ~350k lower gas).
    ///         The `useMorphoFlashLoan` parameter is retained for ABI compatibility and ignored.
    /// @return profit Exact net profit in `IEVault(liabilityVault).asset()` retained in this contract.
    function liquidateEuler(
        address evc,
        address liabilityVault,
        address collateralVault,
        address violator,
        uint256 repayAssets,
        uint256 minYieldBalance,
        bool, // retained for ABI compatibility; EVC native deferred check needs no flashLoan
        SwapStep[] calldata steps,
        uint256 minProfit
    ) external onlyOwner returns (uint256 profit) {
        if (evc == address(0)) revert UnauthorizedCallback();
        if (repayAssets == 0) revert ZeroAmount();
        bytes memory cbData = abi.encodeWithSelector(
            this.onEvcLiquidate.selector,
            EulerCtx({
                evc: evc,
                liabilityVault: liabilityVault,
                collateralVault: collateralVault,
                violator: violator,
                repayAssets: repayAssets,
                minYieldBalance: minYieldBalance,
                minProfit: minProfit,
                steps: steps
            })
        );

        _tstore(TSLOT_PROFIT, 0);
        _tstore(TSLOT_EVC, uint256(uint160(evc)));
        _tstore(TSLOT_CALLBACK, CB_EULER_EVC);
        IEVC(evc).call(address(this), address(this), 0, cbData);
        _tstore(TSLOT_CALLBACK, CB_NONE);
        _tstore(TSLOT_EVC, 0);
        profit = _tload(TSLOT_PROFIT);
    }

    /// @notice EVC deferred-liquidity callback for Euler V2 liquidations (no external flashLoan).
    function onEvcLiquidate(EulerCtx calldata ctx) external {
        if (msg.sender != address(uint160(_tload(TSLOT_EVC))) || _tload(TSLOT_CALLBACK) != CB_EULER_EVC) {
            revert UnauthorizedCallback();
        }

        address debtToken = IEVault(ctx.liabilityVault).asset();
        uint256 balBefore = IERC20(debtToken).balanceOf(address(this));

        // 1. Enable liability vault as controller (no collateral vault enablement needed because
        //    we redeem, swap, repay full debt, and disableController before EVC checks run).
        IEVC(ctx.evc).enableController(address(this), ctx.liabilityVault);

        // 2. Execute liquidation directly through EVC to skip the vault's EVC self-bounce.
        IEVC(ctx.evc).call(
            ctx.liabilityVault,
            address(this),
            0,
            abi.encodeWithSelector(
                IEVault.liquidate.selector,
                ctx.violator,
                ctx.collateralVault,
                ctx.repayAssets,
                ctx.minYieldBalance
            )
        );

        // 3. Redeem seized collateral vault shares into underlying collateral tokens.
        uint256 seizedShares = IEVault(ctx.collateralVault).balanceOf(address(this));
        if (seizedShares == 0) revert ZeroAmount();
        bytes memory redeemRet = IEVC(ctx.evc).call(
            ctx.collateralVault,
            address(this),
            0,
            abi.encodeWithSelector(IEVault.redeem.selector, seizedShares, address(this), address(this))
        );
        uint256 seized = abi.decode(redeemRet, (uint256));
        if (seized == 0) revert ZeroAmount();

        // 4. Swap underlying collateral -> debtToken (skipped for same-asset collateral/debt).
        if (ctx.steps.length > 0) {
            _executeSwapPath(ctx.steps, seized);
        }

        // 5. Repay exact transferred debt and disable controller before deferred EVC checks.
        uint256 debtNow = IEVault(ctx.liabilityVault).debtOf(address(this));
        if (debtNow > 0) {
            _safeApprove(debtToken, ctx.liabilityVault, debtNow);
            IEVC(ctx.evc).call(
                ctx.liabilityVault,
                address(this),
                0,
                abi.encodeWithSelector(IEVault.repay.selector, type(uint256).max, address(this))
            );
        }
        IEVault(ctx.liabilityVault).disableController();

        // 6. Assert atomic net profit in debtToken (protects any pre-existing contract balance).
        uint256 profit = _assertProfit(debtToken, balBefore, ctx.minProfit);
        _tstore(TSLOT_PROFIT, profit);
        address collateralToken = ctx.steps.length > 0 ? ctx.steps[0].tokenIn : debtToken;
        emit LiquidationExecuted(
            3,
            ctx.violator,
            collateralToken,
            debtToken,
            seized,
            debtNow,
            profit
        );
    }

    /// @notice Morpho Blue liquidation callback (0% fee).
    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        if (morpho == address(0) || msg.sender != morpho || _tload(TSLOT_CALLBACK) != CB_MORPHO_LIQ) {
            revert UnauthorizedCallback();
        }
        CallbackCtx memory ctx = abi.decode(data, (CallbackCtx));

        uint256 seized = IERC20(ctx.collateralToken).balanceOf(address(this)) - ctx.collBefore;
        if (ctx.steps.length > 0 && seized > 0) {
            _executeSwapPath(ctx.steps, seized);
        }

        uint256 profit = _assertProfit(ctx.debtToken, ctx.balBefore + repaidAssets, ctx.minProfit);

        _safeApprove(ctx.debtToken, morpho, repaidAssets);
        _tstore(TSLOT_PROFIT, profit);
        emit LiquidationExecuted(1, ctx.borrower, ctx.collateralToken, ctx.debtToken, seized, repaidAssets, profit);
    }

    /// @notice Morpho Blue 0%-fee flashLoan callback used to liquidate HyperLend (Aave V3).
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (morpho == address(0) || msg.sender != morpho || _tload(TSLOT_CALLBACK) != CB_MORPHO_FL) {
            revert UnauthorizedCallback();
        }
        _finishAaveLiquidation(morpho, assets, 0, data);
    }

    /// @notice Aave V3 (HyperLend) `flashLoanSimple` fallback callback.
    function executeOperation(
        address,
        uint256 amount,
        uint256 premium,
        address initiator,
        bytes calldata params
    ) external returns (bool) {
        if (msg.sender != hyperlend || initiator != address(this) || _tload(TSLOT_CALLBACK) != CB_AAVE_FL) {
            revert UnauthorizedCallback();
        }
        _finishAaveLiquidation(hyperlend, amount, premium, params);
        return true;
    }

    function _finishAaveLiquidation(
        address flashLender,
        uint256 borrowedAmount,
        uint256 flashFee,
        bytes calldata payload
    ) internal {
        CallbackCtx memory ctx = abi.decode(payload, (CallbackCtx));

        uint256 seized = IERC20(ctx.collateralToken).balanceOf(address(this));
        _safeApprove(ctx.debtToken, hyperlend, borrowedAmount);
        IAavePool(hyperlend).liquidationCall(
            ctx.collateralToken,
            ctx.debtToken,
            ctx.borrower,
            borrowedAmount,
            false
        );

        seized = IERC20(ctx.collateralToken).balanceOf(address(this)) - seized;
        if (ctx.steps.length > 0 && seized > 0) {
            _executeSwapPath(ctx.steps, seized);
        }

        uint256 repayTotal = borrowedAmount + flashFee;
        uint256 profit = _assertProfit(ctx.debtToken, ctx.balBefore + repayTotal, ctx.minProfit);

        _safeApprove(ctx.debtToken, flashLender, repayTotal);
        _tstore(TSLOT_PROFIT, profit);
        emit LiquidationExecuted(
            2,
            ctx.borrower,
            ctx.collateralToken,
            ctx.debtToken,
            seized,
            borrowedAmount,
            profit
        );
    }

    function _assertProfit(address token, uint256 required, uint256 minProfit) internal view returns (uint256 profit) {
        uint256 balAfter = IERC20(token).balanceOf(address(this));
        if (balAfter < required) revert InsufficientProfit(0, minProfit);
        profit = balAfter - required;
        if (profit < minProfit) revert InsufficientProfit(profit, minProfit);
    }

    function _executeSwapPath(SwapStep[] memory steps, uint256 amountIn) internal returns (uint256 curAmt) {
        curAmt = amountIn;
        uint256 len = steps.length;
        for (uint256 i = 0; i < len; ) {
            SwapStep memory st = steps[i];
            _tstore(TSLOT_V3_POOL, uint256(uint160(st.pool)));
            (int256 d0, int256 d1) = IUniswapV3Pool(st.pool).swap(
                address(this),
                st.zeroForOne,
                int256(curAmt),
                st.zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE,
                abi.encode(st.tokenIn)
            );
            _tstore(TSLOT_V3_POOL, 0);
            int256 outDelta = st.zeroForOne ? d1 : d0;
            require(outDelta < 0, "ZERO_SWAP_OUT");
            curAmt = uint256(-outDelta);
            unchecked {
                ++i;
            }
        }
    }

    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function hyperswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function algebraSwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function _handleV3Callback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) internal {
        address expected = address(uint160(_tload(TSLOT_V3_POOL)));
        if (msg.sender != expected || expected == address(0)) revert BadPoolCallback();
        uint256 amountToPay = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);
        address tokenIn = abi.decode(data, (address));
        _safeTransfer(tokenIn, msg.sender, amountToPay);
    }

    /// @notice Withdraw accumulated ERC-20 profits to `to` (owner-only).
    function withdraw(address token, address to, uint256 amount) external onlyOwner {
        require(to != address(0), "ZERO_TO");
        uint256 amt = amount == type(uint256).max ? IERC20(token).balanceOf(address(this)) : amount;
        _safeTransfer(token, to, amt);
    }

    /// @notice Withdraw native HYPE to `to` (owner-only).
    function withdrawNative(address payable to, uint256 amount) external onlyOwner {
        require(to != address(0), "ZERO_TO");
        uint256 amt = amount == type(uint256).max ? address(this).balance : amount;
        (bool ok, ) = to.call{value: amt}("");
        require(ok, "NATIVE_XFER_FAIL");
    }

    function _safeTransfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory ret) =
            token.call(abi.encodeWithSelector(IERC20.transfer.selector, to, amount));
        if (!ok || (ret.length > 0 && !abi.decode(ret, (bool)))) revert TokenCallFailed();
    }

    function _safeApprove(address token, address spender, uint256 amount) internal {
        (bool ok, bytes memory ret) =
            token.call(abi.encodeWithSelector(IERC20.approve.selector, spender, amount));
        if (!ok || (ret.length > 0 && !abi.decode(ret, (bool)))) {
            // USDT-style tokens require resetting allowance to 0 before setting a new non-zero value
            (bool ok0, bytes memory ret0) =
                token.call(abi.encodeWithSelector(IERC20.approve.selector, spender, 0));
            if (!ok0 || (ret0.length > 0 && !abi.decode(ret0, (bool)))) revert TokenCallFailed();
            (bool ok2, bytes memory ret2) =
                token.call(abi.encodeWithSelector(IERC20.approve.selector, spender, amount));
            if (!ok2 || (ret2.length > 0 && !abi.decode(ret2, (bool)))) revert TokenCallFailed();
        }
    }
}
