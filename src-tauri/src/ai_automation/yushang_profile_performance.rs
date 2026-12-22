use super::{params, AiProfilePerformance, Connection};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Eq, Hash, PartialEq)]
struct YushangFillKey {
    yushang_account: String,
    yushang_environment: String,
    yushang_instrument: String,
    yushang_bill: String,
}

pub(super) fn yushang_finite(yushang_value: Option<&str>) -> Option<f64> {
    yushang_value?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|yushang_number| yushang_number.is_finite())
}

pub(super) fn yushang_load_profile_performance(
    yushang_conn: &Connection,
    yushang_window_days: i64,
    yushang_now: i64,
) -> Result<Vec<AiProfilePerformance>, rusqlite::Error> {
    let yushang_since = yushang_now - yushang_window_days * 86_400_000;
    let mut yushang_stmt = yushang_conn.prepare(include_str!("yushang_profile_fills.sql"))?;
    let mut yushang_rows = yushang_stmt.query(params![yushang_since, yushang_now])?;
    let mut yushang_performance = BTreeMap::new();
    let mut yushang_entries = Vec::new();
    let mut yushang_closes = HashMap::new();
    while let Some(yushang_row) = yushang_rows.next()? {
        let yushang_profile: String = yushang_row.get(0)?;
        let yushang_total = yushang_performance
            .entry(yushang_profile.clone())
            .or_insert_with(|| AiProfilePerformance {
                profile_id: yushang_profile.clone(),
                net_pnl_usdt: 0.0,
                fees_usdt: 0.0,
                fill_count: 0,
                window_days: yushang_window_days,
                yushang_pending: false,
            });
        let yushang_timestamp = yushang_row.get::<_, Option<i64>>(7)?;
        if yushang_timestamp.is_none()
            || yushang_row.get::<_, bool>(12)?
            || yushang_row.get::<_, bool>(13)?
        {
            yushang_total.yushang_pending = true;
            continue;
        }
        let yushang_pnl = yushang_row.get::<_, Option<String>>(8)?;
        let yushang_fee = yushang_row.get::<_, Option<String>>(9)?;
        let yushang_currency = yushang_row.get::<_, Option<String>>(10)?;
        let yushang_amount = match (
            yushang_finite(yushang_pnl.as_deref()),
            yushang_finite(yushang_fee.as_deref()),
        ) {
            (Some(yushang_pnl), Some(yushang_fee))
                if yushang_fee == 0.0 || yushang_currency.as_deref() == Some("USDT") =>
            {
                Some((yushang_pnl, yushang_fee))
            }
            _ => {
                yushang_total.yushang_pending = true;
                None
            }
        };
        let yushang_key = YushangFillKey {
            yushang_account: yushang_row.get(1)?,
            yushang_environment: yushang_row.get(2)?,
            yushang_instrument: yushang_row.get(3)?,
            yushang_bill: yushang_row.get(4)?,
        };
        match yushang_row.get::<_, Option<String>>(11)?.as_deref() {
            Some("open") => yushang_entries.push((yushang_profile, yushang_key, yushang_amount)),
            Some("close") => {
                if let Some(yushang_amount) = yushang_amount {
                    yushang_add_fill(yushang_total, yushang_amount);
                    yushang_closes.insert(yushang_key, yushang_profile);
                }
            }
            _ => yushang_total.yushang_pending = true,
        }
    }

    let mut yushang_checked = HashSet::new();
    let mut yushang_episode = yushang_conn.prepare(include_str!("yushang_profile_episode.sql"))?;
    for (yushang_profile, yushang_key, yushang_amount) in yushang_entries {
        let yushang_total = yushang_performance
            .get_mut(&yushang_profile)
            .expect("profile aggregated above");
        if let Some(yushang_amount) = yushang_amount {
            if yushang_entry_is_settled(
                &mut yushang_episode,
                &mut yushang_checked,
                &yushang_closes,
                &yushang_profile,
                &yushang_key,
                yushang_since,
                yushang_now,
            )? {
                yushang_add_fill(yushang_total, yushang_amount);
                continue;
            }
        }
        yushang_total.yushang_pending = true;
    }
    for yushang_total in yushang_performance.values_mut() {
        if !yushang_total.net_pnl_usdt.is_finite() || !yushang_total.fees_usdt.is_finite() {
            yushang_total.yushang_pending = true;
            yushang_total.net_pnl_usdt = 0.0;
            yushang_total.fees_usdt = 0.0;
            yushang_total.fill_count = 0;
        }
    }
    Ok(yushang_performance.into_values().collect())
}

fn yushang_add_fill(
    yushang_total: &mut AiProfilePerformance,
    (yushang_pnl, yushang_fee): (f64, f64),
) {
    yushang_total.net_pnl_usdt += yushang_pnl + yushang_fee;
    yushang_total.fees_usdt += yushang_fee;
    yushang_total.fill_count += 1;
}

fn yushang_entry_is_settled(
    yushang_stmt: &mut rusqlite::Statement<'_>,
    yushang_checked: &mut HashSet<(String, String)>,
    yushang_closes: &HashMap<YushangFillKey, String>,
    yushang_profile: &str,
    yushang_key: &YushangFillKey,
    yushang_since: i64,
    yushang_now: i64,
) -> Result<bool, rusqlite::Error> {
    let mut yushang_rows = yushang_stmt.query(params![
        yushang_key.yushang_account,
        yushang_key.yushang_environment,
        yushang_key.yushang_instrument,
        yushang_key.yushang_bill
    ])?;
    let mut yushang_episode_id = None;
    let mut yushang_totals = (0.0_f64, 0.0_f64);
    let mut yushang_expects = (0.0_f64, 0.0_f64);
    let mut yushang_saw_close = false;
    let mut yushang_bills = HashSet::new();
    while let Some(yushang_row) = yushang_rows.next()? {
        let yushang_id = yushang_row.get::<_, String>(0)?;
        if let Some(yushang_first) = &yushang_episode_id {
            if yushang_first != &yushang_id {
                return Ok(false);
            }
        } else {
            let yushang_status: String = yushang_row.get(1)?;
            let yushang_remaining: String = yushang_row.get(2)?;
            let yushang_open: String = yushang_row.get(3)?;
            let yushang_closed: String = yushang_row.get(4)?;
            if yushang_status != "closed" || yushang_finite(Some(&yushang_remaining)) != Some(0.0) {
                return Ok(false);
            }
            match (
                yushang_finite(Some(&yushang_open)),
                yushang_finite(Some(&yushang_closed)),
            ) {
                (Some(yushang_open), Some(yushang_closed))
                    if yushang_open > 0.0 && yushang_closed > 0.0 =>
                {
                    yushang_expects = (yushang_open, yushang_closed)
                }
                _ => return Ok(false),
            }
            yushang_episode_id = Some(yushang_id);
        }
        // If another entry already checked this episode, still verify that this
        // entry doesn't point to a second episode before trusting the cache.
        if yushang_episode_id.as_ref().is_some_and(|yushang_id| {
            yushang_checked.contains(&(yushang_profile.to_string(), yushang_id.clone()))
        }) {
            continue;
        }
        let yushang_event: String = yushang_row.get(5)?;
        let yushang_qty: String = yushang_row.get(6)?;
        let yushang_bill: Option<String> = yushang_row.get(7)?;
        let yushang_ts: Option<i64> = yushang_row.get(8)?;
        let (Some(yushang_qty), Some(yushang_bill), Some(yushang_ts)) =
            (yushang_finite(Some(&yushang_qty)), yushang_bill, yushang_ts)
        else {
            return Ok(false);
        };
        if yushang_qty <= 0.0 || !yushang_bills.insert(yushang_bill.clone()) {
            return Ok(false);
        }
        match yushang_event.as_str() {
            "OPEN" | "ADD" => yushang_totals.0 += yushang_qty,
            "REDUCE" | "CLOSE" => {
                yushang_totals.1 += yushang_qty;
                yushang_saw_close |= yushang_event == "CLOSE";
                let yushang_close_key = YushangFillKey {
                    yushang_account: yushang_key.yushang_account.clone(),
                    yushang_environment: yushang_key.yushang_environment.clone(),
                    yushang_instrument: yushang_key.yushang_instrument.clone(),
                    yushang_bill,
                };
                if yushang_ts < yushang_since
                    || yushang_ts > yushang_now
                    || !yushang_closes
                        .get(&yushang_close_key)
                        .is_some_and(|yushang_owner| yushang_owner == yushang_profile)
                {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    let Some(yushang_id) = yushang_episode_id else {
        return Ok(false);
    };
    let yushang_cache_key = (yushang_profile.to_string(), yushang_id);
    if yushang_checked.contains(&yushang_cache_key) {
        return Ok(true);
    }
    let yushang_qty_eq = |yushang_a: f64, yushang_b: f64| {
        yushang_a.is_finite()
            && yushang_b.is_finite()
            && (yushang_a - yushang_b).abs() <= 1e-10 * yushang_a.abs().max(yushang_b.abs())
    };
    if !yushang_saw_close
        || !yushang_qty_eq(yushang_totals.0, yushang_totals.1)
        || !yushang_qty_eq(yushang_totals.0, yushang_expects.0)
        || !yushang_qty_eq(yushang_totals.1, yushang_expects.1)
    {
        return Ok(false);
    }
    yushang_checked.insert(yushang_cache_key);
    Ok(true)
}
