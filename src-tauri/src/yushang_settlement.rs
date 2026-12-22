//! Reconcile only records with exchange evidence; never infer a missing loss from a price.
use super::{now_ms, parse_optional_f64, trim_float, Connection, OfficialPositionHistoryRow};
use rusqlite::params;

pub(super) fn yushang_official_net(yushang_row: &OfficialPositionHistoryRow) -> Option<String> {
    if let Some(yushang_value) = yushang_row.realized_pnl.as_deref().map(str::trim) {
        if parse_optional_f64(yushang_value).is_some() {
            return Some(yushang_value.to_owned());
        }
    }
    // With no official net, only a complete breakdown (including explicit zeroes) suffices.
    let yushang_total = [
        &yushang_row.pnl,
        &yushang_row.fee,
        &yushang_row.funding_fee,
        &yushang_row.liq_penalty,
    ]
    .into_iter()
    .try_fold(0.0, |yushang_acc, yushang_field| {
        Some(yushang_acc + parse_optional_f64(yushang_field.as_deref()?)?)
    })?;
    yushang_total.is_finite().then(|| trim_float(yushang_total))
}

pub(super) fn yushang_fill_blanks(
    yushang_db: &mut Connection,
    yushang_account: &str,
    yushang_environment: &str,
    yushang_inst: Option<&str>,
) -> Result<usize, String> {
    let yushang_tx = yushang_db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|yushang_e| yushang_e.to_string())?;
    let yushang_candidates = {
        let mut yushang_stmt = yushang_tx
            .prepare(
                "SELECT f.bill_id,b.pnl FROM okx_fills f JOIN okx_account_bills b
               ON b.account_id=f.account_id AND b.environment=f.environment AND b.bill_id=f.bill_id
               AND b.inst_id=f.inst_id AND b.ord_id=f.ord_id AND b.trade_id=f.trade_id
               AND b.sub_type=f.sub_type AND b.inst_type=f.inst_type
             WHERE f.account_id=?1 AND f.environment=?2 AND (?3 IS NULL OR f.inst_id=?3)
               AND f.inst_type='SWAP' AND f.inst_id LIKE '%-USDT-SWAP' AND b.ccy='USDT'
               AND f.ord_id<>'' AND f.trade_id<>'' AND b.bill_type='2' AND b.sub_type IN ('5','6')
               AND NULLIF(TRIM(f.fill_pnl),'') IS NULL AND NULLIF(TRIM(b.pnl),'') IS NOT NULL",
            )
            .map_err(|yushang_e| yushang_e.to_string())?;
        let yushang_rows = yushang_stmt
            .query_map(
                params![yushang_account, yushang_environment, yushang_inst],
                |yushang_row| {
                    Ok((
                        yushang_row.get::<_, String>(0)?,
                        yushang_row.get::<_, String>(1)?,
                    ))
                },
            )
            .map_err(|yushang_e| yushang_e.to_string())?;
        yushang_rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|yushang_e| yushang_e.to_string())?
    };
    let mut yushang_changed = 0;
    for (yushang_bill, yushang_value) in yushang_candidates {
        if parse_optional_f64(&yushang_value).is_some() {
            yushang_changed+=yushang_tx.execute(
                "UPDATE okx_fills SET fill_pnl=?4 WHERE account_id=?1 AND environment=?2 AND bill_id=?3 AND NULLIF(TRIM(fill_pnl),'') IS NULL",
                params![yushang_account,yushang_environment,yushang_bill,yushang_value.trim()]
            ).map_err(|yushang_e|yushang_e.to_string())?;
        }
    }
    yushang_tx
        .commit()
        .map_err(|yushang_e| yushang_e.to_string())?;
    Ok(yushang_changed)
}

// Called inside V1's existing startup transaction. A previous release might have left
// an opening fee in net_pnl. Never rematch by time alone, or edit review text/audit.
pub(super) fn yushang_repair_linked_net(yushang_conn: &Connection) -> Result<(), String> {
    const YUSHANG_KEY: &str = "yushang-linked-net-v1";
    let yushang_done: bool = yushang_conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM local_data_migrations WHERE id=?1)",
            [YUSHANG_KEY],
            |yushang_row| yushang_row.get(0),
        )
        .map_err(|yushang_error| yushang_error.to_string())?;
    if yushang_done {
        return Ok(());
    }
    let mut yushang_query = yushang_conn
        .prepare(
            "SELECT e.id,h.realized_pnl FROM position_episodes e
             JOIN okx_position_history h ON h.account_id=e.account_id AND h.environment=e.environment
               AND h.pos_id=e.exchange_pos_id AND h.inst_id=e.inst_id AND h.okx_utime=e.close_time
             WHERE e.status='closed' AND e.exchange_pos_id<>'' AND e.close_time>0
               AND (CASE WHEN h.pos_side IN ('long','short') THEN h.pos_side ELSE h.direction END)=e.episode_side
               AND h.okx_ctime>0 AND ABS(h.okx_ctime-e.open_time)<=300000
               AND h.realized_pnl IS NOT NULL AND TRIM(h.realized_pnl)<>''
               AND e.net_pnl IS NOT h.realized_pnl
               AND NOT EXISTS (SELECT 1 FROM position_episodes other WHERE other.account_id=e.account_id
                     AND other.environment=e.environment AND other.inst_id=e.inst_id
                     AND other.exchange_pos_id=e.exchange_pos_id AND other.close_time=e.close_time
                     AND other.id<>e.id)",
        )
        .map_err(|yushang_error| yushang_error.to_string())?;
    let yushang_rows = yushang_query
        .query_map([], |yushang_row| {
            Ok((
                yushang_row.get::<_, String>(0)?,
                yushang_row.get::<_, String>(1)?,
            ))
        })
        .map_err(|yushang_error| yushang_error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|yushang_error| yushang_error.to_string())?;
    for (yushang_id, yushang_value) in yushang_rows {
        if parse_optional_f64(&yushang_value).is_some() {
            yushang_conn
                .execute(
                    "UPDATE position_episodes SET net_pnl=?1 WHERE id=?2",
                    params![yushang_value.trim(), yushang_id],
                )
                .map_err(|yushang_error| yushang_error.to_string())?;
        }
    }
    yushang_conn
        .execute(
            "INSERT INTO local_data_migrations(id,applied_at) VALUES (?1,?2)",
            params![YUSHANG_KEY, now_ms()],
        )
        .map_err(|yushang_error| yushang_error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod yushang_tests {
    use super::*;

    #[test]
    fn yushang_only_correct_fully_scoped_history_once() {
        let yushang_db = Connection::open_in_memory().unwrap();
        yushang_db.execute_batch(
            "CREATE TABLE local_data_migrations(id TEXT PRIMARY KEY,applied_at INTEGER);
             CREATE TABLE position_episodes(id TEXT PRIMARY KEY,account_id TEXT,environment TEXT,inst_id TEXT,exchange_pos_id TEXT,episode_side TEXT,open_time INTEGER,close_time INTEGER,status TEXT,net_pnl TEXT);
             CREATE TABLE okx_position_history(account_id TEXT,environment TEXT,inst_id TEXT,pos_id TEXT,pos_side TEXT,direction TEXT,okx_ctime INTEGER,okx_utime INTEGER,realized_pnl TEXT);
             INSERT INTO position_episodes VALUES('a','test','demo','X','pos','long',10,20,'closed','-0.1'),('b','test','live','X','pos','long',10,20,'closed','-0.1');
             INSERT INTO okx_position_history VALUES('test','demo','X','pos','long',NULL,10,20,'-5.2');"
        ).unwrap();
        yushang_repair_linked_net(&yushang_db).unwrap();
        yushang_repair_linked_net(&yushang_db).unwrap();
        let yushang_net = |yushang_id: &str| {
            yushang_db
                .query_row(
                    "SELECT net_pnl FROM position_episodes WHERE id=?1",
                    [yushang_id],
                    |yushang_row| yushang_row.get::<_, String>(0),
                )
                .unwrap()
        };
        assert_eq!(yushang_net("a"), "-5.2");
        assert_eq!(yushang_net("b"), "-0.1");
    }
}
