-- Read-path indexes only. No reconciliation writes, projections, or triggers.
CREATE INDEX IF NOT EXISTS yushang_profile_fill_time ON okx_fills(okx_ts);
CREATE INDEX IF NOT EXISTS yushang_profile_fill_missing_time ON okx_fills(synced_at)
  WHERE okx_ts IS NULL AND (agent_run_id IS NOT NULL OR opportunity_id IS NOT NULL);
CREATE INDEX IF NOT EXISTS yushang_profile_algo_child ON okx_orders(account_id, environment, inst_id,
  CAST(json_extract(CASE WHEN json_valid(raw_json) THEN raw_json END, '$.ordId') AS TEXT))
  WHERE source_endpoint LIKE 'orders-algo%';
CREATE INDEX IF NOT EXISTS yushang_profile_exec_order
  ON trade_execution_attempts(account_id, environment, order_id) WHERE status='accepted';
CREATE INDEX IF NOT EXISTS yushang_profile_exec_attach_scope
  ON trade_execution_attempts(account_id, environment,
    json_extract(CASE WHEN json_valid(request_json) THEN request_json END,'$.instId'))
  WHERE status='accepted' AND operation='place_order'
    AND json_type(CASE WHEN json_valid(request_json) THEN request_json END,'$.attachAlgoOrds')='array';
CREATE INDEX IF NOT EXISTS yushang_profile_review_time ON ai_trade_reviews(created_at DESC);
CREATE INDEX IF NOT EXISTS yushang_profile_review_scope ON ai_domain_events(episode_id, event_type);
