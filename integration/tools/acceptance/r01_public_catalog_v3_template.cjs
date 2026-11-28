#!/usr/bin/env node
'use strict';
// Export original V3 Pool template plus compiler-derived immutable references.
// This is a code template identity, never one runtime hash for all pools.
const fs=require('node:fs'),path=require('node:path'),assert=require('node:assert/strict'),crypto=require('node:crypto');
const ROOT=path.resolve(__dirname,'../../..'),BASE=path.join(ROOT,'integration/test/source/deployment-catalog');
const sha=b=>crypto.createHash('sha256').update(b).digest('hex');
const {compileStandardHeap}=require('./r01_public_catalog_sources.cjs');
const compilerPath=path.join(ROOT,'integration/artifacts/local/r01-public-compilers/soljson-v0.7.6+commit.7338295f.js');

function compilePoolTemplate(standardInput) {
  const compilerDigest = sha(fs.readFileSync(compilerPath));
  assert.equal(compilerDigest, 'b94e69dfb056b3e26080f805ab43b668afbc0ac70bf124bfb7391ecfc0172ad2', 'V3_TEMPLATE_COMPILER_SHA256');
  const compiler = require(compilerPath);
  const wrapper = require(path.join(ROOT, 'integration/.runtime/stable-reference/node_modules/solc/wrapper.js'))(compiler);
  assert.equal(wrapper.version(), '0.7.6+commit.7338295f.Emscripten.clang');
  const input = structuredClone(standardInput);
  const pool = 'contracts/UniswapV3Pool.sol';
  const noDelegate = 'contracts/NoDelegateCall.sol';
  assert(input.sources[pool] && input.sources[noDelegate]);
  input.settings.outputSelection = {
    [pool]: { '': ['ast'], UniswapV3Pool: ['abi', 'evm.deployedBytecode', 'metadata'] },
    [noDelegate]: { '': ['ast'] },
  };
  const compiled = JSON.parse(compileStandardHeap(compiler, JSON.stringify(input)));
  assert(!(compiled.errors || []).some(error => error.severity === 'error'), JSON.stringify(compiled.errors));
  const contract = compiled.contracts[pool].UniswapV3Pool;
  const bytecode = contract.evm.deployedBytecode;
  const declarations = {};
  function walk(node, file) {
    if (!node || typeof node !== 'object') return;
    if (node.nodeType === 'VariableDeclaration' && bytecode.immutableReferences[node.id]) {
      declarations[node.id] = { name: node.name, type: node.typeDescriptions.typeString, source: file, src: node.src };
    }
    for (const value of Object.values(node)) {
      if (Array.isArray(value)) value.forEach(child => walk(child, file));
      else walk(value, file);
    }
  }
  for (const [file, output] of Object.entries(compiled.sources)) walk(output.ast, file);
  assert.deepEqual(Object.keys(declarations).sort(), Object.keys(bytecode.immutableReferences).sort());
  const template = {
    compiler: wrapper.version(),
    compiler_sha256: compilerDigest,
    settings: input.settings,
    standard_json_input_sha256: sha(JSON.stringify(input)),
    deployedBytecode: '0x' + bytecode.object,
    runtime_template_sha256: sha(Buffer.from(bytecode.object, 'hex')),
    immutableReferences: bytecode.immutableReferences,
    immutableDeclarations: declarations,
    metadata: JSON.parse(contract.metadata),
    abi: contract.abi,
  };
  const sourcePins = Object.fromEntries(Object.entries(input.sources).map(([name, source]) => [name, sha(source.content)]));
  return { template, sourcePins };
}

function main() {
  const file = path.join(BASE, 'verified-source-inputs/ethereum-uniswap-v3.json');
  const sourceBytes = fs.readFileSync(file);
  const {template, sourcePins} = compilePoolTemplate(JSON.parse(sourceBytes).stdJsonInput);
  const npmPath = path.join(ROOT, 'integration/.runtime/v3-sdk-oracle/node_modules/@uniswap/v3-core/artifacts/contracts/UniswapV3Pool.sol/UniswapV3Pool.json');
  const npmBytes = fs.readFileSync(npmPath);
  assert.equal(template.deployedBytecode, JSON.parse(npmBytes).deployedBytecode, 'OFFICIAL_NPM_POOL_TEMPLATE_EXACT');
  const output = {
    schema_version: 1,
    protocol: 'uniswap-v3',
    artifact: 'UniswapV3Pool',
    ...template,
    source_input: { path: path.relative(ROOT, file), sha256: sha(sourceBytes) },
    official_npm_artifact: { path: path.relative(ROOT, npmPath), sha256: sha(npmBytes) },
    source_pins: sourcePins,
    matching_policy: 'Match every byte including metadata; only these compiler-declared zero immutable slots may bind per pool. Enforce repeated values and typed factory/token/fee/tickSpacing/maxLiquidityPerTick/self-address bindings. Preserve actual per-pool runtime hash.',
    cache_identity: ['chain_key','factory','runtime_template_sha256','pool_address','typed_immutable_bindings','actual_runtime_sha256'],
    single_runtime_hash_for_all_pools: false,
  };
  const directory = path.join(BASE, 'v3-pool-template');
  fs.mkdirSync(directory, { recursive: true });
  const outputPath = path.join(directory, 'template.json');
  fs.writeFileSync(outputPath, JSON.stringify(output, null, 2) + '\n', { flag: 'wx' });
  fs.writeFileSync(path.join(directory, 'official-npm-artifact.json'), npmBytes, { flag: 'wx' });
  console.log(JSON.stringify({
    path: outputPath,
    template_sha256: output.runtime_template_sha256,
    immutable_fields: Object.values(template.immutableDeclarations).map(declaration => declaration.name),
  }, null, 2));
}

module.exports = { compilePoolTemplate };
if (require.main === module) main();
