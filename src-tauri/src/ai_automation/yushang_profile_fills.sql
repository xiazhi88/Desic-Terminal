-- A bounded set of exchange fills is the only monetary input. All joins below
-- use exact identifiers; episode grouping is never an attribution source.
WITH yushang_fills AS MATERIALIZED (
  SELECT * FROM okx_fills WHERE okx_ts>=?1 AND okx_ts<=?2
  UNION ALL
  SELECT * FROM okx_fills INDEXED BY yushang_profile_fill_missing_time WHERE okx_ts IS NULL AND synced_at>=?1 AND synced_at<=?2
    AND (agent_run_id IS NOT NULL OR opportunity_id IS NOT NULL)
), yushang_base AS MATERIALIZED (
  SELECT yushang_f.*,
    CASE WHEN json_valid(yushang_f.raw_json) THEN yushang_f.raw_json END AS yushang_fill_json,
    CASE WHEN json_valid(yushang_o.raw_json) THEN yushang_o.raw_json END AS yushang_order_json,
    yushang_o.agent_run_id AS yushang_order_run,
    yushang_o.opportunity_id AS yushang_order_opportunity,
    yushang_o.execution_key AS yushang_order_execution,
    yushang_o.operator AS yushang_order_operator,
    CASE WHEN yushang_f.sub_type IN ('3','4','206','207','272','273','326','327') THEN 'open'
         WHEN yushang_f.sub_type IN ('5','6','208','209','274','275','328','329') THEN 'close'
         WHEN (yushang_f.pos_side='long' AND yushang_f.side='buy') OR (yushang_f.pos_side='short' AND yushang_f.side='sell') THEN 'open'
         WHEN (yushang_f.pos_side='long' AND yushang_f.side='sell') OR (yushang_f.pos_side='short' AND yushang_f.side='buy') THEN 'close'
    END AS yushang_role
  FROM yushang_fills yushang_f
  LEFT JOIN okx_orders yushang_o ON yushang_o.account_id=yushang_f.account_id
    AND yushang_o.environment=yushang_f.environment AND yushang_o.inst_id=yushang_f.inst_id
    AND yushang_o.ord_id=yushang_f.ord_id
  WHERE yushang_f.inst_type='SWAP' AND yushang_f.inst_id LIKE '%-USDT-SWAP'
), yushang_parent AS MATERIALIZED (
  SELECT yushang_f.account_id,yushang_f.environment,yushang_f.bill_id,yushang_f.inst_id,
     yushang_p.ord_id,yushang_p.cl_ord_id,yushang_p.agent_run_id,yushang_p.opportunity_id,
     yushang_p.execution_key,yushang_p.operator,
     CASE WHEN json_valid(yushang_p.raw_json) THEN yushang_p.raw_json END AS yushang_json
  FROM yushang_base yushang_f
  CROSS JOIN okx_orders yushang_p ON yushang_p.account_id=yushang_f.account_id AND yushang_p.environment=yushang_f.environment
    AND yushang_p.inst_id=yushang_f.inst_id AND yushang_p.ord_id<>yushang_f.ord_id
    AND yushang_p.ord_id IN (CAST(json_extract(yushang_f.yushang_order_json,'$.algoId') AS TEXT),
                             CAST(json_extract(yushang_f.yushang_fill_json,'$.algoId') AS TEXT))
  WHERE yushang_f.yushang_role='close' AND yushang_p.source_endpoint LIKE 'orders-algo%'
  UNION
  SELECT yushang_f.account_id,yushang_f.environment,yushang_f.bill_id,yushang_f.inst_id,
     yushang_p.ord_id,yushang_p.cl_ord_id,yushang_p.agent_run_id,yushang_p.opportunity_id,
     yushang_p.execution_key,yushang_p.operator,
     CASE WHEN json_valid(yushang_p.raw_json) THEN yushang_p.raw_json END
  FROM yushang_base yushang_f
  CROSS JOIN okx_orders yushang_p INDEXED BY yushang_profile_algo_child ON yushang_p.account_id=yushang_f.account_id AND yushang_p.environment=yushang_f.environment
    AND yushang_p.inst_id=yushang_f.inst_id AND yushang_p.ord_id<>yushang_f.ord_id
    AND CAST(json_extract(CASE WHEN json_valid(yushang_p.raw_json) THEN yushang_p.raw_json END,'$.ordId') AS TEXT)=yushang_f.ord_id
  WHERE yushang_f.yushang_role='close' AND yushang_p.source_endpoint LIKE 'orders-algo%'
), yushang_attach_ids AS (
  SELECT yushang_f.account_id,yushang_f.environment,yushang_f.bill_id,yushang_f.inst_id,
    json_extract(yushang_f.yushang_fill_json,'$.attachAlgoClOrdId') AS yushang_id
  FROM yushang_base yushang_f WHERE yushang_role='close'
  UNION
  SELECT account_id,environment,bill_id,inst_id,json_extract(yushang_order_json,'$.attachAlgoClOrdId')
  FROM yushang_base WHERE yushang_role='close'
  UNION
  SELECT account_id,environment,bill_id,inst_id,json_extract(yushang_order_json,'$.algoClOrdId')
  FROM yushang_base WHERE yushang_role='close'
  UNION
  SELECT account_id,environment,bill_id,inst_id,json_extract(yushang_fill_json,'$.algoClOrdId')
  FROM yushang_base WHERE yushang_role='close'
  UNION
  SELECT account_id,environment,bill_id,inst_id,json_extract(yushang_json,'$.attachAlgoClOrdId')
  FROM yushang_parent
  UNION
  SELECT account_id,environment,bill_id,inst_id,json_extract(yushang_json,'$.algoClOrdId') FROM yushang_parent
  UNION
  SELECT account_id,environment,bill_id,inst_id,cl_ord_id FROM yushang_parent
), yushang_candidate_ids AS MATERIALIZED (
  SELECT * FROM yushang_attach_ids WHERE typeof(yushang_id)='text' AND yushang_id<>''
), yushang_attach_scopes AS MATERIALIZED (
  SELECT DISTINCT account_id,environment,inst_id FROM yushang_candidate_ids
), yushang_accepted_attachments AS MATERIALIZED (
  -- Inspect each affected account/environment/instrument once. Parent orders
  -- may predate the fill window, so there is intentionally no attempt-time filter.
  SELECT yushang_s.account_id,yushang_s.environment,yushang_s.inst_id,yushang_e.execution_key,
    CASE WHEN yushang_j.type='object' THEN json_extract(yushang_j.value,'$.attachAlgoClOrdId') END AS yushang_id
  FROM yushang_attach_scopes yushang_s
  CROSS JOIN trade_execution_attempts yushang_e ON yushang_e.account_id=yushang_s.account_id
    AND yushang_e.environment=yushang_s.environment
    AND json_extract(CASE WHEN json_valid(yushang_e.request_json) THEN yushang_e.request_json END,'$.instId')=yushang_s.inst_id
  CROSS JOIN json_each(CASE WHEN json_valid(yushang_e.request_json) THEN yushang_e.request_json END,'$.attachAlgoOrds') yushang_j
  WHERE yushang_e.status='accepted' AND yushang_e.operation='place_order'
    AND json_type(CASE WHEN json_valid(yushang_e.request_json) THEN yushang_e.request_json END,'$.attachAlgoOrds')='array'
), yushang_matches AS MATERIALIZED (
  SELECT DISTINCT yushang_i.account_id,yushang_i.environment,yushang_i.bill_id,yushang_a.execution_key AS yushang_execution_key
  FROM yushang_candidate_ids yushang_i
  JOIN yushang_accepted_attachments yushang_a USING(account_id,environment,inst_id,yushang_id)
), yushang_references AS (
  -- Even conflicting references are retained so their Profiles can show pending.
  SELECT account_id,environment,bill_id,inst_id,agent_run_id,opportunity_id,execution_key FROM yushang_base
  UNION ALL
  SELECT account_id,environment,bill_id,inst_id,yushang_order_run,yushang_order_opportunity,yushang_order_execution FROM yushang_base
  UNION ALL
  SELECT account_id,environment,bill_id,inst_id,agent_run_id,opportunity_id,execution_key FROM yushang_parent
  UNION ALL
  SELECT yushang_f.account_id,yushang_f.environment,yushang_f.bill_id,yushang_f.inst_id,NULL,NULL,yushang_m.yushang_execution_key
  FROM yushang_matches yushang_m JOIN yushang_base yushang_f USING(account_id,environment,bill_id)
  UNION ALL
  SELECT yushang_f.account_id,yushang_f.environment,yushang_f.bill_id,yushang_f.inst_id,NULL,NULL,yushang_e.execution_key
  FROM yushang_base yushang_f CROSS JOIN trade_execution_attempts yushang_e
    ON yushang_e.account_id=yushang_f.account_id AND yushang_e.environment=yushang_f.environment
    AND yushang_e.order_id=yushang_f.ord_id AND yushang_e.status='accepted'
  WHERE yushang_e.operation IN ('place_order','place_algo_order','close_position')
    AND json_extract(CASE WHEN json_valid(yushang_e.request_json) THEN yushang_e.request_json END,'$.instId')=yushang_f.inst_id
), yushang_evidence AS (
  SELECT yushang_r.account_id,yushang_r.environment,yushang_r.bill_id,
    NULLIF(yushang_r.agent_run_id,'') AS yushang_direct,
    NULLIF(yushang_o.agent_run_id,'') AS yushang_opportunity,
    NULLIF(yushang_e.agent_run_id,'') AS yushang_execution,
    NULLIF(yushang_eo.agent_run_id,'') AS yushang_execution_opportunity,
    CASE WHEN (yushang_o.id IS NOT NULL AND yushang_o.origin_type IN ('manual','strategy','system') AND NULLIF(yushang_o.agent_run_id,'') IS NULL)
      OR (yushang_e.execution_key IS NOT NULL AND json_extract(CASE WHEN json_valid(yushang_e.request_json) THEN yushang_e.request_json END,'$.operator') IN ('user','strategy','system'))
      OR (yushang_eo.id IS NOT NULL AND yushang_eo.origin_type IN ('manual','strategy','system') AND NULLIF(yushang_eo.agent_run_id,'') IS NULL)
      THEN 1 ELSE 0 END AS yushang_foreign
  FROM yushang_references yushang_r
  LEFT JOIN trade_opportunities yushang_o ON yushang_o.id=yushang_r.opportunity_id AND yushang_o.account_id=yushang_r.account_id
    AND yushang_o.environment=yushang_r.environment AND yushang_o.inst_id=yushang_r.inst_id
  LEFT JOIN trade_execution_attempts yushang_e ON yushang_e.execution_key=yushang_r.execution_key AND yushang_e.account_id=yushang_r.account_id
    AND yushang_e.environment=yushang_r.environment AND yushang_e.status='accepted'
    AND json_extract(CASE WHEN json_valid(yushang_e.request_json) THEN yushang_e.request_json END,'$.instId')=yushang_r.inst_id
  LEFT JOIN trade_opportunities yushang_eo ON yushang_eo.id=yushang_e.opportunity_id AND yushang_eo.account_id=yushang_r.account_id
    AND yushang_eo.environment=yushang_r.environment AND yushang_eo.inst_id=yushang_r.inst_id
  WHERE yushang_r.agent_run_id IS NOT NULL OR yushang_r.opportunity_id IS NOT NULL OR yushang_r.execution_key IS NOT NULL
), yushang_run_ids AS MATERIALIZED (
  SELECT account_id,environment,bill_id,yushang_direct AS yushang_run FROM yushang_evidence WHERE yushang_direct IS NOT NULL
  UNION
  SELECT account_id,environment,bill_id,yushang_opportunity FROM yushang_evidence WHERE yushang_opportunity IS NOT NULL
  UNION
  SELECT account_id,environment,bill_id,yushang_execution FROM yushang_evidence WHERE yushang_execution IS NOT NULL
  UNION
  SELECT account_id,environment,bill_id,yushang_execution_opportunity FROM yushang_evidence WHERE yushang_execution_opportunity IS NOT NULL
), yushang_run_counts AS (
  SELECT account_id,environment,bill_id,COUNT(*) AS yushang_count FROM yushang_run_ids GROUP BY account_id,environment,bill_id
), yushang_foreign_keys AS (
  SELECT account_id,environment,bill_id FROM yushang_evidence WHERE yushang_foreign=1
  UNION
  SELECT account_id,environment,bill_id FROM yushang_parent WHERE operator IN ('strategy','system')
), yushang_match_counts AS (
  SELECT account_id,environment,bill_id,COUNT(*) AS yushang_count FROM yushang_matches GROUP BY account_id,environment,bill_id
), yushang_parent_counts AS (
  SELECT account_id,environment,bill_id,COUNT(*) AS yushang_count FROM yushang_parent GROUP BY account_id,environment,bill_id
)
SELECT yushang_run.profile_id, yushang_f.account_id,yushang_f.environment,yushang_f.inst_id,yushang_f.bill_id,
  yushang_f.ord_id,yushang_f.trade_id,yushang_f.okx_ts,yushang_f.fill_pnl,yushang_f.fee,yushang_f.fee_ccy,yushang_f.yushang_role,
  CASE WHEN yushang_n.yushang_count<>1 OR COALESCE(yushang_m.yushang_count,0)>1 OR COALESCE(yushang_p.yushang_count,0)>1
    OR yushang_x.bill_id IS NOT NULL OR yushang_f.operator IN ('strategy','system') OR yushang_f.yushang_order_operator IN ('strategy','system')
    OR COALESCE(NULLIF(json_extract(CASE WHEN json_valid(yushang_run.profile_snapshot_json) THEN yushang_run.profile_snapshot_json END,'$.accountId'),''),yushang_f.account_id)<>yushang_f.account_id
    OR COALESCE(NULLIF(json_extract(CASE WHEN json_valid(yushang_run.profile_snapshot_json) THEN yushang_run.profile_snapshot_json END,'$.environment'),''),yushang_f.environment)<>yushang_f.environment
    OR EXISTS (
      SELECT 1 FROM yushang_parent yushang_mismatch
      WHERE yushang_mismatch.account_id=yushang_f.account_id AND yushang_mismatch.environment=yushang_f.environment
        AND yushang_mismatch.bill_id=yushang_f.bill_id
        AND (COALESCE(NULLIF(CAST(json_extract(yushang_f.yushang_order_json,'$.algoId') AS TEXT),''),yushang_mismatch.ord_id)<>yushang_mismatch.ord_id
          OR COALESCE(NULLIF(CAST(json_extract(yushang_f.yushang_fill_json,'$.algoId') AS TEXT),''),yushang_mismatch.ord_id)<>yushang_mismatch.ord_id)
    )
    THEN 1 ELSE 0 END AS yushang_conflict,
  CASE WHEN NULLIF(yushang_f.ord_id,'') IS NOT NULL AND NULLIF(yushang_f.trade_id,'') IS NOT NULL AND EXISTS (
    SELECT 1 FROM okx_fills yushang_dup WHERE yushang_dup.account_id=yushang_f.account_id AND yushang_dup.environment=yushang_f.environment
      AND yushang_dup.inst_id=yushang_f.inst_id AND yushang_dup.ord_id=yushang_f.ord_id AND yushang_dup.trade_id=yushang_f.trade_id
      AND yushang_dup.bill_id<>yushang_f.bill_id
  ) THEN 1 ELSE 0 END AS yushang_duplicate
FROM yushang_run_ids yushang_r
JOIN ai_agent_runs yushang_run ON yushang_run.id=yushang_r.yushang_run
JOIN yushang_base yushang_f USING(account_id,environment,bill_id)
JOIN yushang_run_counts yushang_n USING(account_id,environment,bill_id)
LEFT JOIN yushang_foreign_keys yushang_x USING(account_id,environment,bill_id)
LEFT JOIN yushang_match_counts yushang_m USING(account_id,environment,bill_id)
LEFT JOIN yushang_parent_counts yushang_p USING(account_id,environment,bill_id)
