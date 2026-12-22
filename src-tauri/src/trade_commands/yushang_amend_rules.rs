pub(super) const YUSHANG_AMEND_STRATEGY_GUIDANCE: &str = "目标是策略/附属委托，或同时存在普通与策略身份，未提交普通改单。请刷新当前委托，核对策略单身份后在策略委托中明确选择止盈或止损字段；不要用通用改价猜测字段。";

pub(super) fn yushang_identity(yushang_value: Option<&str>) -> Option<&str> {
    yushang_value
        .map(str::trim)
        .filter(|yushang_value| !yushang_value.is_empty())
}

pub(super) fn yushang_is_attached_id(yushang_id: Option<&str>) -> bool {
    yushang_identity(yushang_id)
        .and_then(|yushang_id| yushang_id.get(..5))
        .is_some_and(|yushang_prefix| yushang_prefix.eq_ignore_ascii_case("dtatt"))
}

pub(super) fn yushang_has_strategy_identity(
    yushang_ord_id: Option<&str>,
    yushang_cl_ord_id: Option<&str>,
    yushang_algo_id: Option<&str>,
    yushang_algo_cl_ord_id: Option<&str>,
) -> bool {
    yushang_is_attached_id(yushang_ord_id)
        || yushang_is_attached_id(yushang_cl_ord_id)
        || yushang_identity(yushang_algo_id).is_some()
        || yushang_identity(yushang_algo_cl_ord_id).is_some()
}

pub(super) fn yushang_is_legacy_attach_id(yushang_id: &str, yushang_suffix: char) -> bool {
    yushang_id
        .strip_prefix("dtatt")
        .and_then(|yushang_id| yushang_id.strip_suffix(yushang_suffix))
        .is_some_and(|yushang_timestamp| {
            yushang_timestamp.len() == 13
                && yushang_timestamp
                    .bytes()
                    .all(|yushang_byte| yushang_byte.is_ascii_digit())
        })
}

pub(super) fn yushang_is_strategy_type(yushang_type: &str) -> bool {
    matches!(
        yushang_type.trim().to_ascii_lowercase().as_str(),
        "trigger" | "conditional" | "oco" | "move_order_stop" | "iceberg" | "twap"
    )
}

pub(super) fn yushang_is_price_order_type(yushang_type: &str) -> bool {
    matches!(
        yushang_type.trim().to_ascii_lowercase().as_str(),
        "limit" | "post_only" | "ioc" | "fok" | "optimal_limit_ioc" | "mmp" | "mmp_and_post_only"
    )
}

pub(super) fn yushang_is_terminal_order(yushang_state: &str) -> bool {
    matches!(
        yushang_state.trim().to_ascii_lowercase().as_str(),
        "filled"
            | "canceled"
            | "cancelled"
            | "rejected"
            | "failed"
            | "mmp_canceled"
            | "order_failed"
            | "effective"
            | "triggered"
            | "expired"
    )
}

pub(super) fn yushang_is_resting_order(yushang_state: &str) -> bool {
    matches!(
        yushang_state.trim().to_ascii_lowercase().as_str(),
        "live" | "partially_filled"
    )
}

pub(super) fn yushang_amend_preflight_status(yushang_identity_conflict: bool) -> &'static str {
    if yushang_identity_conflict {
        "blocked"
    } else {
        "rejected"
    }
}

// market_ws renders nonzero envelopes as `WS amend-order <code> ... sCode=<row code>`.
// Do not treat an unstructured timeout mentioning a number as a business rejection.
pub(super) fn yushang_ws_rejection_code(yushang_error: &str) -> Option<&str> {
    let yushang_envelope = yushang_error.strip_prefix("WS amend-order ")?;
    let mut yushang_parts = yushang_envelope.split_whitespace();
    let yushang_top = yushang_parts.next()?;
    if yushang_top == "0"
        || !yushang_top
            .bytes()
            .all(|yushang_byte| yushang_byte.is_ascii_digit())
    {
        return None;
    }
    let yushang_row = yushang_parts
        .filter_map(|yushang_part| yushang_part.strip_prefix("sCode="))
        .find(|yushang_code| {
            yushang_code.len() == 5
                && yushang_code
                    .bytes()
                    .all(|yushang_byte| yushang_byte.is_ascii_digit())
        });
    Some(yushang_row.unwrap_or(yushang_top))
}

// Only local failures known to precede enqueueing permit a transport fallback.
pub(super) fn yushang_ws_not_sent(yushang_error: &str) -> bool {
    matches!(
        yushang_error,
        "private trade socket unavailable" | "private trade socket sender closed"
    )
}

pub(super) fn yushang_order_not_amendable_code(yushang_code: &str) -> bool {
    matches!(yushang_code, "51503" | "51603")
}

// A client ID can be reused after a fill. During recovery never resolve an old
// amendment by that ID alone, and never replace a conflicting exchange ID.
pub(super) fn yushang_recovery_target<'a>(
    yushang_requested: Option<&'a str>,
    yushang_persisted: Option<&'a str>,
) -> Result<&'a str, &'static str> {
    let yushang_requested = yushang_identity(yushang_requested);
    let yushang_persisted = yushang_identity(yushang_persisted);
    if yushang_requested.is_some()
        && yushang_persisted.is_some()
        && yushang_requested != yushang_persisted
    {
        return Err("改单目标与已存交易所订单编号不同，已停止自动对账");
    }
    let yushang_target = yushang_persisted
        .or(yushang_requested)
        .ok_or("未保存交易所订单编号，不能仅按客户端编号认定改单成功")?;
    if yushang_is_attached_id(Some(yushang_target)) {
        return Err(YUSHANG_AMEND_STRATEGY_GUIDANCE);
    }
    Ok(yushang_target)
}

pub(super) fn yushang_uncertain_amend_code(yushang_code: &str) -> bool {
    // A timeout, generic envelope or infrastructure failure is not an exchange
    // confirmation that the order was rejected. Only issue read-only lookups.
    matches!(
        yushang_code,
        "" | "1" | "2" | "50004" | "50013" | "50026" | "50027" | "50028" | "50040"
    )
}

// Canonicalize unsigned exchange decimal strings without f64 rounding. Use only for
// remote equality (not persisted request signatures or existing idempotency keys).
fn yushang_decimal(yushang_value: &str) -> Option<(&str, &str)> {
    let yushang_value = yushang_value.trim();
    let (yushang_whole, yushang_fraction) =
        yushang_value.split_once('.').unwrap_or((yushang_value, ""));
    if yushang_value.is_empty()
        || (yushang_whole.is_empty() && yushang_fraction.is_empty())
        || !yushang_whole
            .bytes()
            .chain(yushang_fraction.bytes())
            .all(|yushang_byte| yushang_byte.is_ascii_digit())
    {
        return None;
    }
    Some((
        yushang_whole.trim_start_matches('0'),
        yushang_fraction.trim_end_matches('0'),
    ))
}

pub(super) fn yushang_amend_number_matches(
    yushang_expected: Option<&str>,
    yushang_actual: &str,
) -> bool {
    yushang_identity(yushang_expected).is_none_or(|yushang_expected| {
        yushang_decimal(yushang_expected).is_some_and(|yushang_decimal| {
            self::yushang_decimal(yushang_actual) == Some(yushang_decimal)
        })
    })
}

#[cfg(test)]
mod yushang_tests {
    use super::*;

    #[test]
    fn yushang_strategy_and_attachment_identity_cannot_use_ordinary_route() {
        assert!(yushang_has_strategy_identity(
            Some("123"),
            Some("dtatt123o"),
            None,
            None
        ));
        assert!(yushang_has_strategy_identity(
            Some(" DTATT123o"),
            None,
            None,
            None
        ));
        assert!(yushang_has_strategy_identity(
            Some("123"),
            None,
            Some("456"),
            None
        ));
        assert!(!yushang_has_strategy_identity(
            Some("123"),
            Some("dtNormal"),
            None,
            Some(" ")
        ));
        assert!(yushang_is_legacy_attach_id("dtatt1760000000000o", 'o'));
        assert!(!yushang_is_legacy_attach_id("dtatt1760000000000o", 's'));
        assert!(yushang_is_strategy_type(" OCO "));
        assert!(yushang_is_price_order_type("post_only"));
        assert!(!yushang_is_price_order_type("market"));
    }

    #[test]
    fn yushang_business_rejection_and_uncertain_transport_never_fallback() {
        assert_eq!(yushang_ws_rejection_code("WS amend-order 1 Operation failed sCode=51503 sMsg=Order does not exist ordId=123 clOrdId="), Some("51503"));
        assert_eq!(
            yushang_ws_rejection_code("WS amend-order 51503 Order does not exist"),
            Some("51503")
        );
        assert_eq!(
            yushang_ws_rejection_code("WS amend-order 1 Operation failed"),
            Some("1")
        );
        assert_eq!(
            yushang_ws_rejection_code("private trade command timeout 51503"),
            None
        );
        assert!(yushang_order_not_amendable_code("51503"));
        assert!(yushang_order_not_amendable_code("51603"));
        assert!(yushang_ws_not_sent("private trade socket sender closed"));
        assert!(!yushang_ws_not_sent("private trade command timeout"));
        assert!(!yushang_ws_not_sent("private trade command ack dropped"));
        assert!(!yushang_ws_not_sent(
            "private trade socket account mismatch"
        ));
    }

    #[test]
    fn yushang_recovery_needs_an_unambiguous_exchange_target() {
        assert!(yushang_recovery_target(None, None).is_err());
        assert!(yushang_recovery_target(Some(" "), Some("")).is_err());
        assert!(yushang_recovery_target(Some("original"), Some("other")).is_err());
        assert!(yushang_recovery_target(None, Some("dtattDEMOo")).is_err());
        assert_eq!(
            yushang_recovery_target(None, Some("original")),
            Ok("original")
        );
        assert_eq!(
            yushang_recovery_target(Some("original"), None),
            Ok("original")
        );
        assert_eq!(
            yushang_recovery_target(Some("original"), Some("original")),
            Ok("original")
        );
        assert!(yushang_uncertain_amend_code("50004"));
        assert!(yushang_uncertain_amend_code("1"));
        assert!(!yushang_uncertain_amend_code("51503"));
        assert!(!yushang_uncertain_amend_code("51603"));
    }

    #[test]
    fn yushang_reconciliation_preserves_exact_fields_and_state_semantics() {
        assert!(yushang_amend_number_matches(Some("020.00"), "20"));
        assert!(yushang_amend_number_matches(None, ""));
        assert!(!yushang_amend_number_matches(
            Some("1.00000000001"),
            "1.00000000002"
        ));
        assert!(!yushang_amend_number_matches(Some("1"), "1e0"));
        assert!(!yushang_amend_number_matches(Some("."), "."));
        assert!(yushang_is_terminal_order("filled"));
        assert!(yushang_is_terminal_order("mmp_canceled"));
        assert!(yushang_is_resting_order("partially_filled"));
        assert!(!yushang_is_resting_order("unknown"));
        assert_eq!(yushang_amend_preflight_status(false), "rejected");
        assert_eq!(yushang_amend_preflight_status(true), "blocked");
    }
}
