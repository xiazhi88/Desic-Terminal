//! Foreground watchlist integrity. Never release the gate on partial coverage.
use super::*;
use std::cell::Cell;

const YUSHANG_STEP: i64 = 60_000;
const YUSHANG_LANES: usize = 3;
const YUSHANG_DAY: i64 = 86_400_000;
const YUSHANG_PAGE: i64 = 300;

tokio::task_local! { static YUSHANG_REQUESTS: Cell<u64>; }

pub(super) fn yushang_count_request() {
    let _ = YUSHANG_REQUESTS.try_with(|yushang_n| yushang_n.set(yushang_n.get() + 1));
}

#[derive(Default, Serialize)]
struct YushangTiming {
    #[serde(rename = "scanMs")]
    yushang_scan: u64,
    #[serde(rename = "fetchMs")]
    yushang_fetch: u64,
    #[serde(rename = "writeMs")]
    yushang_write: u64,
    #[serde(rename = "requests")]
    yushang_requests: u64,
}

pub(super) fn yushang_ensure_metrics(yushang_db: &Connection) -> Result<(), String> {
    let yushang_has: bool = yushang_db.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('kline_sync_runs') WHERE name='yushang_timing')",
        [], |yushang_row| yushang_row.get(0),
    ).map_err(|yushang_error| yushang_error.to_string())?;
    if !yushang_has {
        yushang_db
            .execute(
                "ALTER TABLE kline_sync_runs ADD COLUMN yushang_timing TEXT",
                [],
            )
            .map_err(|yushang_error| yushang_error.to_string())?;
    }
    Ok(())
}

fn yushang_cutoff() -> i64 {
    align_open_time(okx_adjusted_now_ms(now_ms()), "1m", YUSHANG_STEP) - YUSHANG_STEP
}

pub(super) async fn yushang_batch(
    yushang_app: &tauri::AppHandle,
    yushang_symbols: &[String],
    yushang_hours: i64,
) -> Result<KlineSyncSummary, String> {
    let yushang_handle = yushang_app.clone();
    let yushang_listing = crate::blocking_work::run_blocking(move || {
        let mut yushang_map = HashMap::new();
        if let Some(yushang_market) = load_market_assets_summary(&yushang_handle)? {
            for yushang_item in yushang_market.instruments {
                if let Ok(yushang_ts) = yushang_item.list_time.parse::<i64>() {
                    if yushang_ts > 0 {
                        yushang_map.insert(yushang_item.inst_id, yushang_ts);
                    }
                }
            }
        }
        Ok(yushang_map)
    })
    .await?;
    let mut yushang_end = yushang_cutoff();
    let mut yushang_from = yushang_end - yushang_hours * 3_600_000;
    let mut yushang_totals = HashMap::<String, (usize, usize)>::new();
    // A cold restore may cross a minute. Only scan the newly closed suffix in later rounds.
    for yushang_round in 0..3 {
        let yushang_jobs: Vec<_> = yushang_symbols
            .iter()
            .map(|yushang_symbol| {
                let yushang_listed = yushang_listing.get(yushang_symbol).copied();
                let yushang_symbol = yushang_symbol.clone();
                let yushang_app = yushang_app.clone();
                async move {
                    YUSHANG_REQUESTS
                        .scope(
                            Cell::new(0),
                            yushang_one(
                                yushang_app,
                                yushang_symbol,
                                yushang_listed,
                                yushang_from,
                                yushang_end,
                            ),
                        )
                        .await
                }
            })
            .collect();
        let mut yushang_reports: Vec<_> = futures_util::stream::iter(yushang_jobs)
            .buffer_unordered(YUSHANG_LANES)
            .collect()
            .await;
        yushang_reports.sort_by(|yushang_l, yushang_r| yushang_l.symbol.cmp(&yushang_r.symbol));
        if yushang_reports.is_empty()
            || yushang_reports.len() != yushang_symbols.len()
            || yushang_reports
                .iter()
                .zip(yushang_symbols)
                .any(|(yushang_r, yushang_symbol)| {
                    &yushang_r.symbol != yushang_symbol || yushang_r.interval != "1m"
                })
        {
            return Err("启动检查缺少交易对报告，未进入终端".to_owned());
        }
        // Counters presented at entry span all rounds. Per-round rows in SQLite
        // stay independent so timings and request counts are never counted twice.
        for yushang_r in &mut yushang_reports {
            let yushang_totals = yushang_totals.entry(yushang_r.symbol.clone()).or_default();
            yushang_totals.0 += yushang_r.fetched;
            yushang_totals.1 += yushang_r.inserted;
            (yushang_r.fetched, yushang_r.inserted) = *yushang_totals;
        }
        if yushang_reports.iter().any(|yushang_r| {
            yushang_r.status != "complete"
                || yushang_r.missing != 0
                || yushang_r.invalid != 0
                || yushang_r.expected == 0
                || yushang_r.existing != yushang_r.expected
        }) {
            return Ok(KlineSyncSummary {
                reports: yushang_reports,
            });
        }
        let Some((yushang_next, yushang_latest)) =
            yushang_next_window(yushang_end, yushang_cutoff(), yushang_round)?
        else {
            return Ok(KlineSyncSummary {
                reports: yushang_reports,
            });
        };
        yushang_from = yushang_next;
        yushang_end = yushang_latest;
    }
    Err("启动检查未完成".to_owned())
}

fn yushang_next_window(
    yushang_end: i64,
    yushang_latest: i64,
    yushang_round: usize,
) -> Result<Option<(i64, i64)>, &'static str> {
    if yushang_latest == yushang_end {
        return Ok(None);
    }
    // Limit catch-up to a bounded range even if the local clock jumps during sync.
    let yushang_delta = yushang_latest.saturating_sub(yushang_end);
    if yushang_delta <= 0
        || yushang_delta > YUSHANG_DAY
        || yushang_delta % YUSHANG_STEP != 0
        || yushang_round >= 2
    {
        return Err("收线时间变化异常或连续跨分钟，请重新检查最新数据");
    }
    Ok(Some((yushang_end + YUSHANG_STEP, yushang_latest)))
}

async fn yushang_one(
    yushang_app: tauri::AppHandle,
    yushang_symbol: String,
    yushang_listed: Option<i64>,
    yushang_start: i64,
    yushang_end: i64,
) -> KlineSyncReport {
    let mut yushang_report = KlineSyncReport {
        symbol: yushang_symbol.clone(),
        interval: "1m".into(),
        status: "scanning".into(),
        expected: 0,
        existing: 0,
        missing: 0,
        invalid: 0,
        invalid_reasons: Vec::new(),
        attempt: 1,
        retry_state: "none".into(),
        retry_after: None,
        fetched: 0,
        inserted: 0,
        started_at: now_ms(),
        finished_at: None,
        message: "扫描本地 K 线完整性".into(),
        progress_detail: None,
    };
    emit_kline_sync(&yushang_app, &yushang_report);
    let mut yushang_timing = YushangTiming::default();
    let yushang_time = Instant::now();
    let yushang_listed = match yushang_listed {
        Some(yushang_ts) => Some(yushang_ts),
        None => fetch_instrument_from_okx(&yushang_symbol)
            .await
            .ok()
            .and_then(|yushang_i| yushang_i.list_time.parse::<i64>().ok())
            .filter(|yushang_ts| *yushang_ts > 0),
    };
    yushang_timing.yushang_fetch += yushang_time.elapsed().as_millis() as u64;
    let yushang_start =
        clip_expected_start_to_list_time(yushang_start, yushang_listed, "1m", YUSHANG_STEP);
    let yushang_result = yushang_check(
        &yushang_app,
        &yushang_symbol,
        yushang_start,
        yushang_end,
        &mut yushang_report,
        &mut yushang_timing,
    )
    .await;
    if let Err(yushang_error) = yushang_result {
        yushang_report.status = "failed".into();
        yushang_report.message = yushang_error;
    }
    yushang_report.finished_at = Some(now_ms());
    yushang_report.progress_detail = None;
    yushang_timing.yushang_requests = YUSHANG_REQUESTS.with(Cell::get);
    let mut yushang_copy = yushang_report.clone();
    let yushang_saved = run_kline_database_blocking(&yushang_app, move |yushang_db| {
        let yushang_tx = yushang_db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|yushang_e| yushang_e.to_string())?;
        apply_kline_retry_state(&yushang_tx, &mut yushang_copy);
        insert_kline_sync_run(&yushang_tx, &yushang_copy)?;
        let yushang_json =
            serde_json::to_string(&yushang_timing).map_err(|yushang_e| yushang_e.to_string())?;
        yushang_tx
            .execute(
                "UPDATE kline_sync_runs SET yushang_timing=?1 WHERE id=?2",
                params![yushang_json, yushang_tx.last_insert_rowid()],
            )
            .map_err(|yushang_e| yushang_e.to_string())?;
        yushang_tx
            .commit()
            .map_err(|yushang_e| yushang_e.to_string())?;
        Ok(yushang_copy)
    })
    .await;
    match yushang_saved {
        Ok(yushang_saved) => yushang_report = yushang_saved,
        Err(yushang_error) => {
            yushang_report.status = "failed".into();
            yushang_report.message = format!(
                "{}；保存同步报告失败：{}",
                yushang_report.message, yushang_error
            );
        }
    }
    emit_kline_sync(&yushang_app, &yushang_report);
    yushang_report
}

async fn yushang_check(
    yushang_app: &tauri::AppHandle,
    yushang_symbol: &str,
    yushang_start: i64,
    yushang_end: i64,
    yushang_report: &mut KlineSyncReport,
    yushang_timing: &mut YushangTiming,
) -> Result<(), String> {
    if yushang_end < yushang_start {
        return Err("合约尚无已收盘分钟线".into());
    }
    let yushang_expected = expected_open_times(yushang_start, yushang_end, YUSHANG_STEP);
    yushang_report.expected = yushang_expected.len();
    for yushang_round in 0..=2 {
        let yushang_clock = Instant::now();
        let yushang_scan = scan_kline_window(
            yushang_app,
            yushang_symbol,
            "1m",
            yushang_start,
            yushang_end,
            yushang_end + YUSHANG_STEP,
        )
        .await;
        yushang_timing.yushang_scan += yushang_clock.elapsed().as_millis() as u64;
        let yushang_scan = yushang_scan?;
        yushang_report.existing = yushang_scan.existing.len();
        let mut yushang_gaps = yushang_missing(&yushang_expected, &yushang_scan.existing);
        yushang_report.missing = yushang_gaps.len();
        yushang_report.invalid_reasons = yushang_scan.invalid_reasons;
        yushang_report.invalid = yushang_report.invalid_reasons.len();
        if yushang_report.invalid == 0
            && yushang_report.missing == 0
            && yushang_report.existing == yushang_report.expected
        {
            yushang_report.status = "complete".into();
            yushang_report.message = "分钟线已完整并确认".into();
            return Ok(());
        }
        yushang_gaps.extend(
            invalid_reason_open_times(&yushang_report.invalid_reasons)
                .into_iter()
                .filter(|yushang_ts| {
                    *yushang_ts >= yushang_start
                        && *yushang_ts <= yushang_end
                        && *yushang_ts % YUSHANG_STEP == 0
                }),
        );
        yushang_gaps.sort_unstable();
        yushang_gaps.dedup();
        if yushang_gaps.is_empty()
            || yushang_round == 2
            || (yushang_round == 1 && yushang_gaps[0] < yushang_end - YUSHANG_STEP)
        {
            break;
        }
        if yushang_round == 1 {
            sleep(Duration::from_millis(350)).await;
        }
        yushang_report.status = "backfilling".into();
        yushang_report.message = format!("补齐并核验 {} 根分钟线", yushang_gaps.len());
        emit_kline_sync(yushang_app, yushang_report);
        let yushang_clock = Instant::now();
        let yushang_rows =
            yushang_fetch(yushang_app, yushang_symbol, &yushang_gaps, yushang_report).await;
        yushang_timing.yushang_fetch += yushang_clock.elapsed().as_millis() as u64;
        let yushang_rows = yushang_rows?;
        yushang_report.fetched += yushang_rows.len();
        if !yushang_rows.is_empty() {
            let yushang_clock = Instant::now();
            let yushang_result = write_kline_candles(
                yushang_app,
                yushang_symbol,
                "1m",
                yushang_rows,
                "history-repair",
            )
            .await;
            yushang_timing.yushang_write += yushang_clock.elapsed().as_millis() as u64;
            yushang_report.inserted += yushang_result?;
        }
    }
    yushang_report.status = "partial".into();
    yushang_report.message = format!(
        "缺失 {} 根，未确认或异常 {} 项，请重试",
        yushang_report.missing, yushang_report.invalid
    );
    Ok(())
}

// Both lists are sorted. A middle hole cannot be hidden by matching endpoints.
fn yushang_missing(yushang_expected: &[i64], yushang_existing: &[i64]) -> Vec<i64> {
    let mut yushang_cursor = 0;
    yushang_expected
        .iter()
        .copied()
        .filter(|yushang_t| {
            while yushang_cursor < yushang_existing.len()
                && yushang_existing[yushang_cursor] < *yushang_t
            {
                yushang_cursor += 1;
            }
            yushang_existing.get(yushang_cursor) != Some(yushang_t)
        })
        .collect()
}

fn yushang_accept(
    yushang_rows: &mut BTreeMap<i64, RawCandle>,
    yushang_gaps: &[i64],
    yushang_batch: Vec<RawCandle>,
) {
    for yushang_raw in yushang_batch {
        if yushang_raw.confirm
            && yushang_gaps
                .binary_search(&yushang_raw.open_time_ms)
                .is_ok()
            && validate_raw_candle("1m", &yushang_raw, YUSHANG_STEP, None).is_empty()
        {
            yushang_rows.insert(yushang_raw.open_time_ms, yushang_raw);
        }
    }
}

async fn yushang_fetch(
    yushang_app: &tauri::AppHandle,
    yushang_symbol: &str,
    yushang_gaps: &[i64],
    yushang_report: &mut KlineSyncReport,
) -> Result<Vec<RawCandle>, String> {
    let mut yushang_rows = BTreeMap::new();
    let Some(&yushang_last) = yushang_gaps.last() else {
        return Ok(Vec::new());
    };
    let yushang_first = yushang_gaps[0];
    if yushang_last >= yushang_cutoff() - (YUSHANG_PAGE - 2) * YUSHANG_STEP {
        // One current page can repair several holes at once. Historical REST is the fallback.
        if let Ok(yushang_recent) =
            fetch_recent_market_candles(yushang_symbol, "1m", yushang_first, yushang_last).await
        {
            yushang_accept(&mut yushang_rows, yushang_gaps, yushang_recent);
        }
    }
    let yushang_today = utc_day_start_ms(okx_adjusted_now_ms(now_ms()));
    let mut yushang_days = BTreeMap::<i64, usize>::new();
    for &yushang_t in yushang_gaps {
        if yushang_t < yushang_today && !yushang_rows.contains_key(&yushang_t) {
            *yushang_days.entry(utc_day_start_ms(yushang_t)).or_default() += 1;
        }
    }
    for (yushang_day, yushang_count) in yushang_days {
        if yushang_count <= YUSHANG_PAGE as usize || yushang_day + YUSHANG_DAY > yushang_today {
            continue;
        }
        yushang_report.progress_detail =
            Some(format!("核验 {} 的分钟线", utc_day_label(yushang_day)));
        emit_kline_sync(yushang_app, yushang_report);
        let yushang_client = reqwest_client()?;
        yushang_count_request();
        if let Ok(yushang_daily) =
            fetch_static_daily_candles_for_day(&yushang_client, yushang_symbol, yushang_day).await
        {
            yushang_accept(&mut yushang_rows, yushang_gaps, yushang_daily);
        }
    }
    let yushang_rest: Vec<_> = yushang_gaps
        .iter()
        .copied()
        .filter(|yushang_t| !yushang_rows.contains_key(yushang_t))
        .collect();
    for (yushang_from, yushang_to) in yushang_history_windows(&yushang_rest) {
        yushang_report.progress_detail = Some("正在补齐剩余缺口".into());
        emit_kline_sync(yushang_app, yushang_report);
        let yushang_history =
            fetch_history_candles(yushang_symbol, "1m", yushang_from, yushang_to).await?;
        yushang_accept(&mut yushang_rows, &yushang_rest, yushang_history);
    }
    Ok(yushang_rows.into_values().collect())
}

// One history page can contain several small holes. The caller still accepts
// only missing timestamps, never overwriting valid candles between them.
fn yushang_history_windows(yushang_gaps: &[i64]) -> Vec<(i64, i64)> {
    let mut yushang_windows = Vec::new();
    let mut yushang_tail = yushang_gaps;
    while let Some(&yushang_first) = yushang_tail.first() {
        let yushang_exclusive = yushang_first.saturating_add(YUSHANG_PAGE * YUSHANG_STEP);
        let yushang_len = yushang_tail
            .partition_point(|yushang_ts| *yushang_ts < yushang_exclusive)
            .max(1);
        yushang_windows.push((yushang_first, yushang_tail[yushang_len - 1]));
        yushang_tail = &yushang_tail[yushang_len..];
    }
    yushang_windows
}

#[cfg(test)]
mod yushang_tests {
    use super::*;
    #[test]
    fn yushang_catch_up_covers_every_new_minute_and_stops() {
        let yushang_step = YUSHANG_STEP;
        assert_eq!(yushang_next_window(0, 0, 0), Ok(None));
        assert_eq!(
            yushang_next_window(0, yushang_step, 0),
            Ok(Some((yushang_step, yushang_step)))
        );
        assert_eq!(
            yushang_next_window(yushang_step, 4 * yushang_step, 1),
            Ok(Some((2 * yushang_step, 4 * yushang_step)))
        );
        assert_eq!(
            yushang_next_window(4 * yushang_step, 4 * yushang_step, 2),
            Ok(None)
        );
        assert!(yushang_next_window(yushang_step, 0, 0).is_err());
        assert!(yushang_next_window(0, 10 * YUSHANG_DAY, 1).is_err());
        assert!(yushang_next_window(0, yushang_step, 2).is_err());
    }
    #[test]
    fn yushang_sparse_holes_share_pages_without_losing_edges() {
        let yushang_step = YUSHANG_STEP;
        assert!(yushang_history_windows(&[]).is_empty());
        assert_eq!(
            yushang_history_windows(&[0, 5 * yushang_step, 299 * yushang_step, 300 * yushang_step]),
            vec![
                (0, 299 * yushang_step),
                (300 * yushang_step, 300 * yushang_step)
            ]
        );
        let yushang_times: Vec<_> = (0..601).map(|yushang_i| yushang_i * yushang_step).collect();
        assert_eq!(yushang_history_windows(&yushang_times).len(), 3);
    }
    #[test]
    fn yushang_detects_inner_holes_and_extra_unaligned_rows() {
        assert_eq!(
            yushang_missing(&[0, 60, 120, 180], &[0, 59, 120, 180]),
            vec![60]
        );
        assert_eq!(
            yushang_missing(&[0, 60, 120, 180], &[]),
            vec![0, 60, 120, 180]
        );
        assert!(yushang_missing(&[0, 60, 120], &[0, 60, 120]).is_empty());
    }
    #[test]
    fn yushang_only_valid_confirmed_missing_minutes_are_written() {
        let mut yushang_map = BTreeMap::new();
        let yushang_candle = RawCandle {
            open_time_ms: 0,
            open: "10".into(),
            high: "11".into(),
            low: "9".into(),
            close: "10".into(),
            volume: "0".into(),
            volume_ccy: None,
            volume_quote: None,
            confirm: true,
        };
        yushang_accept(
            &mut yushang_map,
            &[0, 60000, 120000],
            vec![
                yushang_candle.clone(),
                RawCandle {
                    open_time_ms: 60000,
                    confirm: false,
                    ..yushang_candle.clone()
                },
                RawCandle {
                    open_time_ms: 120000,
                    low: "NaN".into(),
                    ..yushang_candle.clone()
                },
                RawCandle {
                    open_time_ms: 180000,
                    ..yushang_candle
                },
            ],
        );
        assert_eq!(yushang_map.keys().copied().collect::<Vec<_>>(), vec![0]);
    }
}
