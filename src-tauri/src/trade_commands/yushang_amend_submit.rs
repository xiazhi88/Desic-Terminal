use super::*;

// A network read may take longer than expected. Never write or start another
// reconciliation round after another owner has taken over this execution.
pub(super) fn yushang_renew_amend(
    yushang_app: &tauri::AppHandle,
    yushang_lease: &NormalExecutionLease,
    yushang_account: &LocalAccount,
    yushang_bind: Option<&str>,
) -> Result<Option<String>, String> {
    ensure_account_snapshot_current(yushang_app, yushang_account)?;
    let yushang_conn = open_database(yushang_app)?;
    let yushang_now = now_ms();
    // Record the exchange ID *before* dispatch, in the same conditional write as
    // lease renewal. Keep the original request untouched for idempotency checks.
    yushang_bind_target(
        &yushang_conn,
        yushang_lease,
        &yushang_account.id,
        &yushang_account.environment,
        &account_config_cache_fingerprint(yushang_account),
        yushang_now,
        yushang_bind,
    )
}

fn yushang_bind_target(
    yushang_conn: &Connection,
    yushang_lease: &NormalExecutionLease,
    yushang_account_id: &str,
    yushang_environment: &str,
    yushang_fingerprint: &str,
    yushang_now: i64,
    yushang_bind: Option<&str>,
) -> Result<Option<String>, String> {
    yushang_conn.query_row(
        "UPDATE trade_execution_attempts
         SET lease_expires_at=?1, order_id=COALESCE(NULLIF(order_id,''),?8)
         WHERE execution_key=?2 AND operation='amend_order' AND owner_token=?3 AND lease_expires_at>?4
           AND status IN ('submitting','reconciling') AND account_id=?5 AND environment=?6 AND credential_fingerprint=?7
           AND (?8 IS NULL OR (status='submitting' AND TRIM(?8)<>'' AND (NULLIF(order_id,'') IS NULL OR order_id=?8)))
         RETURNING order_id",
        params![yushang_now.saturating_add(NORMAL_EXECUTION_LEASE_MS),yushang_lease.execution_key,
            yushang_lease.owner_token,yushang_now,yushang_account_id,yushang_environment,
            yushang_fingerprint,yushang_bind],
        |yushang_row| yushang_row.get::<_,Option<String>>(0),
    ).optional().map_err(|yushang_error|yushang_error.to_string())?
        .ok_or_else(||format!("{NORMAL_EXECUTION_LEASE_LOST}: 改单租约或目标已变化，已停止"))
}

#[cfg(test)]
#[test]
fn yushang_amend_target_survives_timeout_without_rebinding() {
    let yushang_db = Connection::open_in_memory().unwrap();
    crate::migrate_database(&yushang_db).unwrap();
    yushang_db.execute_batch("INSERT INTO trade_execution_attempts(execution_key,account_id,environment,credential_fingerprint,operation,client_order_id,status,request_json,owner_token,lease_expires_at,created_at,updated_at)
        VALUES('test','A','demo','placeholder','amend_order','reservation','submitting','{}','first',100,5,5)").unwrap();
    let yushang_first = NormalExecutionLease {
        execution_key: "test".into(),
        operation: "amend_order".into(),
        owner_token: "first".into(),
    };
    let yushang_second = NormalExecutionLease {
        owner_token: "second".into(),
        ..yushang_first.clone()
    };
    let yushang_bind =
        |yushang_owner: &NormalExecutionLease, yushang_at: i64, yushang_remote: Option<&str>| {
            yushang_bind_target(
                &yushang_db,
                yushang_owner,
                "A",
                "demo",
                "placeholder",
                yushang_at,
                yushang_remote,
            )
        };
    assert!(yushang_bind(&yushang_second, 10, Some("other")).is_err());
    assert!(yushang_bind(&yushang_first, 100, Some("expired")).is_err());
    assert_eq!(
        yushang_bind(&yushang_first, 20, Some("original"))
            .unwrap()
            .as_deref(),
        Some("original")
    );
    assert!(yushang_bind(&yushang_first, 21, Some("other")).is_err());
    assert!(cas_finish_normal_execution_with_conn(
        &yushang_db,
        &yushang_first,
        "unknown",
        None,
        None,
        Some("timeout"),
        25
    )
    .unwrap());
    let yushang_expiry = 25 + NORMAL_EXECUTION_LEASE_MS;
    assert!(claim_normal_execution_lease_with_conn(
        &yushang_db,
        "test",
        "amend_order",
        "second",
        yushang_expiry
    )
    .unwrap());
    assert!(yushang_bind(&yushang_first, yushang_expiry + 1, None).is_err());
    assert!(yushang_bind(&yushang_second, yushang_expiry + 1, Some("other")).is_err());
    assert_eq!(
        yushang_bind(&yushang_second, yushang_expiry + 1, None)
            .unwrap()
            .as_deref(),
        Some("original")
    );
}

pub(super) fn yushang_amend_audit(
    yushang_app: &tauri::AppHandle,
    yushang_account: &LocalAccount,
    yushang_request: &AmendOrderRequest,
    yushang_body: Option<&AmendOrderBody>,
    yushang_transport: &str,
    yushang_status: &str,
    yushang_result: Option<&OkxOrderResult>,
    yushang_code: Option<&str>,
    yushang_error: Option<&str>,
) {
    audit_trade_event(
        yushang_app,
        yushang_account,
        &yushang_request.inst_id,
        "order_amend",
        "amend_order",
        yushang_status,
        Some("limit"),
        yushang_result
            .map(|yushang_result| yushang_result.ord_id.as_str())
            .filter(|yushang_id| !yushang_id.is_empty())
            .or(yushang_request.ord_id.as_deref()),
        yushang_result
            .map(|yushang_result| yushang_result.cl_ord_id.as_str())
            .filter(|yushang_id| !yushang_id.is_empty())
            .or(yushang_request.cl_ord_id.as_deref()),
        None,
        None,
        None,
        yushang_request.new_size.as_deref(),
        yushang_request.new_price.as_deref(),
        &normalize_trade_operator(yushang_request.operator.as_ref()),
        optional_non_empty(&yushang_request.opportunity_id),
        optional_non_empty(&yushang_request.agent_run_id),
        yushang_request.confirmed_live == Some(true),
        yushang_code,
        yushang_result.map(|yushang_result| yushang_result.s_msg.as_str()),
        yushang_error,
        json!({ "request": yushang_request, "okxBody": yushang_body, "transport": yushang_transport }),
        yushang_result.map(|yushang_result| json!(yushang_result)),
    );
}

fn yushang_finish_amend(
    yushang_app: &tauri::AppHandle,
    yushang_account: &LocalAccount,
    yushang_request: &AmendOrderRequest,
    yushang_body: &AmendOrderBody,
    yushang_lease: &NormalExecutionLease,
    yushang_transport: &str,
    yushang_status: &str,
    yushang_result: Option<&OkxOrderResult>,
    yushang_code: Option<&str>,
    yushang_error: Option<&str>,
) -> Result<(), String> {
    finish_amend_execution(
        yushang_app,
        yushang_lease,
        yushang_status,
        yushang_result,
        yushang_error,
    )?;
    yushang_amend_audit(
        yushang_app,
        yushang_account,
        yushang_request,
        Some(yushang_body),
        yushang_transport,
        yushang_status,
        yushang_result,
        yushang_code,
        yushang_error,
    );
    Ok(())
}

fn yushang_amend_rejection(yushang_code: &str, yushang_message: &str) -> String {
    if !yushang_order_not_amendable_code(yushang_code) {
        return classified_okx_error("okx_amend_order", "改单", yushang_code, yushang_message);
    }
    serde_json::to_string(&ClassifiedOkxError {
        desic_terminal_error: true,
        source: "okx_amend_order".to_string(),
        operation: "改单".to_string(),
        category: "order_not_amendable".to_string(),
        code: yushang_code.to_string(),
        message: yushang_message.to_string(),
        user_message: "OKX 未接受这次普通改单：目标已不存在或无法作为当前普通委托修改，未重发。"
            .to_string(),
        suggestion: "刷新当前委托；若是附属保护，请先核对策略单身份，再明确选择止盈或止损字段。"
            .to_string(),
        retryable: false,
    })
    .unwrap_or_else(|_| format!("普通改单被 OKX 拒绝 {yushang_code}，未重发：{yushang_message}"))
}

pub(super) async fn yushang_reconcile_submitted_amend(
    yushang_app: &tauri::AppHandle,
    yushang_account: &LocalAccount,
    yushang_request: &AmendOrderRequest,
    yushang_body: &AmendOrderBody,
    yushang_lease: &NormalExecutionLease,
    yushang_transport: &str,
    yushang_cause: &str,
    yushang_ack: Option<&OkxOrderResult>,
) -> Result<OkxOrderResult, String> {
    // A valid ACK can supply the resolved ordId when the original request had only clOrdId.
    let mut yushang_exact_request = AmendOrderRequest::clone(yushang_request);
    if let Some(yushang_ack) = yushang_ack {
        yushang_exact_request.ord_id = Some(yushang_ack.ord_id.clone());
        if !yushang_ack.cl_ord_id.trim().is_empty() {
            yushang_exact_request.cl_ord_id = Some(yushang_ack.cl_ord_id.clone());
        }
    }
    let (yushang_status, yushang_error) = match reconcile_amend_order_with_retry(
        yushang_app,
        yushang_lease,
        yushang_account,
        &yushang_exact_request,
    )
    .await
    {
        Ok(Some(yushang_order)) if amend_matches_order(&yushang_exact_request, &yushang_order) => {
            let yushang_result =
                reconciled_amend_result(&yushang_order, "OKX 对账已确认普通改单的目标和修改参数");
            yushang_finish_amend(
                yushang_app,
                yushang_account,
                yushang_request,
                yushang_body,
                yushang_lease,
                yushang_transport,
                "accepted",
                Some(&yushang_result),
                Some("0"),
                None,
            )?;
            return Ok(yushang_result);
        }
        Ok(Some(yushang_order))
            if yushang_validate_amend_order_target(&yushang_exact_request, &yushang_order)
                .is_err() =>
        {
            (
                "blocked",
                format!(
                    "{yushang_cause}；{}",
                    yushang_validate_amend_order_target(&yushang_exact_request, &yushang_order)
                        .unwrap_err()
                ),
            )
        }
        Ok(Some(yushang_order)) if yushang_is_terminal_order(&yushang_order.state) => (
            "rejected",
            format!(
                "{yushang_cause}；订单已终态（{}）且修改参数未获对账确认，未重发",
                yushang_order.state
            ),
        ),
        Ok(None) => (
            "rejected",
            format!("{yushang_cause}；OKX 对账未查到目标普通委托，未重发"),
        ),
        Ok(Some(_)) => (
            "unknown",
            format!("{yushang_cause}；尚未对账确认新参数，未重发，请刷新订单后核对"),
        ),
        Err(yushang_err) => (
            "unknown",
            format!("{yushang_cause}；OKX 对账失败，未重发：{yushang_err}"),
        ),
    };
    yushang_finish_amend(
        yushang_app,
        yushang_account,
        yushang_request,
        yushang_body,
        yushang_lease,
        yushang_transport,
        yushang_status,
        yushang_ack,
        None,
        Some(&yushang_error),
    )?;
    Err(yushang_error)
}

pub(super) async fn yushang_submit_ordinary_amend(
    yushang_app: &tauri::AppHandle,
    yushang_runtime: &MarketRuntime,
    yushang_account: &LocalAccount,
    yushang_request: &AmendOrderRequest,
    yushang_body: &AmendOrderBody,
    yushang_instrument: &OkxInstrument,
    yushang_lease: &NormalExecutionLease,
) -> Result<OkxOrderResult, String> {
    let mut yushang_pinned = AmendOrderRequest::clone(yushang_request);
    let yushang_preflight = match reconcile_order(
        yushang_account,
        &yushang_request.inst_id,
        yushang_request.ord_id.as_deref(),
        yushang_request.cl_ord_id.as_deref(),
        false,
    )
    .await
    {
        Ok(Some(yushang_order)) => {
            yushang_validate_amend_order_target(yushang_request, &yushang_order).and_then(|()| {
                if !yushang_is_resting_order(&yushang_order.state) {
                    return Err(format!(
                        "目标普通委托状态为 {}，并非可修改的当前委托，未提交改单",
                        yushang_order.state
                    ));
                }
                yushang_pinned.ord_id = Some(yushang_order.ord_id);
                Ok(())
            })
        }
        Ok(None) => Err(
            "OKX 未找到目标普通委托，未提交改单；请刷新委托并核对是否为策略/附属委托。".to_string(),
        ),
        Err(yushang_err) => Err(format!(
            "未核实普通改单的目标订单，未提交改单：{yushang_err}"
        )),
    };
    let yushang_request = &yushang_pinned;
    let yushang_body = &AmendOrderBody {
        inst_id: yushang_body.inst_id.clone(),
        ord_id: yushang_request.ord_id.clone(),
        cl_ord_id: yushang_body.cl_ord_id.clone(),
        new_sz: yushang_body.new_sz.clone(),
        new_px: yushang_body.new_px.clone(),
    };
    let yushang_ws_body = match yushang_preflight
        .and_then(|()| okx_ws_trade_body(yushang_body, yushang_instrument, "改单"))
    {
        Ok(yushang_value) => yushang_value,
        Err(yushang_err) => {
            let yushang_status = yushang_amend_preflight_status(
                yushang_err == YUSHANG_AMEND_STRATEGY_GUIDANCE
                    || yushang_err.contains("OKX_ORDER_LOOKUP_IDENTITY_MISMATCH:"),
            );
            yushang_finish_amend(
                yushang_app,
                yushang_account,
                yushang_request,
                yushang_body,
                yushang_lease,
                "preflight",
                yushang_status,
                None,
                None,
                Some(&yushang_err),
            )?;
            return Err(yushang_err);
        }
    };
    if let Err(yushang_err) = ensure_account_snapshot_current(yushang_app, yushang_account) {
        let yushang_err = format!("未提交普通改单：{yushang_err}");
        yushang_finish_amend(
            yushang_app,
            yushang_account,
            yushang_request,
            yushang_body,
            yushang_lease,
            "preflight",
            "rejected",
            None,
            None,
            Some(&yushang_err),
        )?;
        return Err(yushang_err);
    }
    let yushang_remote = yushang_recovery_target(yushang_request.ord_id.as_deref(), None)?;
    yushang_renew_amend(
        yushang_app,
        yushang_lease,
        yushang_account,
        Some(yushang_remote),
    )?;
    let yushang_ws_id = format!(
        "amd{}",
        &sha256_hex(yushang_lease.owner_token.as_bytes())[..29]
    );
    let yushang_ws_payload =
        json!({ "id": yushang_ws_id, "op": "amend-order", "args": [yushang_ws_body] });
    let mut yushang_transport = "ws";
    let (yushang_code, yushang_message, yushang_row) = match send_private_trade_command(
        yushang_runtime,
        yushang_account,
        yushang_ws_payload,
    )
    .await
    {
        Ok(yushang_value) => (
            yushang_value
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("0")
                .to_string(),
            yushang_value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            yushang_value
                .get("data")
                .and_then(Value::as_array)
                .filter(|yushang_rows| yushang_rows.len() == 1)
                .and_then(|yushang_rows| {
                    serde_json::from_value::<OkxOrderResult>(yushang_rows[0].clone()).ok()
                }),
        ),
        Err(yushang_err) if yushang_ws_rejection_code(&yushang_err).is_some() => (
            yushang_ws_rejection_code(&yushang_err)
                .unwrap_or_default()
                .to_string(),
            yushang_err,
            None,
        ),
        Err(yushang_err) if yushang_ws_not_sent(&yushang_err) => {
            yushang_renew_amend(
                yushang_app,
                yushang_lease,
                yushang_account,
                Some(yushang_remote),
            )?;
            yushang_transport = "rest_fallback_ws_not_sent";
            match okx_private_post::<OkxOrderResult, _>(
                yushang_account,
                "/api/v5/trade/amend-order",
                yushang_body,
            )
            .await
            {
                Ok(mut yushang_envelope) => (
                    yushang_envelope.code,
                    yushang_envelope.msg,
                    if yushang_envelope.data.len() == 1 {
                        yushang_envelope.data.pop()
                    } else {
                        None
                    },
                ),
                Err(yushang_err) => {
                    let yushang_code = serde_json::from_str::<Value>(&yushang_err).ok().and_then(
                        |yushang_error| {
                            yushang_error
                                .get("code")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        },
                    );
                    if let Some(yushang_code) = yushang_code
                        .filter(|yushang_code| yushang_order_not_amendable_code(yushang_code))
                    {
                        (yushang_code, yushang_err, None)
                    } else {
                        return yushang_reconcile_submitted_amend(
                            yushang_app,
                            yushang_account,
                            yushang_request,
                            yushang_body,
                            yushang_lease,
                            yushang_transport,
                            &yushang_err,
                            None,
                        )
                        .await;
                    }
                }
            }
        }
        Err(yushang_err) => {
            return yushang_reconcile_submitted_amend(
                yushang_app,
                yushang_account,
                yushang_request,
                yushang_body,
                yushang_lease,
                yushang_transport,
                &yushang_err,
                None,
            )
            .await;
        }
    };
    let yushang_row_error = yushang_row
        .as_ref()
        .filter(|yushang_row| !yushang_row.s_code.is_empty() && yushang_row.s_code != "0");
    if yushang_code != "0" || yushang_row_error.is_some() {
        let (yushang_rejection_code, yushang_rejection_message) = yushang_row_error
            .map(|yushang_row| (yushang_row.s_code.as_str(), yushang_row.s_msg.as_str()))
            .unwrap_or((&yushang_code, &yushang_message));
        if yushang_uncertain_amend_code(yushang_rejection_code) {
            let yushang_cause = format!("OKX 未确认改单结果（{yushang_rejection_code}）");
            return yushang_reconcile_submitted_amend(
                yushang_app,
                yushang_account,
                yushang_request,
                yushang_body,
                yushang_lease,
                yushang_transport,
                &yushang_cause,
                None,
            )
            .await;
        }
        let yushang_error =
            yushang_amend_rejection(yushang_rejection_code, yushang_rejection_message);
        yushang_finish_amend(
            yushang_app,
            yushang_account,
            yushang_request,
            yushang_body,
            yushang_lease,
            yushang_transport,
            "rejected",
            yushang_row_error,
            Some(yushang_rejection_code),
            Some(&yushang_error),
        )?;
        return Err(yushang_error);
    }
    let yushang_ack = yushang_row.as_ref().filter(|yushang_result| {
        yushang_validate_amend_result(yushang_request, yushang_result).is_ok()
    });
    let yushang_cause = if yushang_ack.is_some() {
        "OKX 已应答，正在核对修改参数"
    } else {
        "OKX 普通改单响应缺少可信的目标身份或结果"
    };
    yushang_reconcile_submitted_amend(
        yushang_app,
        yushang_account,
        yushang_request,
        yushang_body,
        yushang_lease,
        yushang_transport,
        yushang_cause,
        yushang_ack,
    )
    .await
}
