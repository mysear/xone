// SPDX-License-Identifier: MIT
pragma solidity 0.8.19;

interface TridentWalletToken {
    function balanceOf(address owner) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
    function approve(address spender, uint256 amount) external returns (bool);
    function transferFrom(address owner, address recipient, uint256 amount) external returns (bool);
}

interface TridentBento {
    function deposit(address token, address from, address to, uint256 amount, uint256 shares)
        external returns (uint256 amountOut, uint256 sharesOut);
}

interface TridentMaster {
    function bento() external view returns (address);
    function pools(address pool) external view returns (bool);
}

interface TridentConstantProductFactory {
    function masterDeployer() external view returns (address);
    function calculatePoolAddress(address token0, address token1, uint256 fee, bool twap)
        external view returns (address);
}

interface TridentConstantProductPool {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function swapFee() external view returns (uint256);
    function bento() external view returns (address);
    function masterDeployer() external view returns (address);
    function swap(bytes calldata data) external returns (uint256 outputShares);
}

/// Wallet-to-wallet settlement for standard ERC-20 routes in one pinned BentoBox.
contract TridentShareSwap {
    TridentMaster public immutable master;
    TridentBento public immutable bento;
    TridentConstantProductFactory public immutable factory;
    bool private active;

    struct Hop {
        address pool;
        bool twap;
    }

    error InvalidSwap();
    error AmountMismatch();
    error ReentrantSwap();

    constructor(TridentMaster master_, TridentBento bento_, TridentConstantProductFactory factory_) {
        if (address(master_).code.length == 0 || address(bento_).code.length == 0 ||
            address(factory_).code.length == 0 || master_.bento() != address(bento_) ||
            factory_.masterDeployer() != address(master_)) revert InvalidSwap();
        master = master_;
        bento = bento_;
        factory = factory_;
    }

    function execute(Hop[] calldata path, address sell, address buy, uint256 input, uint256 minimum,
        address recipient, uint256 deadline) external returns (uint256 received)
    {
        if (active) revert ReentrantSwap();
        if (path.length == 0 || path.length > 8 || sell == buy || input == 0 || minimum == 0 ||
            sell.code.length == 0 || buy.code.length == 0 || recipient == address(0) ||
            recipient == address(this) || recipient == address(bento) || block.timestamp > deadline) {
            revert InvalidSwap();
        }
        active = true;
        address[] memory tokens = validatePath(path, sell, buy, recipient);
        TridentWalletToken outputToken = TridentWalletToken(buy);
        uint256 recipientBefore = outputToken.balanceOf(recipient);
        deposit(sell, path[0].pool, input);

        for (uint256 i; i < path.length; ++i) {
            bool last = i + 1 == path.length;
            address target = last ? recipient : path[i + 1].pool;
            TridentConstantProductPool(path[i].pool).swap(abi.encode(tokens[i], target, last));
        }
        uint256 recipientAfter = outputToken.balanceOf(recipient);
        if (recipientAfter < recipientBefore || recipientAfter - recipientBefore < minimum) revert AmountMismatch();
        received = recipientAfter - recipientBefore;
        active = false;
    }

    function validatePath(Hop[] calldata path, address sell, address buy, address recipient)
        private view returns (address[] memory tokens)
    {
        tokens = new address[](path.length + 1);
        tokens[0] = sell;
        for (uint256 i; i < path.length; ++i) {
            address next = nextToken(path[i], tokens[i], recipient);
            for (uint256 j; j <= i; ++j) {
                if (tokens[j] == next) revert InvalidSwap();
            }
            tokens[i + 1] = next;
        }
        if (tokens[path.length] != buy) revert InvalidSwap();
    }

    function nextToken(Hop calldata hop, address input, address recipient) private view returns (address) {
        address id = hop.pool;
        if (id == recipient || id.code.length == 0 || !master.pools(id)) revert InvalidSwap();
        TridentConstantProductPool pool = TridentConstantProductPool(id);
        address token0 = pool.token0();
        address token1 = pool.token1();
        if (token0 >= token1 || token0.code.length == 0 || token1.code.length == 0 ||
            pool.bento() != address(bento) || pool.masterDeployer() != address(master) ||
            factory.calculatePoolAddress(token0, token1, pool.swapFee(), hop.twap) != id) {
            revert InvalidSwap();
        }
        if (input == token0) return token1;
        if (input == token1) return token0;
        revert InvalidSwap();
    }

    function deposit(address sell, address pool, uint256 input) private {
        TridentWalletToken token = TridentWalletToken(sell);
        uint256 payerBefore = token.balanceOf(msg.sender);
        uint256 executorBefore = token.balanceOf(address(this));
        uint256 vaultBefore = token.balanceOf(address(bento));
        if (token.allowance(address(this), address(bento)) != 0 ||
            !token.transferFrom(msg.sender, address(this), input) ||
            token.balanceOf(address(this)) != executorBefore + input ||
            !token.approve(address(bento), input)) revert AmountMismatch();
        (uint256 paid, uint256 shares) = bento.deposit(sell, address(this), pool, input, 0);
        if (paid != input || shares == 0 || token.balanceOf(msg.sender) + input != payerBefore ||
            token.balanceOf(address(this)) != executorBefore || token.balanceOf(address(bento)) != vaultBefore + input ||
            token.allowance(address(this), address(bento)) != 0) revert AmountMismatch();
    }
}
