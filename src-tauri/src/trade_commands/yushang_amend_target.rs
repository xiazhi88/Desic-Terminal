use super::*;

fn yushang_order_has_strategy_identity(yushang_order: &OkxPendingOrder) -> bool {
    yushang_order.is_algo
        || yushang_is_strategy_type(&yushang_order.ord_type)
        || yushang_has_strategy_identity(
            Some(&yushang_order.ord_id),
            Some(&yushang_order.cl_ord_id),
            Some(&yushang_order.algo_id),
            Some(&yushang_order.algo_cl_ord_id),
        )
}

pub(super) fn yushang_check_amend_identity(
    yushang_snapshot: Option<&PrivateAccountSnapshot>,
    yushang_conn: &Connection,
    yushang_account_id: &str,
    yushang_environment: &str,
    yushang_inst_id: &str,
    yushang_ord_id: Option<&str>,
    yushang_cl_ord_id: Option<&str>,
) -> Result<(), String> {
    let yushang_ord_id = yushang_identity(yushang_ord_id);
    let yushang_cl_ord_id = yushang_identity(yushang_cl_ord_id);
    if yushang_has_strategy_identity(yushang_ord_id, yushang_cl_ord_id, None, None) {
        return Err(YUSHANG_AMEND_STRATEGY_GUIDANCE.to_string());
    }
    if yushang_snapshot.is_some_and(|yushang_snapshot| {
        yushang_snapshot.account_id == yushang_account_id
            && normalize_environment(&yushang_snapshot.environment) == yushang_environment
            && yushang_snapshot.orders.iter().any(|yushang_order| {
                yushang_order
                    .inst_id
                    .eq_ignore_ascii_case(yushang_inst_id.trim())
                    && yushang_order_has_strategy_identity(yushang_order)
                    && (yushang_ord_id.is_some_and(|yushang_id| {
                        yushang_id == yushang_order.ord_id.trim()
                            || yushang_id == yushang_order.algo_id.trim()
                    }) || yushang_cl_ord_id.is_some_and(|yushang_id| {
                        yushang_id == yushang_order.cl_ord_id.trim()
                            || yushang_id == yushang_order.algo_cl_ord_id.trim()
                    }))
            })
    }) {
        return Err(YUSHANG_AMEND_STRATEGY_GUIDANCE.to_string());
    }
    // Use exact target identities, not position side, price or the presence of the
    // parent's attachAlgoOrds. The latter does not turn the entry into a child.
    let mut yushang_stmt = yushang_conn
        .prepare(
            "SELECT ord_type,source_endpoint,raw_json FROM okx_orders
         WHERE account_id=?1 AND environment=?2 AND inst_id=?3 COLLATE NOCASE
           AND (ord_id=?4 OR cl_ord_id=?5)",
        )
        .map_err(|yushang_err| yushang_err.to_string())?;
    let yushang_rows = yushang_stmt
        .query_map(
            params![
                yushang_account_id,
                yushang_environment,
                yushang_inst_id.trim(),
                yushang_ord_id,
                yushang_cl_ord_id
            ],
            |yushang_row| {
                Ok((
                    yushang_row.get::<_, Option<String>>(0)?,
                    yushang_row.get::<_, String>(1)?,
                    yushang_row.get::<_, String>(2)?,
                ))
            },
        )
        .map_err(|yushang_err| yushang_err.to_string())?;
    for yushang_row in yushang_rows {
        let (yushang_type, yushang_source, yushang_raw) =
            yushang_row.map_err(|yushang_err| yushang_err.to_string())?;
        if yushang_source.starts_with("orders-algo-")
            || yushang_type
                .as_deref()
                .is_some_and(yushang_is_strategy_type)
            || serde_json::from_str::<OkxPendingOrder>(&yushang_raw)
                .is_ok_and(|yushang_order| yushang_order_has_strategy_identity(&yushang_order))
        {
            return Err(YUSHANG_AMEND_STRATEGY_GUIDANCE.to_string());
        }
    }
    Ok(())
}

pub(super) fn yushang_validate_amend_order_target(
    yushang_request: &AmendOrderRequest,
    yushang_order: &OkxPendingOrder,
) -> Result<(), String> {
    if yushang_order_has_strategy_identity(yushang_order) {
        return Err(YUSHANG_AMEND_STRATEGY_GUIDANCE.to_string());
    }
    if !yushang_is_price_order_type(&yushang_order.ord_type) {
        return Err("OKX 对账未确认目标为可修改的普通限价类委托，未提交普通改单。".to_string());
    }
    validate_reconciled_order_identity(
        &yushang_order,
        &yushang_request.inst_id,
        yushang_request.ord_id.as_deref(),
        yushang_request.cl_ord_id.as_deref(),
        false,
    )
}

pub(super) fn yushang_validate_amend_result(
    yushang_request: &AmendOrderRequest,
    yushang_result: &OkxOrderResult,
) -> Result<(), String> {
    if yushang_result.s_code != "0"
        || yushang_result.ord_id.trim().is_empty()
        || yushang_identity(yushang_request.ord_id.as_deref())
            .is_some_and(|yushang_id| yushang_id != yushang_result.ord_id.trim())
        || yushang_identity(yushang_request.cl_ord_id.as_deref())
            .is_some_and(|yushang_id| yushang_id != yushang_result.cl_ord_id.trim())
    {
        return Err("OKX 普通改单成功响应缺少目标身份或与目标不一致".to_string());
    }
    Ok(())
}

pub(super) fn yushang_algo_amend_intent(
    yushang_order_type: &str,
    yushang_order_id: Option<&str>,
    yushang_client_order_id: Option<&str>,
    yushang_algo_id: Option<&str>,
    yushang_algo_client_order_id: Option<&str>,
    yushang_has_protection_fields: bool,
) -> Result<(), String> {
    if yushang_is_strategy_type(yushang_order_type)
        || yushang_has_protection_fields
        || yushang_has_strategy_identity(
            yushang_order_id,
            yushang_client_order_id,
            yushang_algo_id,
            yushang_algo_client_order_id,
        )
    {
        return Err(YUSHANG_AMEND_STRATEGY_GUIDANCE.to_string());
    }
    Ok(())
}
