// SPDX-License-Identifier: MIT
pragma solidity 0.8.24;
import "../src/BaseEdge.sol";

interface VmEdge {
    function createSelectFork(string calldata, uint256) external returns (uint256);
    function prank(address) external;
    function expectRevert() external;
}

contract BaseEdgeTest {
    VmEdge constant vm = VmEdge(address(uint160(uint256(keccak256("hevm cheat code")))));
    string constant URL = "https://base-rpc.publicnode.com";
    IEdgeToken constant USDC = IEdgeToken(0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913);

    function positive(uint256 height, bool aero, uint256 expected) private {
        vm.createSelectFork(URL, height);
        BaseEdge edge = new BaseEdge();
        uint256 beforePay = USDC.balanceOf(edge.BENEFICIARY());
        uint256 profit = edge.execute(aero, 2500e6, height - 1, blockhash(height-1));
        require(profit == expected && USDC.balanceOf(edge.BENEFICIARY()) == beforePay + expected);
        require(USDC.balanceOf(address(edge)) == 0);
    }
    function testAeroFirst() external { positive(65502081, true, 11390680); }
    function testUniFirst() external { positive(65502076, false, 57789471); }
    function testLossAndControls() external {
        vm.createSelectFork(URL, 65502081);
        BaseEdge edge = new BaseEdge();
        bytes32 h = blockhash(65502080);
        uint256 beforePay = USDC.balanceOf(edge.BENEFICIARY());
        vm.expectRevert();
        edge.execute(false, 2500e6, 65502080, h);
        vm.expectRevert();
        edge.execute(true, 100e6, 65502080, h);
        vm.expectRevert();
        edge.execute(true, 5000e6, 65502080, h);
        vm.expectRevert();
        edge.execute(true, 2500e6, 65502080, bytes32(uint256(1)));
        bytes32 old = blockhash(65502077);
        vm.expectRevert();
        edge.execute(true, 2500e6, 65502077, old);
        vm.expectRevert();
        vm.prank(address(0x123));
        edge.execute(true, 2500e6, 65502080, h);
        vm.expectRevert();
        vm.prank(0x4e962BB3889Bf030368F56810A9c96B83CB3E778);
        edge.uniswapV3SwapCallback(10,-1,abi.encode(true,10));
        require(USDC.balanceOf(edge.BENEFICIARY()) == beforePay);
    }
}
