-- Locate an entry by its actual fill, not by the time or symbol of a position.
-- Read only trade events of the matching local episode. An official 'closed'
-- override without locally attributable close fills does not settle the card.
WITH yushang_episodes AS MATERIALIZED (
  SELECT DISTINCT yushang_p.id, yushang_p.status, yushang_p.remaining_qty, yushang_p.open_qty, yushang_p.closed_qty
  FROM position_episode_events yushang_entry
  JOIN position_episodes yushang_p ON yushang_p.id=yushang_entry.episode_id
    AND yushang_p.account_id=?1 AND yushang_p.environment=?2 AND yushang_p.inst_id=?3
  WHERE yushang_entry.bill_id=?4 AND yushang_entry.source='okx_fills' AND yushang_entry.event_type IN ('OPEN','ADD')
)
SELECT yushang_p.id,yushang_p.status,yushang_p.remaining_qty,yushang_p.open_qty,yushang_p.closed_qty,
  yushang_e.event_type,yushang_e.qty,yushang_e.bill_id,yushang_f.okx_ts
FROM yushang_episodes yushang_p
JOIN position_episode_events yushang_e ON yushang_e.episode_id=yushang_p.id
LEFT JOIN okx_fills yushang_f ON yushang_f.account_id=?1 AND yushang_f.environment=?2
  AND yushang_f.inst_id=?3 AND yushang_f.bill_id=yushang_e.bill_id
WHERE yushang_e.source='okx_fills' AND yushang_e.event_type IN ('OPEN','ADD','REDUCE','CLOSE')
