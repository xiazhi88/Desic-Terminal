WITH yushang_reviews AS MATERIALIZED (
  SELECT * FROM ai_trade_reviews ORDER BY created_at DESC,id DESC LIMIT ?1
)
SELECT yushang_r.id,yushang_r.episode_id,yushang_r.status,yushang_r.summary,yushang_r.findings_json,yushang_r.suggestions_json,
  CASE
    -- A deleted/rebuilt episode has no current value; preserve the old snapshot.
    WHEN yushang_p.id IS NULL THEN yushang_r.net_pnl
    WHEN yushang_p.status='closed' AND yushang_p.primary_origin<>'exchange'
      AND yushang_r.id='review:' || yushang_p.id || ':' || yushang_r.review_version
      AND EXISTS (
        SELECT 1 FROM ai_domain_events yushang_d
        WHERE yushang_d.episode_id=yushang_r.episode_id AND yushang_d.event_type='episode_closed'
          AND json_extract(CASE WHEN json_valid(yushang_d.payload_json) THEN yushang_d.payload_json END,'$.reviewId')=yushang_r.id
          AND yushang_d.account_id=yushang_p.account_id AND yushang_d.inst_id=yushang_p.inst_id
          AND COALESCE(json_extract(CASE WHEN json_valid(yushang_d.payload_json) THEN yushang_d.payload_json END,'$.environment'),yushang_p.environment)=yushang_p.environment
      ) AND NOT EXISTS (
        SELECT 1 FROM ai_domain_events yushang_d
        WHERE yushang_d.episode_id=yushang_r.episode_id AND yushang_d.event_type='episode_closed'
          AND json_extract(CASE WHEN json_valid(yushang_d.payload_json) THEN yushang_d.payload_json END,'$.reviewId')=yushang_r.id
          AND (yushang_d.account_id IS NOT yushang_p.account_id OR yushang_d.inst_id IS NOT yushang_p.inst_id
            OR COALESCE(json_extract(CASE WHEN json_valid(yushang_d.payload_json) THEN yushang_d.payload_json END,'$.environment'),yushang_p.environment)<>yushang_p.environment)
      ) AND NOT EXISTS (
        -- Legacy episode IDs omit account/environment. Check exact same-opening
        -- candidates (not similarity) to veto collisions, never to link a review.
        SELECT 1 FROM okx_fills yushang_f
        WHERE yushang_f.okx_ts=yushang_p.open_time AND yushang_f.inst_id=yushang_p.inst_id
          AND (yushang_f.account_id<>yushang_p.account_id OR yushang_f.environment<>yushang_p.environment)
          AND (yushang_f.pos_side=yushang_p.episode_side OR COALESCE(yushang_f.pos_side,'net')='net')
      )
    THEN yushang_p.net_pnl
  END,
  yushang_r.created_at,yushang_r.updated_at
FROM yushang_reviews yushang_r LEFT JOIN position_episodes yushang_p ON yushang_p.id=yushang_r.episode_id
ORDER BY yushang_r.created_at DESC,yushang_r.id DESC
