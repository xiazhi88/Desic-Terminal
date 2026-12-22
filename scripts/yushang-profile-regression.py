"""Offline regression for the shipped Profile SQL. Fixtures use SQLite :memory: only."""
from pathlib import Path
import json
import re
import sqlite3
import unittest

YUSHANG_SRC = Path(__file__).resolve().parents[1] / 'src-tauri' / 'src'
YUSHANG_SQL = YUSHANG_SRC / 'ai_automation'
YUSHANG_NOW = 2_000_000_000_000
YUSHANG_SINCE = YUSHANG_NOW - 30 * 86_400_000
YUSHANG_BTC = 'BTC-USDT-SWAP'


def yushang_table(yushang_source, yushang_name):
    return re.search(rf'CREATE TABLE IF NOT EXISTS {yushang_name} \(.*?\);', yushang_source, re.S)[0]


class YushangProfileRegression(unittest.TestCase):
    def setUp(self):
        self.yushang_db = sqlite3.connect(':memory:')
        self.addCleanup(self.yushang_db.close)
        self.yushang_db.row_factory = sqlite3.Row
        yushang_lib = (YUSHANG_SRC / 'lib.rs').read_text()
        yushang_ai = (YUSHANG_SRC / 'ai_automation.rs').read_text()
        for yushang_name in ('okx_orders', 'okx_fills', 'trade_execution_attempts', 'trade_opportunities', 'position_episodes', 'position_episode_events'):
            self.yushang_db.executescript(yushang_table(yushang_lib, yushang_name))
        for yushang_name in ('ai_agent_runs', 'ai_trade_reviews', 'ai_domain_events'):
            self.yushang_db.executescript(yushang_table(yushang_ai, yushang_name))
        for yushang_index in ('idx_okx_fills_order', 'idx_position_episode_events_episode', 'idx_position_episode_events_fill'):
            self.yushang_db.executescript(re.search(rf'CREATE INDEX IF NOT EXISTS {yushang_index}\s+ON .*?;', yushang_lib, re.S)[0])
        self.yushang_apply_schema()
        for yushang_run, yushang_profile in [('entry', 'first'), ('close', 'first'), ('bot', 'second')]:
            self.yushang_db.execute('''INSERT INTO ai_agent_runs(id,profile_id,trigger_type,status,started_at,created_at,updated_at)
                VALUES (?,?,'schedule','completed',0,0,0)''', (yushang_run, yushang_profile))

    def yushang_apply_schema(self):
        self.yushang_db.executescript((YUSHANG_SQL / 'yushang_profile_schema.sql').read_text())

    def yushang_fill(self, yushang_bill, yushang_ord=None, *, yushang_run=None, yushang_opportunity=None,
                     yushang_kind='5', yushang_pnl='0', yushang_fee='-0.1', yushang_trade=None,
                     yushang_raw=None, yushang_account='account', yushang_env='demo', yushang_inst=YUSHANG_BTC,
                     yushang_ts=YUSHANG_NOW, yushang_operator='user'):
        self.yushang_db.execute('''INSERT INTO okx_fills(account_id,environment,bill_id,ord_id,trade_id,inst_id,inst_type,
            sub_type,fill_pnl,fee,fee_ccy,agent_run_id,opportunity_id,operator,okx_ts,synced_at,raw_json)
            VALUES (?,?,?,?,?,?,'SWAP',?,?,?,'USDT',?,?,?,?,?,?)''',
            (yushang_account, yushang_env, yushang_bill, yushang_ord, yushang_trade, yushang_inst,
             yushang_kind, yushang_pnl, yushang_fee, yushang_run, yushang_opportunity, yushang_operator,
             yushang_ts, YUSHANG_NOW, json.dumps(yushang_raw or {})))

    def yushang_execution(self, yushang_key='execution', yushang_attach='attached', *, yushang_run='entry',
                          yushang_status='accepted', yushang_env='demo', yushang_inst=YUSHANG_BTC,
                          yushang_operator='ai', yushang_order='entry-order', yushang_request=None):
        self.yushang_db.execute('''INSERT INTO trade_execution_attempts(execution_key,agent_run_id,account_id,environment,
            operation,client_order_id,order_id,status,request_json,created_at,updated_at)
            VALUES (?,?,'account',?,'place_order',?,?,?,?,0,0)''',
            (yushang_key, yushang_run, yushang_env, 'client-' + yushang_key, yushang_order, yushang_status,
             yushang_request if yushang_request is not None else json.dumps({'instId': yushang_inst, 'operator': yushang_operator,
               'attachAlgoOrds': [{'attachAlgoClOrdId': yushang_attach}]})))

    def yushang_order(self, yushang_id, yushang_raw, *, yushang_parent=False, yushang_client=None, yushang_run=None):
        self.yushang_db.execute('''INSERT INTO okx_orders(account_id,environment,ord_id,cl_ord_id,inst_id,inst_type,
            source_endpoint,agent_run_id,raw_json,synced_at) VALUES ('account','demo',?,?,?,'SWAP',?,?,?,0)''',
            (yushang_id, yushang_client, YUSHANG_BTC, 'orders-algo-history' if yushang_parent else 'orders-history',
             yushang_run, json.dumps(yushang_raw)))

    def yushang_query(self, yushang_name, *yushang_params):
        return self.yushang_db.execute((YUSHANG_SQL / f'yushang_profile_{yushang_name}.sql').read_text(), yushang_params).fetchall()

    def yushang_fills(self):
        return self.yushang_query('fills', YUSHANG_SINCE, YUSHANG_NOW)

    def test_attached_from_wire_snapshot_and_child_order(self):
        self.yushang_execution()
        self.yushang_execution('bad-json', yushang_request='{')
        self.yushang_execution('bad-member', yushang_request='{"instId":"BTC-USDT-SWAP","attachAlgoOrds":["no",null,{},5]}')
        self.yushang_order('algo', {'ordId': 'child-a'}, yushang_parent=True, yushang_client='attached')
        self.yushang_order('child-b', {'algoId': 'algo'})
        self.yushang_fill('open', 'entry-order', yushang_kind='3')
        self.yushang_fill('close-a', 'child-a', yushang_pnl='-2', yushang_trade='one')
        self.yushang_fill('close-b', 'child-b', yushang_pnl='0', yushang_fee='0.03', yushang_trade='two')
        self.yushang_fill('close-c', 'child-b', yushang_pnl='1', yushang_fee='-0.02', yushang_trade='three')
        self.yushang_fill('manual-same-time', 'manual')
        self.yushang_fill('demo-id-in-live', 'child-a', yushang_env='live', yushang_raw={'algoClOrdId': 'attached'})
        self.yushang_fill('different-symbol', 'child-a', yushang_inst='ETH-USDT-SWAP', yushang_raw={'algoClOrdId': 'attached'})
        self.yushang_fill('different-account', 'child-a', yushang_account='other', yushang_raw={'algoClOrdId': 'attached'})
        self.yushang_fill('old', 'child-a', yushang_ts=YUSHANG_SINCE - 1)
        self.yushang_fill('future', 'child-a', yushang_ts=YUSHANG_NOW + 1)
        yushang_result = self.yushang_fills()
        self.assertEqual({yushang_row['bill_id'] for yushang_row in yushang_result}, {'open', 'close-a', 'close-b', 'close-c'})
        self.assertTrue(all(yushang_row['profile_id'] == 'first' and not yushang_row['yushang_conflict'] for yushang_row in yushang_result))
        self.assertAlmostEqual(sum(float(yushang_row['fill_pnl']) + float(yushang_row['fee']) for yushang_row in yushang_result), -1.19)

    def test_opportunity_scope_and_attached_ambiguity_excludes_other_bots(self):
        self.yushang_execution()
        self.yushang_execution('manual', yushang_run=None, yushang_operator='user')
        self.yushang_fill('collision', 'child', yushang_raw={'algoClOrdId': 'attached'})
        self.yushang_fill('other-bot', 'child', yushang_run='bot', yushang_raw={'algoClOrdId': 'attached'})
        self.yushang_db.execute('''INSERT INTO trade_opportunities(id,account_id,environment,inst_id,td_mode,intent,
            direction,ticket_mode,action,order_type,size,reason,origin_type,agent_run_id,status,created_at,updated_at)
            VALUES ('opportunity','account','demo',?,'cross','close','long','close','sell','market','1','fixture','ai','close','executed',0,0)''', (YUSHANG_BTC,))
        self.yushang_fill('opportunity', yushang_opportunity='opportunity')
        self.yushang_fill('cross-account-opportunity', yushang_opportunity='opportunity', yushang_account='different')
        self.yushang_fill('bot-only', yushang_run='bot')
        yushang_result = {(yushang_row['bill_id'], yushang_row['profile_id']): yushang_row['yushang_conflict'] for yushang_row in self.yushang_fills()}
        self.assertEqual(yushang_result, {('collision','first'): 1, ('other-bot','first'): 1, ('other-bot','second'): 1,
                                         ('opportunity','first'): 0, ('bot-only','second'): 0})

    def test_late_acceptance_and_schema_reentry_without_triggers(self):
        self.yushang_execution(yushang_status='submitting')
        self.yushang_fill('pending', 'child', yushang_raw={'attachAlgoClOrdId': 'attached'})
        self.assertEqual(self.yushang_fills(), [])
        self.yushang_db.execute("UPDATE trade_execution_attempts SET status='accepted'")
        self.yushang_apply_schema()
        self.assertEqual(self.yushang_db.execute("SELECT name FROM sqlite_master WHERE type IN ('trigger','view') AND name LIKE 'yushang%'").fetchall(), [])
        yushang_changes = self.yushang_db.total_changes
        self.assertEqual(len(self.yushang_fills()), 1)
        self.assertEqual(self.yushang_db.total_changes, yushang_changes)
        self.yushang_db.execute("UPDATE trade_execution_attempts SET request_json=json_set(request_json,'$.attachAlgoOrds[0].attachAlgoClOrdId','different')")
        self.assertEqual(self.yushang_fills(), [])

    def test_missing_and_true_zero_values_are_distinct_as_are_duplicate_bills(self):
        self.yushang_fill('null', yushang_run='entry', yushang_pnl=None)
        self.yushang_fill('bad', yushang_run='entry', yushang_pnl='0oops', yushang_fee='')
        self.yushang_fill('zero', yushang_run='entry', yushang_pnl='0', yushang_fee='0')
        self.yushang_fill('missing-time', yushang_run='entry', yushang_ts=None)
        self.yushang_fill('dup-a', 'ord', yushang_run='entry', yushang_trade='same')
        self.yushang_fill('dup-b', 'ord', yushang_trade='same')
        yushang_rows = {yushang_row['bill_id']: yushang_row for yushang_row in self.yushang_fills()}
        self.assertIsNone(yushang_rows['null']['fill_pnl'])
        self.assertEqual(yushang_rows['bad']['fill_pnl'], '0oops')
        self.assertEqual(yushang_rows['bad']['fee'], '')
        self.assertEqual(yushang_rows['zero']['fill_pnl'], '0')
        self.assertIsNone(yushang_rows['missing-time']['okx_ts'])
        self.assertEqual(yushang_rows['dup-a']['yushang_duplicate'], 1)
        self.assertNotIn('dup-b', yushang_rows)

    def yushang_episode(self, yushang_id='episode', yushang_net='-2', yushang_status='closed'):
        self.yushang_db.execute('''INSERT INTO position_episodes(id,account_id,environment,exchange,inst_type,inst_id,pos_mode,
            mgn_mode,episode_side,status,primary_origin,open_time,open_qty,max_qty,closed_qty,remaining_qty,net_pnl,created_at,updated_at)
            VALUES (?,'account','demo','okx','SWAP',?,'long_short_mode','cross','long',?,'ai',?,'2','2','2','0',?,0,0)''',
            (yushang_id, YUSHANG_BTC, yushang_status, YUSHANG_NOW, yushang_net))

    def test_episode_evidence_exposes_missing_and_split_closes(self):
        self.yushang_episode()
        self.yushang_fill('opening', yushang_run='entry', yushang_kind='3')
        self.yushang_fill('reduce', yushang_run='close', yushang_kind='5')
        for yushang_bill, yushang_kind, yushang_qty in [('opening','OPEN','2'), ('reduce','REDUCE','1'), ('closing','CLOSE','1')]:
            self.yushang_db.execute('''INSERT INTO position_episode_events(id,episode_id,event_type,origin,bill_id,qty,event_time,source,created_at)
                VALUES (?,'episode',?,'ai',?,?,0,'okx_fills',0)''', (yushang_bill, yushang_kind, yushang_bill, yushang_qty))
        yushang_rows = {yushang_row[5]: tuple(yushang_row[6:]) for yushang_row in self.yushang_query('episode','account','demo',YUSHANG_BTC,'opening')}
        self.assertEqual(yushang_rows, {'OPEN': ('2','opening',YUSHANG_NOW), 'REDUCE': ('1','reduce',YUSHANG_NOW), 'CLOSE': ('1','closing',None)})
        self.yushang_fill('closing', yushang_run='close')
        self.assertEqual(next(yushang_row[8] for yushang_row in self.yushang_query('episode','account','demo',YUSHANG_BTC,'opening') if yushang_row[5]=='CLOSE'), YUSHANG_NOW)
        self.assertEqual(self.yushang_query('episode','different','demo',YUSHANG_BTC,'opening'), [])

    def test_review_list_latest_net_or_snapshot_without_writes(self):
        for yushang_id, yushang_status in [('episode','closed'), ('ambiguous','closed'), ('open','open'), ('scope-unknown','closed')]:
            self.yushang_episode(yushang_id, yushang_status=yushang_status)
        for yushang_id in ('episode', 'ambiguous', 'missing', 'open', 'scope-unknown'):
            self.yushang_db.execute("INSERT INTO ai_trade_reviews(id,episode_id,status,net_pnl,created_at,updated_at) VALUES (?,?,'completed','-0.1',0,0)", (f'review:{yushang_id}:1', yushang_id))
        for yushang_id, yushang_account in [('episode','account'), ('ambiguous','account'), ('ambiguous','other'), ('open','account')]:
            self.yushang_db.execute('''INSERT INTO ai_domain_events(id,event_type,episode_id,account_id,inst_id,payload_json,occurred_at)
                VALUES (?,'episode_closed',?,?,?,?,0)''', (yushang_id + yushang_account, yushang_id, yushang_account, YUSHANG_BTC,
                  json.dumps({'reviewId': f'review:{yushang_id}:1'})))
        yushang_changes = self.yushang_db.total_changes
        self.assertEqual({yushang_row[1]: yushang_row[6] for yushang_row in self.yushang_query('reviews',10)},
                         {'episode': '-2', 'missing': '-0.1', 'ambiguous': None, 'open': None, 'scope-unknown': None})
        self.assertEqual(self.yushang_db.total_changes, yushang_changes)
        self.assertEqual(self.yushang_db.execute('SELECT DISTINCT net_pnl FROM ai_trade_reviews').fetchone()[0], '-0.1')

    def test_query_plan_ranges_historical_fills_and_indexes_attachment(self):
        yushang_sql = (YUSHANG_SQL / 'yushang_profile_fills.sql').read_text()
        yushang_plan = '\n'.join(yushang_row[3] for yushang_row in self.yushang_db.execute('EXPLAIN QUERY PLAN ' + yushang_sql, (YUSHANG_SINCE,YUSHANG_NOW)))
        self.assertIn('yushang_profile_fill_time (okx_ts>? AND okx_ts<?)', yushang_plan)
        self.assertIn('yushang_profile_fill_missing_time', yushang_plan)
        self.assertIn('SEARCH yushang_e USING INDEX yushang_profile_exec_attach_scope', yushang_plan)
        self.assertIn('SEARCH yushang_p USING INDEX yushang_profile_algo_child', yushang_plan)
        self.assertNotRegex(yushang_plan, r'SCAN (yushang_e\b|yushang_p\b|okx_fills\b|trade_execution_attempts\b)')


if __name__ == '__main__':
    unittest.main(verbosity=2)
