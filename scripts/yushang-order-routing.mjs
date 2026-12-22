import assert from 'node:assert/strict';
import { build } from 'esbuild';
import { fileURLToPath } from 'node:url';

const yushangRoot = fileURLToPath(new URL('../', import.meta.url));
// Load the actual chart modules without loading their Tauri/OKX transport.
const yushangBundle = await build({
  absWorkingDir: yushangRoot,
  stdin: { contents: `export { buildSharedChartOrderLines } from './src/lib/chartTradeLines';
    export { amendChartOrder } from './src/lib/chartTradeActions';
    export { isOrdinaryPendingOrder, mergePendingAlgoOrders } from './src/lib/pendingOrderClassification';`, resolveDir: yushangRoot },
  bundle: true, platform: 'node', format: 'esm', write: false,
  plugins: [{
    name: 'yushang-offline-order-mock',
    setup(yushangBuilder) {
      yushangBuilder.onResolve({ filter: /^\.\/okx$/ }, () => ({ path: 'yushang-okx', namespace: 'yushang-mock' }));
      yushangBuilder.onLoad({ filter: /.*/, namespace: 'yushang-mock' }, () => ({ contents: `
        const yushangSend = (yushangOperation, yushangRequest) => globalThis.yushangMockOrderTransport(yushangOperation, yushangRequest);
        export const amendOkxOrder = (yushangRequest) => yushangSend('ordinary', yushangRequest);
        export const amendOkxAlgoOrder = (yushangRequest) => yushangSend('strategy', yushangRequest);
        export const cancelOkxOrder = () => { throw new Error('Unexpected cancel'); };
        export const closeOkxPosition = () => { throw new Error('Unexpected close'); };
        export const placeOkxAlgoOrder = () => { throw new Error('Unexpected strategy order'); };
        export const placeOkxOrder = () => { throw new Error('Unexpected ordinary order'); };`, loader: 'js' }));
    },
  }],
});
const { buildSharedChartOrderLines, amendChartOrder, isOrdinaryPendingOrder, mergePendingAlgoOrders } = await import(
  `data:text/javascript;base64,${Buffer.from(yushangBundle.outputFiles[0].text).toString('base64')}`,
);
const yushangRequests = [];
globalThis.yushangMockOrderTransport = (yushangOperation, yushangRequest) => {
  yushangRequests.push({ yushangOperation, yushangRequest });
  return { sCode: '0' };
};
const yushangSymbol = 'MOCK-USDT-SWAP';
const yushangContext = { accountId: 'mock-account', environment: 'demo', defaultInstId: yushangSymbol,
  getInstrument: () => ({ tickSz: '1', lotSz: '1', minSz: '1' }) };
const yushangOrder = { instId: yushangSymbol, ordId: 'ordinary-1', clOrdId: 'dtNormal', isAlgo: false,
  ordType: 'limit', px: '100', state: 'live', side: 'buy', posSide: 'long', sz: '10' };
const yushangAttached = { ...yushangOrder, ordId: 'child-1', clOrdId: 'dtatt1760000000000o',
  algoId: 'algo-1', algoClOrdId: 'dtatt1760000000000o', tpTriggerPx: '120', slTriggerPx: '90' };
const yushangAlgo = { ...yushangAttached, ordType: 'oco', sourceEndpoint: 'orders-algo-pending' };
const yushangDraw = (yushangOrders, yushangAlgoOrders = []) => buildSharedChartOrderLines({
  t: (yushangKey) => yushangKey, symbol: yushangSymbol, positions: [], orders: yushangOrders, algoOrders: yushangAlgoOrders,
});
const yushangEdit = (yushangLine, yushangPrice, yushangOverrides = {}) => amendChartOrder(yushangContext, {
  line: yushangLine, price: yushangPrice, ...yushangOverrides,
});

assert.equal(isOrdinaryPendingOrder(yushangAttached), false);
assert.equal(isOrdinaryPendingOrder({ ...yushangOrder, clOrdId: 'dtatt1760000000000o' }), false);
assert.equal(isOrdinaryPendingOrder(yushangOrder), true);
assert.deepEqual(yushangDraw([yushangAttached]), []);
assert.deepEqual(yushangDraw([{ ...yushangAttached, algoId: undefined, algoClOrdId: undefined }]), []);
assert.deepEqual(mergePendingAlgoOrders([], [yushangAttached], 'mock-account', 'demo'), []);
assert.deepEqual(mergePendingAlgoOrders([yushangAlgo], [{ ...yushangAttached, isAlgo: true, algoId: undefined }], 'mock-account', 'demo'), [yushangAlgo]);
const yushangLines = yushangDraw([yushangOrder, yushangAttached], [yushangAlgo]);
assert.deepEqual(yushangLines.map((yushangLine) => yushangLine.editKind), ['order-price', 'algo-tp', 'algo-sl']);
for (const [yushangLine, yushangPrice] of [[yushangLines[0], 110], [yushangLines[1], 130], [yushangLines[2], 80]]) {
  await yushangEdit(yushangLine, yushangPrice);
}
assert.deepEqual(yushangRequests.map((yushangCall) => yushangCall.yushangOperation), ['ordinary', 'strategy', 'strategy']);
assert.equal(yushangRequests[0].yushangRequest.newPrice, '110');
assert.equal(yushangRequests[0].yushangRequest.ordId, yushangOrder.ordId);
assert.equal(yushangRequests[0].yushangRequest.newSize, undefined);
assert.equal(yushangRequests[1].yushangRequest.newTpTriggerPx, '130');
assert.equal(yushangRequests[1].yushangRequest.newSlTriggerPx, undefined);
assert.equal(yushangRequests[2].yushangRequest.newSlTriggerPx, '80');
assert.equal(yushangRequests[2].yushangRequest.newTpTriggerPx, undefined);
for (const yushangCall of yushangRequests.slice(1)) {
  assert.equal(yushangCall.yushangRequest.algoId, 'algo-1');
  assert.equal(yushangCall.yushangRequest.newSize, undefined);
  assert.match(yushangCall.yushangRequest.executionKey, /^manual:/);
}

for (const yushangConflict of [{ algoId: 'algo-1' }, { algoClientOrderId: 'algo-client-1' },
  { source: 'algo' }, { clientOrderId: 'dtatt1760000000000o' }, { type: 'tp' }, { source: undefined }]) {
  await assert.rejects(yushangEdit({ ...yushangLines[0], ...yushangConflict }, 110), /ordinary limit/);
}
await assert.rejects(yushangEdit({ ...yushangLines[1], editKind: 'algo-sl' }, 80), /explicit price field/);
await assert.rejects(yushangEdit({ ...yushangLines[1], algoId: undefined, algoClientOrderId: undefined, orderId: 'parent-1' }, 120), /strategy order identity/);
await assert.rejects(amendChartOrder({ ...yushangContext, environment: 'live' }, { line: yushangLines[0], price: 110 }), /confirmation/);
assert.equal(yushangRequests.length, 3);

const yushangTrigger = { ...yushangAlgo, algoId: 'algo-2', algoClOrdId: 'algo-client-2', ordType: 'trigger',
  triggerPx: '150', ordPx: '-1', tpTriggerPx: '', slTriggerPx: '' };
assert.equal(yushangDraw([], [{ ...yushangTrigger, triggerPx: '' }]).length, 0);
assert.equal(yushangDraw([], [{ ...yushangTrigger, ordPx: '' }])[0].editable, false);
const [yushangTriggerLine] = yushangDraw([], [yushangTrigger]);
assert.equal(yushangTriggerLine.editKind, 'algo-trigger');
await yushangEdit(yushangTriggerLine, 160);
assert.equal(yushangRequests[3].yushangOperation, 'strategy');
assert.equal(yushangRequests[3].yushangRequest.newTriggerPx, '160');
assert.equal(yushangRequests[3].yushangRequest.newOrdPx, '-1');
assert.equal(yushangDraw([{ ...yushangOrder, state: 'filled' }]).length, 0);
assert.equal(yushangDraw([{ ...yushangOrder, ordType: 'market' }])[0].editable, false);
assert.equal(yushangDraw([{ ...yushangOrder, ordType: 'post_only', state: 'partially_filled' }])[0].editKind, 'order-price');
const yushangParentLines = yushangDraw([{ ...yushangOrder, tpTriggerPx: '120', slTriggerPx: '90' }]);
assert.deepEqual(yushangParentLines.map((yushangLine) => yushangLine.editable), [true, false, false]);
console.log('PASS: shared order routing, exact TP/SL/trigger payloads, stale lines, and live confirmation (mock only)');
