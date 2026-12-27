// SPDX-License-Identifier: MIT
pragma solidity 0.8.24;

interface IEdgeToken {
    function balanceOf(address user) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

interface IEdgePool {
    function swap(address recipient, bool zeroForOne, int256 amount, uint160 limit, bytes calldata data)
        external returns (int256, int256);
}

/// Base only. Receive cbBTC before settling the first pool, settle both legs in
/// nested callbacks, then send all new USDC to the predetermined beneficiary.
contract BaseEdge {
    address public constant BENEFICIARY = 0x5ba92fbcF76cD31B0eC03490dBc497b0A881186d;
    address constant AERO = 0x4e962BB3889Bf030368F56810A9c96B83CB3E778;
    address constant UNI = 0xfBB6Eed8e7aa03B138556eeDaF5D271A5E1e43ef;
    IEdgeToken constant USDC = IEdgeToken(0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913);
    IEdgeToken constant BTC = IEdgeToken(0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf);
    uint256 constant FLOOR = 2_250_000;
    address public operator;
    address private expected;
    event Settled(bool aeroFirst, uint256 amount, uint256 profit);

    constructor() {
        require(block.chainid == 8453);
        operator = msg.sender;
    }

    function execute(bool aeroFirst, uint256 amount, uint256 observed, bytes32 hash)
        external returns (uint256 profit)
    {
        require(msg.sender == operator && expected == address(0));
        require(amount == 100e6 || amount == 500e6 || amount == 2500e6);
        require(block.number >= observed && block.number - observed <= 3);
        require(hash != bytes32(0) && (block.number == observed || blockhash(observed) == hash));
        uint256 start = USDC.balanceOf(address(this));
        uint256 btcStart = BTC.balanceOf(address(this));
        address first = aeroFirst ? AERO : UNI;
        expected = first;
        (int256 paid,) = IEdgePool(first).swap(address(this), true, int256(amount), 4295128740,
                                             abi.encode(true, amount));
        require(expected == address(1) && paid == int256(amount));
        require(BTC.balanceOf(address(this)) == btcStart);
        profit = USDC.balanceOf(address(this)) - start;
        require(profit >= FLOOR);
        uint256 beforePay = USDC.balanceOf(BENEFICIARY);
        require(USDC.transfer(BENEFICIARY, profit));
        require(USDC.balanceOf(BENEFICIARY) == beforePay + profit && USDC.balanceOf(address(this)) == start);
        expected = address(0);
        emit Settled(aeroFirst, amount, profit);
    }

    function uniswapV3SwapCallback(int256 d0, int256 d1, bytes calldata data) external {
        require(msg.sender == expected && (msg.sender == AERO || msg.sender == UNI));
        (bool first, uint256 due) = abi.decode(data, (bool, uint256));
        if (first) {
            require(d0 > 0 && uint256(d0) == due && d1 < 0);
            address second = msg.sender == AERO ? UNI : AERO;
            expected = second;
            (int256 sold, int256 used) = IEdgePool(second).swap(
                address(this), false, -d1, 1461446703485210103287273052203988822378723970341,
                abi.encode(false, uint256(-d1)));
            require(expected == address(1) && used == -d1 && sold <= -int256(due + FLOOR));
            require(USDC.transfer(msg.sender, due));
        } else {
            require(d1 > 0 && uint256(d1) == due && d0 < 0);
            expected = address(1);
            require(BTC.transfer(msg.sender, due));
        }
    }
}
