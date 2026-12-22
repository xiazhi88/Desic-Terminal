//! Local evidence only. No raw exchange bodies, account configuration, free text or uploads.
use super::{now_ms, open_read_database, parse_optional_f64};
use rusqlite::{params, types::ValueRef, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const YUSHANG_LIMIT: i64 = 1400;
const YUSHANG_BYTES: usize = 4 * 1024 * 1024;
const YUSHANG_WINDOW: i64 = 31 * 86_400_000;
const YUSHANG_READ_ERROR: &str = "无法读取本地诊断数据，请缩短时间范围或稍后重试";
const YUSHANG_EXPIRED: &str = "预览已失效，请重新预览 / Preview expired";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct YushangRequest {
    #[serde(rename = "fromMs")]
    yushang_from: i64,
    #[serde(rename = "toMs")]
    yushang_to: i64,
    #[serde(rename = "symbol")]
    yushang_symbol: String,
    #[serde(rename = "sections")]
    yushang_sections: Vec<String>,
}

struct YushangPreview {
    yushang_ticket: String,
    yushang_created: Instant,
    yushang_content: String,
}

// One short-lived snapshot. Export cannot pass a path, supply bytes or run a second query.
static YUSHANG_PREVIEW: Mutex<Option<YushangPreview>> = Mutex::new(None);

fn yushang_contract(yushang_value: &str) -> bool {
    yushang_value.len() <= 64
        && yushang_value.contains('-')
        && yushang_value.split('-').all(|yushang_part| {
            !yushang_part.is_empty()
                && yushang_part
                    .bytes()
                    .all(|yushang_b| yushang_b.is_ascii_uppercase() || yushang_b.is_ascii_digit())
        })
}

impl YushangRequest {
    fn yushang_validate(&self) -> Result<(), String> {
        if self.yushang_from < 0
            || self.yushang_to <= self.yushang_from
            || self.yushang_to > 253_402_300_799_999
            || self.yushang_to - self.yushang_from > YUSHANG_WINDOW
            || (!self.yushang_symbol.is_empty() && !yushang_contract(&self.yushang_symbol))
            || self.yushang_sections.is_empty()
            || self.yushang_sections.len() > 7
            || self.yushang_sections.iter().collect::<HashSet<_>>().len()
                != self.yushang_sections.len()
            || self
                .yushang_sections
                .iter()
                .any(|yushang_kind| yushang_sql(yushang_kind).is_none())
        {
            return Err("请检查合约、诊断类别和日期，最长 31 天 / Invalid diagnostic scope".into());
        }
        Ok(())
    }
}

// SQL never includes a user-supplied fragment. Never export a run's prompt, response,
// free-form reason, execution key, request/response JSON or a raw error message.
fn yushang_sql(yushang_section: &str) -> Option<&'static str> {
    Some(match yushang_section {
        "attempt" => {
            r#"WITH a AS (
            SELECT updated_at AS atMs,account_id AS account,environment,status,operation AS op,
                   order_id AS remote,client_order_id AS generated,opportunity_id AS opportunity,agent_run_id AS run,
                   CASE WHEN updated_at >= created_at THEN updated_at-created_at END AS elapsedMs,
                   CASE WHEN json_valid(request_json) THEN request_json ELSE '{}' END AS req,
                   CASE WHEN json_valid(response_json) THEN response_json ELSE '{}' END AS res,
                   CASE WHEN json_valid(error) THEN json_extract(error,'$.code')
                        WHEN instr(error,'sCode=51503 ')>0 THEN '51503'
                        WHEN instr(error,'sCode=51603 ')>0 THEN '51603' END AS known_code
            FROM trade_execution_attempts WHERE updated_at BETWEEN ?1 AND ?2),
            timeline AS (
            SELECT atMs,account,environment,status,op,opportunity,run,json_extract(req,'$.instId') AS symbol,
                   CASE WHEN op IN ('place_order','amend_order') THEN COALESCE(NULLIF(remote,''),NULLIF(json_extract(req,'$.ordId'),''),json_extract(res,'$.ordId')) END AS [order],
                   CASE WHEN op='place_order' THEN generated ELSE json_extract(req,'$.clOrdId') END AS client,
                   COALESCE(json_extract(req,'$.algoId'),json_extract(res,'$.algoId'),json_extract(req,'$.attachAlgoOrds[0].attachAlgoId')) AS algo,
                   COALESCE(json_extract(req,'$.attachAlgoOrds[0].attachAlgoClOrdId'),json_extract(req,'$.algoClOrdId'),json_extract(res,'$.algoClOrdId')) AS algoClient,
                   CASE WHEN json_extract(req,'$.attachAlgoOrds[0]') IS NOT NULL OR json_extract(req,'$.clOrdId') LIKE 'dtatt%' THEN 1 END AS attached,
                   COALESCE(known_code,json_extract(res,'$.sCode')) AS code,json_extract(req,'$.operator') AS source,
                   elapsedMs,NULL AS transport
            FROM a WHERE ?3='' OR json_extract(req,'$.instId')=?3
            UNION ALL
            SELECT created_at,account_id,environment,status,operation,opportunity_id,agent_run_id,inst_id,
                   order_id,client_order_id,
                   json_extract(CASE WHEN json_valid(request_json) THEN request_json END,'$.request.algoId'),
                   json_extract(CASE WHEN json_valid(request_json) THEN request_json END,'$.request.algoClOrdId'),
                   CASE WHEN client_order_id LIKE 'dtatt%' THEN 1 END,
                   okx_code,operator,NULL,json_extract(CASE WHEN json_valid(request_json) THEN request_json END,'$.transport')
            FROM trade_audit_events WHERE ((operation='amend_order' AND event_type='order_amend')
                OR (event_type='order_submit' AND operation IN ('place_order','close_position_fallback')
                    AND status='rejected' AND okx_code IN ('51001','51169','51023')))
                AND created_at BETWEEN ?1 AND ?2 AND (?3='' OR inst_id=?3))
            SELECT * FROM timeline ORDER BY atMs DESC LIMIT ?4"#
        }
        "order" => {
            r#"WITH o AS (
             SELECT COALESCE(okx_utime,okx_ctime,synced_at) AS atMs,account_id AS account,environment,inst_id AS symbol,
                 state AS status,ord_type AS op,operator AS source,ord_id,cl_ord_id,opportunity_id AS opportunity,agent_run_id AS run,
                 CASE WHEN json_valid(raw_json) THEN raw_json ELSE '{}' END AS body,
                 CASE WHEN source_endpoint LIKE '%algo%' OR ord_type IN ('oco','conditional','trigger','move_order_stop') THEN 1 ELSE 0 END AS strategy
             FROM okx_orders WHERE COALESCE(okx_utime,okx_ctime,synced_at) BETWEEN ?1 AND ?2 AND (?3='' OR inst_id=?3))
             SELECT atMs,account,environment,symbol,status,op,source,opportunity,run,
                 CASE WHEN strategy THEN json_extract(body,'$.ordId') ELSE ord_id END AS [order],
                 CASE WHEN NOT strategy THEN cl_ord_id END AS client,
                 CASE WHEN strategy THEN ord_id ELSE json_extract(body,'$.algoId') END AS algo,
                 CASE WHEN strategy THEN COALESCE(NULLIF(cl_ord_id,''),json_extract(body,'$.algoClOrdId')) ELSE COALESCE(json_extract(body,'$.algoClOrdId'),json_extract(body,'$.attachAlgoOrds[0].attachAlgoClOrdId')) END AS algoClient,
                 CASE WHEN cl_ord_id LIKE 'dtatt%' OR json_extract(body,'$.attachAlgoOrds[0]') IS NOT NULL THEN 1 END AS attached
             FROM o ORDER BY atMs DESC LIMIT ?4"#
        }
        "fill" => {
            r#"SELECT COALESCE(f.okx_ts,f.synced_at) AS atMs, f.account_id AS account,f.environment,f.inst_id AS symbol,
                    f.ord_id AS [order],f.agent_run_id AS run,r.profile_id AS profile,f.opportunity_id AS opportunity,
                    f.fill_pnl AS pnl,f.fee,f.operator AS source,
                    CASE WHEN f.sub_type IN ('5','6','208','209','274','275','328','329') THEN 1
                         WHEN f.sub_type IN ('3','4','206','207','272','273','326','327') THEN 0
                         WHEN f.pos_side IN ('long','short') AND f.side IN ('buy','sell') THEN (f.pos_side='long')=(f.side='sell') END AS closing
             FROM okx_fills f LEFT JOIN ai_agent_runs r ON r.id=f.agent_run_id
             WHERE COALESCE(f.okx_ts,f.synced_at) BETWEEN ?1 AND ?2 AND (?3='' OR f.inst_id=?3) ORDER BY atMs DESC LIMIT ?4"#
        }
        "episode" => {
            r#"SELECT COALESCE(e.close_time,e.last_fill_time,e.open_time) AS atMs,e.account_id AS account,e.environment,
                    e.inst_id AS symbol,e.id AS episode,e.agent_run_id AS run,e.opportunity_id AS opportunity,
                    e.status,e.status='closed' AS closing,e.primary_origin AS source,
                    CASE WHEN h.pos_id IS NOT NULL THEN h.pnl ELSE e.realized_pnl END AS pnl,
                    e.fees AS fee,e.funding_fee AS funding,e.liq_penalty AS penalty,e.net_pnl AS net,h.realized_pnl AS officialNet
             FROM position_episodes e LEFT JOIN okx_position_history h ON h.account_id=e.account_id AND h.environment=e.environment
               AND h.inst_id=e.inst_id AND h.pos_id=e.exchange_pos_id AND h.okx_utime=e.close_time
             WHERE COALESCE(e.close_time,e.last_fill_time,e.open_time) BETWEEN ?1 AND ?2 AND (?3='' OR e.inst_id=?3) ORDER BY atMs DESC LIMIT ?4"#
        }
        "review" => {
            r#"SELECT r.created_at AS atMs,e.account_id AS account,e.environment,e.inst_id AS symbol,r.episode_id AS episode,
                    r.status,r.net_pnl AS net,h.realized_pnl AS officialNet,e.fees AS fee,e.funding_fee AS funding,e.liq_penalty AS penalty,
                    CASE WHEN h.pos_id IS NOT NULL THEN h.pnl ELSE e.realized_pnl END AS pnl,'review_snapshot' AS source
             FROM ai_trade_reviews r LEFT JOIN position_episodes e ON e.id=r.episode_id AND e.status='closed'
             LEFT JOIN okx_position_history h ON h.account_id=e.account_id AND h.environment=e.environment AND h.inst_id=e.inst_id
               AND h.pos_id=e.exchange_pos_id AND h.okx_utime=e.close_time
             WHERE r.created_at BETWEEN ?1 AND ?2 AND (?3='' OR e.inst_id=?3) ORDER BY atMs DESC LIMIT ?4"#
        }
        "run" => {
            r#"SELECT r.started_at AS atMs,r.id AS run,r.profile_id AS profile,r.status,
                    CASE WHEN r.finished_at>=r.started_at THEN r.finished_at-r.started_at END AS elapsedMs,
                    NULLIF(?3,'') AS symbol, r.trigger_type AS source
             FROM ai_agent_runs r WHERE r.started_at BETWEEN ?1 AND ?2 AND (?3='' OR EXISTS (
                SELECT 1 FROM json_each(CASE WHEN json_valid(r.profile_snapshot_json) THEN r.profile_snapshot_json ELSE '{}' END,'$.symbols') s WHERE s.value=?3))
             ORDER BY atMs DESC LIMIT ?4"#
        }
        "kline" => {
            r#"SELECT started_at AS atMs,symbol,status,expected,missing,invalid,fetched,inserted,
                CASE WHEN finished_at>=started_at THEN finished_at-started_at END AS elapsedMs,
                json_extract(yushang_timing,'$.scanMs') AS scanMs,json_extract(yushang_timing,'$.fetchMs') AS fetchMs,
                json_extract(yushang_timing,'$.writeMs') AS writeMs,json_extract(yushang_timing,'$.requests') AS requests,
                'startup' AS source FROM kline_sync_runs WHERE started_at BETWEEN ?1 AND ?2 AND (?3='' OR symbol=?3)
                AND json_valid(yushang_timing) AND interval='1m' ORDER BY atMs DESC LIMIT ?4"#
        }
        _ => return None,
    })
}

fn yushang_word(yushang_value: &str) -> bool {
    matches!(
        yushang_value,
        "accepted"
            | "rejected"
            | "blocked"
            | "unknown"
            | "confirmed_missing"
            | "confirmed_not_applied"
            | "fallback_accepted"
            | "submitting"
            | "reconciling"
            | "live"
            | "partially_filled"
            | "filled"
            | "canceled"
            | "cancelled"
            | "effective"
            | "partially_effective"
            | "triggered"
            | "order_failed"
            | "open"
            | "closed"
            | "complete"
            | "completed"
            | "partial"
            | "failed"
            | "timeout"
            | "running"
            | "queued"
            | "skipped"
            | "expired"
            | "success"
            | "error"
            | "pending"
            | "executed"
            | "place_order"
            | "close_position_fallback"
            | "place_algo_order"
            | "amend_order"
            | "amend_algo_order"
            | "cancel_order"
            | "cancel_algo_order"
            | "limit"
            | "market"
            | "conditional"
            | "trigger"
            | "oco"
            | "move_order_stop"
            | "post_only"
            | "fok"
            | "ioc"
            | "ai"
            | "system"
            | "user"
            | "manual"
            | "strategy"
            | "exchange"
            | "mixed"
            | "review_snapshot"
            | "startup"
            | "scheduled"
            | "interval"
            | "price"
            | "wake_condition"
            | "timer"
            | "event"
    )
}

// Anonymisation is local to the bundle, not a stable account fingerprint. Re-use the
// same alias for a client ID even if an old client projected it into the wrong column.
#[derive(Default)]
struct YushangAliases(HashMap<(String, String), usize>);
impl YushangAliases {
    fn yushang_alias(&mut self, yushang_key: &str, yushang_value: &str) -> String {
        let yushang_namespace = match yushang_key {
            "order" | "algo" | "client" | "algoClient" => "ref",
            _ => yushang_key,
        };
        let yushang_next = self.0.len() + 1;
        let yushang_id = self
            .0
            .entry((yushang_namespace.to_owned(), yushang_value.to_owned()))
            .or_insert(yushang_next);
        format!("{yushang_namespace}-{yushang_id}")
    }
    fn yushang_project(&mut self, yushang_key: &str, yushang_raw: ValueRef<'_>) -> Option<Value> {
        let yushang_owned;
        let yushang_value = match yushang_raw {
            ValueRef::Null | ValueRef::Blob(_) => return None,
            ValueRef::Text(yushang_t) => std::str::from_utf8(yushang_t).ok()?.trim(),
            ValueRef::Integer(yushang_n) => {
                yushang_owned = yushang_n.to_string();
                &yushang_owned
            }
            ValueRef::Real(yushang_n) => {
                yushang_owned = yushang_n.to_string();
                &yushang_owned
            }
        };
        if yushang_value.is_empty() || yushang_value.len() > 512 {
            return None;
        }
        match yushang_key {
            "account" | "run" | "profile" | "episode" | "order" | "algo" | "client"
            | "algoClient" | "opportunity" => {
                Some(json!(self.yushang_alias(yushang_key, yushang_value)))
            }
            "symbol" if yushang_contract(yushang_value) => Some(json!(yushang_value)),
            "environment" if matches!(yushang_value, "live" | "demo") => Some(json!(yushang_value)),
            "transport"
                if matches!(
                    yushang_value,
                    "ws" | "rest_fallback"
                        | "rest_fallback_ws_not_sent"
                        | "preflight"
                        | "startup_reconciliation"
                        | "existing_reconciliation"
                        | "identity_guard"
                ) =>
            {
                Some(json!(yushang_value))
            }
            "status" | "op" | "source" if yushang_word(yushang_value) => Some(json!(yushang_value)),
            "code"
                if yushang_value.len() <= 6
                    && yushang_value
                        .bytes()
                        .all(|yushang_b| yushang_b.is_ascii_digit()) =>
            {
                Some(json!(yushang_value))
            }
            "attached" | "closing" if matches!(yushang_value, "0" | "1") => {
                Some(json!(yushang_value == "1"))
            }
            "pnl" | "fee" | "net" | "funding" | "penalty" | "officialNet" => {
                parse_optional_f64(yushang_value)
                    .filter(|yushang_n| yushang_n.abs() <= 9_007_199_254_740_991.0)
                    .map(Value::from)
            }
            "atMs" | "elapsedMs" | "scanMs" | "fetchMs" | "writeMs" | "requests" | "missing"
            | "invalid" | "fetched" | "inserted" | "expected" => yushang_value
                .parse::<u64>()
                .ok()
                .filter(|yushang_n| *yushang_n <= 9_007_199_254_740_991)
                .map(Value::from),
            _ => None,
        }
    }
}

fn yushang_bundle(
    yushang_db: &Connection,
    yushang_request: &YushangRequest,
) -> Result<String, String> {
    yushang_request.yushang_validate()?;
    let mut yushang_events = Vec::new();
    let mut yushang_aliases = YushangAliases::default();
    let mut yushang_truncated = false;
    let mut yushang_size = 2048;
    for yushang_kind in &yushang_request.yushang_sections {
        let yushang_sql = yushang_sql(yushang_kind).ok_or(YUSHANG_READ_ERROR)?;
        let mut yushang_stmt = yushang_db
            .prepare(yushang_sql)
            .map_err(|_| YUSHANG_READ_ERROR)?;
        let yushang_names: Vec<String> = yushang_stmt
            .column_names()
            .into_iter()
            .map(String::from)
            .collect();
        let mut yushang_rows = yushang_stmt
            .query(params![
                yushang_request.yushang_from,
                yushang_request.yushang_to,
                yushang_request.yushang_symbol,
                YUSHANG_LIMIT + 1
            ])
            .map_err(|_| YUSHANG_READ_ERROR)?;
        let mut yushang_count = 0;
        while let Some(yushang_row) = yushang_rows.next().map_err(|_| YUSHANG_READ_ERROR)? {
            if yushang_count >= YUSHANG_LIMIT {
                yushang_truncated = true;
                break;
            }
            let mut yushang_event = json!({"kind":yushang_kind});
            for (yushang_i, yushang_key) in yushang_names.iter().enumerate() {
                let yushang_raw = yushang_row
                    .get_ref(yushang_i)
                    .map_err(|_| YUSHANG_READ_ERROR)?;
                if let Some(yushang_v) = yushang_aliases.yushang_project(yushang_key, yushang_raw) {
                    yushang_event[yushang_key.as_str()] = yushang_v;
                }
            }
            if yushang_event.get("atMs").is_none() {
                yushang_truncated = true;
                continue;
            }
            yushang_size += yushang_event.to_string().len() + 1;
            if yushang_size > YUSHANG_BYTES {
                yushang_truncated = true;
                break;
            }
            yushang_events.push(yushang_event);
            yushang_count += 1;
        }
    }
    yushang_events.sort_by_key(|yushang_item| yushang_item["atMs"].as_u64());
    let yushang_content=json!({"schema":"desic-diagnostics/1","version":env!("CARGO_PKG_VERSION"),"createdAt":now_ms(),
        "fromMs":yushang_request.yushang_from,"toMs":yushang_request.yushang_to,"symbol":yushang_request.yushang_symbol,
        "sections":yushang_request.yushang_sections,"truncated":yushang_truncated,"events":yushang_events}).to_string();
    if yushang_content.len() > YUSHANG_BYTES {
        return Err(YUSHANG_READ_ERROR.into());
    }
    Ok(yushang_content)
}

#[tauri::command]
pub(crate) async fn yushang_diagnostics_preview(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    request: YushangRequest,
) -> Result<Value, String> {
    if window.label() != "main" {
        return Err("仅在主窗口提供诊断".into());
    }
    request.yushang_validate()?;
    crate::blocking_work::run_blocking(move || {
        let mut yushang_db = open_read_database(&app).map_err(|_| YUSHANG_READ_ERROR)?;
        let yushang_tx = yushang_db.transaction().map_err(|_| YUSHANG_READ_ERROR)?;
        let yushang_content = yushang_bundle(&yushang_tx, &request)?;
        yushang_tx.commit().map_err(|_| YUSHANG_READ_ERROR)?;
        let yushang_ticket = format!("{:032x}", rand::random::<u128>());
        let yushang_result = json!({"ticket":yushang_ticket,"content":yushang_content});
        *YUSHANG_PREVIEW.lock().map_err(|_| YUSHANG_EXPIRED)? = Some(YushangPreview {
            yushang_ticket,
            yushang_created: Instant::now(),
            yushang_content,
        });
        Ok(yushang_result)
    })
    .await
}

#[tauri::command]
pub(crate) async fn yushang_diagnostics_export(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    ticket: String,
) -> Result<Value, String> {
    if window.label() != "main" || ticket.len() != 32 {
        return Err(YUSHANG_EXPIRED.into());
    }
    crate::blocking_work::run_blocking(move || {
        let yushang_preview={
            let mut yushang_slot=YUSHANG_PREVIEW.lock().map_err(|_|YUSHANG_EXPIRED)?;
            if yushang_slot.as_ref().map(|yushang_saved|&yushang_saved.yushang_ticket)!=Some(&ticket) {return Err(YUSHANG_EXPIRED.into());}
            yushang_slot.take().ok_or(YUSHANG_EXPIRED)?
        };
        if yushang_preview.yushang_created.elapsed()>Duration::from_secs(600){return Err(YUSHANG_EXPIRED.into());}
        let yushang_dir=crate::storage_config::diagnostics_dir(&app).map_err(|_|"无法创建诊断目录")?;
        let yushang_path=yushang_dir.join(format!("desic-evidence-{}-{:016x}.json",now_ms(),rand::random::<u64>()));
        let mut yushang_options=std::fs::OpenOptions::new();
        yushang_options.create_new(true).write(true);
        #[cfg(unix)]
        { use std::os::unix::fs::OpenOptionsExt; yushang_options.mode(0o600); }
        let mut yushang_out=yushang_options.open(&yushang_path).map_err(|_|"无法创建本地诊断文件，请重新预览")?;
        yushang_out.write_all(yushang_preview.yushang_content.as_bytes()).and_then(|_|yushang_out.sync_all()).map_err(|_|"写入失败，请勿分享不完整文件")?;
        Ok(json!({"path":yushang_path.to_string_lossy(),"sizeBytes":yushang_preview.yushang_content.len()}))
    }).await
}

#[cfg(test)]
mod yushang_tests {
    use super::*;
    #[test]
    fn yushang_scope_aliases_and_free_text_redaction() {
        let yushang_db = Connection::open_in_memory().unwrap();
        crate::initialize_database_v1_with_conn(&yushang_db).unwrap();
        yushang_db.execute_batch(r#"INSERT INTO trade_execution_attempts (execution_key,account_id,environment,operation,client_order_id,status,request_json,error,created_at,updated_at)
            VALUES ('demo-key','private-name','demo','amend_order','local-reservation','rejected','{"instId":"X-USDT-SWAP","clOrdId":"dtattDEMOo","reason":"hidden-text"}','sCode=51503 private-message',5,6);
            INSERT INTO okx_orders(account_id,environment,ord_id,cl_ord_id,inst_id,inst_type,source_endpoint,operator,raw_json,synced_at)
            VALUES ('private-name','demo','a','dtattDEMOo','X-USDT-SWAP','SWAP','orders-algo-pending','user','{}',7);
            INSERT INTO trade_audit_events(id,account_id,environment,exchange,inst_id,inst_type,event_type,operation,status,client_order_id,operator,okx_code,request_json,created_at)
            VALUES ('audit-demo','private-name','demo','okx','X-USDT-SWAP','SWAP','order_amend','amend_order','rejected','dtattDEMOo','user','51503','{"transport":"ws","reason":"private-message"}',8);"#).unwrap();
        let mut yushang_req:YushangRequest=serde_json::from_value(json!({"fromMs":0,"toMs":10,"symbol":"X-USDT-SWAP","sections":["attempt","order","fill","episode","review","run","kline"]})).unwrap();
        let yushang_text = yushang_bundle(&yushang_db, &yushang_req).unwrap();
        for yushang_key in [
            "dtattDEMOo",
            "private-name",
            "demo-key",
            "hidden-text",
            "private-message",
            "local-reservation",
        ] {
            assert!(!yushang_text.contains(yushang_key));
        }
        let yushang_v: Value = serde_json::from_str(&yushang_text).unwrap();
        assert_eq!(yushang_v["events"][0]["code"], "51503");
        assert!(yushang_v["events"][0]["client"].is_string());
        assert_eq!(yushang_v["events"][2]["transport"], "ws");
        assert_eq!(
            yushang_v["events"][2]["client"],
            yushang_v["events"][0]["client"]
        );
        assert_eq!(
            yushang_v["events"][0]["client"],
            yushang_v["events"][1]["algoClient"]
        );
        yushang_req.yushang_symbol = "Y-USDT-SWAP".into();
        let yushang_other: Value =
            serde_json::from_str(&yushang_bundle(&yushang_db, &yushang_req).unwrap()).unwrap();
        assert_eq!(yushang_other["events"], json!([]));
        yushang_req.yushang_to = YUSHANG_WINDOW + 1;
        assert!(yushang_req.yushang_validate().is_err());
    }
}
