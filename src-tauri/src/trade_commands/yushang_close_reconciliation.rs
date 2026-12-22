//! Manual full close: the ordinary order and fallback use the same client ID.
//! A missing position does not, by itself, identify the order that closed it.
use super::*;

pub(super) const YUSHANG_CLOSE_PATH: &str = "/api/v5/trade/close-position";
const YUSHANG_UNCERTAIN: &str = "平仓尚未核实，请勿重复操作；请在未决执行中重新对账";

pub(super) fn yushang_ordinary_no_position(yushang_error: &str) -> bool {
    serde_json::from_str::<ClosePositionFallbackError>(yushang_error).is_ok_and(|yushang_value| {
        yushang_value.desic_terminal_error
            && !yushang_value.retryable
            && yushang_value.source == "okx_trade_order"
            && matches!(yushang_value.code.as_str(), "51169" | "51023")
    })
}

// Only a single, explicit negative ACK is terminal. Never infer rejection from
// transport failure text or from an error about another client's order.
pub(super) fn yushang_ws_close_rejection(
    yushang_message: &str,
    yushang_client: &str,
) -> Option<OkxOrderResult> {
    let yushang_envelope = yushang_message.strip_prefix("WS order ")?;
    let mut yushang_fields = yushang_envelope.split_whitespace();
    let yushang_top = yushang_fields.next()?;
    let mut yushang_row = None;
    for yushang_field in yushang_fields {
        if let Some(yushang_code) = yushang_field.strip_prefix("sCode=") {
            if yushang_row.replace(yushang_code).is_some() {
                return None;
            }
        }
        if let Some(yushang_id) = yushang_field.strip_prefix("clOrdId=") {
            if !yushang_id.is_empty() && yushang_id != yushang_client {
                return None;
            }
        }
        if yushang_field
            .strip_prefix("ordId=")
            .is_some_and(|yushang_id| !yushang_id.is_empty())
        {
            return None;
        }
    }
    let yushang_code = match (yushang_top, yushang_row) {
        ("1", Some(yushang_code)) => yushang_code,
        (yushang_code, None) => yushang_code,
        _ => return None,
    };
    let yushang_reason = match yushang_code {
        "51001" => "当前环境合约编号无效，未再次提交平仓",
        "51169" | "51023" => "当前方向没有可平仓位，未再次提交平仓",
        _ => return None,
    };
    Some(OkxOrderResult {
        cl_ord_id: yushang_client.to_owned(),
        s_code: yushang_code.to_owned(),
        s_msg: yushang_reason.to_owned(),
        ..Default::default()
    })
}

pub(super) fn yushang_no_position(yushang_error: &str) -> bool {
    let Ok(yushang_value) = serde_json::from_str::<Value>(yushang_error) else {
        return false;
    };
    yushang_value["desicTerminalError"] == true
        && yushang_value["retryable"] == false
        && yushang_value["code"] == "51023"
        && yushang_value["category"] == "order_param"
        && ((yushang_value["source"] == "okx_private_post"
            && yushang_value["operation"] == YUSHANG_CLOSE_PATH)
            || (yushang_value["source"] == "okx_trade_close_position"
                && yushang_value["operation"] == "市价全平"))
}

fn yushang_verified_missing(yushang_error: &str, yushang_path: &str) -> bool {
    let Ok(yushang_value) = serde_json::from_str::<Value>(yushang_error) else {
        return false;
    };
    yushang_value["desicTerminalError"] == true
        && yushang_value["source"] == "okx_private_get"
        && yushang_value["operation"] == yushang_path
        && yushang_value["code"] == "51603"
        && yushang_value["retryable"] == false
}

fn yushang_target_side<'a>(
    yushang_account: &LocalAccount,
    yushang_request: &PlaceOrderRequest,
    yushang_key: &'a str,
    yushang_client: &str,
) -> Result<&'a str, String> {
    let yushang_inst = &yushang_request.inst_id;
    let yushang_prefix = format!("user-close-position:{}:{yushang_inst}:", yushang_account.id);
    let (yushang_side, yushang_time) = yushang_key
        .strip_prefix(&yushang_prefix)
        .and_then(|yushang_suffix| yushang_suffix.split_once(':'))
        .ok_or(YUSHANG_UNCERTAIN)?;
    if !matches!(
        (yushang_side, yushang_request.action.as_str()),
        ("long", "close-long") | ("short", "close-short") | ("net", "close-long" | "close-short")
    ) || !matches!(yushang_request.td_mode.as_str(), "cross" | "isolated")
        || !yushang_inst.ends_with("-USDT-SWAP")
        || !yushang_inst
            .bytes()
            .all(|yushang_b| yushang_b.is_ascii_alphanumeric() || yushang_b == b'-')
        || yushang_time.parse::<i64>().unwrap_or(0) <= 0
        || yushang_request.ticket_mode != "close"
        || yushang_request.order_type != "market"
        || yushang_request.execution_leg.as_deref() != Some("close-position")
        || yushang_request.operator.as_deref() != Some("user")
        || yushang_request.account_id.as_deref() != Some(yushang_account.id.as_str())
        || yushang_request.environment != yushang_account.environment
        || yushang_request.execution_key.as_deref() != Some(yushang_key)
        || yushang_request.opportunity_id.is_some()
        || yushang_request.agent_run_id.is_some()
        || yushang_request.algo_cl_ord_id.is_some()
        || yushang_request
            .attach_algo_ords
            .as_ref()
            .is_some_and(|yushang_v| !yushang_v.is_empty())
        || canonical_decimal_text(&yushang_request.size).is_none_or(|yushang_sz| yushang_sz == "0")
        || (normalize_environment(&yushang_account.environment) == "live"
            && yushang_request.confirmed_live != Some(true))
        || yushang_client != stable_client_order_id(yushang_key)
    {
        return Err(YUSHANG_UNCERTAIN.into());
    }
    Ok(yushang_side)
}

fn yushang_confirm_flat(
    yushang_positions: &[OkxPosition],
    yushang_inst: &str,
    yushang_side: &str,
) -> Result<(), String> {
    for yushang_row in yushang_positions {
        if yushang_row.inst_id != yushang_inst
            || yushang_row.inst_type != "SWAP"
            || !matches!(
                (yushang_side, yushang_row.pos_side.as_str()),
                ("net", "net") | ("long" | "short", "long" | "short")
            )
        {
            return Err(YUSHANG_UNCERTAIN.into());
        }
        if yushang_row.pos_side == yushang_side
            && canonical_decimal_text(&yushang_row.pos).as_deref() != Some("0")
        {
            return Err("仍有同向仓位或数量不明确，保留未决执行，请核对仓位与委托".into());
        }
    }
    Ok(())
}

fn yushang_validate_closed_order(
    yushang_order: &OkxPendingOrder,
    yushang_request: &PlaceOrderRequest,
    yushang_client: &str,
    yushang_side: &str,
) -> Result<(), String> {
    validate_reconciled_order_identity(
        yushang_order,
        &yushang_request.inst_id,
        None,
        Some(yushang_client),
        false,
    )?;
    let (yushang_direction, _, _) = recovery_action_defaults(&yushang_request.action);
    let yushang_expected =
        canonical_decimal_text(&yushang_request.size).ok_or(YUSHANG_UNCERTAIN)?;
    if yushang_order.side != yushang_direction
        || yushang_order.pos_side != yushang_side
        || yushang_order.td_mode != yushang_request.td_mode
        || yushang_order.ord_type != "market"
        || yushang_order.inst_type != "SWAP"
        || yushang_order.is_algo
        || !yushang_order.algo_id.is_empty()
        || !yushang_order.algo_cl_ord_id.is_empty()
        || (yushang_side == "net" && !matches!(yushang_order.reduce_only.as_str(), "true" | "1"))
        || yushang_expected == "0"
        || !decimal_matches_normalized(&yushang_order.sz, &yushang_expected)
        || yushang_order.state != "filled"
        || !decimal_matches_normalized(&yushang_order.acc_fill_sz, &yushang_expected)
    {
        return Err(YUSHANG_UNCERTAIN.into());
    }
    Ok(())
}

// Treat zero rows on a successful order query, an unbound error, and an
// incomplete lookup sequence differently from an explicit exchange rejection.
fn yushang_close_outcome(
    yushang_found: Option<OkxPendingOrder>,
    yushang_missing: usize,
    yushang_rejected: bool,
    yushang_positions: &[OkxPosition],
    yushang_inst: &str,
    yushang_side: &str,
) -> Result<Option<OkxPendingOrder>, String> {
    if yushang_found.is_none() && !(yushang_rejected && yushang_missing == YUSHANG_LOOKUPS.len()) {
        return Err(YUSHANG_UNCERTAIN.into());
    }
    yushang_confirm_flat(yushang_positions, yushang_inst, yushang_side)?;
    Ok(yushang_found)
}

const YUSHANG_LOOKUPS: [u64; 3] = [0, 150, 300];

// Both immediate and restart reconciliation are read-only at OKX. Require an exact
// terminal fill, or repeated structured not-found replies, plus a fresh flat snapshot.
pub(super) async fn yushang_check_close(
    yushang_app: &tauri::AppHandle,
    yushang_account: &LocalAccount,
    yushang_request: &PlaceOrderRequest,
    yushang_key: &str,
    yushang_client: &str,
    yushang_explicit_rejection: bool,
) -> Result<Option<OkxPendingOrder>, String> {
    let yushang_side = yushang_target_side(
        yushang_account,
        yushang_request,
        yushang_key,
        yushang_client,
    )?;
    ensure_account_snapshot_current(yushang_app, yushang_account)?;
    let yushang_inst = &yushang_request.inst_id;
    let yushang_path =
        format!("/api/v5/trade/order?instId={yushang_inst}&clOrdId={yushang_client}");
    let mut yushang_found = None;
    let mut yushang_missing = 0;
    for yushang_wait in YUSHANG_LOOKUPS {
        if yushang_wait != 0 {
            sleep(Duration::from_millis(yushang_wait)).await;
        }
        match okx_private_get::<OkxPendingOrder>(yushang_account, &yushang_path).await {
            Ok(mut yushang_response) if yushang_response.data.len() == 1 => {
                let yushang_order = yushang_response.data.pop().ok_or(YUSHANG_UNCERTAIN)?;
                yushang_validate_closed_order(
                    &yushang_order,
                    yushang_request,
                    yushang_client,
                    yushang_side,
                )?;
                yushang_found = Some(yushang_order);
                break;
            }
            Err(yushang_error) if yushang_verified_missing(&yushang_error, &yushang_path) => {
                yushang_missing += 1;
            }
            _ => return Err(YUSHANG_UNCERTAIN.into()),
        }
    }
    if yushang_found.is_none() && !yushang_explicit_rejection {
        // A timeout is not a rejection; no amount of empty local data proves it.
        return Err(YUSHANG_UNCERTAIN.into());
    }
    let yushang_path = format!("/api/v5/account/positions?instType=SWAP&instId={yushang_inst}");
    let yushang_positions = okx_private_get::<OkxPosition>(yushang_account, &yushang_path).await?;
    ensure_account_snapshot_current(yushang_app, yushang_account)?;
    yushang_close_outcome(
        yushang_found,
        yushang_missing,
        yushang_explicit_rejection,
        &yushang_positions.data,
        yushang_inst,
        yushang_side,
    )
}

pub(super) async fn yushang_finish_no_position(
    yushang_app: &tauri::AppHandle,
    yushang_account: &LocalAccount,
    yushang_request: &PlaceOrderRequest,
    yushang_lease: &NormalExecutionLease,
    yushang_client: &str,
    yushang_error: &str,
) -> Result<PlaceOrderResponse, String> {
    let yushang_outcome = yushang_check_close(
        yushang_app,
        yushang_account,
        yushang_request,
        &yushang_lease.execution_key,
        yushang_client,
        yushang_no_position(yushang_error),
    )
    .await;
    let (yushang_side, yushang_pos_side, _) = recovery_action_defaults(&yushang_request.action);
    let yushang_status = match &yushang_outcome {
        Ok(Some(_)) => "accepted",
        Ok(None) => "rejected",
        Err(_) => "unknown",
    };
    // The fallback was rejected even if the ordinary order filled. Preserve that
    // distinction and its exchange code in audit history, not just an exception.
    audit_trade_event(
        yushang_app,
        yushang_account,
        &yushang_request.inst_id,
        "order_submit",
        "close_position_fallback",
        "rejected",
        Some("market"),
        None,
        Some(yushang_client),
        Some(yushang_side),
        yushang_pos_side,
        Some(&yushang_request.td_mode),
        Some(&yushang_request.size),
        None,
        "user",
        None,
        None,
        yushang_request.confirmed_live == Some(true),
        Some("51023"),
        Some("Position doesn't exist."),
        Some(yushang_error),
        json!({"request":yushang_request,"reconciliation":yushang_status}),
        None,
    );
    match yushang_outcome {
        Ok(Some(yushang_order)) => {
            let mut yushang_response = reconciled_place_order_response(
                yushang_request,
                &yushang_order,
                yushang_side,
                yushang_pos_side,
                Some(true),
                false,
            );
            yushang_response.s_msg = "已核对原平仓单全部成交，目标方向已无持仓，未重发".into();
            upsert_recovered_execution_order(
                yushang_app,
                yushang_account,
                yushang_request,
                &yushang_order,
                &yushang_response,
                false,
            )?;
            finish_trade_execution(
                yushang_app,
                yushang_lease,
                "accepted",
                Some(&yushang_response.ord_id),
                Some(&yushang_response),
                None,
            )?;
            Ok(yushang_response)
        }
        Ok(None) => {
            finish_trade_execution(
                yushang_app,
                yushang_lease,
                "rejected",
                None,
                None,
                Some(yushang_error),
            )?;
            Err("OKX 51023：目标方向已无持仓，未查到本次平仓委托。已完成对账，请查看历史成交，不要重复平仓。".into())
        }
        Err(_) => {
            finish_trade_execution(
                yushang_app,
                yushang_lease,
                "unknown",
                None,
                None,
                Some(yushang_error),
            )?;
            Err(format!("OKX 51023：{YUSHANG_UNCERTAIN}"))
        }
    }
}

#[cfg(test)]
mod yushang_tests {
    use super::*;
    const YUSHANG_INST: &str = "BTC-USDT-SWAP";
    const YUSHANG_KEY: &str = "user-close-position:account-demo:BTC-USDT-SWAP:long:10000";

    fn yushang_inputs() -> (LocalAccount, PlaceOrderRequest, String) {
        let yushang_account = LocalAccount {
            id: "account-demo".into(),
            name: "Offline".into(),
            exchange: "okx".into(),
            environment: "demo".into(),
            okx_uid: "fixture".into(),
            okx_main_uid: "fixture".into(),
            api_key: String::new(),
            secret_key: String::new(),
            passphrase: String::new(),
            permissions: Permissions {
                read: true,
                trade: true,
                withdraw: false,
            },
        };
        let yushang_request=serde_json::from_value(json!({
            "accountId":"account-demo", "instId":YUSHANG_INST,"tdMode":"cross", "orderType":"market",
            "ticketMode":"close", "action":"close-long", "price":"100", "size":"1.25", "lever":"1",
            "environment":"demo", "operator":"user", "executionKey":YUSHANG_KEY, "executionLeg":"close-position"
        })).unwrap();
        (
            yushang_account,
            yushang_request,
            stable_client_order_id(YUSHANG_KEY),
        )
    }
    #[test]
    fn yushang_51001_51169_51023_stop_without_fallback() {
        for yushang_code in ["51001", "51169", "51023"] {
            let yushang_ws = format!("WS order {yushang_code} demo");
            let yushang_reply = yushang_ws_close_rejection(&yushang_ws, "fixture").unwrap();
            assert_eq!(yushang_reply.s_code, yushang_code);
            let yushang_error = classified_okx_error(
                "okx_trade_order",
                "下单",
                &yushang_reply.s_code,
                &yushang_reply.s_msg,
            );
            assert!(!should_fallback_close_position(&yushang_error));
            assert_eq!(
                yushang_ordinary_no_position(&yushang_error),
                yushang_code != "51001"
            );
        }
        assert!(yushang_ws_close_rejection(
            "WS order 1 sCode=51169 sMsg=empty ordId= clOrdId=fixture",
            "fixture"
        )
        .is_some());
        for yushang_text in [
            "private trade command timeout",
            "WS order 1 sCode=51169 clOrdId=other",
            "WS order 1 sCode=51169 ordId=other",
            "WS order 1 sCode=51169 sCode=0",
            "WS order 50004 timeout",
            "WS amend-order 51023 rejected",
        ] {
            assert!(yushang_ws_close_rejection(yushang_text, "fixture").is_none());
        }
    }
    #[test]
    fn yushang_require_typed_errors_bound_to_request() {
        let yushang_path = "/api/v5/trade/order?instId=BTC-USDT-SWAP&clOrdId=fixture";
        let yushang_rejected = classified_okx_error(
            "okx_private_post",
            YUSHANG_CLOSE_PATH,
            "51023",
            "Position doesn't exist.",
        );
        let yushang_absent = classified_okx_error(
            "okx_private_get",
            yushang_path,
            "51603",
            "Order does not exist",
        );
        assert!(yushang_no_position(&yushang_rejected));
        assert!(yushang_verified_missing(&yushang_absent, yushang_path));
        assert!(!yushang_verified_missing(&yushang_absent, "wrong request"));
        assert!(!yushang_no_position(&yushang_absent));
        assert!(!yushang_verified_missing(&yushang_rejected, yushang_path));
        assert!(!yushang_verified_missing(
            "51603 order not found",
            yushang_path
        ));
        assert!(!yushang_no_position(&classified_okx_error(
            "okx_private_get",
            YUSHANG_CLOSE_PATH,
            "51023",
            "test"
        )));
        assert!(!yushang_no_position(&classified_okx_error(
            "okx_private_post",
            YUSHANG_CLOSE_PATH,
            "50004",
            "timeout 51023"
        )));
        assert!(!yushang_no_position(&classified_okx_error(
            "okx_private_post",
            yushang_path,
            "51023",
            "test"
        )));
    }
    #[test]
    fn yushang_missing_needs_rejection_three_lookups_and_flat_side() {
        let yushang_test = |yushang_n, yushang_rejected, yushang_rows: &[OkxPosition]| {
            yushang_close_outcome(
                None,
                yushang_n,
                yushang_rejected,
                yushang_rows,
                YUSHANG_INST,
                "long",
            )
        };
        for yushang_n in 0..3 {
            assert!(yushang_test(yushang_n, true, &[]).is_err());
        }
        assert!(yushang_test(3, false, &[]).is_err());
        assert!(yushang_test(3, true, &[]).unwrap().is_none());
        let mut yushang_p = OkxPosition {
            inst_type: "SWAP".into(),
            inst_id: YUSHANG_INST.into(),
            pos_side: "long".into(),
            pos: "0.000".into(),
            ..Default::default()
        };
        assert!(yushang_test(3, true, &[yushang_p.clone()])
            .unwrap()
            .is_none());
        for yushang_bad in ["1", "-1", "NaN", "", "0.00000000000000001"] {
            yushang_p.pos = yushang_bad.into();
            assert!(yushang_test(3, true, &[yushang_p.clone()]).is_err());
        }
        yushang_p.pos_side = "short".into();
        yushang_p.pos = "1".into();
        assert!(yushang_test(3, true, &[yushang_p.clone()]).is_ok());
        yushang_p.inst_id = "OTHER-USDT-SWAP".into();
        assert!(yushang_test(3, true, &[yushang_p]).is_err());
    }
    #[test]
    fn yushang_check_close_rejects_wrong_scope_and_partial_fills() {
        let (yushang_account, yushang_request, yushang_client) = yushang_inputs();
        let yushang_check = |yushang_r: &PlaceOrderRequest| {
            yushang_target_side(&yushang_account, yushang_r, YUSHANG_KEY, &yushang_client)
        };
        assert_eq!(yushang_check(&yushang_request).unwrap(), "long");
        for (yushang_key, yushang_value) in [
            ("environment", "live"),
            ("operator", "ai"),
            ("ticketMode", "open"),
            ("action", "close-short"),
            ("accountId", "other"),
            ("size", "0"),
            ("instId", "OTHER-USDT-SWAP"),
            ("executionKey", "other"),
        ] {
            let mut yushang_row = serde_json::to_value(&yushang_request).unwrap();
            yushang_row[yushang_key] = json!(yushang_value);
            assert!(yushang_check(&serde_json::from_value(yushang_row).unwrap()).is_err());
        }
        let yushang_order = json!({"instId":YUSHANG_INST,"instType":"SWAP","ordId":"fixture-order","clOrdId":yushang_client,"ordType":"market","tdMode":"cross","state":"filled","side":"sell","posSide":"long","sz":"1.250","accFillSz":"1.25"});
        let yushang_verify = |yushang_o: Value| {
            yushang_validate_closed_order(
                &serde_json::from_value(yushang_o).unwrap(),
                &yushang_request,
                &yushang_client,
                "long",
            )
        };
        assert!(yushang_verify(yushang_order.clone()).is_ok());
        for (yushang_key, yushang_val) in [
            ("accFillSz", "1"),
            ("state", "partially_filled"),
            ("state", "canceled"),
            ("ordId", ""),
            ("clOrdId", "other"),
            ("instId", "OTHER-USDT-SWAP"),
            ("posSide", "short"),
            ("tdMode", "isolated"),
            ("side", "buy"),
            ("algoId", "strategy"),
            ("sz", "2"),
        ] {
            let mut yushang_bad = yushang_order.clone();
            yushang_bad[yushang_key] = json!(yushang_val);
            assert!(yushang_verify(yushang_bad).is_err());
        }
    }
    #[test]
    fn yushang_old_rejection_retains_evidence_and_blocks_until_owner_finishes() {
        let (yushang_a, yushang_req, yushang_cid) = yushang_inputs();
        let yushang_db = Connection::open_in_memory().unwrap();
        migrate_database(&yushang_db).unwrap();
        let yushang_error = classified_okx_error(
            "okx_private_post",
            YUSHANG_CLOSE_PATH,
            "51023",
            "Position doesn't exist.",
        );
        yushang_db.execute("INSERT INTO trade_execution_attempts(execution_key,account_id,environment,credential_fingerprint,operation,client_order_id,status,request_json,error,lease_expires_at,created_at,updated_at) VALUES(?1,?2,'demo',?3,'place_order',?4,'unknown',?5,?6,500,10,10)",params![YUSHANG_KEY,yushang_a.id,account_config_cache_fingerprint(&yushang_a),yushang_cid,serde_json::to_string(&yushang_req).unwrap(),yushang_error]).unwrap();
        let yushang_guards = || {
            unresolved_trade_execution_guards_for_scope_with_conn(
                &yushang_db,
                &yushang_a,
                YUSHANG_INST,
                None,
            )
            .unwrap()
        };
        assert_eq!(yushang_guards()[0].yushang_retry_at, Some(500));
        assert!(!claim_normal_execution_lease_with_conn(
            &yushang_db,
            YUSHANG_KEY,
            "place_order",
            "other",
            499
        )
        .unwrap());
        assert!(claim_normal_execution_lease_with_conn(
            &yushang_db,
            YUSHANG_KEY,
            "place_order",
            "winner",
            500
        )
        .unwrap());
        assert!(yushang_guards()[0].message.contains("51023"));
        let yushang_finish = |yushang_owner: &str| {
            cas_finish_normal_execution_with_conn(
                &yushang_db,
                &NormalExecutionLease {
                    execution_key: YUSHANG_KEY.into(),
                    operation: "place_order".into(),
                    owner_token: yushang_owner.into(),
                },
                "rejected",
                None,
                None,
                Some(&yushang_error),
                510,
            )
            .unwrap()
        };
        assert!(!yushang_finish("other"));
        assert_eq!(yushang_guards().len(), 1);
        assert!(yushang_finish("winner"));
        assert!(yushang_guards().is_empty());
        assert!(!claim_normal_execution_lease_with_conn(
            &yushang_db,
            YUSHANG_KEY,
            "place_order",
            "other",
            999999
        )
        .unwrap());
        assert_eq!(yushang_db.query_row("SELECT COUNT(*) FROM trade_execution_attempts WHERE status='rejected' AND error=?1",[yushang_error],|yushang_r|yushang_r.get::<_,i64>(0)).unwrap(),1);
    }
}
