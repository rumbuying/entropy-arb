use anyhow::{anyhow, Result};

/// Verified HyperEVM Read Precompile addresses (raw staticcall(abi.encode(uint32)), no 4-byte selector)
pub const PRECOMPILE_MARK_PX: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x08, 0x06,
];
pub const PRECOMPILE_ORACLE_PX: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x08, 0x07,
];
pub const PRECOMPILE_SPOT_PX: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x08, 0x08,
];
pub const PRECOMPILE_BBO: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x08, 0x0e,
];

/// Arbitrum One ArbSys precompile (`0x0000000000000000000000000000000000000064`)
pub const ARBSYS_PRECOMPILE: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x64,
];

/// Standard Solidity 4-byte function selectors
pub const SEL_AGGREGATE3: [u8; 4] = [0x82, 0xad, 0x56, 0xcb]; // aggregate3((address,bool,bytes)[])
pub const SEL_GET_BLOCK_NUMBER: [u8; 4] = [0x42, 0xcb, 0xb1, 0x5c]; // getBlockNumber()
pub const SEL_ARB_BLOCK_NUMBER: [u8; 4] = [0xa3, 0xb1, 0xb3, 0x1d]; // ArbSys.arbBlockNumber()
pub const SEL_GET_BASEFEE: [u8; 4] = [0x3e, 0x64, 0xa6, 0x96]; // getBasefee()
pub const SEL_SLOT0: [u8; 4] = [0x38, 0x50, 0xc7, 0xbd]; // slot0()
pub const SEL_GLOBAL_STATE: [u8; 4] = [0xe7, 0x6c, 0x01, 0xe4]; // globalState()
pub const SEL_LIQUIDITY: [u8; 4] = [0x1a, 0x68, 0x65, 0x02]; // liquidity()
pub const SEL_TOKEN0: [u8; 4] = [0x0d, 0xfe, 0x16, 0x81]; // token0()
pub const SEL_GET_USER_ACCOUNT_DATA: [u8; 4] = [0xbf, 0x92, 0x85, 0x7c]; // getUserAccountData(address)
pub const SEL_EULER_ACCOUNT_LIQUIDITY: [u8; 4] = [0xa8, 0x24, 0xbf, 0x67]; // accountLiquidity(address,bool)
pub const SEL_EULER_EVC: [u8; 4] = [0xa7, 0x03, 0x54, 0xa1]; // EVC()
pub const SEL_EULER_ASSET: [u8; 4] = [0x38, 0xd5, 0x2e, 0x0f]; // asset()
pub const SEL_EULER_CASH: [u8; 4] = [0x96, 0x1b, 0xe3, 0x91]; // cash()
pub const SEL_EULER_CHECK_LIQUIDATION: [u8; 4] = [0x88, 0xaa, 0x6f, 0x12]; // checkLiquidation(address,address,address)
pub const SEL_EULER_CONVERT_TO_ASSETS: [u8; 4] = [0x07, 0xa2, 0xd1, 0x3a]; // convertToAssets(uint256)
pub const SEL_EVC_GET_COLLATERALS: [u8; 4] = [0xa4, 0xd2, 0x5d, 0x1e]; // getCollaterals(address)
pub const SEL_MORPHO_ID_TO_MARKET_PARAMS: [u8; 4] = [0x2c, 0x3c, 0x91, 0x57]; // idToMarketParams(bytes32)
pub const SEL_MORPHO_MARKET: [u8; 4] = [0x5c, 0x60, 0xe3, 0x9a]; // market(bytes32)
pub const SEL_MORPHO_POSITION: [u8; 4] = [0x93, 0xc5, 0x20, 0x62]; // position(bytes32,address)
pub const SEL_MORPHO_ORACLE_PRICE: [u8; 4] = [0xa0, 0x35, 0xb1, 0xfe]; // price()
pub const SEL_MORPHO_IRM_BORROW_RATE_VIEW: [u8; 4] = [0x8c, 0x00, 0xbf, 0x6b]; // borrowRateView(MarketParams,Market)
pub const SEL_ERC20_SYMBOL: [u8; 4] = [0x95, 0xd8, 0x9b, 0x41]; // symbol()
pub const SEL_ERC20_DECIMALS: [u8; 4] = [0x31, 0x3c, 0xe5, 0x67]; // decimals()
pub const SEL_ERC20_BALANCE_OF: [u8; 4] = [0x70, 0xa0, 0x82, 0x31]; // balanceOf(address)
pub const SEL_AAVE_GET_RESERVES_LIST: [u8; 4] = [0xd1, 0x94, 0x6d, 0xbc]; // getReservesList()
pub const SEL_AAVE_GET_RESERVE_DATA: [u8; 4] = [0x35, 0xea, 0x6a, 0x75]; // getReserveData(address)
pub const SEL_AAVE_GET_USER_CONFIGURATION: [u8; 4] = [0x44, 0x17, 0xa5, 0x83]; // getUserConfiguration(address)
pub const SEL_AAVE_GET_USER_EMODE: [u8; 4] = [0xed, 0xdf, 0x1b, 0x79]; // getUserEMode(address)
pub const SEL_OWNER: [u8; 4] = [0x8d, 0xa5, 0xcb, 0x5b]; // owner()
/// HyperLiquidator.liquidateMorpho((address,address,address,address,uint256),address,uint256,uint256,(address,address,bool)[],uint256)
pub const SEL_LIQUIDATE_MORPHO: [u8; 4] = [0x92, 0xd7, 0x6b, 0x3a];
/// HyperLiquidator.liquidateAave(address,address,address,uint256,bool,(address,address,bool)[],uint256)
pub const SEL_LIQUIDATE_AAVE: [u8; 4] = [0x50, 0x71, 0x33, 0xe9];
/// HyperLiquidator.liquidateEuler(address,address,address,address,uint256,uint256,bool,(address,address,bool)[],uint256)
pub const SEL_LIQUIDATE_EULER: [u8; 4] = [0x4c, 0x61, 0xa2, 0xe2];

/// Mirrors `HyperLiquidator.SwapStep` struct: `(address pool, address tokenIn, bool zeroForOne)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapStep {
    pub pool: [u8; 20],
    pub token_in: [u8; 20],
    pub zero_for_one: bool,
}

/// Aave V3 event topic0 hashes (all place borrower/user in topics[2])
/// Borrow(address indexed reserve, address user, address indexed onBehalfOf, uint256 amount, uint8 interestRateMode, uint256 borrowRate, uint16 indexed referralCode)
pub const TOPIC_AAVE_V3_BORROW: &str =
    "0xb3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0";
/// Repay(address indexed reserve, address indexed user, address indexed repayer, uint256 amount, bool useATokens)
pub const TOPIC_AAVE_V3_REPAY: &str =
    "0xa534c8dbe71f871f9f3530e97a74601fea17b426cae02e1c5aee42c96c784051";
/// Supply(address indexed reserve, address user, address indexed onBehalfOf, uint256 amount, uint16 indexed referralCode)
pub const TOPIC_AAVE_V3_SUPPLY: &str =
    "0x2b627736bca15cd5381dcf80b0bf11fd197d01a037c52b927a881a10fb73ba61";
/// Withdraw(address indexed reserve, address indexed user, address indexed to, uint256 amount)
pub const TOPIC_AAVE_V3_WITHDRAW: &str =
    "0x3115d1449a7b732c986cba18244e897a450f61e1bb8d589cd2e69e6c8924f9f7";
/// LiquidationCall(address indexed collateralAsset, address indexed debtAsset, address indexed user, uint256 debtToCover, uint256 liquidatedCollateralAmount, address liquidator, bool receiveAToken)
pub const TOPIC_AAVE_V3_LIQUIDATION_CALL: &str =
    "0xe413a321e8681d831f4dbccbca790d2952b56f977908e45be37335533e005286";

/// Euler V2 (EVK) event topic0 hashes (both place account in topics[1])
/// Borrow(address indexed account, uint256 assets)
pub const TOPIC_EULER_V2_BORROW: &str =
    "0xcbc04eca7e9da35cb1393a6135a199ca52e450d5e9251cbd99f7847d33a36750";
/// Repay(address indexed account, uint256 assets)
pub const TOPIC_EULER_V2_REPAY: &str =
    "0x5c16de4f8b59bd9caf0f49a545f25819a895ed223294290b408242e72a594231";
/// Liquidate(address indexed liquidator, address indexed violator, address collateral, uint256 repayAssets, uint256 yieldBalance)
pub const TOPIC_EULER_V2_LIQUIDATE: &str =
    "0x8246cc71ab01533b5bebc672a636df812f10637ad720797319d5741d5ebb3962";

/// Morpho Blue (Felix) event topic0 hashes (topics[1] = bytes32 marketId, topics[2] = address onBehalf)
/// Borrow(bytes32 indexed id, address caller, address indexed onBehalf, address indexed receiver, uint256 assets, uint256 shares)
pub const TOPIC_MORPHO_BORROW: &str =
    "0x570954540bed6b1304a87dfe815a5eda4a648f7097a16240dcd85c9b5fd42a43";
/// Repay(bytes32 indexed id, address caller, address indexed onBehalf, uint256 assets, uint256 shares)
pub const TOPIC_MORPHO_REPAY: &str =
    "0x52acb05cebbd3cd39715469f22afbf5a17496295ef3bc9bb5944056c63ccaa09";
/// Liquidate(bytes32 indexed id, address caller, address indexed borrower, uint256 repaidAssets, uint256 repaidShares, uint256 seizedAssets, uint256 badDebtAssets, uint256 badDebtShares)
pub const TOPIC_MORPHO_LIQUIDATE: &str =
    "0xa4946ede45d0c6f06a0f5ce92c9ad3b4751452d2fe0e25010783bcab57a67e41";

#[derive(Debug, Clone)]
pub struct Call3 {
    pub target: [u8; 20],
    pub allow_failure: bool,
    pub call_data: Vec<u8>,
}

/// Returns a Multicall3 `Call3` reading the canonical L2 block number:
/// on Arbitrum One (`chain_id == 42161`), `block.number` / `Multicall3.getBlockNumber()` returns
/// the Ethereum L1 block number (~26M), so we call `ArbSys(0x64).arbBlockNumber()` instead.
pub fn call_l2_block_number(chain_id: u64, mc3_addr: [u8; 20], allow_failure: bool) -> Call3 {
    if chain_id == 42161 {
        Call3 {
            target: ARBSYS_PRECOMPILE,
            allow_failure,
            call_data: SEL_ARB_BLOCK_NUMBER.to_vec(),
        }
    } else {
        Call3 {
            target: mc3_addr,
            allow_failure,
            call_data: SEL_GET_BLOCK_NUMBER.to_vec(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Call3Result {
    pub success: bool,
    pub return_data: Vec<u8>,
}

pub fn parse_address(s: &str) -> Result<[u8; 20]> {
    let trimmed = s.trim().strip_prefix("0x").or_else(|| s.trim().strip_prefix("0X")).unwrap_or(s.trim());
    if trimmed.len() != 40 {
        return Err(anyhow!("invalid address length {}: {}", trimmed.len(), s));
    }
    let bytes = hex::decode(trimmed)?;
    let mut out = [0u8; 20];
    out.copy_from_slice(&bytes);
    Ok(out)
}

pub fn format_address(addr: &[u8; 20]) -> String {
    format!("0x{}", hex::encode(addr))
}

pub fn parse_bytes32(s: &str) -> Result<[u8; 32]> {
    let trimmed = s
        .trim()
        .strip_prefix("0x")
        .or_else(|| s.trim().strip_prefix("0X"))
        .unwrap_or(s.trim());
    if trimmed.len() != 64 {
        return Err(anyhow!("invalid bytes32 length {}: {}", trimmed.len(), s));
    }
    let bytes = hex::decode(trimmed)?;
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

pub fn encode_u256_u64(val: u64) -> [u8; 32] {
    let mut word = [0u8; 32];
    word[24..32].copy_from_slice(&val.to_be_bytes());
    word
}

pub fn encode_u256_u128(val: u128) -> [u8; 32] {
    let mut word = [0u8; 32];
    word[16..32].copy_from_slice(&val.to_be_bytes());
    word
}

pub fn encode_balance_of(account: &[u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&SEL_ERC20_BALANCE_OF);
    out.extend_from_slice(&encode_address_word(account));
    out
}

pub fn encode_aave_get_reserve_data(asset: &[u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&SEL_AAVE_GET_RESERVE_DATA);
    out.extend_from_slice(&encode_address_word(asset));
    out
}

/// Encodes `HyperLiquidator.liquidateMorpho(MarketParams,address,uint256,uint256,SwapStep[],uint256)`.
pub fn encode_liquidate_morpho(
    mp: &DecodedMorphoMarketParams,
    borrower: &[u8; 20],
    seized_assets: u128,
    repaid_shares: u128,
    steps: &[SwapStep],
    min_profit: u128,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 320 + 32 + steps.len() * 96);
    out.extend_from_slice(&SEL_LIQUIDATE_MORPHO);
    // Static MarketParams tuple inline (5 words = 160 bytes)
    out.extend_from_slice(&encode_address_word(&mp.loan_token));
    out.extend_from_slice(&encode_address_word(&mp.collateral_token));
    out.extend_from_slice(&encode_address_word(&mp.oracle));
    out.extend_from_slice(&encode_address_word(&mp.irm));
    out.extend_from_slice(&encode_u256_u128(mp.lltv_raw));
    // borrower, seizedAssets, repaidShares, offset(steps)=0x140 (10*32), minProfit
    out.extend_from_slice(&encode_address_word(borrower));
    out.extend_from_slice(&encode_u256_u128(seized_assets));
    out.extend_from_slice(&encode_u256_u128(repaid_shares));
    out.extend_from_slice(&encode_u256_u64(320));
    out.extend_from_slice(&encode_u256_u128(min_profit));
    // Dynamic SwapStep[] tail (each SwapStep is a static 3-word tuple)
    out.extend_from_slice(&encode_u256_u64(steps.len() as u64));
    for st in steps {
        out.extend_from_slice(&encode_address_word(&st.pool));
        out.extend_from_slice(&encode_address_word(&st.token_in));
        out.extend_from_slice(&encode_u256_u64(u64::from(st.zero_for_one)));
    }
    out
}

/// Encodes `HyperLiquidator.liquidateAave(address,address,address,uint256,bool,SwapStep[],uint256)`.
pub fn encode_liquidate_aave(
    collateral_asset: &[u8; 20],
    debt_asset: &[u8; 20],
    borrower: &[u8; 20],
    debt_to_cover: u128,
    use_morpho_flash_loan: bool,
    steps: &[SwapStep],
    min_profit: u128,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 224 + 32 + steps.len() * 96);
    out.extend_from_slice(&SEL_LIQUIDATE_AAVE);
    // 7 head words (224 bytes = 0xe0)
    out.extend_from_slice(&encode_address_word(collateral_asset));
    out.extend_from_slice(&encode_address_word(debt_asset));
    out.extend_from_slice(&encode_address_word(borrower));
    out.extend_from_slice(&encode_u256_u128(debt_to_cover));
    out.extend_from_slice(&encode_u256_u64(u64::from(use_morpho_flash_loan)));
    out.extend_from_slice(&encode_u256_u64(224));
    out.extend_from_slice(&encode_u256_u128(min_profit));
    // Dynamic SwapStep[] tail
    out.extend_from_slice(&encode_u256_u64(steps.len() as u64));
    for st in steps {
        out.extend_from_slice(&encode_address_word(&st.pool));
        out.extend_from_slice(&encode_address_word(&st.token_in));
        out.extend_from_slice(&encode_u256_u64(u64::from(st.zero_for_one)));
    }
    out
}

/// Encodes `HyperLiquidator.liquidateEuler(address,address,address,address,uint256,uint256,bool,SwapStep[],uint256)`.
#[allow(clippy::too_many_arguments)]
pub fn encode_liquidate_euler(
    evc: &[u8; 20],
    liability_vault: &[u8; 20],
    collateral_vault: &[u8; 20],
    violator: &[u8; 20],
    repay_assets: u128,
    min_yield_balance: u128,
    use_morpho_flash_loan: bool,
    steps: &[SwapStep],
    min_profit: u128,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 288 + 32 + steps.len() * 96);
    out.extend_from_slice(&SEL_LIQUIDATE_EULER);
    // 9 head words (288 bytes = 0x120)
    out.extend_from_slice(&encode_address_word(evc));
    out.extend_from_slice(&encode_address_word(liability_vault));
    out.extend_from_slice(&encode_address_word(collateral_vault));
    out.extend_from_slice(&encode_address_word(violator));
    out.extend_from_slice(&encode_u256_u128(repay_assets));
    out.extend_from_slice(&encode_u256_u128(min_yield_balance));
    out.extend_from_slice(&encode_u256_u64(u64::from(use_morpho_flash_loan)));
    out.extend_from_slice(&encode_u256_u64(288));
    out.extend_from_slice(&encode_u256_u128(min_profit));
    // Dynamic SwapStep[] tail
    out.extend_from_slice(&encode_u256_u64(steps.len() as u64));
    for st in steps {
        out.extend_from_slice(&encode_address_word(&st.pool));
        out.extend_from_slice(&encode_address_word(&st.token_in));
        out.extend_from_slice(&encode_u256_u64(u64::from(st.zero_for_one)));
    }
    out
}

pub fn encode_address_word(addr: &[u8; 20]) -> [u8; 32] {
    let mut word = [0u8; 32];
    word[12..32].copy_from_slice(addr);
    word
}

pub fn encode_precompile_index(index: u32) -> Vec<u8> {
    encode_u256_u64(index as u64).to_vec()
}

pub fn encode_get_user_account_data(user: &[u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&SEL_GET_USER_ACCOUNT_DATA);
    out.extend_from_slice(&encode_address_word(user));
    out
}

pub fn encode_aave_get_user_configuration(user: &[u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&SEL_AAVE_GET_USER_CONFIGURATION);
    out.extend_from_slice(&encode_address_word(user));
    out
}

pub fn encode_aave_get_user_emode(user: &[u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&SEL_AAVE_GET_USER_EMODE);
    out.extend_from_slice(&encode_address_word(user));
    out
}

/// Checks Aave V3 `UserConfigurationMap` bitmask: bit `reserve_id * 2` is set iff
/// the user is borrowing `reserve_id`.
pub fn aave_user_is_borrowing(config_word: &[u8], reserve_id: u16) -> bool {
    if config_word.len() < 32 {
        return false;
    }
    let bit_idx = (reserve_id as usize).saturating_mul(2);
    if bit_idx >= 256 {
        return false;
    }
    let byte_from_right = bit_idx / 8;
    let bit_in_byte = bit_idx % 8;
    let byte = config_word[31 - byte_from_right];
    (byte & (1u8 << bit_in_byte)) != 0
}

/// Checks Aave V3 `UserConfigurationMap` bitmask: bit `reserve_id * 2 + 1` is set iff
/// the user has enabled `reserve_id` as collateral.
pub fn aave_user_using_as_collateral(config_word: &[u8], reserve_id: u16) -> bool {
    if config_word.len() < 32 {
        return true;
    }
    let bit_idx = (reserve_id as usize).saturating_mul(2).saturating_add(1);
    if bit_idx >= 256 {
        return false;
    }
    let byte_from_right = bit_idx / 8;
    let bit_in_byte = bit_idx % 8;
    let byte = config_word[31 - byte_from_right];
    (byte & (1u8 << bit_in_byte)) != 0
}

pub fn encode_euler_account_liquidity(user: &[u8; 20], liquidation: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(68);
    out.extend_from_slice(&SEL_EULER_ACCOUNT_LIQUIDITY);
    out.extend_from_slice(&encode_address_word(user));
    out.extend_from_slice(&encode_u256_u64(u64::from(liquidation)));
    out
}

pub fn encode_evc_get_collaterals(account: &[u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&SEL_EVC_GET_COLLATERALS);
    out.extend_from_slice(&encode_address_word(account));
    out
}

pub fn encode_euler_check_liquidation(
    liquidator: &[u8; 20],
    violator: &[u8; 20],
    collateral_vault: &[u8; 20],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(100);
    out.extend_from_slice(&SEL_EULER_CHECK_LIQUIDATION);
    out.extend_from_slice(&encode_address_word(liquidator));
    out.extend_from_slice(&encode_address_word(violator));
    out.extend_from_slice(&encode_address_word(collateral_vault));
    out
}

pub fn encode_euler_convert_to_assets(shares: u128) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&SEL_EULER_CONVERT_TO_ASSETS);
    out.extend_from_slice(&encode_u256_u128(shares));
    out
}

/// Decodes Euler V2 EVK `checkLiquidation(address,address,address)` returning `(maxRepay, maxYield)`.
pub fn decode_euler_check_liquidation(raw: &[u8]) -> Result<(u128, u128)> {
    if raw.len() < 64 {
        return Err(anyhow!(
            "euler checkLiquidation too short: {} bytes",
            raw.len()
        ));
    }
    Ok((read_u128_word(raw, 0)?, read_u128_word(raw, 32)?))
}

pub fn encode_morpho_id_to_market_params(market_id: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&SEL_MORPHO_ID_TO_MARKET_PARAMS);
    out.extend_from_slice(market_id);
    out
}

pub fn encode_morpho_market(market_id: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&SEL_MORPHO_MARKET);
    out.extend_from_slice(market_id);
    out
}

pub fn encode_morpho_position(market_id: &[u8; 32], user: &[u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(68);
    out.extend_from_slice(&SEL_MORPHO_POSITION);
    out.extend_from_slice(market_id);
    out.extend_from_slice(&encode_address_word(user));
    out
}

/// Encodes Morpho IRM `borrowRateView(MarketParams, Market)` using the raw 192-byte `market(id)` output.
pub fn encode_morpho_borrow_rate_view(
    mp: &DecodedMorphoMarketParams,
    market_raw: &[u8],
) -> Option<Vec<u8>> {
    if market_raw.len() < 192 {
        return None;
    }
    let mut out = Vec::with_capacity(4 + 160 + 192);
    out.extend_from_slice(&SEL_MORPHO_IRM_BORROW_RATE_VIEW);
    out.extend_from_slice(&encode_address_word(&mp.loan_token));
    out.extend_from_slice(&encode_address_word(&mp.collateral_token));
    out.extend_from_slice(&encode_address_word(&mp.oracle));
    out.extend_from_slice(&encode_address_word(&mp.irm));
    out.extend_from_slice(&encode_u256_u128(mp.lltv_raw));
    out.extend_from_slice(&market_raw[..192]);
    Some(out)
}

/// Encodes Multicall3 `aggregate3((address target, bool allowFailure, bytes callData)[])`.
pub fn encode_aggregate3(calls: &[Call3]) -> Vec<u8> {
    let n = calls.len();
    let mut tuples: Vec<Vec<u8>> = Vec::with_capacity(n);
    for c in calls {
        let padded_len = c.call_data.len().div_ceil(32) * 32;
        let mut t = Vec::with_capacity(128 + padded_len);
        t.extend_from_slice(&encode_address_word(&c.target));
        t.extend_from_slice(&encode_u256_u64(u64::from(c.allow_failure)));
        t.extend_from_slice(&encode_u256_u64(0x60)); // offset to bytes payload within tuple
        t.extend_from_slice(&encode_u256_u64(c.call_data.len() as u64));
        t.extend_from_slice(&c.call_data);
        t.resize(t.len() + (padded_len - c.call_data.len()), 0u8);
        tuples.push(t);
    }

    let total_tuples_bytes: usize = tuples.iter().map(|t| t.len()).sum();
    let mut out = Vec::with_capacity(4 + 64 + n * 32 + total_tuples_bytes);
    out.extend_from_slice(&SEL_AGGREGATE3);
    out.extend_from_slice(&encode_u256_u64(0x20)); // offset to array
    out.extend_from_slice(&encode_u256_u64(n as u64));

    let mut offset = (n * 32) as u64;
    for t in &tuples {
        out.extend_from_slice(&encode_u256_u64(offset));
        offset += t.len() as u64;
    }
    for t in tuples {
        out.extend_from_slice(&t);
    }
    out
}

/// Decodes Multicall3 `aggregate3` return value `((bool success, bytes returnData)[])`.
pub fn decode_aggregate3(raw: &[u8]) -> Result<Vec<Call3Result>> {
    if raw.len() < 64 {
        return Err(anyhow!("aggregate3 response too short: {} bytes", raw.len()));
    }
    let arr_off = read_usize_word(raw, 0)?;
    if arr_off + 32 > raw.len() {
        return Err(anyhow!("aggregate3 array offset out of bounds"));
    }
    let n = read_usize_word(raw, arr_off)?;
    let base = arr_off + 32;
    if base + n * 32 > raw.len() {
        return Err(anyhow!("aggregate3 tuple offset table out of bounds"));
    }

    let mut results = Vec::with_capacity(n);
    for i in 0..n {
        let rel = read_usize_word(raw, base + i * 32)?;
        let pos = base + rel;
        if pos + 64 > raw.len() {
            return Err(anyhow!("aggregate3 tuple {} header out of bounds", i));
        }
        let success = read_u64_word(raw, pos)? != 0;
        let b_rel = read_usize_word(raw, pos + 32)?;
        let b_pos = pos + b_rel;
        if b_pos + 32 > raw.len() {
            return Err(anyhow!("aggregate3 tuple {} bytes len out of bounds", i));
        }
        let b_len = read_usize_word(raw, b_pos)?;
        let b_start = b_pos + 32;
        if b_start + b_len > raw.len() {
            return Err(anyhow!("aggregate3 tuple {} bytes data out of bounds", i));
        }
        results.push(Call3Result {
            success,
            return_data: raw[b_start..b_start + b_len].to_vec(),
        });
    }
    Ok(results)
}

pub fn decode_hex_bytes(hex_str: &str) -> Result<Vec<u8>> {
    let trimmed = hex_str
        .trim()
        .strip_prefix("0x")
        .or_else(|| hex_str.trim().strip_prefix("0X"))
        .unwrap_or(hex_str.trim());
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    Ok(hex::decode(trimmed)?)
}

pub fn read_u64_word(buf: &[u8], offset: usize) -> Result<u64> {
    if offset + 32 > buf.len() {
        return Err(anyhow!("word out of bounds at {}", offset));
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[offset + 24..offset + 32]);
    Ok(u64::from_be_bytes(b))
}

pub fn read_usize_word(buf: &[u8], offset: usize) -> Result<usize> {
    Ok(read_u64_word(buf, offset)? as usize)
}

pub fn read_u128_word(buf: &[u8], offset: usize) -> Result<u128> {
    if offset + 32 > buf.len() {
        return Err(anyhow!("u128 word out of bounds at {}", offset));
    }
    let mut b = [0u8; 16];
    b.copy_from_slice(&buf[offset + 16..offset + 32]);
    Ok(u128::from_be_bytes(b))
}

/// Converts a 32-byte big-endian unsigned integer (`uint256`/`uint160`) to `f64`
/// without any intermediate overflow.
pub fn u256_word_to_f64(buf: &[u8], offset: usize) -> Result<f64> {
    if offset + 32 > buf.len() {
        return Err(anyhow!("u256 word out of bounds at {}", offset));
    }
    let mut acc = 0.0_f64;
    for &byte in &buf[offset..offset + 32] {
        acc = acc * 256.0 + (byte as f64);
    }
    Ok(acc)
}

/// Decodes a signed 24-bit `int24` sign-extended inside a 32-byte EVM word.
pub fn read_i32_word(buf: &[u8], offset: usize) -> Result<i32> {
    if offset + 32 > buf.len() {
        return Err(anyhow!("i32 word out of bounds at {}", offset));
    }
    let mut b = [0u8; 4];
    b.copy_from_slice(&buf[offset + 28..offset + 32]);
    Ok(i32::from_be_bytes(b))
}

pub fn read_address_word(buf: &[u8], offset: usize) -> Result<[u8; 20]> {
    if offset + 32 > buf.len() {
        return Err(anyhow!("address word out of bounds at {}", offset));
    }
    let mut addr = [0u8; 20];
    addr.copy_from_slice(&buf[offset + 12..offset + 32]);
    Ok(addr)
}

#[derive(Debug, Clone, Copy)]
pub struct DecodedSlot0 {
    pub sqrt_price_x96: f64,
    pub tick: i32,
    pub dynamic_fee_bps: Option<f64>,
}

pub fn decode_slot0(raw: &[u8], is_algebra: bool) -> Result<DecodedSlot0> {
    if raw.len() < 64 {
        return Err(anyhow!("slot0/globalState response too short: {}", raw.len()));
    }
    let sqrt_price_x96 = u256_word_to_f64(raw, 0)?;
    let tick = read_i32_word(raw, 32)?;
    let dynamic_fee_bps = if is_algebra && raw.len() >= 96 {
        let fee_pips = read_u64_word(raw, 64)?;
        if fee_pips > 0 && fee_pips <= 100_000 {
            Some(fee_pips as f64 / 100.0)
        } else {
            None
        }
    } else {
        None
    };
    Ok(DecodedSlot0 {
        sqrt_price_x96,
        tick,
        dynamic_fee_bps,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct DecodedAaveAccountData {
    pub total_collateral_usd: f64,
    pub total_debt_usd: f64,
    pub available_borrows_usd: f64,
    pub current_liq_threshold_bps: f64,
    pub ltv_bps: f64,
    pub health_factor: f64,
}

/// Decodes Aave V3 `getUserAccountData(address)` returning 6 `uint256` words.
/// Base currency is USD scaled by 1e8; healthFactor is scaled by 1e18.
pub fn decode_aave_user_account_data(raw: &[u8]) -> Result<DecodedAaveAccountData> {
    if raw.len() < 192 {
        return Err(anyhow!("getUserAccountData too short: {} bytes", raw.len()));
    }
    let coll = u256_word_to_f64(raw, 0)? / 1e8;
    let debt = u256_word_to_f64(raw, 32)? / 1e8;
    let avail = u256_word_to_f64(raw, 64)? / 1e8;
    let liq_thresh = read_u64_word(raw, 96)? as f64; // already in bps (e.g. 8250 = 82.5%)
    let ltv = read_u64_word(raw, 128)? as f64;
    let hf_raw = u256_word_to_f64(raw, 160)?;
    // Aave V3 returns type(uint256).max when debt == 0
    let health_factor = if hf_raw > 1e30 {
        f64::INFINITY
    } else {
        hf_raw / 1e18
    };
    Ok(DecodedAaveAccountData {
        total_collateral_usd: coll,
        total_debt_usd: debt,
        available_borrows_usd: avail,
        current_liq_threshold_bps: liq_thresh,
        ltv_bps: ltv,
        health_factor,
    })
}

/// Decodes Euler V2 EVK `accountLiquidity(address, bool)` returning
/// `(uint256 collateralValue, uint256 liabilityValue)`.
/// For vaults with `unitOfAccount == USD (0x348)`, both values are USD scaled by 1e18.
/// With `liquidation = true`, `collateralValue` is already liquidation-LTV-adjusted, so
/// `health_factor = collateralValue / liabilityValue` (`< 1.0` => liquidatable).
pub fn decode_euler_account_liquidity(raw: &[u8]) -> Result<DecodedAaveAccountData> {
    if raw.len() < 64 {
        return Err(anyhow!(
            "euler accountLiquidity too short: {} bytes",
            raw.len()
        ));
    }
    let coll = u256_word_to_f64(raw, 0)? / 1e18;
    let debt = u256_word_to_f64(raw, 32)? / 1e18;
    let health_factor = if debt <= 0.0 {
        f64::INFINITY
    } else {
        coll / debt
    };
    Ok(DecodedAaveAccountData {
        total_collateral_usd: coll,
        total_debt_usd: debt,
        available_borrows_usd: (coll - debt).max(0.0),
        current_liq_threshold_bps: 10_000.0,
        ltv_bps: 0.0,
        health_factor,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct DecodedMorphoMarketParams {
    pub loan_token: [u8; 20],
    pub collateral_token: [u8; 20],
    pub oracle: [u8; 20],
    pub irm: [u8; 20],
    /// Exact on-chain `uint256 lltv` (1e18-scaled) required for `MarketParams` hash matching.
    pub lltv_raw: u128,
    /// Liquidation LTV as fraction in `(0, 1]` (e.g. `0.86` for 86% LLTV).
    pub lltv: f64,
}

/// Decodes Morpho Blue `idToMarketParams(bytes32)` -> `(address, address, address, address, uint256)`.
pub fn decode_morpho_market_params(raw: &[u8]) -> Result<DecodedMorphoMarketParams> {
    if raw.len() < 160 {
        return Err(anyhow!(
            "morpho idToMarketParams too short: {} bytes",
            raw.len()
        ));
    }
    let lltv_raw = read_u128_word(raw, 128)?;
    Ok(DecodedMorphoMarketParams {
        loan_token: read_address_word(raw, 0)?,
        collateral_token: read_address_word(raw, 32)?,
        oracle: read_address_word(raw, 64)?,
        irm: read_address_word(raw, 96)?,
        lltv_raw,
        lltv: (lltv_raw as f64) / 1e18,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct DecodedMorphoMarketState {
    pub total_supply_assets: f64,
    pub total_supply_shares: f64,
    pub total_borrow_assets: f64,
    pub total_borrow_shares: f64,
    pub last_update: u64,
}

/// Decodes Morpho Blue `market(bytes32)` returning 6 words
/// `(totalSupplyAssets, totalSupplyShares, totalBorrowAssets, totalBorrowShares, lastUpdate, fee)`.
pub fn decode_morpho_market(raw: &[u8]) -> Result<DecodedMorphoMarketState> {
    if raw.len() < 192 {
        return Err(anyhow!("morpho market too short: {} bytes", raw.len()));
    }
    Ok(DecodedMorphoMarketState {
        total_supply_assets: u256_word_to_f64(raw, 0)?,
        total_supply_shares: u256_word_to_f64(raw, 32)?,
        total_borrow_assets: u256_word_to_f64(raw, 64)?,
        total_borrow_shares: u256_word_to_f64(raw, 96)?,
        last_update: read_u64_word(raw, 128)?,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct DecodedMorphoPosition {
    pub supply_shares: f64,
    pub borrow_shares: f64,
    pub collateral: f64,
    pub borrow_shares_raw: u128,
    pub collateral_raw: u128,
}

/// Decodes Morpho Blue `position(bytes32, address)` returning 3 words
/// `(uint256 supplyShares, uint128 borrowShares, uint128 collateral)`.
pub fn decode_morpho_position(raw: &[u8]) -> Result<DecodedMorphoPosition> {
    if raw.len() < 96 {
        return Err(anyhow!("morpho position too short: {} bytes", raw.len()));
    }
    let borrow_shares_raw = read_u128_word(raw, 32)?;
    let collateral_raw = read_u128_word(raw, 64)?;
    Ok(DecodedMorphoPosition {
        supply_shares: u256_word_to_f64(raw, 0)?,
        borrow_shares: borrow_shares_raw as f64,
        collateral: collateral_raw as f64,
        borrow_shares_raw,
        collateral_raw,
    })
}

/// Decodes ABI-encoded `address[]` (e.g., Aave V3 `Pool.getReservesList()`).
pub fn decode_address_array(raw: &[u8]) -> Result<Vec<[u8; 20]>> {
    if raw.len() < 64 {
        return Err(anyhow!("address[] response too short: {} bytes", raw.len()));
    }
    let off = read_usize_word(raw, 0)?;
    if off + 32 > raw.len() {
        return Err(anyhow!("address[] offset out of bounds"));
    }
    let n = read_usize_word(raw, off)?;
    let base = off + 32;
    if base + n * 32 > raw.len() {
        return Err(anyhow!("address[] data out of bounds"));
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(read_address_word(raw, base + i * 32)?);
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
pub struct DecodedAaveReserveData {
    pub reserve_id: u16,
    pub a_token: [u8; 20],
    pub variable_debt_token: [u8; 20],
    pub decimals: u8,
    pub liq_bonus_bps: f64,
}

/// Decodes Aave V3 `Pool.getReserveData(address)` returning 15 static 32-byte words.
/// - Word 0: `ReserveConfigurationMap` bitmask (`bits 32..47 = liquidationBonus`, `bits 48..55 = decimals`)
/// - Word 7 (byte 224): `id` (`uint16` reserve index in `UserConfigurationMap`)
/// - Word 8 (byte 256): `aTokenAddress`
/// - Word 10 (byte 320): `variableDebtTokenAddress`
pub fn decode_aave_reserve_data(raw: &[u8]) -> Result<DecodedAaveReserveData> {
    if raw.len() < 352 {
        return Err(anyhow!(
            "aave getReserveData too short: {} bytes",
            raw.len()
        ));
    }
    let cfg_low = read_u64_word(raw, 0)?;
    let liq_bonus_raw = (cfg_low >> 32) & 0xffff;
    let liq_bonus_bps = liq_bonus_raw.saturating_sub(10_000) as f64;
    let decimals = ((cfg_low >> 48) & 0xff) as u8;
    let reserve_id = (read_u64_word(raw, 7 * 32)? & 0xffff) as u16;
    let a_token = read_address_word(raw, 8 * 32)?;
    let variable_debt_token = read_address_word(raw, 10 * 32)?;
    Ok(DecodedAaveReserveData {
        reserve_id,
        a_token,
        variable_debt_token,
        decimals,
        liq_bonus_bps,
    })
}

/// Decodes Morpho Blue oracle `price()` -> `uint256` scaled by `10^(36 + loanDec - collDec)`.
pub fn decode_morpho_oracle_price(raw: &[u8]) -> Result<f64> {
    if raw.len() < 32 {
        return Err(anyhow!("morpho oracle price too short: {} bytes", raw.len()));
    }
    u256_word_to_f64(raw, 0)
}

/// Decodes ERC-20 `decimals()` -> `uint8`.
pub fn decode_erc20_decimals(raw: &[u8]) -> Result<u8> {
    if raw.len() < 32 {
        return Err(anyhow!("erc20 decimals too short: {} bytes", raw.len()));
    }
    Ok(read_u64_word(raw, 0)? as u8)
}

/// Decodes ERC-20 `symbol()` supporting both ABI dynamic `string` and legacy `bytes32` symbols.
pub fn decode_erc20_symbol(raw: &[u8]) -> Result<String> {
    if raw.is_empty() {
        return Err(anyhow!("empty symbol return data"));
    }
    if raw.len() >= 64 {
        if let Ok(off) = read_usize_word(raw, 0) {
            if off + 32 <= raw.len() {
                if let Ok(slen) = read_usize_word(raw, off) {
                    if slen > 0 && slen <= 64 && off + 32 + slen <= raw.len() {
                        let s = String::from_utf8_lossy(&raw[off + 32..off + 32 + slen])
                            .trim_matches('\0')
                            .trim()
                            .to_string();
                        if !s.is_empty() {
                            return Ok(s);
                        }
                    }
                }
            }
        }
    }
    let trimmed: Vec<u8> = raw.iter().copied().take_while(|&b| b != 0).collect();
    let s = String::from_utf8_lossy(&trimmed).trim().to_string();
    if s.is_empty() {
        Err(anyhow!("failed to decode erc20 symbol"))
    } else {
        Ok(s)
    }
}

/// Decodes HyperEVM Read Precompile `0x080e` (`bbo(uint32)` -> `(uint64 bid, uint64 ask)`).
pub fn decode_precompile_bbo(raw: &[u8], scale: f64) -> Result<(f64, f64)> {
    if raw.len() < 64 {
        return Err(anyhow!("precompile bbo too short: {} bytes", raw.len()));
    }
    let bid = read_u64_word(raw, 0)? as f64 / scale;
    let ask = read_u64_word(raw, 32)? as f64 / scale;
    Ok((bid, ask))
}

/// Decodes HyperEVM Read Precompile `0x0807` (`oraclePx(uint32)` -> `uint64`).
pub fn decode_precompile_px(raw: &[u8], scale: f64) -> Result<f64> {
    if raw.len() < 32 {
        return Err(anyhow!("precompile px too short: {} bytes", raw.len()));
    }
    Ok(read_u64_word(raw, 0)? as f64 / scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_decode_aggregate3_roundtrip_structure() {
        let addr = parse_address("0x5555555555555555555555555555555555555555").unwrap();
        let calls = vec![
            Call3 {
                target: addr,
                allow_failure: true,
                call_data: SEL_SLOT0.to_vec(),
            },
            Call3 {
                target: PRECOMPILE_ORACLE_PX,
                allow_failure: true,
                call_data: encode_precompile_index(159),
            },
        ];
        let encoded = encode_aggregate3(&calls);
        assert_eq!(&encoded[0..4], &SEL_AGGREGATE3);
        assert_eq!(read_usize_word(&encoded, 4).unwrap(), 0x20);
        assert_eq!(read_usize_word(&encoded, 36).unwrap(), 2);

        // Build a synthetic aggregate3 return blob with 2 results
        let mut resp = Vec::new();
        resp.extend_from_slice(&encode_u256_u64(0x20)); // array offset
        resp.extend_from_slice(&encode_u256_u64(2)); // array len
        resp.extend_from_slice(&encode_u256_u64(64)); // offset tuple 0
        resp.extend_from_slice(&encode_u256_u64(64 + 128)); // offset tuple 1
        // tuple 0: success=true, bytes=32 bytes (value 42)
        resp.extend_from_slice(&encode_u256_u64(1));
        resp.extend_from_slice(&encode_u256_u64(64));
        resp.extend_from_slice(&encode_u256_u64(32));
        resp.extend_from_slice(&encode_u256_u64(42));
        // tuple 1: success=false, bytes=empty
        resp.extend_from_slice(&encode_u256_u64(0));
        resp.extend_from_slice(&encode_u256_u64(64));
        resp.extend_from_slice(&encode_u256_u64(0));

        let decoded = decode_aggregate3(&resp).unwrap();
        assert_eq!(decoded.len(), 2);
        assert!(decoded[0].success);
        assert_eq!(read_u64_word(&decoded[0].return_data, 0).unwrap(), 42);
        assert!(!decoded[1].success);
        assert!(decoded[1].return_data.is_empty());
    }

    #[test]
    fn test_u256_word_to_f64_large_sqrt_price() {
        // 2^96 = 79228162514264337593543950336 (byte 19 = 1 in 32-byte BE)
        let mut word = [0u8; 32];
        word[19] = 1; // 2^(12*8) = 2^96
        let val = u256_word_to_f64(&word, 0).unwrap();
        let expected = 2.0_f64.powi(96);
        assert!((val - expected).abs() / expected < 1e-15);
    }

    #[test]
    fn test_negative_tick_decode() {
        // -100 in two's complement 256-bit
        let mut word = [0xffu8; 32];
        let neg100 = (-100i32).to_be_bytes();
        word[28..32].copy_from_slice(&neg100);
        assert_eq!(read_i32_word(&word, 0).unwrap(), -100);
    }

    #[test]
    fn test_decode_aave_user_account_data() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_u256_u64(10_000 * 100_000_000)); // $10,000 coll
        buf.extend_from_slice(&encode_u256_u64(8_000 * 100_000_000)); // $8,000 debt
        buf.extend_from_slice(&encode_u256_u64(500 * 100_000_000)); // $500 avail
        buf.extend_from_slice(&encode_u256_u64(8250)); // 82.5% liq threshold
        buf.extend_from_slice(&encode_u256_u64(8000)); // 80% ltv
        // HF = 1.03125 * 1e18 = 1_031_250_000_000_000_000
        buf.extend_from_slice(&encode_u256_u64(1_031_250_000_000_000_000));
        let d = decode_aave_user_account_data(&buf).unwrap();
        assert!((d.total_collateral_usd - 10_000.0).abs() < 1e-6);
        assert!((d.total_debt_usd - 8_000.0).abs() < 1e-6);
        assert!((d.health_factor - 1.03125).abs() < 1e-9);
    }

    #[test]
    fn test_encode_decode_euler_account_liquidity() {
        let user = parse_address("0x19f928a200000000000000000000000000000001").unwrap();
        let cd = encode_euler_account_liquidity(&user, true);
        assert_eq!(cd.len(), 68);
        assert_eq!(&cd[0..4], &SEL_EULER_ACCOUNT_LIQUIDITY);
        assert_eq!(read_address_word(&cd, 4).unwrap(), user);
        assert_eq!(read_u64_word(&cd, 36).unwrap(), 1);

        // Synthetic 1e18-scaled USD values: coll=$997.21, debt=$382.28 -> HF ~ 2.6086
        let mut raw = Vec::new();
        let coll_wei: u128 = 997_210_000_000_000_000_000;
        let debt_wei: u128 = 382_280_000_000_000_000_000;
        let mut w0 = [0u8; 32];
        w0[16..32].copy_from_slice(&coll_wei.to_be_bytes());
        let mut w1 = [0u8; 32];
        w1[16..32].copy_from_slice(&debt_wei.to_be_bytes());
        raw.extend_from_slice(&w0);
        raw.extend_from_slice(&w1);

        let d = decode_euler_account_liquidity(&raw).unwrap();
        assert!((d.total_collateral_usd - 997.21).abs() < 1e-4);
        assert!((d.total_debt_usd - 382.28).abs() < 1e-4);
        assert!((d.health_factor - (997.21 / 382.28)).abs() < 1e-4);
    }

    #[test]
    fn test_morpho_blue_abi_encode_decode() {
        let mid = parse_bytes32(
            "0x96c47d3797000000000000000000000000000000000000000000000000000001",
        )
        .unwrap();
        let user = parse_address("0xa5d685f500000000000000000000000000000002").unwrap();
        let cd = encode_morpho_position(&mid, &user);
        assert_eq!(cd.len(), 68);
        assert_eq!(&cd[0..4], &SEL_MORPHO_POSITION);
        assert_eq!(&cd[4..36], &mid);
        assert_eq!(read_address_word(&cd, 36).unwrap(), user);

        // Synthetic idToMarketParams with 77% LLTV (0.77 * 1e18)
        let mut mp = Vec::new();
        let loan = parse_address("0xb88339cb7199b77e23db6e890353e22632ba630f").unwrap();
        let coll = parse_address("0xfd739d4e423301ce9385c1fb8850539d657c296d").unwrap();
        let ora = parse_address("0x1111111111111111111111111111111111111111").unwrap();
        let irm = parse_address("0x2222222222222222222222222222222222222222").unwrap();
        mp.extend_from_slice(&encode_address_word(&loan));
        mp.extend_from_slice(&encode_address_word(&coll));
        mp.extend_from_slice(&encode_address_word(&ora));
        mp.extend_from_slice(&encode_address_word(&irm));
        mp.extend_from_slice(&encode_u256_u64(770_000_000_000_000_000));
        let dmp = decode_morpho_market_params(&mp).unwrap();
        assert_eq!(dmp.loan_token, loan);
        assert_eq!(dmp.collateral_token, coll);
        assert_eq!(dmp.oracle, ora);
        assert!((dmp.lltv - 0.77).abs() < 1e-9);

        // Synthetic dynamic ABI string symbol() = "USDC"
        let mut sym_raw = Vec::new();
        sym_raw.extend_from_slice(&encode_u256_u64(0x20));
        sym_raw.extend_from_slice(&encode_u256_u64(4));
        let mut w = [0u8; 32];
        w[0..4].copy_from_slice(b"USDC");
        sym_raw.extend_from_slice(&w);
        assert_eq!(decode_erc20_symbol(&sym_raw).unwrap(), "USDC");
    }

    #[test]
    fn test_encode_liquidate_morpho_and_aave_layout() {
        let mp = DecodedMorphoMarketParams {
            loan_token: parse_address("0xb88339cb7199b77e23db6e890353e22632ba630f").unwrap(),
            collateral_token: parse_address("0x5555555555555555555555555555555555555555").unwrap(),
            oracle: [0x11u8; 20],
            irm: [0x22u8; 20],
            lltv_raw: 770_000_000_000_000_000,
            lltv: 0.77,
        };
        let borrower = [0x33u8; 20];
        let step = SwapStep {
            pool: parse_address("0x6c9a33e3b592c0d65b3ba59355d5be0d38259285").unwrap(),
            token_in: mp.collateral_token,
            zero_for_one: true,
        };
        let cd_m = encode_liquidate_morpho(&mp, &borrower, 0, 12345, &[step], 10_000_000);
        assert_eq!(&cd_m[0..4], &SEL_LIQUIDATE_MORPHO);
        assert_eq!(cd_m.len(), 4 + 320 + 32 + 96);
        assert_eq!(read_u64_word(&cd_m, 4 + 8 * 32).unwrap(), 320); // steps offset
        assert_eq!(read_u64_word(&cd_m, 4 + 10 * 32).unwrap(), 1); // steps.len()

        let cd_a = encode_liquidate_aave(
            &mp.collateral_token,
            &mp.loan_token,
            &borrower,
            50_000_000,
            true,
            &[step],
            1_000_000,
        );
        assert_eq!(&cd_a[0..4], &SEL_LIQUIDATE_AAVE);
        assert_eq!(cd_a.len(), 4 + 224 + 32 + 96);
        assert_eq!(read_u64_word(&cd_a, 4 + 4 * 32).unwrap(), 1); // useMorphoFlashLoan=true
        assert_eq!(read_u64_word(&cd_a, 4 + 5 * 32).unwrap(), 224); // steps offset
        assert_eq!(read_u64_word(&cd_a, 4 + 7 * 32).unwrap(), 1); // steps.len()
    }

    #[test]
    fn test_aave_user_configuration_collateral_bitmask() {
        // Real Base Aave V3 userConfiguration words: WETH=id 0, USDC=id 4, cbBTC=id 6
        let w_2100 = encode_u256_u64(0x2100);
        assert!(!aave_user_using_as_collateral(&w_2100, 0)); // WETH not collateral
        assert!(!aave_user_using_as_collateral(&w_2100, 4)); // USDC borrowing only (bit 8, not bit 9)
        assert!(aave_user_is_borrowing(&w_2100, 4));         // USDC borrowing (bit 8)
        assert!(!aave_user_is_borrowing(&w_2100, 6));        // cbBTC collateral only
        assert!(aave_user_using_as_collateral(&w_2100, 6));  // cbBTC collateral (bit 13)

        let w_2102 = encode_u256_u64(0x2102);
        assert!(aave_user_using_as_collateral(&w_2102, 0));  // WETH collateral (bit 1)
        assert!(aave_user_using_as_collateral(&w_2102, 6));  // cbBTC collateral (bit 13)

        let w_2302 = encode_u256_u64(0x2302);
        assert!(aave_user_using_as_collateral(&w_2302, 4));  // USDC also collateral (bit 9)
    }

    #[test]
    fn test_call_l2_block_number_uses_arbsys_on_arbitrum() {
        let mc3 = [0xca; 20];
        let arb = call_l2_block_number(42161, mc3, false);
        assert_eq!(arb.target, ARBSYS_PRECOMPILE);
        assert_eq!(arb.call_data, SEL_ARB_BLOCK_NUMBER.to_vec());

        let base = call_l2_block_number(8453, mc3, true);
        assert_eq!(base.target, mc3);
        assert_eq!(base.call_data, SEL_GET_BLOCK_NUMBER.to_vec());
        assert!(base.allow_failure);
    }

    #[test]
    fn test_encode_liquidate_euler_and_helpers() {
        let evc = [0x10u8; 20];
        let liab = [0x20u8; 20];
        let coll = [0x30u8; 20];
        let violator = [0x40u8; 20];
        let step = SwapStep {
            pool: [0x50u8; 20],
            token_in: [0x60u8; 20],
            zero_for_one: false,
        };
        let cd = encode_liquidate_euler(
            &evc,
            &liab,
            &coll,
            &violator,
            1_500_000_000_000_000_000,
            0,
            true,
            &[step],
            50_000_000_000_000_000,
        );
        assert_eq!(&cd[0..4], &SEL_LIQUIDATE_EULER);
        assert_eq!(cd.len(), 4 + 288 + 32 + 96);
        assert_eq!(read_address_word(&cd, 4).unwrap(), evc);
        assert_eq!(read_address_word(&cd, 4 + 32).unwrap(), liab);
        assert_eq!(read_address_word(&cd, 4 + 64).unwrap(), coll);
        assert_eq!(read_address_word(&cd, 4 + 96).unwrap(), violator);
        assert_eq!(read_u128_word(&cd, 4 + 128).unwrap(), 1_500_000_000_000_000_000);
        assert_eq!(read_u64_word(&cd, 4 + 192).unwrap(), 1); // useMorphoFlashLoan
        assert_eq!(read_u64_word(&cd, 4 + 224).unwrap(), 288); // steps offset
        assert_eq!(read_u128_word(&cd, 4 + 256).unwrap(), 50_000_000_000_000_000);
        assert_eq!(read_u64_word(&cd, 4 + 288).unwrap(), 1); // steps.len()

        let chk = encode_euler_check_liquidation(&evc, &violator, &coll);
        assert_eq!(chk.len(), 100);
        assert_eq!(&chk[0..4], &SEL_EULER_CHECK_LIQUIDATION);
        let mut chk_ret = Vec::new();
        chk_ret.extend_from_slice(&encode_u256_u128(12345));
        chk_ret.extend_from_slice(&encode_u256_u128(67890));
        assert_eq!(decode_euler_check_liquidation(&chk_ret).unwrap(), (12345, 67890));
    }
}
