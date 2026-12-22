// Node --experimental-strip-types. No IPC, credentials, transport or app database.
import { strict as yushangAssert } from 'node:assert';
import { yushangBuildReplay, yushangParseDiagnostics, yushangDecodeDiagnostics, YUSHANG_MAX_BYTES } from '../src/lib/yushangReplay.ts';
import { yushangComplete, yushangMissingSeries } from '../src/lib/yushangStartup.ts';

const yushangScope = { account: 'account-1', environment: 'demo', symbol: 'X-USDT-SWAP' };
const yushangBase = { schema: 'desic-diagnostics/1', version: 'test', fromMs: 0, toMs: 100, createdAt: 101, symbol: '', sections: ['attempt', 'order', 'fill', 'review', 'kline'], truncated: false };
const yushangEvents = [
  { ...yushangScope, kind:'fill', closing:true, atMs:15, order:'ref-2', pnl:0, fee:-0.1 },
  { ...yushangScope, kind:'order', atMs:10, algo:'ref-2' },
  { ...yushangScope, kind:'attempt', atMs:11, status:'rejected', op:'amend_order', code:'51503' },
  { ...yushangScope, kind:'review', atMs:20, net:-0.1, officialNet:-5.2, pnl:-5, fee:-0.2, funding:0, penalty:0 },
  { kind:'kline', atMs:30, elapsedMs:200, scanMs:50, fetchMs:130, writeMs:20, requests:1, invalid:0, missing:0 },
  { ...yushangScope, environment:'live', kind:'fill', closing:true, atMs:35, order:'ref-2' },
];
const yushangString = JSON.stringify({...yushangBase, events:yushangEvents});
const yushangParsed = yushangParseDiagnostics(yushangString);
const yushangReplay = yushangBuildReplay(yushangParsed);
yushangAssert.deepEqual(yushangReplay.steps.map(yushangStep=>yushangStep.event.atMs),[10,11,15,20,30,35]);
const yushangFinding = (yushangIndex,yushangCode)=>yushangReplay.steps[yushangIndex].findings.find(yushangItem=>yushangItem.code===yushangCode);
yushangAssert.ok(yushangFinding(1,'amend_rejected'));
const yushangAudit = yushangBuildReplay(yushangParseDiagnostics(JSON.stringify({...yushangBase,events:[
  {...yushangScope,kind:'attempt',atMs:10,status:'unknown',op:'amend_order',attached:true,transport:'ws'},
  {...yushangScope,kind:'attempt',atMs:11,status:'accepted',op:'amend_algo_order',attached:true},
]})));
yushangAssert.deepEqual(yushangAudit.steps[0].findings.map(yushangItem=>yushangItem.code),['amend_attachment','amend_unconfirmed']);
yushangAssert.deepEqual(yushangAudit.steps[1].findings,[]);
yushangAssert.equal(yushangFinding(2,'attribution_unrecorded').relatedStep,1);
yushangAssert.ok(yushangFinding(2,'fee_only'));
yushangAssert.equal(yushangFinding(3,'net_official_difference').expected,-5.2);
yushangAssert.ok(yushangFinding(4,'startup_timing'));
yushangAssert.equal(yushangFinding(5,'attribution_unrecorded').relatedStep,undefined);
yushangAssert.ok(yushangFinding(5,'fields_unrecorded'));
yushangAssert.equal(JSON.stringify(yushangParsed),yushangString);
for(const yushangInput of [
  '{', yushangString.replace('"atMs":10','"atMs":15,"atMs":10'),yushangString.replace('"pnl":0','"pnl":"0"'),
  JSON.stringify({...yushangParsed, unknown:'test'}),JSON.stringify({...yushangParsed, toMs:32*86400000}),
  JSON.stringify({...yushangParsed, sections:['attempt']}), JSON.stringify({...yushangParsed, symbol:'Y-USDT-SWAP'}),
  JSON.stringify({...yushangParsed, events:[{kind:'fill',atMs:0,request_json:'test'}]}),
]) yushangAssert.throws(()=>yushangParseDiagnostics(yushangInput));
yushangAssert.throws(()=>yushangDecodeDiagnostics(new Uint8Array(YUSHANG_MAX_BYTES+1)));
yushangAssert.throws(()=>yushangDecodeDiagnostics(new Uint8Array([0xff,0xff])));

const yushangSymbols=Array.from({length:10},(_,yushangIndex)=>`X${yushangIndex}-USDT-SWAP`);
const yushangFull=yushangSymbols.map(yushangSymbol=>({symbol:yushangSymbol,interval:'1m',status:'complete',missing:0,invalid:0,existing:43201,expected:43201}));
const yushangGate=yushangRows=>yushangRows.every(yushangComplete) && yushangMissingSeries(yushangSymbols,['1m'],yushangRows).length===0;
yushangAssert.ok(yushangGate([...yushangFull].reverse()));
for(const yushangRows of [[],yushangFull.slice(1),[...yushangFull.slice(1),yushangFull[1]]]) yushangAssert.ok(!yushangGate(yushangRows));
for(const yushangDelta of [{invalid:1},{missing:1},{existing:43200},{status:'failed'},{interval:'1H'},{expected:0,existing:0}]) {
  yushangAssert.ok(!yushangGate([{...yushangFull[0],...yushangDelta},...yushangFull.slice(1)]));
}
console.log('PASS: read-only timeline, scope, differences, malformed inputs, startup gate');
