#!/usr/bin/env node
'use strict';
// Read the archived Avalanche clone and implementation in an isolated Ganache
// VM. Only LBPair's read-only quote functions run, with the original block clock.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const {execFileSync} = require('node:child_process');
const root = path.resolve(__dirname, '../../..');
const modules = path.join(root, 'integration/.runtime/stable-reference/node_modules');
const ganache = require(path.join(modules, 'ganache'));
const {ethers} = require(path.join(modules, 'ethers'));
const sha = data => crypto.createHash('sha256').update(data).digest('hex');
const id = 'avalanche-lfj-v21';
const poolId = '0xd446eb1660f766d533beceef890df7a69d26f7d1';
const catalog = path.join(root, 'integration/test/source/deployment-catalog');
const bundle = path.join(catalog, 'evidence/avalanche-lfj-v21-101598757.tar.gz');
const archiveDigest = 'f654014552fc0a2bad187beff4fd9adc111d40423b274b3201cd427a3bf87c35';
const member = 'integration/test/source/deployment-catalog/evm-continuation-v2/avalanche-lfj-anchor.EbsiIkbo/prestate-evidence.json';
const word = value => ethers.utils.hexZeroPad(ethers.BigNumber.from(value).toHexString(), 32);
const mapping = (key, slot) => ethers.utils.keccak256(ethers.utils.concat([word(key), word(slot)]));
const packed = (x, y) => BigInt(x) + (BigInt(y) << 128n);

// Cross-check projected storage against the digest-pinned eth_getProof replies.
// This does not reverify the trie against an independent header.
function archivedSlots() {
    const directory = fs.mkdtempSync(path.join(require('node:os').tmpdir(), 'lfj-proof-'));
    const prefix = 'integration/test/source/deployment-catalog/evm-normal-v4/avalanche-lfj-proof.no6DPSRo/';
    const names = Array.from({length: 41}, (_, i) => prefix + 'proof-' + String(i + 1).padStart(3, '0') + '.json');
    const slots = new Map();
    try {
        execFileSync('tar', ['-xzf', bundle, '-C', directory, ...names]);
        for (const name of names) {
            const {method, params, response: {result}} = JSON.parse(fs.readFileSync(path.join(directory, name)));
            assert.equal(method, 'eth_getProof');
            assert.equal(result.address, poolId);
            assert.equal(Number(BigInt(params[2])), 101598757);
            for (const {key, value} of result.storageProof) {
                if (slots.has(key)) assert.equal(slots.get(key), word(value));
                slots.set(key, word(value));
            }
        }
        return slots;
    } finally {
        fs.rmSync(directory, {recursive: true});
    }
}

async function install(provider, pool, prestate) {
    const s = pool.lfj;
    for (const [address, digest] of [[poolId, s.code_sha256], [s.implementation, s.implementation_code_sha256]]) {
        const {code} = prestate.deployments.find(d => d.address === address);
        assert.equal(sha(Buffer.from(code.slice(2), 'hex')), digest);
        await provider.send('evm_setAccountCode', [address, code]);
    }
    // Layout of the original v2.1 clone, including the three-level bitmap.
    // getSwapIn and getSwapOut read _parameters, _bins and _tree, not ERC20s.
    const slots = archivedSlots(), installed = new Set();
    const write = (key, value) => {
        // Avalanche proof keys clear bit 248 (chain_receipts_state_proof.go).
        // Standard Ganache still addresses the unmodified Solidity mapping.
        const archived = slots.get(word(BigInt(key) & ~(1n << 248n)));
        assert.equal(archived, word(value), 'unbound LFJ slot ' + word(key));
        installed.add(word(key));
        return provider.send('evm_setAccountStorageAt', [poolId, word(key), archived]);
    };
    // The write path also consumes the guard, raw reserves and protocol fees.
    assert.deepEqual(s.oracle_samples, []);
    await write(3, 1);
    await write(4, s.parameters);
    await write(5, packed(s.raw_reserve0, s.raw_reserve1));
    await write(6, packed(s.protocol_fees0, s.protocol_fees1));
    const tree = new Map();
    const mark = (slot, bit) => tree.set(slot, (tree.get(slot) || 0n) | (1n << BigInt(bit)));
    assert.equal(s.bins.length, 1209);
    let prior = -1;
    for (const bin of s.bins) {
        assert(Number.isInteger(bin.id) && bin.id > prior && bin.id < 2 ** 24);
        prior = bin.id;
        await write(mapping(bin.id, 7), packed(bin.reserve0, bin.reserve1));
        mark(8, bin.id >>> 16);
        mark(mapping(bin.id >>> 16, 9), (bin.id >>> 8) & 255);
        mark(mapping(bin.id >>> 8, 10), bin.id & 255);
    }
    for (const [slot, bits] of tree) await write(slot, bits);
    const pair = new ethers.Contract(poolId, [
        'function getTokenX() view returns(address)', 'function getTokenY() view returns(address)',
        'function getBinStep() view returns(uint16)', 'function getActiveId() view returns(uint24)',
        'function getSwapOut(uint128,bool) view returns(uint128,uint128,uint128)',
        'function getSwapIn(uint128,bool) view returns(uint128,uint128,uint128)',
    ], provider);
    assert.equal((await provider.getBlock('latest')).timestamp, s.timestamp);
    assert.equal((await pair.getTokenX()).toLowerCase(), pool.token0);
    assert.equal((await pair.getTokenY()).toLowerCase(), pool.token1);
    assert.equal(await pair.getBinStep(), s.bin_step);
    assert.equal(await pair.getActiveId(), Number(BigInt(s.parameters) >> 232n));
    return {pair, installed};
}

async function withLfjArchive(directory, run, expectedReportDigest) {
    const raw = fs.readFileSync(path.join(directory, id, 'report.json'));
    const reportDigest = sha(raw);
    if (expectedReportDigest !== undefined) {
        assert.equal(reportDigest, expectedReportDigest, 'LFJ report changed');
    }
    const report = JSON.parse(raw);
    const snapshot = report.parser_baseline.body;
    assert.equal(report.id, id);
    assert.equal(snapshot.pools.length, 1);
    const pool = snapshot.pools[0], s = pool.lfj;
    assert.equal(pool.pool_id, poolId);
    assert.equal(pool.protocol, 'lfj-lb-v21');
    assert.equal(sha(fs.readFileSync(bundle)), archiveDigest);
    const source = execFileSync('tar', ['-xOzf', bundle, member], {maxBuffer: 2 << 20});
    const prestate = JSON.parse(source);
    assert.equal(prestate.expected_block_hash, s.block_hash);
    assert.equal(snapshot.reference.block.hash, s.block_hash);
    assert.equal(snapshot.reference.block.number_or_slot, 101598757);
    assert.equal(snapshot.reference.block.chain_key, 'evm:43114');
    assert.equal(s.timestamp, Number(BigInt(prestate.block.timestamp)));
    const transport = ganache.provider({logging: {quiet: true}, wallet: {deterministic: true},
        chain: {chainId: 43114, hardfork: 'shanghai', time: new Date(1000 * s.timestamp)},
        miner: {timestampIncrement: 0}});
    try {
        const {pair, installed} = await install(new ethers.providers.Web3Provider(transport), pool, prestate);
        return await run({transport, pair, installed, pool, snapshot, archiveDigest,
            reportDigest, sourceDigest: sha(source)});
    } finally {
        await transport.disconnect();
    }
}

async function execute(grid, directory, result) {
    return withLfjArchive(directory, async ({pair, pool, snapshot, reportDigest, sourceDigest}) => {
        const s = pool.lfj;
        const seen = new Set();
        for (const [index, {request, response}] of grid.rows.entries()) {
            const exactIn = request.kind === 'EXACT_IN';
            const route = response.routes[0], edge = (exactIn ? route.path : route).edges[0];
            if (edge.pool_id !== poolId) continue;
            assert.deepEqual(snapshot.reference, response.snapshotRef);
            assert(exactIn || request.kind === 'EXACT_OUT');
            const zero = request.sellToken === pool.token0;
            assert.equal(edge.zero_for_one, zero);
            assert.equal(request.sellToken, zero ? pool.token0 : pool.token1);
            assert.equal(request.buyToken, zero ? pool.token1 : pool.token0);
            const method = exactIn ? 'getSwapOut' : 'getSwapIn';
            const specified = exactIn ? request.sellAmount : request.buyAmount;
            const values = (await pair[method](specified, zero)).map(v => v.toString());
            assert.equal(values[exactIn ? 0 : 1], '0', 'partial fill');
            const amount_in = exactIn ? specified : values[0];
            const amount_out = exactIn ? values[1] : specified;
            seen.add(method + zero);
            result.rows.push({index, archive_id: id, report_sha256: reportDigest,
                engine: 'ARCHIVED_LFJ_PAIR_GETTERS_EVM', amount_in, amount_out,
                proof: {archive_sha256: archiveDigest, prestate_sha256: sourceDigest,
                    runtime_sha256: s.implementation_code_sha256, clone_sha256: s.code_sha256,
                    state_source: 'PARSER_PROJECTED_PARAMETERS_BINS_TREE_MATCHED_TO_ARCHIVED_GETPROOF',
                    bins: s.bins.length, block_hash: s.block_hash, method, zero_for_one: zero, specified, values}});
            assert.equal(amount_in, exactIn ? response.consumedIn : response.requiredSellAmount);
            assert.equal(amount_out, response.grossBuyAmount);
        }
        assert.equal(seen.size, 4);
        assert.equal(result.rows.length, 4);
    });
}

async function main() {
    const [file, directory, output] = process.argv.slice(2);
    const bytes = fs.readFileSync(file);
    const result = {grid_sha256: sha(bytes), rows: [], errors: []};
    try {
        await execute(JSON.parse(bytes), directory, result);
    } catch (error) {
        result.errors.push(error.message);
        throw error;
    } finally {
        fs.writeFileSync(output, JSON.stringify(result, null, 2) + '\n', {flag: 'wx'});
    }
}
module.exports = {withLfjArchive, mapping, packed};
if (require.main === module) main().catch(error => { console.error(error); process.exitCode = 1; });
