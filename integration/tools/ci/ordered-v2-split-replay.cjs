// Integration entry point retains the original reference runtimes and grid drivers.
const path = require('node:path');
const main = require('../../../dex-router/test/tools/ordered-v2-split-replay.cjs');
const root = path.resolve(__dirname, '../../..');
const deps = name => require(path.join(root, 'integration/.runtime/stable-reference/node_modules', name));

main({
  ethers: deps('ethers').ethers,
  ganache: deps('ganache'),
  solc: require(path.join(root, 'integration/.runtime/singleton-reference/node_modules/solc')),
  ref: path.join(root, 'integration/tools/reference/evm-execution'),
  replayGrid(mode, context) {
    const grid = mode === '--ordered-fee-grid'
      ? require('./ordered-fee-grid.cjs') : require('./ordered-large-grid.cjs');
    return grid.replayGrid({root, ...context});
  },
}).catch(e => { console.error(e); process.exitCode = 1; });
