use super::*;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use desic_storage_config::{
    AiConfig, AiConfigSummary, AiConfigUpdate, AiConnectionTestResult, AiLocalAuthStatus,
    AiLocalCliStatus, AiModelConfig, AiModelConfigSummary, AiModelConfigUpdate, AiSkillDefinition,
    DiagnosticExportResult, FrontendLogEntry, KlineDataRange, ProxyConfig, ProxyConfigSummary,
    ProxyConfigUpdate, ProxyTestResult, SensitiveConfigMigrationResult, StorageMaintenanceResult,
    StorageStatusResult, UiPreferencesConfig, UiPreferencesQuery, UiPreferencesSummary,
    UiPreferencesUpdate, WatchlistConfig, REQUIRED_AI_SKILL_IDS,
};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use zip::{read::ZipArchive, write::SimpleFileOptions, CompressionMethod, ZipWriter};

static AI_CONFIG_WRITE_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
static ATOMIC_WRITE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static RUNTIME_PATHS: std::sync::OnceLock<RuntimePaths> = std::sync::OnceLock::new();
static REQWEST_CLIENT_CACHE: std::sync::OnceLock<
    std::sync::Mutex<Option<(ProxyConfig, reqwest::Client)>>,
> = std::sync::OnceLock::new();
static LAST_STORAGE_MAINTENANCE_AT: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RuntimePaths {
    pub(crate) config_dir: PathBuf,
    pub(crate) cache_dir: PathBuf,
    pub(crate) log_dir: PathBuf,
    pub(crate) diagnostics_dir: PathBuf,
    pub(crate) work_dir: PathBuf,
    pub(crate) cline_skills_dir: PathBuf,
    /// Agent 库（契约 v3 C1）：`<workspace>/.cline/agents/<id>/AGENTS.md`
    pub(crate) cline_agents_dir: PathBuf,
}

// ===== 数据根目录（可重定位）=====
// 首次启动允许用户选择数据存放位置；选择结果记录在**默认配置目录**下的标记文件中
// （标记自身不随数据迁移，否则无法在启动早期发现「数据根已被移动」）。
// 运行时目录是一次性写入（OnceLock），因此选择必须发生在任何数据落盘之前——
// 由 splash 阶段调用 finalize_data_root_bootstrap 完成。

const DATA_ROOT_MARKER_FILE: &str = "data-dir.json";

fn data_root_marker_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_config_dir()
        .map_err(|err| format!("解析应用配置目录失败: {err}"))?
        .join(DATA_ROOT_MARKER_FILE))
}

/// 读取自定义数据根。未设置 / 内容非法 / 非绝对路径时返回 None（回退默认目录）。
/// **仅 Windows 支持自定义数据目录**：其它平台即使存在标记也一律忽略，始终使用默认位置。
pub(crate) fn read_custom_data_root(app: &tauri::AppHandle) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let marker = data_root_marker_path(app).ok()?;
    let content = fs::read_to_string(marker).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&content).ok()?;
    let raw = parsed.get("dataRoot")?.as_str()?.trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return None;
    }
    Some(path)
}

/// 记录自定义数据根（原子写）。仅记录选择，不做数据搬迁——搬迁由迁移流程负责。
/// **仅 Windows 支持**：其它平台拒绝写入，避免留下会被忽略的标记文件。
pub(crate) fn write_custom_data_root(
    app: &tauri::AppHandle,
    root: &std::path::Path,
) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("自定义数据目录仅 Windows 支持".to_string());
    }
    let marker = data_root_marker_path(app)?;
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("创建配置目录 {} 失败: {err}", parent.display()))?;
    }
    let payload = serde_json::json!({
        "dataRoot": root.to_string_lossy(),
        "updatedAt": now_ms(),
    });
    let content = serde_json::to_string_pretty(&payload).map_err(|err| err.to_string())?;
    write_file_atomically(&marker, content.as_bytes())
}

/// 启动完成标记：显式记录「这台机器上已经走过一次数据位置引导」。
/// 与 `data-dir.json` 同在默认配置目录，同样**不随数据迁移**：它表达的是引导已完成，
/// 而不是数据在哪。缺少它时仍以「是否已有既有数据」兜底，避免老用户被误判为首次启动。
const BOOTSTRAP_DONE_MARKER_FILE: &str = "bootstrap-done.json";

fn bootstrap_done_marker_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_config_dir()
        .map_err(|err| format!("解析应用配置目录失败: {err}"))?
        .join(BOOTSTRAP_DONE_MARKER_FILE))
}

/// 解析启动完成标记内容，返回写入时间戳；内容非法一律视为未写入。
fn bootstrap_done_completed_at(content: &str) -> Option<i64> {
    let parsed: serde_json::Value = serde_json::from_str(content).ok()?;
    parsed.get("completedAt")?.as_i64()
}

/// 读取启动完成标记（返回完成时间戳）。未写入 / 内容非法 / 非 Windows 时返回 None。
/// **仅 Windows 有意义**：选择卡只在 Windows 出现，其它平台不读也不写该标记。
pub(crate) fn read_bootstrap_done_marker(app: &tauri::AppHandle) -> Option<i64> {
    if !cfg!(windows) {
        return None;
    }
    let marker = bootstrap_done_marker_path(app).ok()?;
    bootstrap_done_completed_at(&fs::read_to_string(marker).ok()?)
}

/// 启动引导是否已完成过（存在性判断）。
pub(crate) fn bootstrap_done_marker_exists(app: &tauri::AppHandle) -> bool {
    read_bootstrap_done_marker(app).is_some()
}

/// 写入启动完成标记（原子写）。**仅 Windows 写入**，避免在其它平台留下会被忽略的标记文件。
pub(crate) fn write_bootstrap_done_marker(app: &tauri::AppHandle) -> Result<(), String> {
    if !cfg!(windows) {
        return Ok(());
    }
    let marker = bootstrap_done_marker_path(app)?;
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("创建配置目录 {} 失败: {err}", parent.display()))?;
    }
    let payload = serde_json::json!({
        "completedAt": now_ms(),
    });
    let content = serde_json::to_string_pretty(&payload).map_err(|err| err.to_string())?;
    write_file_atomically(&marker, content.as_bytes())
}

/// 「是否需要让用户选择数据存放位置」的全部输入（纯数据，便于单测）
#[derive(Clone, Copy, Debug)]
pub(crate) struct DataRootChoiceSignals {
    /// 当前平台是否支持自定义数据目录（仅 Windows）
    pub(crate) supported: bool,
    /// 是否存在待执行的迁移登记
    pub(crate) migration_pending: bool,
    /// 是否已持久化自定义数据根
    pub(crate) custom_root_present: bool,
    /// 启动完成标记是否已写入
    pub(crate) bootstrap_done: bool,
    /// 是否已存在既有数据（数据库或配置文件）
    pub(crate) existing_data_present: bool,
}

/// 是否需要弹出「选择数据存放位置」。
/// 只在真正首次启动为 true：支持自定义目录 + 无待迁移 + 无自定义根 + 无完成标记 + 无任何既有数据。
/// 任何一处发现既有痕迹（含老用户丢失完成标记的情况）都判为老用户，绝不打扰。
pub(crate) fn needs_data_root_choice(signals: DataRootChoiceSignals) -> bool {
    signals.supported
        && !signals.migration_pending
        && !signals.custom_root_present
        && !signals.bootstrap_done
        && !signals.existing_data_present
}

/// 数据根下的目录布局（与默认布局一致：config / cache / logs / data）
pub(crate) fn runtime_paths_under(root: &std::path::Path) -> RuntimePaths {
    let data_dir = root.join("data");
    RuntimePaths {
        config_dir: root.join("config"),
        cache_dir: root.join("cache"),
        log_dir: root.join("logs"),
        diagnostics_dir: data_dir.join("diagnostics"),
        work_dir: data_dir.join("workspace"),
        cline_skills_dir: data_dir.join("workspace").join(".cline").join("skills"),
        cline_agents_dir: data_dir.join("workspace").join(".cline").join("agents"),
    }
}

/// 默认（未迁移）运行时目录：用于首次启动展示与「是否需要选择数据位置」判定
pub(crate) fn default_runtime_paths(app: &tauri::AppHandle) -> Result<RuntimePaths, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|err| format!("解析应用数据目录失败: {err}"))?;
    Ok(RuntimePaths {
        config_dir: app
            .path()
            .app_config_dir()
            .map_err(|err| format!("解析应用配置目录失败: {err}"))?,
        cache_dir: app
            .path()
            .app_cache_dir()
            .map_err(|err| format!("解析应用缓存目录失败: {err}"))?,
        log_dir: app
            .path()
            .app_log_dir()
            .map_err(|err| format!("解析应用日志目录失败: {err}"))?,
        diagnostics_dir: data_dir.join("diagnostics"),
        work_dir: data_dir.join("workspace"),
        cline_skills_dir: data_dir.join("workspace").join(".cline").join("skills"),
        cline_agents_dir: data_dir.join("workspace").join(".cline").join("agents"),
    })
}

/// 当前生效的数据目录（数据库 / workspace / 诊断）：自定义数据根为 `<root>/data`，否则沿用默认数据目录
pub(crate) fn runtime_data_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    if let Some(root) = read_custom_data_root(app) {
        return Ok(root.join("data"));
    }
    app.path()
        .app_data_dir()
        .map_err(|err| format!("解析应用数据目录失败: {err}"))
}

/// 运行时目录是否已初始化（用于区分「数据位置选择之前」与之后）
pub(crate) fn runtime_paths_initialized() -> bool {
    RUNTIME_PATHS.get().is_some()
}

/// 校验候选数据根：绝对路径 + 可创建 + 可写（写探针后删除）
pub(crate) fn validate_data_root(root: &std::path::Path) -> Result<(), String> {
    if !root.is_absolute() {
        return Err("请选择绝对路径".to_string());
    }
    fs::create_dir_all(root).map_err(|err| format!("无法创建目录 {}: {err}", root.display()))?;
    let probe = root.join(format!(".desic-write-probe-{}", now_ms()));
    fs::write(&probe, b"probe").map_err(|err| format!("目录不可写 {}: {err}", root.display()))?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

pub(crate) fn initialize_runtime_paths_with_root(
    app: &tauri::AppHandle,
    custom_root: Option<PathBuf>,
) -> Result<(), String> {
    let using_custom_root = !cfg!(debug_assertions) && custom_root.is_some();
    let paths = if cfg!(debug_assertions) {
        development_runtime_paths()
    } else if let Some(root) = custom_root {
        crate::boot_log(&format!("paths: custom data root {}", root.display()));
        runtime_paths_under(&root)
    } else {
        let defaults = default_runtime_paths(app)?;
        let data_dir = runtime_data_dir(app)?;
        crate::boot_log(&format!(
            "paths: config={} cache={} log={} data={}",
            defaults.config_dir.display(),
            defaults.cache_dir.display(),
            defaults.log_dir.display(),
            data_dir.display()
        ));
        for dir in [
            &defaults.config_dir,
            &defaults.cache_dir,
            &defaults.log_dir,
            &defaults.work_dir,
        ] {
            // 旧标识目录迁移是尽力而为：失败只记录，不得阻断首次启动
            if let Err(error) = migrate_legacy_app_identifier_dir(dir) {
                crate::boot_log(&format!(
                    "legacy identifier migration skipped for {}: {error}",
                    dir.display()
                ));
            }
        }
        defaults
    };

    for dir in [
        &paths.config_dir,
        &paths.cache_dir,
        &paths.log_dir,
        &paths.diagnostics_dir,
        &paths.work_dir,
        &paths.cline_skills_dir,
        &paths.cline_agents_dir,
    ] {
        fs::create_dir_all(dir)
            .map_err(|err| format!("创建应用目录 {} 失败: {}", dir.display(), err))?;
    }
    crate::boot_log("paths: directories created");
    if !cfg!(debug_assertions) && !using_custom_root {
        // 旧工作区配置迁移同样是尽力而为：失败只记录（历史上这里的裸 io 错误曾让首次启动直接退出）
        if let Err(error) = migrate_legacy_workspace_config(&paths.config_dir) {
            crate::boot_log(&format!(
                "legacy workspace config migration skipped: {error}"
            ));
        }
    }

    if let Some(existing) = RUNTIME_PATHS.get() {
        if existing == &paths {
            ensure_builtin_skill_bundles_best_effort();
            ensure_builtin_agent_bundles_best_effort();
            return Ok(());
        }
        return Err("应用运行目录已经使用其它路径初始化".to_string());
    }
    RUNTIME_PATHS
        .set(paths)
        .map_err(|_| "应用运行目录初始化失败".to_string())?;
    ensure_builtin_skill_bundles_best_effort();
    ensure_builtin_agent_bundles_best_effort();
    crate::boot_log("paths: runtime paths ready");
    Ok(())
}

/// 内置 Skill 包安装：失败只记录不阻断启动（缺失只影响 AI Skill，不影响应用可用性）
fn ensure_builtin_skill_bundles_best_effort() {
    if let Err(error) = ensure_builtin_skill_bundles() {
        crate::boot_log(&format!("builtin skill bundles install failed: {error}"));
    }
}

fn migrate_legacy_app_identifier_dir(destination: &std::path::Path) -> Result<(), String> {
    const LEGACY_IDENTIFIER: &str = "com.desic.tradeai";
    let Some(parent) = destination.parent() else {
        return Ok(());
    };
    let source = parent.join(LEGACY_IDENTIFIER);
    if source == destination || !source.exists() {
        return Ok(());
    }
    copy_missing_directory_tree(&source, destination)
}

fn copy_missing_directory_tree(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> Result<(), String> {
    fs::create_dir_all(destination)
        .map_err(|err| format!("创建应用迁移目录 {} 失败: {}", destination.display(), err))?;
    for entry in fs::read_dir(source)
        .map_err(|err| format!("读取旧应用目录 {} 失败: {}", source.display(), err))?
    {
        let entry = entry.map_err(|err| format!("读取旧应用目录项失败: {}", err))?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|err| format!("读取旧应用目录项类型失败: {}", err))?;
        if file_type.is_dir() {
            copy_missing_directory_tree(&source_path, &destination_path)?;
        } else if file_type.is_file() && !destination_path.exists() {
            fs::copy(&source_path, &destination_path).map_err(|err| {
                format!(
                    "迁移旧应用文件 {} 到 {} 失败: {}",
                    source_path.display(),
                    destination_path.display(),
                    err
                )
            })?;
        }
    }
    Ok(())
}

fn development_runtime_paths() -> RuntimePaths {
    let root = project_root_path();
    RuntimePaths {
        config_dir: root.join("config"),
        cache_dir: root.join("cache"),
        log_dir: root.join("logs"),
        diagnostics_dir: root.join("diagnostics"),
        work_dir: root.clone(),
        cline_skills_dir: root.join(".cline").join("skills"),
        cline_agents_dir: root.join(".cline").join("agents"),
    }
}

fn runtime_paths() -> RuntimePaths {
    RUNTIME_PATHS
        .get()
        .cloned()
        .unwrap_or_else(development_runtime_paths)
}

pub(crate) fn runtime_cache_root() -> PathBuf {
    runtime_paths().cache_dir
}

pub(crate) fn runtime_config_root() -> PathBuf {
    runtime_paths().config_dir
}

pub(crate) fn runtime_work_dir() -> PathBuf {
    runtime_paths().work_dir
}

fn migrate_legacy_workspace_config(config_dir: &std::path::Path) -> Result<(), String> {
    let legacy_dir = project_root_path().join("config");
    if legacy_dir == config_dir || !legacy_dir.exists() {
        return Ok(());
    }
    for file_name in [
        "accounts.local.json",
        "proxy.local.json",
        "ai.local.json",
        "notification.local.json",
        "ui.local.json",
        "watchlist.local.json",
    ] {
        let source = legacy_dir.join(file_name);
        let destination = config_dir.join(file_name);
        if !source.exists() || destination.exists() {
            continue;
        }
        fs::copy(&source, &destination).map_err(|err| {
            format!(
                "迁移旧配置 {} 到 {} 失败: {}",
                source.display(),
                destination.display(),
                err
            )
        })?;
        if matches!(
            file_name,
            "accounts.local.json"
                | "proxy.local.json"
                | "ai.local.json"
                | "notification.local.json"
        ) {
            harden_sensitive_file_permissions(&destination)?;
        }
    }
    Ok(())
}

fn ai_config_write_mutex() -> &'static std::sync::Mutex<()> {
    AI_CONFIG_WRITE_LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

pub(crate) fn lock_ai_config_writes() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    ai_config_write_mutex()
        .lock()
        .map_err(|err| err.to_string())
}

#[tauri::command]
pub(crate) async fn export_diagnostics(app: tauri::AppHandle) -> Result<DiagnosticExportResult, String> {
    crate::blocking_work::run_blocking(move || {
        export_diagnostics_blocking(app)
    })
    .await
}

pub(crate) fn export_diagnostics_blocking(app: tauri::AppHandle) -> Result<DiagnosticExportResult, String> {
    let created_at = now_ms();
    let dir = diagnostics_dir(&app)?;
    fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let path = dir.join(format!("desictrade-diagnostics-{}.zip", created_at));

    let accounts = load_accounts_config(&app)
        .unwrap_or_default()
        .accounts
        .into_iter()
        .map(account_summary_from)
        .collect::<Vec<_>>();
    let proxy = proxy_config_summary_from(load_proxy_config().unwrap_or_default());
    let watchlist = load_watchlist_config_file(&app).unwrap_or_default();
    let ai = load_ai_config(&app).ok().map(ai_config_summary_from);
    let market_assets_path = market_assets_cache_dir(&app)?.join("swap-instruments.json");
    let market_assets = fs::read_to_string(market_assets_path)
        .ok()
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .map(|value| {
            json!({
                "total": value.get("total"),
                "iconCached": value.get("iconCached"),
                "iconFailed": value.get("iconFailed"),
                "cacheDir": value.get("cacheDir"),
                "updatedAt": value.get("updatedAt")
            })
        });
    let mut frontend_logs = Vec::new();
    let log_dir = frontend_log_dir(&app)?;
    if let Ok(entries) = fs::read_dir(log_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|item| item.to_str()) != Some("jsonl") {
                continue;
            }
            let content = fs::read_to_string(&path).unwrap_or_default();
            frontend_logs.push(json!({
                "file": path.file_name().and_then(|item| item.to_str()).unwrap_or_default(),
                "content": content
                    .lines()
                    .rev()
                    .take(500)
                    .map(redact_diagnostic_line)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
            }));
        }
    }
    let payload = json!({
        "createdAt": created_at,
        "app": {
            "name": "Desic Terminal",
            "version": env!("CARGO_PKG_VERSION")
        },
        "proxy": proxy,
        "accounts": accounts,
        "watchlist": watchlist,
        "ai": ai,
        "marketAssets": market_assets,
        "frontendLogs": frontend_logs
    });
    let content = serde_json::to_string_pretty(&payload).map_err(|err| err.to_string())?;
    write_diagnostics_zip(&path, &content)?;
    let size_bytes = fs::metadata(&path).map_err(|err| err.to_string())?.len();
    Ok(DiagnosticExportResult {
        path: path.to_string_lossy().to_string(),
        size_bytes,
        created_at,
    })
}

// 每条前端日志都会调用：用 async 命令让文件追加在后台线程执行，不占 Tauri 主线程。
#[tauri::command]
pub(crate) async fn frontend_log(app: tauri::AppHandle, entry: FrontendLogEntry) -> Result<(), String> {
    let dir = frontend_log_dir(&app)?;
    fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let file_name = format!("frontend-{}.jsonl", Utc::now().format("%Y-%m-%d"));
    let path = dir.join(file_name);
    let mut line = serde_json::to_string(&entry).map_err(|err| err.to_string())?;
    line.push('\n');
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| err.to_string())?;
    file.write_all(line.as_bytes())
        .map_err(|err| err.to_string())
}

#[tauri::command]
pub(crate) async fn ai_config_summary(app: tauri::AppHandle) -> Result<AiConfigSummary, String> {
    crate::blocking_work::run_blocking(move || {
        ai_config_summary_blocking(app)
    })
    .await
}

pub(crate) fn ai_config_summary_blocking(app: tauri::AppHandle) -> Result<AiConfigSummary, String> {
    match load_ai_config(&app) {
        Ok(config) => Ok(ai_config_summary_from(config)),
        Err(error) if is_unconfigured_ai_config_error(&error) => {
            Ok(unconfigured_ai_config_summary())
        }
        Err(error) => Err(error),
    }
}

#[tauri::command]
pub(crate) async fn ai_save_config(app: tauri::AppHandle, update: AiConfigUpdate) -> Result<AiConfigSummary, String> {
    crate::blocking_work::run_serial(move || {
        ai_save_config_blocking(app, update)
    })
    .await
}

pub(crate) fn ai_save_config_blocking(
    app: tauri::AppHandle,
    update: AiConfigUpdate,
) -> Result<AiConfigSummary, String> {
    let _config_write_guard = lock_ai_config_writes()?;
    let existing = match load_ai_config_locked(&app) {
        Ok(config) => Some(config),
        Err(error) if is_unconfigured_ai_config_error(&error) => None,
        Err(error) => return Err(format!("加载现有 AI 配置失败：{}", error)),
    };
    let models = build_updated_ai_models(&update, existing.as_ref())?;
    let active_model_id = update
        .active_model_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            existing
                .as_ref()
                .map(|config| config.active_model_id.clone())
        })
        .filter(|value| models.iter().any(|model| model.id == *value))
        .or_else(|| models.first().map(|model| model.id.clone()))
        .ok_or_else(|| "至少需要配置一个 AI 模型".to_string())?;
    let active_model = models
        .iter()
        .find(|model| model.id == active_model_id)
        .cloned()
        .ok_or_else(|| "当前 AI 模型配置不存在".to_string())?;
    let skill_definitions = merge_ai_skill_definitions(
        update
            .skill_definitions
            .or_else(|| {
                existing
                    .as_ref()
                    .map(|config| config.skill_definitions.clone())
            })
            .unwrap_or_default(),
    );
    let skill_definitions =
        prepare_ai_skill_bundle_definitions(skill_definitions, existing.as_ref())?;
    let mut skill_runtime_trust = existing
        .as_ref()
        .map(|config| config.skill_runtime_trust.clone())
        .unwrap_or_default();
    revoke_runtime_trust_for_changed_bundles(
        existing.as_ref(),
        &skill_definitions,
        &mut skill_runtime_trust,
    );
    let config = AiConfig {
        provider: Some(active_model.provider.clone()),
        model: active_model.model.clone(),
        base_url: active_model.base_url.clone(),
        api_key: active_model.api_key.clone(),
        stream: Some(true),
        permission_mode: active_model.permission_mode.clone(),
        reasoning_depth: active_model.reasoning_depth.clone(),
        context_window: active_model.context_window,
        active_model_id,
        models,
        system_prompt: update
            .system_prompt
            .or_else(|| existing.as_ref().map(|config| config.system_prompt.clone()))
            .unwrap_or_else(desic_storage_config::default_ai_system_prompt),
        custom_rules: update
            .custom_rules
            .or_else(|| existing.as_ref().map(|config| config.custom_rules.clone()))
            .unwrap_or_default(),
        enabled_skills: normalize_ai_enabled_skills(
            update
                .enabled_skills
                .or_else(|| {
                    existing
                        .as_ref()
                        .map(|config| config.enabled_skills.clone())
                })
                .unwrap_or_default(),
        ),
        skill_definitions,
        skill_runtime_trust,
        open_agent: update
            .open_agent
            .or_else(|| existing.as_ref().map(|config| config.open_agent))
            .unwrap_or(true),
        workspace_roots: normalize_ai_workspace_roots(
            update
                .workspace_roots
                .or_else(|| {
                    existing
                        .as_ref()
                        .map(|config| config.workspace_roots.clone())
                })
                .unwrap_or_default(),
        ),
        // C29：TypeSafe（Jev）Key —— **只进不出**。掩码回显（含 `****`）不覆盖真实 Key；
        // 空串表示显式清空；`None` 沿用现值。明文只在下发侧车快判载荷时读取。
        typesafe_api_key: {
            let mut key = existing
                .as_ref()
                .map(|config| config.typesafe_api_key.clone())
                .unwrap_or_default();
            if let Some(value) = update.typesafe_api_key.as_deref() {
                let trimmed = value.trim();
                if !trimmed.contains("****") {
                    key = trimmed.to_string();
                }
            }
            key
        },
        // C28→C29 收养的旧全局 Jev 端点：界面上没有对应控件，保存时**原样沿用**。
        typesafe_base_url: existing
            .as_ref()
            .and_then(|config| config.typesafe_base_url.clone()),
        typesafe_model: existing
            .as_ref()
            .and_then(|config| config.typesafe_model.clone()),
        // 只读工具并发闸门（可选）：界面上没有对应控件，保存时**原样沿用现值**，
        // 否则用户改任意其它设置都会把并发上限重置回缺省。
        tool_read_concurrency: existing
            .as_ref()
            .and_then(|config| config.tool_read_concurrency),
        tool_domain_concurrency: existing
            .as_ref()
            .and_then(|config| config.tool_domain_concurrency.clone()),
    };
    validate_ai_config(&config)?;
    save_ai_config(&app, &config)?;
    if let Err(sync_error) = sync_cline_skill_files_from_config(&config) {
        let rollback_error = rollback_ai_config_save(&app, existing.as_ref(), &config).err();
        return Err(match rollback_error {
            Some(rollback_error) => format!(
                "Skill 文件同步失败：{}；恢复原 AI 配置也失败：{}",
                sync_error, rollback_error
            ),
            None => format!("Skill 文件同步失败：{}；已恢复原 AI 配置", sync_error),
        });
    }
    drop(_config_write_guard);
    crate::ai_automation::sync_ai_skill_versions(&app)
        .map_err(|error| format!("AI 配置已保存，但 Skill 版本同步失败：{}", error))?;
    let summary = ai_config_summary_from(config);
    let _ = app.emit("ai:config-updated", summary.clone());
    Ok(summary)
}

/// Reads one Codex-style agent TOML file and returns a bounded Agent Template
/// draft for human review. This never writes configuration, never adopts
/// sandbox/MCP/tool settings, and never changes Profile permissions.
#[tauri::command]
pub(crate) fn ai_agent_template_preview_codex(
    path: String,
    agent_name: Option<String>,
) -> Result<desic_skill_runtime::CodexTemplatePreview, String> {
    let path = PathBuf::from(path.trim());
    if !path.is_absolute() {
        return Err("Codex agent 定义路径必须是绝对路径".to_string());
    }
    let metadata = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("Codex agent 定义必须是普通文件".to_string());
    }
    if metadata.len() > 256 * 1024 {
        return Err("Codex agent 定义超过 256 KiB 预览上限".to_string());
    }
    let content =
        fs::read_to_string(&path).map_err(|_| "Codex agent 定义必须是 UTF-8 文本".to_string())?;
    desic_skill_runtime::preview_codex_agent_template(&content, agent_name.as_deref())
}

#[tauri::command]
pub(crate) async fn ai_skill_set_runtime_trust(app: tauri::AppHandle, skill_id: String, trusted: bool) -> Result<AiConfigSummary, String> {
    crate::blocking_work::run_serial(move || {
        ai_skill_set_runtime_trust_blocking(app, skill_id, trusted)
    })
    .await
}

pub(crate) fn ai_skill_set_runtime_trust_blocking(
    app: tauri::AppHandle,
    skill_id: String,
    trusted: bool,
) -> Result<AiConfigSummary, String> {
    let skill_id = skill_id.trim();
    if skill_id.is_empty() || skill_id.len() > 120 {
        return Err("Skill ID 无效".to_string());
    }
    let _config_write_guard = lock_ai_config_writes()?;
    let mut config = load_ai_config_locked(&app)?;
    let skill = config
        .skill_definitions
        .iter()
        .find(|item| item.id == skill_id)
        .ok_or_else(|| format!("找不到 Skill {}", skill_id))?;
    if trusted {
        let runtime = skill
            .bundle
            .as_ref()
            .and_then(|bundle| bundle.manifest.runtime.as_ref())
            .ok_or_else(|| "只有声明 runtime 的完整 Skill bundle 可以被授予执行信任".to_string())?;
        if !matches!(runtime.kind.as_str(), "node" | "python") {
            return Err("当前只支持 Node 或 Python Skill runtime".to_string());
        }
    }
    if trusted {
        config
            .skill_runtime_trust
            .insert(skill_id.to_string(), true);
    } else {
        config.skill_runtime_trust.remove(skill_id);
    }
    save_ai_config(&app, &config)?;
    let summary = ai_config_summary_from(config);
    let _ = app.emit("ai:config-updated", summary.clone());
    Ok(summary)
}

fn rollback_ai_config_save(
    app: &tauri::AppHandle,
    existing: Option<&AiConfig>,
    attempted: &AiConfig,
) -> Result<(), String> {
    if let Some(existing) = existing {
        save_ai_config(app, existing)?;
        return sync_cline_skill_files_from_config(existing);
    }

    let path = workspace_ai_config_path();
    let mut errors = Vec::new();
    if path.exists() {
        if let Err(error) = fs::remove_file(&path) {
            errors.push(format!(
                "删除首次写入的 AI 配置 {} 失败：{}",
                path.display(),
                error
            ));
        }
    }
    let mut empty = attempted.clone();
    empty.enabled_skills.clear();
    empty.skill_definitions = desic_storage_config::default_ai_skill_definitions()
        .into_iter()
        .filter(|skill| skill.id == "desic-core-operations")
        .collect();
    if let Err(error) = sync_cline_skill_files_from_config(&empty) {
        errors.push(error);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

pub(crate) fn sync_cline_skill_files_from_config(config: &AiConfig) -> Result<(), String> {
    let root = runtime_paths().cline_skills_dir;
    fs::create_dir_all(&root).map_err(|err| err.to_string())?;
    let enabled = config
        .enabled_skills
        .iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty() && item != "desic-core-operations")
        .collect::<std::collections::HashSet<_>>();
    let enabled_dirs = enabled
        .iter()
        .map(|item| sanitize_skill_dir_name(item))
        .collect::<std::collections::HashSet<_>>();
    for entry in fs::read_dir(&root).map_err(|err| err.to_string())? {
        let entry = entry.map_err(|err| err.to_string())?;
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|item| item.to_str()) {
                if !enabled_dirs.contains(name) && !is_runtime_scoped_skill_dir(name) {
                    fs::remove_dir_all(&path).map_err(|err| {
                        format!("删除已停用 Skill 目录 {} 失败：{}", path.display(), err)
                    })?;
                }
            }
        }
    }
    for skill in &config.skill_definitions {
        let id = skill.id.trim();
        if id.is_empty() || id == "desic-core-operations" || !enabled.contains(id) {
            continue;
        }
        let dir = root.join(sanitize_skill_dir_name(id));
        // Resource files are a complete immutable snapshot. Clear an older
        // materialization first so a removed reference never leaks forward.
        if dir.exists() {
            fs::remove_dir_all(&dir)
                .map_err(|err| format!("清理旧 Skill 目录 {} 失败：{}", dir.display(), err))?;
        }
        materialize_cline_skill_directory(&dir, id, skill, None)?;
    }
    Ok(())
}

/// Renders one `SKILL.md` body. Shared so a per-run snapshot is byte-identical
/// to the interactive file except for the version banner.
fn render_skill_markdown(
    id: &str,
    skill: &desic_storage_config::AiSkillDefinition,
    locked_version: Option<u32>,
) -> String {
    let banner = match locked_version {
        Some(version) => format!("\n> 本次 Agent Run 锁定版本 v{version}。\n"),
        None => String::new(),
    };
    format!(
        "---\nname: {}\ndescription: {}\ndisabled: false\n---\n\n# {}\n{}\n## 规则\n{}\n\n## 内容\n{}\n",
        yaml_scalar(id),
        yaml_scalar(&skill.description),
        id,
        banner,
        skill.rules.trim(),
        skill.content.trim(),
    )
}

fn skill_bundle_store_dir(
    skill_id: &str,
    bundle: &desic_skill_runtime::SkillBundleSummary,
) -> Result<PathBuf, String> {
    let hash = bundle.bundle_hash.trim().to_ascii_lowercase();
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("Skill bundle hash 无效：{}", bundle.bundle_hash));
    }
    Ok(runtime_work_dir()
        .join("skills")
        .join("bundles")
        .join(sanitize_skill_dir_name(skill_id))
        .join(hash))
}

fn validate_skill_bundle_summary(
    bundle: &desic_skill_runtime::SkillBundleSummary,
) -> Result<(), String> {
    let expected = desic_skill_runtime::build_bundle_summary(
        bundle.files.clone(),
        bundle.source.clone(),
        bundle.manifest.clone(),
    )?;
    if expected.bundle_hash != bundle.bundle_hash {
        return Err("Skill bundle 文件清单与 bundleHash 不一致".to_string());
    }
    Ok(())
}

pub(crate) fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn materialize_skill_bundle_resources(
    skill: &desic_storage_config::AiSkillDefinition,
    target_dir: &Path,
) -> Result<(), String> {
    let Some(bundle) = skill.bundle.as_ref() else {
        return Ok(());
    };
    validate_skill_bundle_summary(bundle)?;
    let source_root = skill_bundle_store_dir(&skill.id, bundle)?;
    let canonical_root = source_root
        .canonicalize()
        .map_err(|err| format!("Skill bundle 存储目录不可用：{}", err))?;
    for file in &bundle.files {
        if file.path == "SKILL.md" {
            continue;
        }
        let relative = desic_skill_runtime::validate_bundle_relative_path(&file.path)?;
        let source = canonical_root.join(&relative);
        let resolved = source.canonicalize().map_err(|_| {
            format!(
                "Skill bundle 缺少受锁定的资源：{}",
                relative.replace('\\', "/")
            )
        })?;
        if !resolved.starts_with(&canonical_root) {
            return Err("Skill bundle 资源路径超出存储目录".to_string());
        }
        let metadata = fs::metadata(&resolved).map_err(|err| err.to_string())?;
        if !metadata.is_file() || metadata.len() != file.bytes {
            return Err(format!("Skill bundle 资源与清单不匹配：{}", relative));
        }
        let bytes = fs::read(&resolved).map_err(|err| err.to_string())?;
        if sha256_bytes(&bytes) != file.sha256.to_ascii_lowercase() {
            return Err(format!("Skill bundle 资源哈希不匹配：{}", relative));
        }
        let destination = target_dir.join(&relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("创建 Skill 资源目录 {} 失败：{}", parent.display(), err))?;
        }
        write_file_atomically(&destination, &bytes)?;
    }
    Ok(())
}

fn materialize_cline_skill_directory(
    directory: &Path,
    id: &str,
    skill: &desic_storage_config::AiSkillDefinition,
    locked_version: Option<u32>,
) -> Result<(), String> {
    fs::create_dir_all(directory).map_err(|err| err.to_string())?;
    write_file_atomically(
        &directory.join("SKILL.md"),
        render_skill_markdown(id, skill, locked_version).as_bytes(),
    )?;
    materialize_skill_bundle_resources(skill, directory)
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedSkillEntrypoint {
    pub skill_id: String,
    pub bundle_hash: String,
    pub bundle_root: PathBuf,
    pub script_path: PathBuf,
    pub runtime: desic_skill_runtime::SkillRuntimeSpec,
    pub entrypoint: desic_skill_runtime::SkillEntrypoint,
    pub files: Vec<desic_skill_runtime::SkillBundleFile>,
    pub capabilities: desic_skill_runtime::SkillCapabilities,
}

fn verify_skill_bundle_store(
    skill_id: &str,
    bundle: &desic_skill_runtime::SkillBundleSummary,
) -> Result<PathBuf, String> {
    validate_skill_bundle_summary(bundle)?;
    let root = skill_bundle_store_dir(skill_id, bundle)?;
    let canonical_root = root
        .canonicalize()
        .map_err(|err| format!("Skill bundle 存储目录不可用：{}", err))?;
    for file in &bundle.files {
        let path = desic_skill_runtime::validate_bundle_relative_path(&file.path)?;
        let resolved = canonical_root
            .join(&path)
            .canonicalize()
            .map_err(|_| format!("Skill bundle 缺少受锁定的文件：{}", path.replace('\\', "/")))?;
        if !resolved.starts_with(&canonical_root) {
            return Err("Skill bundle 文件路径超出存储目录".to_string());
        }
        let metadata = fs::metadata(&resolved).map_err(|err| err.to_string())?;
        if !metadata.is_file() || metadata.len() != file.bytes {
            return Err(format!("Skill bundle 文件与清单不匹配：{}", path));
        }
        let bytes = fs::read(&resolved).map_err(|err| err.to_string())?;
        if sha256_bytes(&bytes) != file.sha256.to_ascii_lowercase() {
            return Err(format!("Skill bundle 文件哈希不匹配：{}", path));
        }
    }
    Ok(canonical_root)
}

pub(crate) fn resolve_active_skill_entrypoint(
    app: &tauri::AppHandle,
    skill_id: &str,
    entrypoint_name: &str,
    active_skill_ids: &std::collections::HashSet<String>,
) -> Result<ResolvedSkillEntrypoint, String> {
    let skill_id = skill_id.trim();
    let entrypoint_name = entrypoint_name.trim();
    if skill_id.is_empty()
        || skill_id.len() > 120
        || entrypoint_name.is_empty()
        || entrypoint_name.len() > 64
    {
        return Err("Skill entrypoint 请求格式无效".to_string());
    }
    if !active_skill_ids.contains(skill_id) {
        return Err(format!("Skill {} 未在当前 Agent 会话中启用", skill_id));
    }
    let config = load_ai_config(app)?;
    if !config
        .skill_runtime_trust
        .get(skill_id)
        .copied()
        .unwrap_or(false)
    {
        return Err(format!("Skill {} 尚未获授脚本执行信任", skill_id));
    }
    let definition = config
        .skill_definitions
        .iter()
        .find(|item| item.id == skill_id)
        .ok_or_else(|| format!("找不到已启用的 Skill {}", skill_id))?;
    let bundle = definition
        .bundle
        .as_ref()
        .ok_or_else(|| format!("Skill {} 没有可执行 bundle", skill_id))?;
    let runtime = bundle
        .manifest
        .runtime
        .as_ref()
        .ok_or_else(|| format!("Skill {} 未声明 runtime", skill_id))?
        .clone();
    if !matches!(runtime.kind.as_str(), "node" | "python") {
        return Err(format!("Skill {} 的 runtime 暂不支持执行", skill_id));
    }
    let entrypoint = runtime
        .entrypoints
        .iter()
        .find(|item| item.name == entrypoint_name)
        .cloned()
        .ok_or_else(|| format!("Skill {} 未声明 entrypoint {}", skill_id, entrypoint_name))?;
    if !bundle
        .files
        .iter()
        .any(|file| file.path == entrypoint.script)
    {
        return Err(format!(
            "Skill entrypoint 脚本不在 bundle 清单中：{}",
            entrypoint.script
        ));
    }
    let bundle_root = verify_skill_bundle_store(skill_id, bundle)?;
    let script_path = bundle_root
        .join(desic_skill_runtime::validate_bundle_relative_path(
            &entrypoint.script,
        )?)
        .canonicalize()
        .map_err(|_| format!("Skill entrypoint 脚本不存在：{}", entrypoint.script))?;
    if !script_path.starts_with(&bundle_root) || !script_path.is_file() {
        return Err("Skill entrypoint 脚本不在受信任 bundle 内".to_string());
    }
    Ok(ResolvedSkillEntrypoint {
        skill_id: skill_id.to_string(),
        bundle_hash: bundle.bundle_hash.clone(),
        bundle_root,
        script_path,
        runtime,
        entrypoint,
        files: bundle.files.clone(),
        capabilities: bundle.manifest.capabilities.clone(),
    })
}

/// The per-run workspace root handed to the sidecar for one background Run.
///
/// Background Runs must read their Skills through the `skills` tool like every
/// other session, but each Run may pin a *different* published version of the
/// same Skill and up to three Runs execute concurrently. A single shared
/// `.cline/skills` directory would let one Run's snapshot overwrite another's,
/// silently feeding a model the wrong version while the Run record still claims
/// the pinned one. Giving each Run its own root keeps the snapshots isolated.
pub(crate) fn run_scoped_workspace_root(run_id: &str) -> Result<PathBuf, String> {
    let safe = sanitize_skill_dir_name(run_id);
    if safe.is_empty() || safe == "item" {
        return Err("Run 标识不可用于工作目录".to_string());
    }
    Ok(runtime_paths().work_dir.join("runs").join(safe))
}

/// Writes the version-locked Skill snapshots for one background Run and returns
/// the names to enable, so the caller can hand them to the `skills` tool.
pub(crate) fn sync_run_scoped_skill_files(
    run_id: &str,
    definitions: &[desic_storage_config::AiSkillDefinition],
    locked_versions: &std::collections::HashMap<String, u32>,
) -> Result<Vec<String>, String> {
    let root = run_scoped_workspace_root(run_id)?
        .join(".cline")
        .join("skills");
    // A crashed Run can leave a stale snapshot behind; never let it leak into
    // this Run's context.
    if root.exists() {
        fs::remove_dir_all(&root)
            .map_err(|err| format!("清理 Run Skill 目录 {} 失败：{}", root.display(), err))?;
    }
    fs::create_dir_all(&root).map_err(|err| err.to_string())?;
    let mut names = Vec::new();
    for skill in definitions {
        let id = skill.id.trim();
        if id.is_empty() || id == "desic-core-operations" {
            continue;
        }
        let dir = root.join(sanitize_skill_dir_name(id));
        materialize_cline_skill_directory(
            &dir,
            id,
            skill,
            locked_versions.get(id).copied().or(Some(1)),
        )?;
        names.push(id.to_string());
    }
    Ok(names)
}

/// Removes one background Run's private workspace. Best-effort: a failure here
/// must never fail the Run itself.
pub(crate) fn cleanup_run_scoped_workspace(run_id: &str) {
    if let Ok(root) = run_scoped_workspace_root(run_id) {
        if root.exists() {
            let _ = fs::remove_dir_all(&root);
        }
    }
}

fn imported_skill_id(value: &str) -> String {
    let mut id = value
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    while id.contains("--") {
        id = id.replace("--", "-");
    }
    id = id.trim_matches('-').chars().take(80).collect();
    if id.is_empty() {
        format!("imported-skill-{}", now_ms())
    } else {
        id
    }
}

fn parse_imported_skill(markdown: &str, fallback: &str) -> Result<AiSkillDefinition, String> {
    let mut name = String::new();
    let mut description = String::new();
    let mut body = markdown;
    if let Some(rest) = markdown.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            let frontmatter = &rest[..end];
            for line in frontmatter.lines() {
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                let value = value.trim().trim_matches(['\"', '\'']);
                match key.trim() {
                    "name" => name = value.to_string(),
                    "description" => description = value.to_string(),
                    _ => {}
                }
            }
            body = &rest[end + 5..];
        }
    }
    let id = imported_skill_id(if name.trim().is_empty() {
        fallback
    } else {
        &name
    });
    let description = if description.trim().is_empty() {
        format!("从 {} 导入的 Skill", fallback)
    } else {
        description.trim().to_string()
    };
    let content = body.trim().to_string();
    if content.is_empty() {
        return Err("SKILL.md 内容为空".to_string());
    }
    Ok(AiSkillDefinition {
        id: id.clone(),
        name: if name.trim().is_empty() {
            id.clone()
        } else {
            name.trim().to_string()
        },
        description,
        rules: String::new(),
        content,
        builtin: false,
        bundle: None,
    })
}

#[derive(Debug, Clone)]
struct ImportedSkillFile {
    path: String,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct ImportedSkillBundle {
    files: Vec<ImportedSkillFile>,
    source: desic_skill_runtime::SkillBundleSource,
}

fn ignored_imported_skill_path(path: &str) -> bool {
    path.split('/').any(|part| {
        part == ".git" || part == "node_modules" || (part.starts_with('.') && part != ".")
    })
}

fn collect_imported_directory_files(
    root: &Path,
    relative: &Path,
    files: &mut Vec<ImportedSkillFile>,
) -> Result<(), String> {
    let directory = root.join(relative);
    let mut entries = fs::read_dir(&directory)
        .map_err(|err| format!("读取 Skill 目录 {} 失败：{}", directory.display(), err))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "Skill bundle 文件名必须是 UTF-8".to_string())?;
        let child_relative = relative.join(&name);
        let child_display = child_relative.to_string_lossy().replace('\\', "/");
        // Hidden metadata, dependency trees, and Git state are not portable
        // Skill resources and must not affect an immutable bundle hash.
        if ignored_imported_skill_path(&child_display) {
            continue;
        }
        let file_type = entry.file_type().map_err(|err| err.to_string())?;
        if file_type.is_symlink() {
            return Err(format!(
                "Skill bundle 不接受符号链接：{}",
                child_relative.display()
            ));
        }
        if file_type.is_dir() {
            collect_imported_directory_files(root, &child_relative, files)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(format!(
                "Skill bundle 只接受普通文件：{}",
                child_relative.display()
            ));
        }
        let path = child_relative.to_string_lossy().replace('\\', "/");
        let path = desic_skill_runtime::validate_bundle_relative_path(&path)?;
        let metadata = entry.metadata().map_err(|err| err.to_string())?;
        if metadata.len() > desic_skill_runtime::MAX_SKILL_BUNDLE_FILE_BYTES {
            return Err(format!("Skill bundle 文件超过大小上限：{}", path));
        }
        files.push(ImportedSkillFile {
            path,
            bytes: fs::read(entry.path()).map_err(|err| err.to_string())?,
        });
    }
    Ok(())
}

fn normalize_imported_skill_files(
    mut files: Vec<ImportedSkillFile>,
) -> Result<Vec<ImportedSkillFile>, String> {
    if files.is_empty() || files.len() > desic_skill_runtime::MAX_SKILL_BUNDLE_FILES {
        return Err(format!(
            "Skill bundle 文件数量必须为 1-{}",
            desic_skill_runtime::MAX_SKILL_BUNDLE_FILES
        ));
    }
    if !files.iter().any(|file| file.path == "SKILL.md") {
        let roots = files
            .iter()
            .filter_map(|file| file.path.split_once('/').map(|(root, _)| root))
            .collect::<std::collections::HashSet<_>>();
        if roots.len() == 1 {
            let prefix = format!("{}/", roots.into_iter().next().unwrap_or_default());
            for file in &mut files {
                if let Some(path) = file.path.strip_prefix(&prefix) {
                    file.path = path.to_string();
                }
            }
        }
    }
    let mut total = 0_u64;
    let mut paths = std::collections::HashSet::new();
    for file in &mut files {
        file.path = desic_skill_runtime::validate_bundle_relative_path(&file.path)?;
        if !paths.insert(file.path.clone()) {
            return Err(format!("Skill bundle 包含重复文件：{}", file.path));
        }
        if file.bytes.len() as u64 > desic_skill_runtime::MAX_SKILL_BUNDLE_FILE_BYTES {
            return Err(format!("Skill bundle 文件超过大小上限：{}", file.path));
        }
        total = total
            .checked_add(file.bytes.len() as u64)
            .ok_or_else(|| "Skill bundle 总大小溢出".to_string())?;
    }
    if total > desic_skill_runtime::MAX_SKILL_BUNDLE_TOTAL_BYTES {
        return Err("Skill bundle 总大小超过上限".to_string());
    }
    if !paths.contains("SKILL.md") {
        return Err("Skill bundle 中必须包含根目录 SKILL.md".to_string());
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

fn read_imported_skill_bundle(
    source: &Path,
    origin: desic_skill_runtime::SkillBundleSource,
) -> Result<ImportedSkillBundle, String> {
    let files = if source.is_dir() {
        let mut files = Vec::new();
        collect_imported_directory_files(source, Path::new(""), &mut files)?;
        files
    } else if source
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("zip"))
    {
        let file = fs::File::open(source).map_err(|err| format!("打开 Skill ZIP 失败：{err}"))?;
        let mut archive =
            ZipArchive::new(file).map_err(|err| format!("读取 Skill ZIP 失败：{err}"))?;
        if archive.len() > desic_skill_runtime::MAX_SKILL_BUNDLE_FILES {
            return Err(format!(
                "Skill ZIP 文件数量超过 {}",
                desic_skill_runtime::MAX_SKILL_BUNDLE_FILES
            ));
        }
        let mut files = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).map_err(|err| err.to_string())?;
            if entry.is_dir() {
                continue;
            }
            let path = entry.name().replace('\\', "/");
            if ignored_imported_skill_path(&path) {
                continue;
            }
            let path = desic_skill_runtime::validate_bundle_relative_path(&path)?;
            if entry.size() > desic_skill_runtime::MAX_SKILL_BUNDLE_FILE_BYTES {
                return Err(format!("Skill ZIP 文件超过大小上限：{}", path));
            }
            let mut bytes = Vec::with_capacity(entry.size() as usize);
            entry
                .read_to_end(&mut bytes)
                .map_err(|err| err.to_string())?;
            files.push(ImportedSkillFile { path, bytes });
        }
        files
    } else {
        return Err("Skill 来源必须是包含 SKILL.md 的目录或 ZIP 文件".to_string());
    };
    Ok(ImportedSkillBundle {
        files: normalize_imported_skill_files(files)?,
        source: origin,
    })
}

fn imported_bundle_definition(
    bundle: &ImportedSkillBundle,
    fallback: &str,
) -> Result<AiSkillDefinition, String> {
    let markdown = bundle
        .files
        .iter()
        .find(|file| file.path == "SKILL.md")
        .ok_or_else(|| "Skill bundle 缺少 SKILL.md".to_string())?;
    let markdown = std::str::from_utf8(&markdown.bytes)
        .map_err(|_| "SKILL.md 必须是 UTF-8 文本".to_string())?;
    let mut definition = parse_imported_skill(markdown, fallback)?;
    let manifest = match bundle
        .files
        .iter()
        .find(|file| file.path == "desic-skill.json")
    {
        Some(file) => desic_skill_runtime::parse_runtime_manifest(
            std::str::from_utf8(&file.bytes)
                .map_err(|_| "desic-skill.json 必须是 UTF-8 文本".to_string())?,
        )?,
        None => desic_skill_runtime::SkillRuntimeManifest::default(),
    };
    let files = bundle
        .files
        .iter()
        .map(|file| desic_skill_runtime::SkillBundleFile {
            path: file.path.clone(),
            sha256: sha256_bytes(&file.bytes),
            bytes: file.bytes.len() as u64,
        })
        .collect();
    definition.bundle = Some(desic_skill_runtime::build_bundle_summary(
        files,
        bundle.source.clone(),
        manifest,
    )?);
    Ok(definition)
}

fn persist_imported_bundle_files(
    definition: &AiSkillDefinition,
    bundle: &ImportedSkillBundle,
) -> Result<(), String> {
    let summary = definition
        .bundle
        .as_ref()
        .ok_or_else(|| "Skill bundle 缺少文件清单".to_string())?;
    validate_skill_bundle_summary(summary)?;
    let target = skill_bundle_store_dir(&definition.id, summary)?;
    if target.exists() {
        return Ok(());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "Skill bundle 存储目录无效".to_string())?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("创建 Skill bundle 父目录 {} 失败: {err}", parent.display()))?;
    let staging = parent.join(format!(".{}-{}.staging", summary.bundle_hash, now_ms()));
    if staging.exists() {
        fs::remove_dir_all(&staging).map_err(|err| err.to_string())?;
    }
    fs::create_dir_all(&staging).map_err(|err| {
        format!(
            "创建 Skill bundle 暂存目录 {} 失败: {err}",
            staging.display()
        )
    })?;
    let result = (|| {
        for file in &bundle.files {
            let path = desic_skill_runtime::validate_bundle_relative_path(&file.path)?;
            let destination = staging.join(path);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    format!(
                        "创建 Skill bundle 文件目录 {} 失败: {err}",
                        parent.display()
                    )
                })?;
            }
            write_file_atomically(&destination, &file.bytes)?;
        }
        fs::rename(&staging, &target).map_err(|err| {
            format!(
                "固化 Skill bundle 到 {} 失败（暂存 {}）: {err}",
                target.display(),
                staging.display()
            )
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn builtin_skill_reference_files(id: &str) -> &'static [(&'static str, &'static str)] {
    match id {
        "desic-trade-operations" => &[
            ("references/trade-opportunity-workflow.md", "# Trade Opportunity Workflow\n\nDescribe the opportunity with symbol, direction, thesis, evidence timestamps, invalidation, sizing intent, and an explicit no-action path. A trade opportunity is analysis output, not an order.\n"),
            ("references/order-protection-reconciliation.md", "# Order and Protection Reconciliation\n\nBefore and after any permitted action, compare intended state with observed order, fill, position, and protection state. Treat unknown, partial, stale, or conflicting state as a reason to stop and re-check.\n"),
            ("references/perpetual-risk-fields.md", "# Perpetual Risk Fields\n\nKeep leverage, margin mode, mark price, maintenance margin, liquidation estimate, available balance, position size, and protection state distinct. Never infer an exchange liquidation result from an incomplete snapshot.\n"),
            ("references/risk-gates.md", "# Risk Gates\n\nRisk review may narrow, delay, or reject an action. It must identify the blocking fact, its observation time, and the smallest safe next step. Missing account or market evidence is not permission to guess.\n"),
            ("references/position-lifecycle.md", "# Position Lifecycle\n\nTrack intended, submitted, partially filled, open, reducing, protected, closed, cancelled, and unknown states separately. Reconcile fills and remaining quantity before issuing another position instruction.\n"),
            ("references/exit-and-protection.md", "# Exit and Protection\n\nA partial close does not remove protection for the remaining quantity. A full close clears protection only after the fill is confirmed. Do not duplicate, reverse, or amend an order from an unverified state.\n"),
            ("references/evidence-quality.md", "# Evidence Quality\n\nLabel each observation with source and time. Separate direct observations, derived calculations, hypotheses, and unknowns. Do not use a newer snapshot to rewrite an earlier calculation without describing the change.\n"),
            ("references/market-coverage.md", "# Market Coverage\n\nCheck instrument, timeframe, freshness, missing fields, and source coverage before drawing a conclusion. News, Smart Money, order flow, and derivative data remain separate evidence categories unless their relationship is explicitly supported.\n"),
        ],
        "okx-market-intelligence" => &[
            ("references/news-and-events.md", "# News and Events\n\nIdentify source, publication time, fetch time, event/article IDs, reaction window, related assets, importance, factual summary, possible impact, validation conditions, and risks.\n"),
            ("references/smart-money-evidence.md", "# Smart Money Evidence\n\nResolve the trader pool, then combine performance, positions, orders, positioning, taker flow, crowding, funding, basis, liquidation samples, and systemic stress. State sample, horizon, coverage, data version, counterexamples, and limitations.\n"),
        ],
        "market-radar-research" => &[
            ("references/ranking-semantics.md", "# Ranking Semantics\n\n`globalRank` is the saved all-market composite rank. `scopeRank` is recomputed inside the requested category and deterministic filter using the requested `rankingBasis`. Always state both the snapshot time and model version. Component values are weighted contributions to the final composite score.\n"),
            ("references/point-in-time-validation.md", "# Point-in-Time Validation\n\nUse only saved historical universes and later confirmed daily candles. Check status, snapshot dates, observations, model versions, chronological training and validation IC, quantile spreads, spread-cost proxy, turnover, regimes, and limitations. An accumulating report supports no effectiveness claim.\n"),
            ("references/research-boundary.md", "# Research Boundary\n\nMarket Radar prioritizes research. Rankings, rank changes, breadth, and validation diagnostics are not profit forecasts, trade signals, position sizing, or order instructions. Read independent live market, instrument, account, and risk evidence before any actionable trade workflow.\n"),
        ],
        _ => &[],
    }
}

pub(crate) fn ensure_builtin_skill_bundles() -> Result<(), String> {
    const BUILTIN_BUNDLE_IDS: [&str; 3] = [
        "desic-trade-operations",
        "okx-market-intelligence",
        "market-radar-research",
    ];
    let defaults = desic_storage_config::default_ai_skill_definitions();
    for id in BUILTIN_BUNDLE_IDS {
        let Some(skill) = defaults.iter().find(|skill| skill.id == id) else {
            return Err(format!("内置 Skill 定义缺失：{id}"));
        };
        let mut files = vec![ImportedSkillFile {
            path: "SKILL.md".to_string(),
            bytes: render_skill_markdown(id, skill, None).into_bytes(),
        }];
        files.extend(
            builtin_skill_reference_files(id)
                .iter()
                .map(|(path, content)| ImportedSkillFile {
                    path: (*path).to_string(),
                    bytes: content.as_bytes().to_vec(),
                }),
        );
        let bundle = ImportedSkillBundle {
            files: files.clone(),
            source: desic_skill_runtime::SkillBundleSource {
                kind: "builtin".to_string(),
                reference: Some(format!("desic://builtin/{id}")),
                revision: None,
                subpath: None,
            },
        };
        let summary = desic_skill_runtime::build_bundle_summary(
            files
                .iter()
                .map(|file| desic_skill_runtime::SkillBundleFile {
                    path: file.path.clone(),
                    sha256: sha256_bytes(&file.bytes),
                    bytes: file.bytes.len() as u64,
                })
                .collect(),
            bundle.source.clone(),
            desic_skill_runtime::SkillRuntimeManifest::default(),
        )?;
        let mut definition = skill.clone();
        definition.bundle = Some(summary);
        persist_imported_bundle_files(&definition, &bundle)?;
    }
    Ok(())
}

// ===== Agent 库（契约 v3 C1 / C2）=====
//
// 文件真相源：`<workspace>/.cline/agents/<id>/AGENTS.md`（可选 `references/*.md`）。
// 本模块只负责**路径、读写、内置安装**；解析、校验与渲染由 `desic_agent_automation` 提供，
// 调用方（ai_automation / lib.rs 工具宿主）拿到的是完整 AGENTS.md 文本，勿再二次格式化。

/// Agent 库根目录（`<workspace>/.cline/agents`）。
pub(crate) fn agent_library_dir() -> PathBuf {
    runtime_paths().cline_agents_dir
}

/// 校验 id 并解析出该 Agent 的库目录；非法 id（含路径分隔符、`..`、大写等）一律拒绝。
fn agent_bundle_dir_in(root: &Path, id: &str) -> Result<PathBuf, String> {
    let id = id.trim();
    if !desic_agent_automation::is_valid_agent_id(id) {
        return Err(format!(
            "Agent id 非法，拒绝访问 Agent 库：{id:?}（要求 {}）",
            desic_agent_automation::AGENT_ID_PATTERN_HINT
        ));
    }
    // 双保险：即使 id 校验被放宽，也要求解析结果是单一普通路径段。
    let mut components = Path::new(id).components();
    let single_normal = matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none();
    if !single_normal {
        return Err(format!("Agent id 非法，拒绝访问 Agent 库：{id:?}"));
    }
    Ok(root.join(id))
}

/// `AGENTS.md` 的绝对路径（不要求文件存在）。
pub(crate) fn agent_bundle_markdown_path(id: &str) -> Result<PathBuf, String> {
    Ok(
        agent_bundle_dir_in(&agent_library_dir(), id)?
            .join(desic_agent_automation::AGENT_FILE_NAME),
    )
}

/// 读取 Agent 文本；不存在返回 `Ok(None)`。
pub(crate) fn read_agent_bundle(id: &str) -> Result<Option<String>, String> {
    read_agent_bundle_in(&agent_library_dir(), id)
}

fn read_agent_bundle_in(root: &Path, id: &str) -> Result<Option<String>, String> {
    let path = agent_bundle_dir_in(root, id)?.join(desic_agent_automation::AGENT_FILE_NAME);
    match fs::read_to_string(&path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读取 Agent 文件 {} 失败: {error}", path.display())),
    }
}

/// `write_agent_bundle` 的结果：`wrote=false` 表示目标已存在且调用方要求不覆盖（迁移幂等）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentBundleWrite {
    pub path: PathBuf,
    pub wrote: bool,
}

/// 写入完整 AGENTS.md（frontmatter + 正文，**逐字写入，不做格式化**）。
///
/// 写前用 `desic_agent_automation::parse_agent_markdown` 校验，并要求 frontmatter 的 `id`
/// 与目录名一致（防串档）。`overwrite=false` 且文件已存在时跳过（`wrote=false`），
/// 供「off/auto/custom/旧模板」迁移与内置安装的幂等路径使用。
pub(crate) fn write_agent_bundle(
    id: &str,
    markdown: &str,
    overwrite: bool,
) -> Result<AgentBundleWrite, String> {
    write_agent_bundle_in(&agent_library_dir(), id, markdown, overwrite)
}

fn write_agent_bundle_in(
    root: &Path,
    id: &str,
    markdown: &str,
    overwrite: bool,
) -> Result<AgentBundleWrite, String> {
    let dir = agent_bundle_dir_in(root, id)?;
    let path = dir.join(desic_agent_automation::AGENT_FILE_NAME);
    if path.exists() && !overwrite {
        return Ok(AgentBundleWrite { path, wrote: false });
    }
    let definition = desic_agent_automation::parse_agent_markdown(markdown)
        .map_err(|error| format!("Agent 文件内容非法（目录 {id}）: {error}"))?;
    if definition.id != id {
        return Err(format!(
            "Agent 文件 frontmatter 的 id（{}）与目录名（{}）不一致",
            definition.id, id
        ));
    }
    fs::create_dir_all(&dir)
        .map_err(|error| format!("创建 Agent 目录 {} 失败: {error}", dir.display()))?;
    fs::write(&path, markdown.as_bytes())
        .map_err(|error| format!("写入 Agent 文件 {} 失败: {error}", path.display()))?;
    Ok(AgentBundleWrite { path, wrote: true })
}

/// 写入 `references/<relative_path>`（相对路径由 crate 校验：禁止绝对路径与 `..`）。
pub(crate) fn write_agent_reference(
    id: &str,
    relative_path: &str,
    content: &str,
) -> Result<PathBuf, String> {
    let dir = agent_bundle_dir_in(&agent_library_dir(), id)?;
    let relative = desic_agent_automation::validate_agent_reference_path(relative_path)?;
    let path = dir.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("创建 Agent 引用目录 {} 失败: {error}", parent.display()))?;
    }
    fs::write(&path, content.as_bytes())
        .map_err(|error| format!("写入 Agent 引用文件 {} 失败: {error}", path.display()))?;
    Ok(path)
}

/// 列出该 Agent 已有的 `references/*.md` 相对路径（`references/xxx.md` 形式）；无目录返回空。
pub(crate) fn list_agent_reference_paths(id: &str) -> Result<Vec<String>, String> {
    let dir = agent_bundle_dir_in(&agent_library_dir(), id)?
        .join(desic_agent_automation::AGENT_REFERENCES_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "读取 Agent 引用目录 {} 失败: {error}",
                dir.display()
            ))
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("读取 {} 条目失败: {error}", dir.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("读取 {} 类型失败: {error}", entry.path().display()))?;
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.to_ascii_lowercase().ends_with(".md") {
            continue;
        }
        paths.push(format!(
            "{}/{name}",
            desic_agent_automation::AGENT_REFERENCES_DIR
        ));
    }
    paths.sort();
    Ok(paths)
}

/// 读取 `references/<relative_path>`；不存在返回 `Ok(None)`。
pub(crate) fn read_agent_reference(
    id: &str,
    relative_path: &str,
) -> Result<Option<String>, String> {
    let dir = agent_bundle_dir_in(&agent_library_dir(), id)?;
    let relative = desic_agent_automation::validate_agent_reference_path(relative_path)?;
    let path = dir.join(relative);
    match fs::read_to_string(&path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "读取 Agent 引用文件 {} 失败: {error}",
            path.display()
        )),
    }
}

/// 库内已存在的 Agent id（目录名合法且含 `AGENTS.md`），按字典序返回。
pub(crate) fn list_agent_bundle_ids() -> Vec<String> {
    list_agent_bundle_ids_in(&agent_library_dir())
}

fn list_agent_bundle_ids_in(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        if !desic_agent_automation::is_valid_agent_id(&id) {
            continue;
        }
        if entry
            .path()
            .join(desic_agent_automation::AGENT_FILE_NAME)
            .is_file()
        {
            ids.push(id);
        }
    }
    ids.sort();
    ids
}

/// 删除整个 Agent 目录（不存在视为成功）。调用方负责确认该 Agent 非内置。
pub(crate) fn delete_agent_bundle(id: &str) -> Result<(), String> {
    let dir = agent_bundle_dir_in(&agent_library_dir(), id)?;
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("删除 Agent 目录 {} 失败: {error}", dir.display())),
    }
}

/// C31：内置 Agent 正文的**历史基线指纹**（sha256 hex，逐字节等于
/// `render_agent_markdown` 的输出）。
///
/// 背景（C31 顺手修掉的静默 bug）：落盘正文比内置基线旧、又不在安装清单里时，旧实现
/// 既不升级也不写日志 —— 用户机上的 `desic-contrarian-review` 就停在了 C23.1 之前的
/// 旧正文上（`3ebcbd70…`，实测值），永远升不上来。把"我们确实出厂过"的正文登记在这里，
/// 安装时就能按"**未改动的旧副本**"安全升级；用户改过的正文指纹既不在这里也不在清单里，
/// 依旧不覆盖。
pub(crate) const LEGACY_BUILTIN_AGENT_FINGERPRINTS: [(&str, &str); 1] = [
    // C23.1 之前出厂的反方正文（已被 C31 的对手盘版取代）。它与"永不升级"的旧落盘
    // 正文逐字节相同，是这条修复的真实现场样本。
    (
        "desic-contrarian-review",
        "3ebcbd709b852472b30762789ce6792174f66ac6f8c13530c9b1e4c1334f0733",
    ),
];

/// 内置 Agent 安装结果（带指纹清单的四态判定 + C31 的删除态）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BuiltinAgentInstall {
    /// 本次新建的文件数。
    pub written: usize,
    /// 本次升级为新版的文件数（清单 / 历史基线指纹证明"是上次我们装的那份、用户没动过"）。
    pub upgraded: usize,
    /// 保持不覆盖的文件数（用户改动，或无法证明是我们写的）。
    pub kept: usize,
    /// C31：本次清理掉的**已删除内置 Agent**目录数（只有证明是我们写的才会删）。
    pub removed: usize,
    /// 新建 / 升级 / 保留 / 清理的 id（**逐 id 留痕**，调用方按此记日志，绝不静默）。
    pub written_ids: Vec<String>,
    pub upgraded_ids: Vec<String>,
    pub kept_ids: Vec<String>,
    pub removed_ids: Vec<String>,
    /// 清单缺失且遇到"已存在但内容不是我们写的"的文件（调用方按此记一行日志）。
    pub manifest_missing: bool,
    /// 安装后的指纹清单；`manifest` 传入 None 时为 None（不猜测、不回写）。
    pub manifest: Option<std::collections::HashMap<String, String>>,
}

/// 该正文是不是"我们出厂过的某一版"（清单 + 历史基线指纹）。
fn builtin_agent_content_is_ours(
    id: &str,
    hash: &str,
    manifest: Option<&std::collections::HashMap<String, String>>,
) -> bool {
    if manifest
        .and_then(|entries| entries.get(id))
        .is_some_and(|previous| previous == hash)
    {
        return true;
    }
    LEGACY_BUILTIN_AGENT_FINGERPRINTS
        .iter()
        .any(|(baseline_id, baseline)| *baseline_id == id && *baseline == hash)
}

/// C31 的"删除清单"卸载：把**已删除内置 Agent** 的落盘目录清掉。
///
/// 只删能证明是我们写的（最后一版出厂指纹命中删除台账里的 `baselines`），或清单里
/// 记着我们写过的那一份；用户改过的文件一律保留（"用户改过就不覆盖"的同一原则），
/// 但会出现在 `kept_ids` 里被记日志，所以不会静默。
fn prune_removed_builtin_agent_bundles(
    root: &std::path::Path,
    manifest: Option<&std::collections::HashMap<String, String>>,
    result: &mut BuiltinAgentInstall,
) -> Result<(), String> {
    for removed in desic_agent_automation::REMOVED_BUILTIN_AGENTS.iter() {
        let dir = agent_bundle_dir_in(root, removed.id)?;
        let path = dir.join(desic_agent_automation::AGENT_FILE_NAME);
        if !path.exists() {
            continue;
        }
        let existing = fs::read(&path)
            .map_err(|error| format!("读取已删除 Agent 文件 {} 失败: {error}", path.display()))?;
        let existing_hash = sha256_bytes(&existing);
        let ours = removed
            .baselines
            .iter()
            .any(|baseline| *baseline == existing_hash)
            || manifest
                .and_then(|entries| entries.get(removed.id))
                .is_some_and(|previous| *previous == existing_hash);
        if !ours {
            result.kept_ids.push(removed.id.to_string());
            if manifest.is_none() {
                result.manifest_missing = true;
            }
            continue;
        }
        fs::remove_dir_all(&dir)
            .map_err(|error| format!("清理已删除的 Agent 目录 {} 失败: {error}", dir.display()))?;
        result.removed += 1;
        result.removed_ids.push(removed.id.to_string());
        if let Some(entries) = result.manifest.as_mut() {
            entries.remove(removed.id);
        }
    }
    Ok(())
}

/// 内置 Agent 包安装（四态 + C31 删除态，C1 + lead 裁决「安装清单指纹」）：
///
/// 1. 文件不存在 → 写入当前版本；
/// 2. 文件内容 == 当前内置渲染 → 跳过；
/// 3. 文件内容命中**清单指纹或历史基线指纹**（上次我们装的那份、用户没动过）→ **覆盖为新版**；
/// 4. 其它（用户改过，或无法证明是我们写的）→ 保持不覆盖，并**逐个 id 记进 `kept_ids`**；
/// 5. C31：`REMOVED_BUILTIN_AGENTS` 的落盘目录，能证明是我们写的就清理（`removed_ids`）。
///
/// 清单来自既有 `ai_automation_settings`（键 `builtin_agent_files_fingerprint`），
/// 由调用方读取/回写；本函数只做文件层判定，保持可测。
pub(crate) fn install_builtin_agent_bundles_with_manifest(
    root: &std::path::Path,
    manifest: Option<&std::collections::HashMap<String, String>>,
) -> Result<BuiltinAgentInstall, String> {
    let mut result = BuiltinAgentInstall {
        manifest: manifest.map(|_| std::collections::HashMap::new()),
        ..Default::default()
    };
    for id in desic_agent_automation::builtin_agent_ids() {
        let markdown = desic_agent_automation::builtin_agent_markdown(&id)
            .ok_or_else(|| format!("内置 Agent 定义缺失：{id}"))?;
        let expected = sha256_bytes(markdown.as_bytes());
        let dir = agent_bundle_dir_in(root, &id)?;
        let path = dir.join(desic_agent_automation::AGENT_FILE_NAME);
        // 只有"我们确实写下的内容"才进清单；未知文件的指纹**不猜测**（lead 裁决 3）。
        let next_fingerprint: Option<String>;
        if !path.exists() {
            fs::create_dir_all(&dir)
                .map_err(|error| format!("创建内置 Agent 目录 {} 失败: {error}", dir.display()))?;
            fs::write(&path, markdown.as_bytes())
                .map_err(|error| format!("写入内置 Agent 文件 {} 失败: {error}", path.display()))?;
            result.written += 1;
            result.written_ids.push(id.clone());
            next_fingerprint = Some(expected.clone());
        } else {
            let existing = fs::read(&path)
                .map_err(|error| format!("读取内置 Agent 文件 {} 失败: {error}", path.display()))?;
            let existing_hash = sha256_bytes(&existing);
            if existing_hash == expected {
                // 已是当前版本：这份内容就是我们的当前版本，可以记录。
                next_fingerprint = Some(expected.clone());
            } else if builtin_agent_content_is_ours(&id, &existing_hash, manifest) {
                // 命中清单或历史基线指纹 = "这就是我们上次装的那份" → 覆盖即安全升级。
                fs::write(&path, markdown.as_bytes()).map_err(|error| {
                    format!("升级内置 Agent 文件 {} 失败: {error}", path.display())
                })?;
                result.upgraded += 1;
                result.upgraded_ids.push(id.clone());
                next_fingerprint = Some(expected.clone());
            } else {
                // 用户改过，或无法证明是我们写的：不覆盖，但要**逐个 id 留痕**。
                result.kept += 1;
                result.kept_ids.push(id.clone());
                if manifest.is_none() {
                    result.manifest_missing = true;
                }
                // 保留该 id 上次记录的指纹（若曾有）：用户把它改回我们装过的版本时
                // 仍可安全升级；没有记录就不写，避免把"用户可能改过"的内容当成我们的。
                next_fingerprint = manifest.and_then(|entries| entries.get(&id)).cloned();
            }
        }
        if let (Some(next), Some(fingerprint)) = (result.manifest.as_mut(), next_fingerprint) {
            next.insert(id, fingerprint);
        }
    }
    prune_removed_builtin_agent_bundles(root, manifest, &mut result)?;
    Ok(result)
}

/// 内置 Agent 包安装（无清单路径，语义与有清单版一致）：补缺失文件、已存在不覆盖、
/// 顺手清理已删除的内置 Agent。返回本次新建的文件数。
pub(crate) fn install_builtin_agent_bundles_in(root: &std::path::Path) -> Result<usize, String> {
    let result = install_builtin_agent_bundles_with_manifest(root, None)?;
    log_builtin_agent_install(&result);
    Ok(result.written)
}

/// C31：内置资产升级**必须有日志**（旧实现只在"新建+升级"有量时打一行，
/// 静默保留的旧正文既无升级也无日志，正是那个 bug 的可见性缺口）。
pub(crate) fn log_builtin_agent_install(result: &BuiltinAgentInstall) {
    if result.manifest_missing {
        crate::boot_log("builtin agent fingerprint manifest missing; unmanaged files kept as-is");
    }
    if !result.removed_ids.is_empty() {
        crate::boot_log(&format!(
            "agents: removed obsolete builtin bundles={:?}",
            result.removed_ids
        ));
    }
    if !result.upgraded_ids.is_empty() {
        crate::boot_log(&format!(
            "agents: builtin bundles upgraded={:?}",
            result.upgraded_ids
        ));
    }
    if !result.written_ids.is_empty() {
        crate::boot_log(&format!(
            "agents: builtin bundles written={:?}",
            result.written_ids
        ));
    }
    if !result.kept_ids.is_empty() {
        crate::boot_log(&format!(
            "agents: builtin bundles kept (user-modified or unverifiable)={:?}",
            result.kept_ids
        ));
    }
}

/// 内置 Agent 包安装（失败只记录不阻断启动，与内置 Skill 同策略）
pub(crate) fn ensure_builtin_agent_bundles() -> Result<(), String> {
    // 无清单路径：只补缺失、已存在（无法证明是我们写的）不覆盖，日志由 `_in` 统一打。
    install_builtin_agent_bundles_in(&agent_library_dir()).map(|_| ())
}

/// 与 `ensure_builtin_skill_bundles_best_effort` 同款：任何错误只 `boot_log`，绝不冒泡阻断启动
/// （v0.1.38/39 的教训：裸 io 错误曾让 Windows 首次启动直接退出）。
fn ensure_builtin_agent_bundles_best_effort() {
    if let Err(error) = ensure_builtin_agent_bundles() {
        crate::boot_log(&format!("builtin agent bundles install failed: {error}"));
    }
}

fn skill_definition_text_matches(left: &AiSkillDefinition, right: &AiSkillDefinition) -> bool {
    left.id == right.id
        && left.name == right.name
        && left.description == right.description
        && left.rules == right.rules
        && left.content == right.content
        && left.builtin == right.builtin
}

fn rebuild_skill_bundle_after_definition_edit(
    definition: &AiSkillDefinition,
) -> Result<AiSkillDefinition, String> {
    let previous = definition
        .bundle
        .as_ref()
        .ok_or_else(|| "Skill bundle 缺少文件清单".to_string())?;
    validate_skill_bundle_summary(previous)?;
    let source_root = skill_bundle_store_dir(&definition.id, previous)?;
    let canonical_root = source_root
        .canonicalize()
        .map_err(|err| format!("无法读取原 Skill bundle：{}", err))?;
    let mut files = Vec::with_capacity(previous.files.len());
    for file in &previous.files {
        let path = desic_skill_runtime::validate_bundle_relative_path(&file.path)?;
        let bytes = if path == "SKILL.md" {
            render_skill_markdown(&definition.id, definition, None).into_bytes()
        } else {
            let resolved = canonical_root
                .join(&path)
                .canonicalize()
                .map_err(|_| format!("原 Skill bundle 缺少资源：{}", path.replace('\\', "/")))?;
            if !resolved.starts_with(&canonical_root) {
                return Err("原 Skill bundle 资源路径超出存储目录".to_string());
            }
            let bytes = fs::read(&resolved).map_err(|err| err.to_string())?;
            if bytes.len() as u64 != file.bytes || sha256_bytes(&bytes) != file.sha256 {
                return Err(format!("原 Skill bundle 资源已损坏：{}", path));
            }
            bytes
        };
        files.push(ImportedSkillFile { path, bytes });
    }
    let mut rebuilt = definition.clone();
    let bundle = ImportedSkillBundle {
        files,
        source: desic_skill_runtime::SkillBundleSource {
            kind: "edited".to_string(),
            reference: Some(previous.bundle_hash.clone()),
            revision: None,
            subpath: None,
        },
    };
    let manifest = previous.manifest.clone();
    let file_summaries = bundle
        .files
        .iter()
        .map(|file| desic_skill_runtime::SkillBundleFile {
            path: file.path.clone(),
            sha256: sha256_bytes(&file.bytes),
            bytes: file.bytes.len() as u64,
        })
        .collect();
    rebuilt.bundle = Some(desic_skill_runtime::build_bundle_summary(
        file_summaries,
        bundle.source.clone(),
        manifest,
    )?);
    persist_imported_bundle_files(&rebuilt, &bundle)?;
    Ok(rebuilt)
}

pub(crate) fn revoke_runtime_trust_for_changed_bundles(
    existing: Option<&AiConfig>,
    definitions: &[AiSkillDefinition],
    trust: &mut HashMap<String, bool>,
) {
    let Some(existing) = existing else {
        return;
    };
    for definition in definitions {
        let previous_hash = existing
            .skill_definitions
            .iter()
            .find(|item| item.id == definition.id)
            .and_then(|item| {
                item.bundle
                    .as_ref()
                    .map(|bundle| bundle.bundle_hash.as_str())
            });
        let next_hash = definition
            .bundle
            .as_ref()
            .map(|bundle| bundle.bundle_hash.as_str());
        if previous_hash != next_hash {
            trust.remove(&definition.id);
        }
    }
}

pub(crate) fn prepare_ai_skill_bundle_definitions(
    definitions: Vec<AiSkillDefinition>,
    existing: Option<&AiConfig>,
) -> Result<Vec<AiSkillDefinition>, String> {
    definitions
        .into_iter()
        .map(|definition| {
            let Some(bundle) = definition.bundle.as_ref() else {
                return Ok(definition);
            };
            validate_skill_bundle_summary(bundle)?;
            let stored = skill_bundle_store_dir(&definition.id, bundle)?;
            if !stored.is_dir() {
                return Err(format!(
                    "Skill {} 引用的 bundle 不在本机存储中，请重新导入来源",
                    definition.id
                ));
            }
            let should_fork = existing
                .and_then(|config| {
                    config
                        .skill_definitions
                        .iter()
                        .find(|item| item.id == definition.id)
                })
                .and_then(|previous| previous.bundle.as_ref().map(|item| (previous, item)))
                .is_some_and(|(previous, previous_bundle)| {
                    previous_bundle.bundle_hash == bundle.bundle_hash
                        && !skill_definition_text_matches(previous, &definition)
                });
            if should_fork {
                rebuild_skill_bundle_after_definition_edit(&definition)
            } else {
                Ok(definition)
            }
        })
        .collect()
}

fn persist_imported_skill_bundle(
    app: &tauri::AppHandle,
    bundle: ImportedSkillBundle,
    fallback: &str,
) -> Result<AiConfigSummary, String> {
    let skill = imported_bundle_definition(&bundle, fallback)?;
    persist_imported_bundle_files(&skill, &bundle)?;
    let _guard = lock_ai_config_writes()?;
    let mut config = load_ai_config_locked(app)?;
    let previous_config = config.clone();
    if let Some(existing) = config
        .skill_definitions
        .iter_mut()
        .find(|item| item.id == skill.id)
    {
        *existing = skill.clone();
    } else {
        config.skill_definitions.push(skill.clone());
    }
    config.enabled_skills.push(skill.id.clone());
    config.enabled_skills = normalize_ai_enabled_skills(config.enabled_skills);
    config.skill_definitions = merge_ai_skill_definitions(config.skill_definitions);
    revoke_runtime_trust_for_changed_bundles(
        Some(&previous_config),
        &config.skill_definitions,
        &mut config.skill_runtime_trust,
    );
    validate_ai_config(&config)?;
    save_ai_config(app, &config)?;
    sync_cline_skill_files_from_config(&config)?;
    drop(_guard);
    crate::ai_automation::sync_ai_skill_versions(app)?;
    let summary = ai_config_summary_from(config);
    let _ = app.emit("ai:config-updated", summary.clone());
    Ok(summary)
}

#[tauri::command]
pub(crate) async fn ai_skill_import(app: tauri::AppHandle, source: String) -> Result<AiConfigSummary, String> {
    crate::blocking_work::run_serial(move || {
        ai_skill_import_blocking(app, source)
    })
    .await
}

pub(crate) fn ai_skill_import_blocking(
    app: tauri::AppHandle,
    source: String,
) -> Result<AiConfigSummary, String> {
    let source = PathBuf::from(source.trim());
    if !source.is_absolute() {
        return Err("Skill 来源路径必须是绝对路径".to_string());
    }
    let fallback = source
        .file_stem()
        .or_else(|| source.file_name())
        .and_then(|value| value.to_str())
        .unwrap_or("imported-skill");
    let bundle = read_imported_skill_bundle(
        &source,
        desic_skill_runtime::SkillBundleSource {
            kind: "local".to_string(),
            reference: source
                .file_name()
                .and_then(|value| value.to_str())
                .map(str::to_string),
            revision: None,
            subpath: None,
        },
    )?;
    persist_imported_skill_bundle(&app, bundle, fallback)
}

#[tauri::command]
pub(crate) fn ai_skill_pick_source(
    app: tauri::AppHandle,
    kind: String,
) -> Result<Option<String>, String> {
    let selected = match kind.trim() {
        "directory" => app
            .dialog()
            .file()
            .set_title("选择包含 SKILL.md 的目录")
            .blocking_pick_folder(),
        "zip" => app
            .dialog()
            .file()
            .set_title("选择 Skill ZIP")
            .add_filter("Skill ZIP", &["zip"])
            .blocking_pick_file(),
        _ => return Err("未知的 Skill 来源类型".to_string()),
    };
    let Some(selected) = selected else {
        return Ok(None);
    };
    match selected {
        FilePath::Path(path) => Ok(Some(path.to_string_lossy().into_owned())),
        FilePath::Url(_) => Err("Skill 来源必须是本地路径".to_string()),
    }
}

#[tauri::command]
pub(crate) async fn ai_skill_install_git(
    app: tauri::AppHandle,
    url: String,
    reference: Option<String>,
    subpath: Option<String>,
) -> Result<AiConfigSummary, String> {
    let url = url.trim().to_string();
    if !(url.starts_with("https://") || url.starts_with("http://") || url.starts_with("git@")) {
        return Err("Git 地址只支持 http(s):// 或 git@ 主机格式".to_string());
    }
    let reference = reference
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if reference
        .as_deref()
        .is_some_and(|value| value.len() > 200 || value.chars().any(char::is_control))
    {
        return Err("Git ref 格式无效".to_string());
    }
    let subpath = subpath
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(desic_skill_runtime::validate_bundle_relative_path)
        .transpose()?;
    let repo = url
        .rsplit('/')
        .next()
        .unwrap_or("skill")
        .trim_end_matches(".git");
    let target = runtime_work_dir()
        .join(".cline")
        .join("imported-git-skills")
        .join(format!("{}-{}", sanitize_skill_dir_name(repo), now_ms()));
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }

    // Prefer system Git because it supports private repositories and SSH. The
    // archive fallback is deliberately limited to an unpinned public source.
    let mut command = Command::new("git");
    hide_windows_command_window(&mut command);
    command.arg("clone").arg("--depth").arg("1");
    if let Some(reference) = reference.as_deref() {
        command.arg("--branch").arg(reference);
    }
    let clone_result = command.arg(&url).arg(&target).output().await;
    let resolved_revision = match clone_result {
        Ok(output) if output.status.success() => {
            let mut revision_command = Command::new("git");
            hide_windows_command_window(&mut revision_command);
            revision_command
                .args(["-C"])
                .arg(&target)
                .args(["rev-parse", "HEAD"])
                .output()
                .await
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|value| value.trim().to_string())
                .filter(|value| {
                    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
        }
        Ok(output) => {
            return Err(format!(
                "Git 安装失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Err(_) if reference.is_some() => {
            return Err("未检测到 Git，无法按指定 ref 导入。请安装 Git 后重试。".to_string());
        }
        Err(_) => {
            let _ = fs::remove_dir_all(&target);
            download_skill_source_archive(&url, &target).await?;
            None
        }
    };

    let bundle_root = subpath
        .as_deref()
        .map(|value| target.join(value))
        .unwrap_or_else(|| target.clone());
    if !bundle_root.is_dir() {
        return Err(format!(
            "Git Skill 子目录不存在：{}",
            subpath.as_deref().unwrap_or(".")
        ));
    }
    let fallback = bundle_root
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("imported-skill");
    let bundle = read_imported_skill_bundle(
        &bundle_root,
        desic_skill_runtime::SkillBundleSource {
            kind: "git".to_string(),
            reference: Some(url),
            revision: resolved_revision,
            subpath,
        },
    )?;
    persist_imported_skill_bundle(&app, bundle, fallback)
}

/// 无 Git 时按顺序尝试的源码包下载地址。
///
/// 只支持公开的 GitHub / GitLab https 仓库：GitHub 用官方 API tarball
/// （跟随重定向，默认分支），GitLab 依次尝试 main 与 master 分支的
/// archive 接口。其余托管平台或 git@ 地址无法无 git 下载。
fn skill_source_archive_candidates(url: &str) -> Result<Vec<String>, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "无法解析 Git 地址".to_string())?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let segments: Vec<String> = parsed
        .path_segments()
        .map(|values| values.map(|value| value.to_string()).collect())
        .unwrap_or_default();
    if host == "github.com" && segments.len() >= 2 {
        let owner = &segments[0];
        let repo = segments[1].trim_end_matches(".git");
        if owner.is_empty() || repo.is_empty() {
            return Err("Git 地址缺少仓库所有者或名称".to_string());
        }
        return Ok(vec![format!(
            "https://api.github.com/repos/{owner}/{repo}/tarball"
        )]);
    }
    if host == "gitlab.com" && segments.len() >= 2 {
        let repo = segments
            .last()
            .map(|value| value.trim_end_matches(".git"))
            .unwrap_or("")
            .to_string();
        let group = segments[..segments.len() - 1].join("/");
        if group.is_empty() || repo.is_empty() {
            return Err("Git 地址缺少仓库组或名称".to_string());
        }
        let base = format!("https://gitlab.com/{group}/{repo}");
        return Ok(vec![
            format!("{base}/-/archive/main/{repo}-main.tar.gz"),
            format!("{base}/-/archive/master/{repo}-master.tar.gz"),
        ]);
    }
    Err(format!(
        "未检测到 Git，且 {} 不是 GitHub 或 GitLab 仓库。请安装 Git 后重试，或改用 GitHub/GitLab 的 https 地址。",
        if host.is_empty() { "该地址" } else { host.as_str() }
    ))
}

async fn download_skill_source_archive(url: &str, target: &Path) -> Result<(), String> {
    let candidates = skill_source_archive_candidates(url)?;
    let mut failures = Vec::<String>::new();
    for candidate in candidates {
        match http_download_skill_archive(&candidate).await {
            Ok(bytes) => return extract_skill_archive(&bytes, target),
            Err(error) => failures.push(error),
        }
    }
    Err(format!(
        "未检测到 Git，且无法从源码包接口下载该仓库（{}）。请确认仓库公开可访问，或安装 Git 后重试。",
        failures.join(" | ")
    ))
}

async fn http_download_skill_archive(url: &str) -> Result<Vec<u8>, String> {
    let response = reqwest::Client::new()
        .get(url)
        .header(reqwest::header::USER_AGENT, "Desic-Terminal")
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .map_err(|error| format!("下载失败：{error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    response
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|error| format!("读取下载内容失败：{error}"))
}

/// 解压 tar.gz 源码包到 target。
///
/// tar crate 的 unpack 会拒绝绝对路径与父目录穿越条目（目录穿越是
/// 恶意源码包最危险的向量之一）。GitHub/GitLab 源码包在顶层包了一层
/// 目录（`repo-sha/` 或 `repo-branch/`），这里把唯一的顶层目录提升为
/// target，让导入逻辑直接看到 SKILL.md。
fn extract_skill_archive(bytes: &[u8], target: &Path) -> Result<(), String> {
    let decoder = flate2::read::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(decoder);
    let staging_parent = target
        .parent()
        .ok_or_else(|| "Skill 目标路径无效".to_string())?;
    let staging = staging_parent.join(format!(".skill-unpack-{}", now_ms()));
    fs::create_dir_all(&staging).map_err(|error| format!("创建解压目录失败：{error}"))?;
    if let Err(error) = archive.unpack(&staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("解压源码包失败：{error}"));
    }
    let promoted = match fs::read_dir(&staging) {
        Ok(mut entries) => {
            let first = entries.next();
            let second = entries.next();
            match (first, second) {
                (Some(Ok(first)), None)
                    if first.file_type().map(|kind| kind.is_dir()).unwrap_or(false) =>
                {
                    first.path()
                }
                _ => staging.clone(),
            }
        }
        Err(_) => staging.clone(),
    };
    let _ = fs::remove_dir_all(target);
    fs::rename(&promoted, target).map_err(|error| format!("移动解压内容失败：{error}"))?;
    if promoted != staging {
        let _ = fs::remove_dir_all(&staging);
    }
    Ok(())
}

/// One on-demand file inside a Skill directory, addressed by a relative path.
#[derive(Debug, Clone)]
pub(crate) struct AiSkillResource {
    pub path: String,
    pub contents: String,
}

/// A Skill plus the progressive-disclosure resources it exposes.
#[derive(Debug, Clone)]
pub(crate) struct AiSkillBundle {
    pub definition: AiSkillDefinition,
    pub resources: Vec<AiSkillResource>,
}

/// Writes an application-owned, non-persistent Skill for a narrowly scoped
/// interaction. These Skills are never inserted into the user's AI
/// configuration; the caller must still explicitly include its id in the
/// per-run Cline configuration before it can be used.
///
/// A bundle whose body already carries its own Markdown structure is written
/// verbatim under generated frontmatter, so it keeps the standard
/// `SKILL.md` + `docs/` layout rather than the legacy 规则/内容 sections.
pub(crate) fn sync_cline_runtime_scoped_skill(bundle: &AiSkillBundle) -> Result<(), String> {
    let skill = &bundle.definition;
    let id = skill.id.trim();
    if id.is_empty() || !is_runtime_scoped_skill_id(id) {
        return Err("未知的运行时 Skill 标识".to_string());
    }
    let root = runtime_paths().cline_skills_dir;
    fs::create_dir_all(&root).map_err(|err| err.to_string())?;
    let dir = root.join(sanitize_skill_dir_name(id));
    fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let content = format!(
        "---\nname: {}\ndescription: {}\ndisabled: false\n---\n\n{}\n",
        yaml_scalar(id),
        yaml_scalar(&skill.description),
        skill.content.trim(),
    );
    write_file_atomically(&dir.join("SKILL.md"), content.as_bytes())?;
    for resource in &bundle.resources {
        let relative = validated_skill_resource_path(&resource.path)?;
        let target = dir.join(&relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("创建 Skill 资源目录 {} 失败：{}", parent.display(), err))?;
        }
        write_file_atomically(&target, resource.contents.as_bytes())?;
    }
    Ok(())
}

/// Validates a Skill-relative resource path.
///
/// Rejects absolute paths, parent traversal, and non-normal components so a
/// bundle can only ever write inside its own Skill directory.
pub(crate) fn validated_skill_resource_path(value: &str) -> Result<PathBuf, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("Skill 资源路径不能为空".to_string());
    }
    if trimmed.len() > 180 {
        return Err("Skill 资源路径过长".to_string());
    }
    if trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(format!("Skill 资源路径不合法：{}", trimmed));
    }
    let candidate = Path::new(trimmed);
    if candidate.is_absolute() {
        return Err(format!("Skill 资源路径必须是相对路径：{}", trimmed));
    }
    // `Path::components` silently drops `.` segments, so reject any dot-prefixed
    // segment on the raw text before normalization can hide it.
    if trimmed
        .split('/')
        .any(|segment| segment.is_empty() || segment.starts_with('.'))
    {
        return Err(format!("Skill 资源路径不合法：{}", trimmed));
    }
    let mut normalized = PathBuf::new();
    for component in candidate.components() {
        match component {
            std::path::Component::Normal(part) => {
                let text = part
                    .to_str()
                    .ok_or_else(|| format!("Skill 资源路径不合法：{}", trimmed))?;
                if text.starts_with('.') {
                    return Err(format!("Skill 资源路径不合法：{}", trimmed));
                }
                normalized.push(text);
            }
            _ => return Err(format!("Skill 资源路径不合法：{}", trimmed)),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(format!("Skill 资源路径不合法：{}", trimmed));
    }
    Ok(normalized)
}

/// Reads one on-demand resource belonging to an application-owned Skill.
///
/// The path is validated, resolved inside the Skill directory, and the final
/// target must be a regular file that is still inside that directory after
/// symlink resolution.
pub(crate) fn read_cline_skill_resource(
    skill_id: &str,
    resource_path: &str,
    active_skill_ids: &[String],
    workspace_skills_dir: Option<&Path>,
) -> Result<String, String> {
    let id = skill_id.trim();
    if id.is_empty() {
        return Err("Skill 标识不能为空".to_string());
    }
    // Any Skill loaded for this turn may expose its own reference documents; the
    // active set is the authorization boundary, not a hard-coded id. The path
    // checks below remain the actual containment guarantee.
    let authorized =
        is_runtime_scoped_skill_id(id) || active_skill_ids.iter().any(|active| active.trim() == id);
    if !authorized {
        return Err(format!("本次会话未加载 Skill：{id}"));
    }
    let relative = validated_skill_resource_path(resource_path)?;
    let dir = workspace_skills_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| runtime_paths().cline_skills_dir)
        .join(sanitize_skill_dir_name(id));
    let root = dir
        .canonicalize()
        .map_err(|err| format!("Skill 目录不可用：{}", err))?;
    let target = root.join(&relative);
    let resolved = target.canonicalize().map_err(|_| {
        format!(
            "Skill 资源不存在：{}",
            relative.to_string_lossy().replace('\\', "/")
        )
    })?;
    if !resolved.starts_with(&root) {
        return Err("Skill 资源路径超出该 Skill 目录".to_string());
    }
    let metadata = fs::metadata(&resolved).map_err(|err| err.to_string())?;
    if !metadata.is_file() {
        return Err("Skill 资源不是普通文件".to_string());
    }
    if metadata.len() > 256 * 1024 {
        return Err("Skill 资源超过 256KB 读取上限".to_string());
    }
    fs::read_to_string(&resolved).map_err(|err| format!("读取 Skill 资源失败：{}", err))
}

fn is_runtime_scoped_skill_id(id: &str) -> bool {
    matches!(id, "systematic-strategy-authoring")
}

fn is_runtime_scoped_skill_dir(name: &str) -> bool {
    is_runtime_scoped_skill_id(name)
}

fn sanitize_skill_dir_name(value: &str) -> String {
    let safe = value
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect::<String>();
    let safe = safe.trim_matches(|ch: char| ch == ' ' || ch == '.');
    if safe.is_empty() {
        "item".to_string()
    } else {
        safe.to_string()
    }
}

fn yaml_scalar(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{}\"", escaped)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AiConnectionProbeProtocol {
    OpenAiResponses,
    AnthropicMessages,
    GeminiGenerateContent,
    OpenAiChat,
}

fn ai_connection_probe_protocol(provider: &str) -> AiConnectionProbeProtocol {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai-native" => AiConnectionProbeProtocol::OpenAiResponses,
        "anthropic" | "minimax" => AiConnectionProbeProtocol::AnthropicMessages,
        "gemini" => AiConnectionProbeProtocol::GeminiGenerateContent,
        _ => AiConnectionProbeProtocol::OpenAiChat,
    }
}

/// 该供应商是否走 OpenAI 风格的 HTTP 接口（可能提供 `/audio/transcriptions`）。
/// 本机 CLI、Anthropic、Gemini 一类不适用。
pub(crate) fn ai_provider_speaks_openai_http(provider: &str) -> bool {
    !ai_provider_uses_local_cli(provider)
        && matches!(
            ai_connection_probe_protocol(provider),
            AiConnectionProbeProtocol::OpenAiChat | AiConnectionProbeProtocol::OpenAiResponses
        )
}

fn ai_provider_uses_local_cli(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "openai-codex-cli" | "claude-code"
    )
}

fn ai_model_is_configured(provider: &str, api_key: &str) -> bool {
    ai_provider_uses_local_cli(provider) || !api_key.trim().is_empty()
}

fn ai_auth_summary(provider: &str, api_key: &str) -> String {
    if ai_provider_uses_local_cli(provider) {
        "本机 CLI".to_string()
    } else {
        mask_key(api_key)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexProviderRoute {
    provider_id: String,
    name: String,
    base_url: String,
    wire_api: String,
    requires_openai_auth: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    env_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supports_websockets: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_max_retries: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_max_retries: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_idle_timeout_ms: Option<u64>,
}

fn valid_codex_config_id(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_environment_variable_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    matches!(bytes.next(), Some(byte) if byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn parse_codex_provider_route(content: &str) -> Result<Option<CodexProviderRoute>, String> {
    let config = content
        .parse::<toml::Value>()
        .map_err(|err| format!("Codex config.toml 语法无效：{err}"))?;
    let Some(provider_id) = config
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let Some(provider) = config
        .get("model_providers")
        .and_then(toml::Value::as_table)
        .and_then(|providers| providers.get(provider_id))
        .and_then(toml::Value::as_table)
    else {
        // Built-in provider ids do not need to be reconstructed after user config is ignored.
        return Ok(None);
    };
    if !valid_codex_config_id(provider_id) {
        return Err("Codex model_provider 只能包含字母、数字、下划线和连字符".to_string());
    }
    let base_url = provider
        .get("base_url")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Codex Provider {provider_id} 缺少 base_url"))?;
    let parsed_url = reqwest::Url::parse(base_url)
        .map_err(|_| format!("Codex Provider {provider_id} 的 base_url 无效"))?;
    if !matches!(parsed_url.scheme(), "http" | "https")
        || !parsed_url.username().is_empty()
        || parsed_url.password().is_some()
        || parsed_url.query().is_some()
        || parsed_url.fragment().is_some()
    {
        return Err(format!(
            "Codex Provider {provider_id} 的 base_url 必须是无凭据、无片段的 HTTP(S) URL"
        ));
    }
    let wire_api = provider
        .get("wire_api")
        .and_then(toml::Value::as_str)
        .unwrap_or("responses")
        .trim();
    if wire_api != "responses" {
        return Err(format!(
            "Codex Provider {provider_id} 的 wire_api={wire_api} 暂不受支持"
        ));
    }
    let env_key = provider
        .get("env_key")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            if valid_environment_variable_name(value) {
                Ok(value.to_string())
            } else {
                Err(format!(
                    "Codex Provider {provider_id} 的 env_key 不是有效环境变量名"
                ))
            }
        })
        .transpose()?;
    let bounded_u64 = |key: &str, maximum: u64| -> Result<Option<u64>, String> {
        provider
            .get(key)
            .map(|value| {
                value
                    .as_integer()
                    .filter(|value| *value >= 0 && (*value as u64) <= maximum)
                    .map(|value| value as u64)
                    .ok_or_else(|| format!("Codex Provider {provider_id} 的 {key} 超出允许范围"))
            })
            .transpose()
    };
    Ok(Some(CodexProviderRoute {
        provider_id: provider_id.to_string(),
        name: provider
            .get("name")
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(provider_id)
            .chars()
            .filter(|ch| !ch.is_control())
            .take(120)
            .collect(),
        base_url: base_url.trim_end_matches('/').to_string(),
        wire_api: wire_api.to_string(),
        requires_openai_auth: provider
            .get("requires_openai_auth")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false),
        env_key,
        supports_websockets: provider
            .get("supports_websockets")
            .and_then(toml::Value::as_bool),
        request_max_retries: bounded_u64("request_max_retries", 100)?,
        stream_max_retries: bounded_u64("stream_max_retries", 100)?,
        stream_idle_timeout_ms: bounded_u64("stream_idle_timeout_ms", 3_600_000)?,
    }))
}

pub(crate) fn load_codex_provider_route() -> Result<Option<CodexProviderRoute>, String> {
    let config_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
            std::env::var_os(home_var)
                .map(PathBuf::from)
                .map(|home| home.join(".codex"))
        });
    let Some(path) = config_home.map(|home| home.join("config.toml")) else {
        return Ok(None);
    };
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("读取 Codex config.toml 失败：{err}")),
    };
    parse_codex_provider_route(&content)
}

fn safe_cli_version(output: &std::process::Output) -> Option<String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(line.chars().take(80).collect())
}

fn ai_cli_candidates(program: &str) -> Vec<PathBuf> {
    let executable_name = if cfg!(windows) {
        format!("{program}.cmd")
    } else {
        program.to_string()
    };
    // A GUI-launched process can have a narrower PATH than an interactive shell.
    // On Windows, prefer known absolute npm locations before a bare command name.
    let mut candidates = if cfg!(windows) {
        Vec::new()
    } else {
        vec![PathBuf::from(program)]
    };
    for env_name in ["NVM_BIN", "VOLTA_HOME"] {
        if let Some(path) = std::env::var_os(env_name).map(PathBuf::from) {
            let bin = if env_name == "VOLTA_HOME" {
                path.join("bin")
            } else {
                path
            };
            candidates.push(bin.join(&executable_name));
        }
    }
    if cfg!(windows) {
        if let Some(app_data) = std::env::var_os("APPDATA").map(PathBuf::from) {
            candidates.push(app_data.join("npm").join(&executable_name));
        }
    }
    let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    if let Some(home) = std::env::var_os(home_var).map(PathBuf::from) {
        for relative in [
            ".local/bin",
            ".npm-global/bin",
            ".volta/bin",
            "AppData/Roaming/npm",
        ] {
            candidates.push(home.join(relative).join(&executable_name));
        }
        let nvm_versions = home.join(".nvm/versions/node");
        if let Ok(entries) = fs::read_dir(nvm_versions) {
            let mut versioned = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path().join("bin").join(&executable_name))
                .collect::<Vec<_>>();
            versioned.sort_by(|left, right| right.cmp(left));
            candidates.extend(versioned);
        }
    }
    if !cfg!(windows) {
        candidates.extend([
            PathBuf::from("/opt/homebrew/bin").join(&executable_name),
            PathBuf::from("/usr/local/bin").join(&executable_name),
        ]);
    } else {
        candidates.push(PathBuf::from(program));
    }
    let mut unique = Vec::new();
    for candidate in candidates {
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    unique
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn hide_windows_command_window(command: &mut tokio::process::Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_windows_command_window(_command: &mut tokio::process::Command) {}

#[cfg(windows)]
fn hide_windows_std_command_window(command: &mut std::process::Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

async fn ai_cli_output(program: &std::path::Path, args: &[&str]) -> Option<std::process::Output> {
    let mut command = if cfg!(windows) {
        let mut command = tokio::process::Command::new("cmd");
        command.arg("/C").arg(program);
        command
    } else {
        tokio::process::Command::new(program)
    };
    hide_windows_command_window(&mut command);
    command.args(args).kill_on_drop(true);
    tokio::time::timeout(std::time::Duration::from_secs(8), command.output())
        .await
        .ok()?
        .ok()
}

pub(crate) async fn resolve_ai_cli_executable(
    program: &str,
) -> Option<(PathBuf, std::process::Output)> {
    for candidate in ai_cli_candidates(program) {
        let Some(output) = ai_cli_output(&candidate, &["--version"]).await else {
            continue;
        };
        if output.status.success() {
            return Some((candidate, output));
        }
    }
    None
}

async fn read_ai_local_cli_status(provider: &str) -> AiLocalCliStatus {
    let (name, program, status_args, login_command) = match provider {
        "openai-codex-cli" => ("Codex", "codex", vec!["login", "status"], "codex login"),
        _ => (
            "Claude Code",
            "claude",
            vec!["auth", "status", "--json"],
            "claude auth login",
        ),
    };
    let resolved = resolve_ai_cli_executable(program).await;
    let executable = resolved.as_ref().map(|(path, _)| path.clone());
    let version_output = resolved.as_ref().map(|(_, output)| output);
    let installed = executable.is_some();
    let version = version_output.and_then(safe_cli_version);
    let status_output = match executable.as_deref() {
        Some(executable) => ai_cli_output(executable, &status_args).await,
        None => None,
    };
    let mut authenticated = false;
    let mut auth_method = None;
    if let Some(output) = status_output
        .as_ref()
        .filter(|output| output.status.success())
    {
        if provider == "openai-codex-cli" {
            let status_text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .to_ascii_lowercase();
            authenticated = status_text.contains("logged in");
            auth_method = authenticated.then(|| {
                if status_text.contains("api key") {
                    "API Key".to_string()
                } else {
                    "ChatGPT OAuth".to_string()
                }
            });
        } else if let Ok(status) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
            authenticated = status
                .get("loggedIn")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            auth_method = status
                .get("authMethod")
                .and_then(serde_json::Value::as_str)
                .map(|method| match method {
                    "oauth_token" => "Claude OAuth".to_string(),
                    "api_key" => "API Key".to_string(),
                    other => other.to_string(),
                });
        }
    }
    AiLocalCliStatus {
        id: provider.to_string(),
        name: name.to_string(),
        installed,
        authenticated,
        version,
        auth_method,
        login_command: login_command.to_string(),
    }
}

#[tauri::command]
pub(crate) async fn ai_local_auth_status() -> Result<AiLocalAuthStatus, String> {
    let (codex, claude) = tokio::join!(
        read_ai_local_cli_status("openai-codex-cli"),
        read_ai_local_cli_status("claude-code")
    );
    Ok(AiLocalAuthStatus {
        providers: vec![codex, claude],
    })
}

fn resolve_ai_connection_test_model(
    stored: Option<&AiConfig>,
    update: &AiModelConfigUpdate,
) -> Result<AiModelConfig, String> {
    let id = update.id.trim().to_string();
    let name = update.name.trim().to_string();
    let provider = update.provider.trim().to_string();
    let model = update.model.trim().to_string();
    let base_url = update.base_url.trim().trim_end_matches('/').to_string();
    if id.is_empty()
        || name.is_empty()
        || provider.is_empty()
        || model.is_empty()
        || base_url.is_empty()
    {
        return Err("请补全选中模型的名称、Provider、Model ID 和 Base URL".to_string());
    }
    let stored_model = stored.and_then(|config| config.models.iter().find(|item| item.id == id));
    let stored_key = stored_model
        .map(|item| item.api_key.trim())
        .filter(|value| !value.is_empty());
    let api_key = update
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(stored_key)
        .unwrap_or_default()
        .to_string();
    if api_key.is_empty() && !ai_provider_uses_local_cli(&provider) {
        return Err(format!("AI 模型配置缺少 API Key：{}", name));
    }
    Ok(AiModelConfig {
        id,
        name,
        provider,
        model,
        base_url,
        api_key,
        permission_mode: normalize_ai_permission_mode(update.permission_mode.as_deref()),
        reasoning_depth: normalize_ai_reasoning_depth(update.reasoning_depth.as_deref()),
        context_window: normalize_context_window(
            update
                .context_window
                .or_else(|| stored_model.and_then(|item| item.context_window)),
        )?,
    })
}

fn ai_connection_probe_endpoint(model: &AiModelConfig) -> Result<String, String> {
    let base_url = model.base_url.trim_end_matches('/');
    match ai_connection_probe_protocol(&model.provider) {
        AiConnectionProbeProtocol::OpenAiResponses => Ok(format!("{base_url}/responses")),
        AiConnectionProbeProtocol::AnthropicMessages => Ok(format!("{base_url}/messages")),
        AiConnectionProbeProtocol::OpenAiChat => Ok(format!("{base_url}/chat/completions")),
        AiConnectionProbeProtocol::GeminiGenerateContent => {
            let mut endpoint = reqwest::Url::parse(base_url)
                .map_err(|error| format!("AI Base URL 无效：{}", error))?;
            endpoint
                .path_segments_mut()
                .map_err(|_| "Gemini Base URL 不能作为 API 基础地址".to_string())?
                .pop_if_empty()
                .push("models")
                .push(&model.model);
            Ok(format!(
                "{}:generateContent",
                endpoint.as_str().trim_end_matches('/')
            ))
        }
    }
}

#[tauri::command]
pub(crate) async fn ai_test_connection(
    app: tauri::AppHandle,
    model: AiModelConfigUpdate,
) -> Result<AiConnectionTestResult, String> {
    let stored = match load_ai_config(&app) {
        Ok(config) => Some(config),
        Err(error) if is_unconfigured_ai_config_error(&error) => None,
        Err(error) => return Err(error),
    };
    let selected = resolve_ai_connection_test_model(stored.as_ref(), &model)?;
    if ai_provider_uses_local_cli(&selected.provider) {
        let status = read_ai_local_cli_status(&selected.provider).await;
        if !status.installed {
            return Err(format!("未检测到 {}，请先安装官方 CLI", status.name));
        }
        if !status.authenticated {
            return Err(format!(
                "{} 尚未登录，请先运行：{}",
                status.name, status.login_command
            ));
        }
        return Ok(AiConnectionTestResult {
            id: selected.id,
            name: selected.name,
            provider: selected.provider,
            model: selected.model,
            context_window: selected.context_window,
        });
    }
    let protocol = ai_connection_probe_protocol(&selected.provider);
    let endpoint = ai_connection_probe_endpoint(&selected)?;
    let body = match protocol {
        AiConnectionProbeProtocol::OpenAiResponses => json!({
            "model": selected.model,
            "input": "只回复两个字：收到",
            "max_output_tokens": 16
        }),
        AiConnectionProbeProtocol::AnthropicMessages => json!({
            "model": selected.model,
            "max_tokens": 16,
            "messages": [{ "role": "user", "content": "只回复两个字：收到" }]
        }),
        AiConnectionProbeProtocol::GeminiGenerateContent => json!({
            "contents": [{ "role": "user", "parts": [{ "text": "只回复两个字：收到" }] }],
            "generationConfig": { "maxOutputTokens": 16 }
        }),
        AiConnectionProbeProtocol::OpenAiChat => {
            let mut body = json!({
                "model": selected.model,
                "stream": false,
                "max_tokens": 16,
                "messages": [{ "role": "user", "content": "只回复两个字：收到" }]
            });
            let provider = selected.provider.trim().to_ascii_lowercase();
            let model = selected.model.trim().to_ascii_lowercase();
            if provider == "doubao"
                || (provider == "moonshot" && matches!(model.as_str(), "kimi-k2.6" | "kimi-k2.5"))
            {
                body["thinking"] = json!({ "type": "disabled" });
            }
            body
        }
    };
    let client = reqwest_client()?;
    let mut request = client
        .post(endpoint)
        .header(CONTENT_TYPE, "application/json");
    request = match protocol {
        AiConnectionProbeProtocol::AnthropicMessages => request
            .header("x-api-key", &selected.api_key)
            .header("anthropic-version", "2023-06-01"),
        AiConnectionProbeProtocol::GeminiGenerateContent => {
            request.header("x-goog-api-key", &selected.api_key)
        }
        AiConnectionProbeProtocol::OpenAiResponses | AiConnectionProbeProtocol::OpenAiChat => {
            request.header(AUTHORIZATION, format!("Bearer {}", selected.api_key))
        }
    };
    let response = request
        .json(&body)
        .send()
        .await
        .map_err(|err| format!("AI test failed: {}", err))?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(format!(
            "AI test HTTP {}: {}",
            status,
            sanitize_secret(&text, &selected.api_key)
        ));
    }
    Ok(AiConnectionTestResult {
        id: selected.id,
        name: selected.name,
        provider: selected.provider,
        model: selected.model,
        context_window: selected.context_window,
    })
}

/// 拉取模型列表只需要连接信息（provider/baseUrl/apiKey），不要求 Model ID——
/// 用户通常还没选定模型。apiKey 为空时回落到已保存配置的 Key，与连接测试一致。
struct AiModelListAccess {
    provider: String,
    base_url: String,
    api_key: String,
}

fn resolve_ai_model_list_access(
    stored: Option<&AiConfig>,
    update: &AiModelConfigUpdate,
) -> Result<AiModelListAccess, String> {
    let provider = update.provider.trim().to_string();
    let base_url = update.base_url.trim().trim_end_matches('/').to_string();
    if provider.is_empty() || base_url.is_empty() {
        return Err("请补全选中模型的 Provider 和 Base URL".to_string());
    }
    let id = update.id.trim();
    let stored_model = stored.and_then(|config| config.models.iter().find(|item| item.id == id));
    let stored_key = stored_model
        .map(|item| item.api_key.trim())
        .filter(|value| !value.is_empty());
    let api_key = update
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(stored_key)
        .unwrap_or_default()
        .to_string();
    if api_key.is_empty() {
        let label = if update.name.trim().is_empty() {
            provider.as_str()
        } else {
            update.name.trim()
        };
        return Err(format!("AI 模型配置缺少 API Key：{}", label));
    }
    Ok(AiModelListAccess {
        provider,
        base_url,
        api_key,
    })
}

/// OpenAI 与 Anthropic 的模型列表响应都是 `data[].id` 包装。
fn parse_data_wrapped_model_list(payload: &serde_json::Value) -> Vec<String> {
    payload
        .get("data")
        .and_then(|data| data.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(|id| id.as_str()))
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Gemini 的 `/models` 同时返回 embedding 等非生成模型，只保留支持
/// generateContent 的条目，并去掉 `models/` 资源名前缀。
fn parse_gemini_model_list(payload: &serde_json::Value) -> Vec<String> {
    payload
        .get("models")
        .and_then(|models| models.as_array())
        .map(|items| {
            items
                .iter()
                .filter(|item| {
                    item.get("supportedGenerationMethods")
                        .and_then(|methods| methods.as_array())
                        .map(|methods| {
                            methods
                                .iter()
                                .any(|method| method.as_str() == Some("generateContent"))
                        })
                        .unwrap_or(false)
                })
                .filter_map(|item| item.get("name").and_then(|name| name.as_str()))
                .map(|name| name.trim().trim_start_matches("models/").to_string())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[tauri::command]
pub(crate) async fn ai_list_models(
    app: tauri::AppHandle,
    model: AiModelConfigUpdate,
) -> Result<Vec<String>, String> {
    let stored = match load_ai_config(&app) {
        Ok(config) => Some(config),
        Err(error) if is_unconfigured_ai_config_error(&error) => None,
        Err(error) => return Err(error),
    };
    let access = resolve_ai_model_list_access(stored.as_ref(), &model)?;
    if ai_provider_uses_local_cli(&access.provider) {
        return Err("本机 CLI 供应商不提供模型列表接口，请手动填写 Model ID".to_string());
    }
    let protocol = ai_connection_probe_protocol(&access.provider);
    let endpoint = format!("{}/models", access.base_url);
    let client = reqwest_client()?;
    let request = match protocol {
        AiConnectionProbeProtocol::AnthropicMessages => client
            .get(endpoint)
            .header("x-api-key", &access.api_key)
            .header("anthropic-version", "2023-06-01"),
        AiConnectionProbeProtocol::GeminiGenerateContent => client
            .get(endpoint)
            .header("x-goog-api-key", &access.api_key),
        AiConnectionProbeProtocol::OpenAiResponses | AiConnectionProbeProtocol::OpenAiChat => {
            client
                .get(endpoint)
                .header(AUTHORIZATION, format!("Bearer {}", access.api_key))
        }
    };
    let response = request
        .send()
        .await
        .map_err(|err| format!("拉取模型列表失败: {}", err))?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(format!(
            "拉取模型列表 HTTP {}: {}",
            status,
            sanitize_secret(&text, &access.api_key)
        ));
    }
    let payload: serde_json::Value = response
        .json()
        .await
        .map_err(|err| format!("模型列表响应不是有效 JSON: {}", err))?;
    let mut models = match protocol {
        AiConnectionProbeProtocol::GeminiGenerateContent => parse_gemini_model_list(&payload),
        _ => parse_data_wrapped_model_list(&payload),
    };
    models.sort();
    models.dedup();
    if models.is_empty() {
        return Err("供应商返回的模型列表为空".to_string());
    }
    Ok(models)
}

#[tauri::command]
pub(crate) fn proxy_config_summary() -> Result<ProxyConfigSummary, String> {
    Ok(proxy_config_summary_from(load_proxy_config()?))
}

#[tauri::command]
pub(crate) fn migrate_sensitive_config(
    app: tauri::AppHandle,
) -> Result<SensitiveConfigMigrationResult, String> {
    let accounts = load_accounts_config(&app)?;
    let ai = match load_ai_config(&app) {
        Ok(config) => Some(config),
        Err(error) if is_unconfigured_ai_config_error(&error) => None,
        Err(error) => return Err(format!("迁移 AI 敏感配置失败：{}", error)),
    };
    let proxy = load_proxy_config().unwrap_or_default();
    harden_existing_sensitive_config_files();
    Ok(SensitiveConfigMigrationResult {
        accounts: accounts.accounts.len(),
        ai_configured: ai.as_ref().is_some_and(|config| {
            ai_model_is_configured(
                config.provider.as_deref().unwrap_or_default(),
                &config.api_key,
            )
        }),
        proxy_auth_configured: proxy
            .password
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        migrated_at: now_ms(),
    })
}

#[tauri::command]
pub(crate) fn save_proxy_config(update: ProxyConfigUpdate) -> Result<ProxyConfigSummary, String> {
    let existing = load_proxy_config().ok();
    let config = ProxyConfig {
        enabled: update.enabled,
        proxy_type: update.proxy_type,
        host: update.host,
        port: update.port,
        username: update.username.and_then(non_empty_string),
        password: resolve_proxy_password(update.password, existing.as_ref()),
    };
    validate_proxy_config(&config)?;
    save_proxy_config_file(&config)?;
    Ok(proxy_config_summary_from(config))
}

#[tauri::command]
pub(crate) async fn test_proxy_config(
    update: ProxyConfigUpdate,
) -> Result<ProxyTestResult, String> {
    let existing = load_proxy_config().ok();
    let config = ProxyConfig {
        enabled: update.enabled,
        proxy_type: update.proxy_type,
        host: update.host,
        port: update.port,
        username: update.username.and_then(non_empty_string),
        password: resolve_proxy_password(update.password, existing.as_ref()),
    };
    validate_proxy_config(&config)?;
    save_proxy_config_file(&config)?;
    let client = reqwest_client_with_proxy(&config)?;
    let started = now_ms();
    let response = client
        .get(format!("{}{}", REST_BASE, "/api/v5/public/time"))
        .send()
        .await
        .map_err(|err| format!("代理测试失败: {}", err))?;
    let latency_ms = now_ms() - started;
    if !response.status().is_success() {
        return Err(format!("代理测试 HTTP {}", response.status()));
    }
    let envelope = response
        .json::<OkxEnvelope<OkxTime>>()
        .await
        .map_err(|err| format!("代理测试响应解析失败: {}", err))?;
    if envelope.code != "0" {
        return Err(format!("代理测试 OKX {}: {}", envelope.code, envelope.msg));
    }
    Ok(ProxyTestResult {
        ok: true,
        latency_ms,
        message: "OKX REST 可达".to_string(),
        config: proxy_config_summary_from(config),
    })
}

#[tauri::command]
pub(crate) fn load_watchlist_config(app: tauri::AppHandle) -> Result<WatchlistConfig, String> {
    load_watchlist_config_file(&app)
}

#[tauri::command]
pub(crate) fn save_watchlist_config(
    app: tauri::AppHandle,
    config: WatchlistConfig,
) -> Result<WatchlistConfig, String> {
    let normalized = WatchlistConfig {
        symbols: normalize_watchlist_symbols(config.symbols),
    };
    save_watchlist_config_file(&app, &normalized)?;
    Ok(normalized)
}

const SUPPORTED_UI_LOCALES: [&str; 10] = [
    "zh-CN", "zh-TW", "en-US", "ja-JP", "ko-KR", "de-DE", "fr-FR", "es-ES", "pt-BR", "ru-RU",
];

fn valid_ui_language_preference(value: &str) -> bool {
    value == "system" || SUPPORTED_UI_LOCALES.contains(&value)
}

fn match_supported_ui_locale(value: Option<&str>) -> Option<&'static str> {
    let normalized = value?.trim().replace('_', "-").to_lowercase();
    if normalized == "zh-hant"
        || normalized.starts_with("zh-hant-")
        || normalized.starts_with("zh-tw")
        || normalized.starts_with("zh-hk")
        || normalized.starts_with("zh-mo")
    {
        return Some("zh-TW");
    }
    if normalized == "zh" || normalized.starts_with("zh-") {
        return Some("zh-CN");
    }
    for (language, locale) in [
        ("en", "en-US"),
        ("ja", "ja-JP"),
        ("ko", "ko-KR"),
        ("de", "de-DE"),
        ("fr", "fr-FR"),
        ("es", "es-ES"),
        ("pt", "pt-BR"),
        ("ru", "ru-RU"),
    ] {
        if normalized == language || normalized.starts_with(&format!("{language}-")) {
            return Some(locale);
        }
    }
    None
}

fn ui_preferences_summary_from(
    config: UiPreferencesConfig,
    system_locale: Option<&str>,
) -> UiPreferencesSummary {
    let language = if valid_ui_language_preference(&config.language) {
        config.language
    } else {
        "system".to_string()
    };
    let resolved_language = if language == "system" {
        match_supported_ui_locale(system_locale)
            .or_else(|| match_supported_ui_locale(config.resolved_language.as_deref()))
            .unwrap_or("en-US")
            .to_string()
    } else {
        language.clone()
    };
    UiPreferencesSummary {
        language,
        resolved_language,
    }
}

/// 界面语言偏好（"system" 或某个具体 locale）解析成受支持的 locale。
///
/// "跟随系统"过去只依赖前端写入的 `resolvedLanguage`：那个字段直到用户改过一次语言才
/// 会被写回，且系统语言不在支持列表内时只能取默认值。这里补上真正的操作系统语言查询，
/// 让"跟随系统"在从未打开过语言设置时也成立（结论语言曾被它悄悄定成英文）。
pub(crate) fn automation_prompt_locale() -> String {
    let config = load_ui_preferences_config().unwrap_or_default();
    automation_prompt_locale_from(&config, sys_locale::get_locale().as_deref())
}

fn automation_prompt_locale_from(
    config: &UiPreferencesConfig,
    system_locale: Option<&str>,
) -> String {
    if config.language != "system" {
        return match_supported_ui_locale(Some(&config.language))
            .unwrap_or("en-US")
            .to_string();
    }
    match_supported_ui_locale(system_locale)
        .or_else(|| match_supported_ui_locale(config.resolved_language.as_deref()))
        .unwrap_or("en-US")
        .to_string()
}

#[tauri::command]
pub(crate) fn ui_preferences_summary(
    request: UiPreferencesQuery,
) -> Result<UiPreferencesSummary, String> {
    Ok(ui_preferences_summary_from(
        load_ui_preferences_config()?,
        request.system_locale.as_deref(),
    ))
}

#[tauri::command]
pub(crate) fn save_ui_preferences(
    app: tauri::AppHandle,
    request: UiPreferencesUpdate,
) -> Result<UiPreferencesSummary, String> {
    if !valid_ui_language_preference(&request.language) {
        return Err("unsupported UI language preference".to_string());
    }
    let resolved_language = if request.language == "system" {
        match_supported_ui_locale(request.system_locale.as_deref())
            .unwrap_or("en-US")
            .to_string()
    } else {
        request.language.clone()
    };
    let config = UiPreferencesConfig {
        language: request.language,
        resolved_language: Some(resolved_language),
    };
    let content = serde_json::to_string_pretty(&config).map_err(|error| error.to_string())?;
    write_file_atomically(&workspace_ui_preferences_path(), content.as_bytes())?;
    let summary = ui_preferences_summary_from(config, request.system_locale.as_deref());
    app.emit("ui:locale-changed", summary.clone())
        .map_err(|error| error.to_string())?;
    Ok(summary)
}

#[tauri::command]
pub(crate) async fn storage_maintenance(
    app: tauri::AppHandle,
) -> Result<StorageMaintenanceResult, String> {
    tauri::async_runtime::spawn_blocking(move || storage_maintenance_blocking(app))
        .await
        .map_err(|error| format!("存储维护任务失败：{error}"))?
}

fn storage_maintenance_blocking(app: tauri::AppHandle) -> Result<StorageMaintenanceResult, String> {
    let path = database_path(&app)?;
    let conn = open_database(&app)?;
    let active_runs = conn
        .query_row(
            "SELECT COUNT(*) FROM ai_agent_runs WHERE status IN ('queued','running')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|err| err.to_string())?;
    if active_runs > 0 {
        return Err("仍有 AI Agent Run 正在排队或运行，请结束后再执行存储维护".to_string());
    }
    let wal_bytes_before = fs::metadata(path.with_extension("sqlite3-wal"))
        .map(|meta| meta.len())
        .unwrap_or_default();
    let cutoff_kline = now_ms() - 30 * 24 * 60 * 60_000;
    let deleted_kline_sync_runs = conn
        .execute(
            "DELETE FROM kline_sync_runs WHERE started_at < ?1",
            params![cutoff_kline],
        )
        .map_err(|err| err.to_string())?;
    let deleted_ai_messages = trim_ai_messages(&conn, 200)?;
    let archived_backtest_series = crate::systematic::archive_backtest_series(&conn)?;
    // Runs recorded before report slimming still hold 100-270 MB of per-bar
    // arrays each, which slows every read of the backtest history page.
    let compacted_legacy_reports = crate::systematic::compact_legacy_backtest_reports(&conn)?;
    let archived_backtest_series = archived_backtest_series + compacted_legacy_reports;
    let intelligence_settings = desic_intelligence::load_settings(&conn)?;
    let deleted_intelligence_rows =
        desic_intelligence::run_retention(&conn, now_ms(), &intelligence_settings)?;
    let _ = conn.execute_batch(
        "
        PRAGMA wal_checkpoint(TRUNCATE);
        PRAGMA optimize;
        ",
    );
    // Reclaim the pages this pass freed. Under incremental auto-vacuum the file
    // actually shrinks. A database created before that setting reports its free
    // pages but cannot return them until a full VACUUM rebuilds it, so this is
    // best-effort and never fails maintenance.
    crate::reclaim_free_database_pages(&conn);
    let rows = storage_table_counts(&conn)?;
    let kline_ranges = storage_kline_ranges(&app, &conn)?;
    let database_bytes = fs::metadata(&path)
        .map(|meta| meta.len())
        .unwrap_or_default();
    let wal_bytes = fs::metadata(path.with_extension("sqlite3-wal"))
        .map(|meta| meta.len())
        .unwrap_or_default();
    let reusable_bytes = storage_reusable_bytes(&conn)?;
    let finished_at = now_ms();
    LAST_STORAGE_MAINTENANCE_AT.store(finished_at, std::sync::atomic::Ordering::Release);
    Ok(StorageMaintenanceResult {
        database_path: path.to_string_lossy().to_string(),
        database_bytes,
        wal_bytes,
        wal_bytes_before,
        reusable_bytes,
        schema_version: database_schema_version(&conn)?,
        rows,
        kline_ranges,
        deleted_kline_sync_runs,
        deleted_ai_messages,
        deleted_intelligence_rows,
        archived_backtest_series,
        finished_at,
    })
}

#[tauri::command]
pub(crate) async fn storage_status(app: tauri::AppHandle) -> Result<StorageStatusResult, String> {
    tauri::async_runtime::spawn_blocking(move || storage_status_blocking(app))
        .await
        .map_err(|error| format!("读取存储状态任务失败：{error}"))?
}

fn storage_status_blocking(app: tauri::AppHandle) -> Result<StorageStatusResult, String> {
    let path = database_path(&app)?;
    let conn = open_read_database(&app)?;
    let last_maintenance_at =
        match LAST_STORAGE_MAINTENANCE_AT.load(std::sync::atomic::Ordering::Acquire) {
            0 => None,
            value => Some(value),
        };
    Ok(StorageStatusResult {
        database_path: path.to_string_lossy().to_string(),
        database_bytes: fs::metadata(&path)
            .map(|meta| meta.len())
            .unwrap_or_default(),
        wal_bytes: fs::metadata(path.with_extension("sqlite3-wal"))
            .map(|meta| meta.len())
            .unwrap_or_default(),
        reusable_bytes: storage_reusable_bytes(&conn)?,
        schema_version: database_schema_version(&conn)?,
        last_maintenance_at,
        rows: storage_table_counts(&conn)?,
        kline_ranges: storage_kline_ranges(&app, &conn)?,
        checked_at: now_ms(),
    })
}

fn storage_reusable_bytes(conn: &Connection) -> Result<u64, String> {
    let page_size = conn
        .query_row("PRAGMA page_size", [], |row| row.get::<_, u64>(0))
        .map_err(|err| err.to_string())?;
    let free_pages = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get::<_, u64>(0))
        .map_err(|err| err.to_string())?;
    Ok(page_size.saturating_mul(free_pages))
}

fn storage_kline_ranges(
    app: &tauri::AppHandle,
    conn: &Connection,
) -> Result<Vec<KlineDataRange>, String> {
    let watchlist = load_watchlist_config_file(app).unwrap_or_default();
    let symbols = normalize_watchlist_symbols(watchlist.symbols);
    let mut rows = Vec::new();
    for symbol in symbols {
        let (first_time, last_time, count) = conn
            .query_row(
                "SELECT MIN(open_time), MAX(open_time), COUNT(*)
                 FROM candles
                 WHERE symbol = ?1 AND interval = '1m'",
                params![symbol],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .map_err(|err| err.to_string())?;
        rows.push(KlineDataRange {
            symbol,
            interval: "1m".to_string(),
            first_time,
            last_time,
            count,
        });
    }
    Ok(rows)
}

fn write_diagnostics_zip(path: &PathBuf, diagnostics_json: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let file = fs::File::create(path).map_err(|err| err.to_string())?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o600);
    zip.start_file("diagnostics.json", options)
        .map_err(|err| err.to_string())?;
    zip.write_all(diagnostics_json.as_bytes())
        .map_err(|err| err.to_string())?;
    zip.start_file("README.txt", options)
        .map_err(|err| err.to_string())?;
    zip.write_all(
        b"Desic Terminal diagnostics export.\nSensitive account, proxy, AI key and authorization fields are redacted before writing this archive.\n",
    )
    .map_err(|err| err.to_string())?;
    zip.finish().map_err(|err| err.to_string())?;
    Ok(())
}

pub(crate) fn load_accounts_config(app: &tauri::AppHandle) -> Result<AccountsConfig, String> {
    let path = workspace_config_path();
    if !path.exists() {
        return Ok(AccountsConfig::default());
    }
    let content = fs::read_to_string(&path).map_err(|err| err.to_string())?;
    let config: AccountsConfig = serde_json::from_str(&content).map_err(|err| err.to_string())?;
    let _ = app;
    Ok(config)
}

pub(crate) fn save_accounts_config(
    app: &tauri::AppHandle,
    config: &AccountsConfig,
) -> Result<(), String> {
    let path = workspace_config_path();
    let content = serde_json::to_string_pretty(config).map_err(|err| err.to_string())?;
    write_sensitive_config_file(&path, &content)?;
    let _ = app;
    Ok(())
}

pub(crate) fn load_proxy_config() -> Result<ProxyConfig, String> {
    let path = workspace_proxy_config_path();
    if !path.exists() {
        return Ok(ProxyConfig::default());
    }
    let content = fs::read_to_string(path).map_err(|err| err.to_string())?;
    let config = serde_json::from_str::<ProxyConfig>(&content).map_err(|err| err.to_string())?;
    validate_proxy_config(&config)?;
    Ok(config)
}

pub(crate) fn ai_sidecar_proxy_url() -> Result<Option<String>, String> {
    ai_sidecar_proxy_url_from(&load_proxy_config()?)
}

fn ai_sidecar_proxy_url_from(config: &ProxyConfig) -> Result<Option<String>, String> {
    if !config.enabled || config.proxy_type.eq_ignore_ascii_case("NONE") {
        return Ok(None);
    }
    if !matches!(config.proxy_type.to_uppercase().as_str(), "HTTP" | "HTTPS") {
        return Err("AI Sidecar 当前仅支持应用的 HTTP/HTTPS 代理".to_string());
    }
    let mut url = reqwest::Url::parse(&proxy_url(config)?)
        .map_err(|err| format!("AI Sidecar 代理配置无效: {err}"))?;
    if let Some(username) = config
        .username
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        url.set_username(username)
            .map_err(|_| "AI Sidecar 代理用户名无效".to_string())?;
        url.set_password(Some(config.password.as_deref().unwrap_or("")))
            .map_err(|_| "AI Sidecar 代理密码无效".to_string())?;
    }
    Ok(Some(url.to_string()))
}

pub(crate) fn load_watchlist_config_file(
    _app: &tauri::AppHandle,
) -> Result<WatchlistConfig, String> {
    let path = workspace_watchlist_config_path();
    if !path.exists() {
        return Ok(WatchlistConfig::default());
    }
    let content = fs::read_to_string(&path).map_err(|err| err.to_string())?;
    let config =
        serde_json::from_str::<WatchlistConfig>(&content).map_err(|err| err.to_string())?;
    Ok(WatchlistConfig {
        symbols: normalize_watchlist_symbols(config.symbols),
    })
}

pub(crate) fn save_watchlist_config_file(
    app: &tauri::AppHandle,
    config: &WatchlistConfig,
) -> Result<(), String> {
    let path = workspace_watchlist_config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let content = serde_json::to_string_pretty(config).map_err(|err| err.to_string())?;
    fs::write(&path, content).map_err(|err| err.to_string())?;
    let _ = app;
    Ok(())
}

pub(crate) fn normalize_watchlist_symbols(symbols: Vec<String>) -> Vec<String> {
    let mut values = vec!["BTC-USDT-SWAP".to_string()];
    values.extend(symbols.into_iter().map(|item| item.trim().to_uppercase()));
    let mut unique = Vec::new();
    for symbol in values {
        if unique.len() >= 10 {
            break;
        }
        if !symbol.ends_with("-USDT-SWAP") || symbol.len() < "A-USDT-SWAP".len() {
            continue;
        }
        if !unique.contains(&symbol) {
            unique.push(symbol);
        }
    }
    if unique.is_empty() {
        vec!["BTC-USDT-SWAP".to_string()]
    } else {
        unique
    }
}

fn save_proxy_config_file(config: &ProxyConfig) -> Result<(), String> {
    let path = workspace_proxy_config_path();
    let content = serde_json::to_string_pretty(config).map_err(|err| err.to_string())?;
    write_sensitive_config_file(&path, &content)
}

fn validate_proxy_config(config: &ProxyConfig) -> Result<(), String> {
    if !matches!(
        config.proxy_type.to_uppercase().as_str(),
        "HTTP" | "HTTPS" | "SOCKS5" | "NONE"
    ) {
        return Err("代理类型必须是 HTTP、HTTPS、SOCKS5 或 NONE".to_string());
    }
    if config.enabled && config.host.trim().is_empty() {
        return Err("代理地址不能为空".to_string());
    }
    if config.enabled && config.port == 0 {
        return Err("代理端口无效".to_string());
    }
    if config.password.as_deref().unwrap_or("").trim().is_empty()
        && config.username.as_deref().unwrap_or("").trim().is_empty()
    {
        return Ok(());
    }
    if config.enabled && config.username.as_deref().unwrap_or("").trim().is_empty() {
        return Err("代理认证用户名不能为空".to_string());
    }
    Ok(())
}

fn proxy_config_summary_from(config: ProxyConfig) -> ProxyConfigSummary {
    let url = if config.enabled {
        proxy_url(&config).ok()
    } else {
        None
    };
    ProxyConfigSummary {
        enabled: config.enabled,
        proxy_type: config.proxy_type,
        host: config.host,
        port: config.port,
        url,
        username: config.username.as_deref().map(mask_key),
        auth_configured: config
            .username
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
    }
}

fn proxy_url(config: &ProxyConfig) -> Result<String, String> {
    let scheme = match config.proxy_type.to_uppercase().as_str() {
        "HTTP" => "http",
        "HTTPS" => "https",
        "SOCKS5" => "socks5h",
        "NONE" => "none",
        _ => return Err("代理类型无效".to_string()),
    };
    if scheme == "none" {
        return Err("未启用代理".to_string());
    }
    Ok(format!(
        "{}://{}:{}",
        scheme,
        config.host.trim(),
        config.port
    ))
}

fn non_empty_string(value: String) -> Option<String> {
    let trimmed = value.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn resolve_proxy_password(
    update: Option<String>,
    existing: Option<&ProxyConfig>,
) -> Option<String> {
    match update.map(|value| value.trim().to_string()) {
        Some(value) if value.is_empty() => existing.and_then(|config| config.password.clone()),
        Some(value) if value.contains("****") => {
            existing.and_then(|config| config.password.clone())
        }
        Some(value) => Some(value),
        None => existing.and_then(|config| config.password.clone()),
    }
}

pub(crate) fn proxy_authorization_header(config: &ProxyConfig) -> String {
    let Some(username) = config
        .username
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return String::new();
    };
    let password = config.password.as_deref().unwrap_or("");
    let token = general_purpose::STANDARD.encode(format!("{username}:{password}"));
    format!("Proxy-Authorization: Basic {token}\r\n")
}

pub(crate) fn reqwest_client() -> Result<reqwest::Client, String> {
    let config = load_proxy_config()?;
    let cache = REQWEST_CLIENT_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_config, client)) = guard.as_ref() {
            if cached_config == &config {
                return Ok(client.clone());
            }
        }
    }
    let client = reqwest_client_with_proxy(&config)?;
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((config, client.clone()));
    }
    Ok(client)
}

pub(crate) fn reqwest_client_with_proxy(config: &ProxyConfig) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .use_native_tls()
        .user_agent("Desic-Terminal/0.1 desktop")
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .http1_only();
    if config.enabled {
        let url = proxy_url(config)?;
        let mut proxy =
            reqwest::Proxy::all(&url).map_err(|err| format!("代理配置无效: {}", err))?;
        if let Some(username) = config
            .username
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            proxy = proxy.basic_auth(username, config.password.as_deref().unwrap_or(""));
        }
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|err| err.to_string())
}

pub(crate) fn frontend_log_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    // 运行时目录初始化之前（数据位置选择阶段）回退到默认日志目录，保证启动早期日志不丢
    let dir = if runtime_paths_initialized() {
        runtime_paths().log_dir
    } else {
        app.path()
            .app_log_dir()
            .map_err(|err| format!("解析应用日志目录失败: {err}"))?
    };
    fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    Ok(dir)
}

pub(crate) fn diagnostics_dir(_app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = runtime_paths().diagnostics_dir;
    fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    Ok(dir)
}

fn redact_diagnostic_line(value: &str) -> String {
    let mut parsed = match serde_json::from_str::<serde_json::Value>(value) {
        Ok(value) => value,
        Err(_) => return redact_sensitive_text(value),
    };
    redact_sensitive_json(&mut parsed);
    serde_json::to_string(&parsed).unwrap_or_else(|_| "[redacted-log]".to_string())
}

fn redact_sensitive_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if is_sensitive_key(key) {
                    *child = serde_json::Value::String("[redacted]".to_string());
                } else {
                    redact_sensitive_json(child);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_sensitive_json(item);
            }
        }
        serde_json::Value::String(text) => {
            *text = redact_sensitive_text(text);
        }
        _ => {}
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let lowered = key.to_ascii_lowercase();
    lowered.contains("apikey")
        || lowered.contains("api_key")
        || lowered.contains("secret")
        || lowered.contains("passphrase")
        || lowered.contains("password")
        || lowered.contains("authorization")
        || lowered.contains("proxy-authorization")
}

fn redact_sensitive_text(value: &str) -> String {
    for marker in [
        "apikey",
        "api_key",
        "secretkey",
        "secret_key",
        "secret",
        "passphrase",
        "password",
        "authorization",
        "proxy-authorization",
    ] {
        if value.to_ascii_lowercase().contains(marker) {
            return "[redacted-sensitive-log-line]".to_string();
        }
    }
    value.to_string()
}

pub(crate) fn write_sensitive_config_file(path: &PathBuf, content: &str) -> Result<(), String> {
    write_file_atomically_internal(path, content.as_bytes(), true)?;
    if let Err(err) = harden_sensitive_file_permissions(path) {
        eprintln!(
            "sensitive config permission hardening failed for {}: {}",
            path.display(),
            err
        );
    }
    Ok(())
}

fn write_file_atomically(path: &std::path::Path, content: &[u8]) -> Result<(), String> {
    write_file_atomically_internal(path, content, false)
}

fn write_file_atomically_internal(
    path: &std::path::Path,
    content: &[u8],
    harden_temp_permissions: bool,
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("文件路径缺少父目录：{}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("创建目录 {} 失败: {err}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| format!("文件名无效：{}", path.display()))?;
    let sequence = ATOMIC_WRITE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp_path = parent.join(format!(
        ".{}.{}-{}-{}.tmp",
        file_name,
        std::process::id(),
        now_ms(),
        sequence
    ));
    let result = (|| -> Result<(), String> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)
            .map_err(|err| format!("创建临时文件 {} 失败: {err}", temp_path.display()))?;
        file.write_all(content)
            .map_err(|err| format!("写入临时文件 {} 失败: {err}", temp_path.display()))?;
        file.sync_all()
            .map_err(|err| format!("刷新临时文件 {} 失败: {err}", temp_path.display()))?;
        drop(file);
        if harden_temp_permissions {
            harden_sensitive_file_permissions(&temp_path)?;
        }
        replace_file_atomically(&temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(windows)]
fn replace_file_atomically(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let source_wide = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination_wide = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // 先尝试带 WRITE_THROUGH 的移动（保证落盘），失败后退化为普通覆盖移动；
    // 两者都失败时（例如 AppData 被重定向到不支持 MoveFileEx 的网络位置）再退化为复制 + 删除。
    let mut last_error = String::new();
    for flags in [
        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        MOVEFILE_REPLACE_EXISTING,
    ] {
        let moved = unsafe { MoveFileExW(source_wide.as_ptr(), destination_wide.as_ptr(), flags) };
        if moved != 0 {
            return Ok(());
        }
        last_error = std::io::Error::last_os_error().to_string();
    }
    fs::copy(source, destination).map_err(|err| {
        format!(
            "替换文件 {} 失败（MoveFileEx: {last_error}）: {err}",
            destination.display()
        )
    })?;
    fs::remove_file(source)
        .map_err(|err| format!("删除临时文件 {} 失败: {err}", source.display()))?;
    Ok(())
}

#[cfg(not(windows))]
fn replace_file_atomically(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> Result<(), String> {
    fs::rename(source, destination).map_err(|err| err.to_string())
}

fn harden_existing_sensitive_config_files() {
    for path in [
        workspace_config_path(),
        workspace_proxy_config_path(),
        workspace_ai_config_path(),
        workspace_notification_config_path(),
    ] {
        if path.exists() {
            if let Err(err) = harden_sensitive_file_permissions(&path) {
                eprintln!(
                    "sensitive config permission hardening failed for {}: {}",
                    path.display(),
                    err
                );
            }
        }
    }
}

#[cfg(windows)]
pub(crate) fn harden_sensitive_file_permissions(path: &PathBuf) -> Result<(), String> {
    let user = std::env::var("USERNAME").map_err(|err| err.to_string())?;
    let mut command = std::process::Command::new("icacls");
    hide_windows_std_command_window(&mut command);
    let output = command
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(format!("{user}:F"))
        .arg("/remove:g")
        .arg("Users")
        .arg("Everyone")
        .arg("Authenticated Users")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|err| format!("运行 icacls 失败({}): {err}", path.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("icacls exited with {}", output.status)
        } else {
            format!("icacls exited with {}: {}", output.status, stderr)
        })
    }
}

#[cfg(unix)]
pub(crate) fn harden_sensitive_file_permissions(path: &PathBuf) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = fs::metadata(path)
        .map_err(|err| err.to_string())?
        .permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(path, permissions).map_err(|err| err.to_string())
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn harden_sensitive_file_permissions(_path: &PathBuf) -> Result<(), String> {
    Ok(())
}

fn ai_config_summary_from(config: AiConfig) -> AiConfigSummary {
    let provider = config
        .provider
        .clone()
        .unwrap_or_else(|| "cline-sdk".to_string());
    let configured = ai_model_is_configured(&provider, &config.api_key);
    let models = config
        .models
        .iter()
        .map(|model| AiModelConfigSummary {
            id: model.id.clone(),
            name: model.name.clone(),
            provider: model.provider.clone(),
            model: model.model.clone(),
            base_url: model.base_url.clone(),
            api_key_masked: ai_auth_summary(&model.provider, &model.api_key),
            configured: ai_model_is_configured(&model.provider, &model.api_key),
            permission_mode: normalize_ai_permission_mode(Some(&model.permission_mode)),
            reasoning_depth: normalize_ai_reasoning_depth(Some(&model.reasoning_depth)),
            context_window: model.context_window,
        })
        .collect();
    AiConfigSummary {
        provider: provider.clone(),
        model: config.model,
        base_url: config.base_url,
        api_key_masked: ai_auth_summary(&provider, &config.api_key),
        stream: true,
        configured,
        permission_mode: normalize_ai_permission_mode(Some(&config.permission_mode)),
        reasoning_depth: normalize_ai_reasoning_depth(Some(&config.reasoning_depth)),
        context_window: config.context_window,
        active_model_id: config.active_model_id,
        models,
        system_prompt: config.system_prompt,
        custom_rules: config.custom_rules,
        enabled_skills: config.enabled_skills,
        skill_definitions: merge_ai_skill_definitions(config.skill_definitions),
        skill_runtime_trust: config.skill_runtime_trust,
        open_agent: config.open_agent,
        workspace_roots: config.workspace_roots,
        // C29：只回掩码（明文绝不出现在读接口/事件/日志/记录里）。
        typesafe_api_key_masked: mask_key(&config.typesafe_api_key),
    }
}

fn unconfigured_ai_config_summary() -> AiConfigSummary {
    ai_config_summary_from(AiConfig {
        typesafe_base_url: None,
        typesafe_model: None,
        provider: Some("openai-compatible".to_string()),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        stream: Some(true),
        permission_mode: "advisor".to_string(),
        reasoning_depth: "medium".to_string(),
        context_window: None,
        active_model_id: String::new(),
        models: Vec::new(),
        system_prompt: desic_storage_config::default_ai_system_prompt(),
        custom_rules: String::new(),
        enabled_skills: normalize_ai_enabled_skills(Vec::new()),
        skill_definitions: desic_storage_config::default_ai_skill_definitions(),
        skill_runtime_trust: HashMap::new(),
        open_agent: true,
        workspace_roots: Vec::new(),
        typesafe_api_key: String::new(),
        tool_read_concurrency: None,
        tool_domain_concurrency: None,
    })
}

const LEGACY_TRADING_PHILOSOPHY_FINGERPRINT: u64 = 0xfbf7_6df2_d6c8_da68;
const LEGACY_DEFAULT_SKILL_FINGERPRINTS: [(&str, u64); 23] = [
    ("trading-philosophy", 0x28b8_35c6_2b63_9623),
    ("okx-news-intelligence", 0x5f37_0325_71e9_8b62),
    ("okx-smart-money-analysis", 0x7cbe_60eb_bc64_0880),
    // Untouched baselines whose descriptions still said "when the user asks".
    // Under on-demand loading the description is the routing signal, so that
    // wording made background Runs skip these Skills entirely: nobody is
    // asking in a scheduled scan. Upgrading an unedited default is safe.
    ("okx-news-intelligence", 0xb640_7d75_2958_c507),
    ("okx-smart-money-analysis", 0x4fb7_3ba6_e18f_2e12),
    // Untouched English baseline that still carried the factual constraints
    // (OI identity, contract-size invention, leverage/margin) before they
    // moved into the fixed skill. Upgrading it is safe precisely because an
    // unedited philosophy carries no user intent.
    ("trading-philosophy", 0x77f1_451b_c3b4_4a7c),
    // Untouched baseline shipped after that move but before the philosophy
    // was de-biased (waiting cost, directional lean, absence review). Same
    // reasoning: no user edit, so the newer default is strictly better.
    ("trading-philosophy", 0x701f_74f8_3aa4_b270),
    // Untouched de-biased baseline shipped before target-side fee economics
    // became deterministic. User-edited philosophy text has a different
    // fingerprint and remains authoritative.
    ("trading-philosophy", 0x70bc_d86c_6f81_36cf),
    // Untouched fee-aware baseline shipped before existing-position lifecycle
    // and deliberate-hedging decisions became mandatory on every run.
    ("trading-philosophy", 0x2d67_2800_126d_8227),
    // Untouched position-lifecycle baseline shipped before ordinary resting
    // limit orders received an explicit, conditional maker-cost preference.
    ("trading-philosophy", 0xaddb_6bab_fa83_ff77),
    // Untouched coordinator-dispatch baseline (v2 wording): it still taught
    // backend-enforced consultation/follow-up budgets, a "backend-orchestrated
    // mode" that pre-attached expert reports, and the removed account-risk
    // hard-evidence gate in front of trade opportunity creation. None of those
    // mechanisms exist after the v3 free-dispatch redesign, so an unedited copy
    // must be upgraded; any user edit changes the fingerprint and stays
    // authoritative.
    ("desic-agent-orchestration", 0x3588_dc57_4293_41ee),
    // Untouched v3 free-dispatch baseline shipped before batch dispatch existed
    // (C18): it taught only single consult_expert/follow_up, so an unedited copy
    // kept dispatching six experts strictly one after another (~15 minutes of
    // wall clock in production). Same rule as above: only the untouched default is
    // upgraded, any user edit keeps its own fingerprint and stays authoritative.
    ("desic-agent-orchestration", 0x05b9_9a0d_3f3f_987a),
    // Untouched C18 baseline that still capped a consult_experts batch at 3 experts.
    // A consult_experts call returns only when the whole batch finishes, so that cap
    // decided how many strictly sequential rounds an eight-expert run needed (three
    // rounds, ~13 minutes of expert wall clock in production). The newer default allows
    // 5; an unedited copy must be upgraded, a user-edited copy keeps its own fingerprint.
    ("desic-agent-orchestration", 0xeccf_0df9_fe00_31fd),
    // Uncommitted development state between raising the concurrency cap to 5 and tightening
    // the parallel/serial rules (dependency test, per-role examples, fill-the-batch guidance).
    // A local copy saved from that build is still an untouched default, so it must upgrade.
    ("desic-agent-orchestration", 0xe4bf_bdfc_5085_31b3),
    // Untouched C18 batch-dispatch baseline that still described consumers of the old eight
    // expert roles and the pre-C20 orchestration wording. C20 replaced the default enabled set
    // with four process roles (data digest / account state / decision proposal / contrarian
    // review) and rewrote this body (no fixed pipeline, degrade-when-a-role-is-missing, triage
    // note, no report cap). An unedited copy must be upgraded; a user edit keeps its fingerprint.
    ("desic-agent-orchestration", 0x1d3a_005c_66d7_8a9f),
    // Untouched orchestration baseline shipped before the explicit degradation path for a missing
    // decision-proposal expert was added (14 items, with the cross-reference in the degrade
    // matrix). Without it the coordinator invents the arrangement silently; an unedited copy must
    // upgrade, a user edit keeps its own fingerprint.
    ("desic-agent-orchestration", 0xd835_d3ec_72e2_0d86),
    // Untouched orchestration baseline shipped before C23.1 made narrowed scopes mandatory when
    // consulting a review/contrarian expert (item 6) and added the cross-reference in item 7.
    // An unedited copy keeps paying the full read-only surface for reviews (the single most
    // expensive expert in the first real 4-expert run), so it must upgrade; a user edit keeps
    // its own fingerprint and stays authoritative.
    ("desic-agent-orchestration", 0x9a54_8460_ecd7_bac6),
    // Untouched C20 orchestration baseline (12 items) shipped before the C22 rewrite added the
    // "escalating to the deep stage is a commitment to delegate" rule (13 items) and gave the last
    // item its `selfAnalysisReason` cross-reference. An unedited copy silently keeps escalating and
    // then working alone, so it must upgrade; a user edit keeps its own fingerprint.
    ("desic-agent-orchestration", 0x2343_bf35_b952_993f),
    // Untouched C20 baseline (14 items) shipped before C27 moved the "what to ask" text into
    // this Skill. Until C27 the sidecar prepended the whole Profile task to every consulted
    // expert, so the coordinator could rely on the expert already seeing the round's Profile
    // text and never wrote the question's evidence / time basis / out-of-scope parts itself.
    // After C27 the expert sees only the injected fact block, so an unedited copy would keep
    // dispatching under-specified tasks; a user edit keeps its own fingerprint and stays
    // authoritative.
    ("desic-agent-orchestration", 0xe3a4_f31b_633d_7fd3),
    // Untouched C27 baseline (15 items) shipped before the dispatch-economics section was added
    // (16-19: you gather the round's facts yourself, experts judge instead of re-gathering, the
    // output spec is written per task in plain language, and an over-length report is trimmed by
    // quoting or one targeted follow-up instead of a re-run). Without it the coordinator keeps
    // paying a full expert round for data one read-only call would have returned, so an unedited
    // copy must upgrade; a user edit changes the fingerprint and stays authoritative.
    ("desic-agent-orchestration", 0x000e_71f5_03dc_5de3),
    // Untouched `desic-core-operations` baseline shipped before C21 added section V
    // ("Analysis-result formatting (run summary)", items 28-34: conclusion first, the five
    // fixed sections, allowed Markdown, paragraph discipline, plain-text readability and the
    // soft-audit consequence). This Skill is always injected, so an unedited copy silently
    // keeps producing unstructured "analysis results"; only an untouched default is upgraded,
    // a user edit changes the fingerprint and stays authoritative.
    ("desic-core-operations", 0x5387_2f01_0cc0_ad05),
    // Untouched orchestration baseline (19 items) shipped before C31 collapsed the built-in
    // agent roster to one optional counterparty agent and removed the "you are the only data
    // gatherer / experts judge instead of re-gathering" dispatch economics. An unedited copy
    // would keep describing process roles that no longer exist, so it must upgrade; a user edit
    // changes the fingerprint and stays authoritative.
    ("desic-agent-orchestration", 0x18ed_c20d_36ac_0536),
    // Untouched philosophy baseline shipped before C31 moved the deleted agents' reasoning
    // habits into this editable Skill (section VII: attack your own plan, separate what is
    // priced from what you disagree with, write a falsifiable conclusion). An unedited copy
    // carries no user intent, so the newer default wins; any user edit keeps its own
    // fingerprint and stays authoritative.
    ("trading-philosophy", 0xa9b8_f433_f3d0_9714),
];

/// C31：**内置固定规范**（唯一一个不可编辑的 Skill）。
///
/// 产品分两类 Skill（契约 C31）：
/// 1. **内置固定规范 / 不可编辑**：只放"不这样写就跑不起来"的东西 —— 系统工具的名称与用途、
///    动作参数的必要字段与单位、报告必须回给系统的必要信息、权限与失败处理。越少越好；
///    凡是"建议 / 偏好 / 理念"一律不进来。
/// 2. **可编辑 Skill / 用户可改可扩**：交易理念等主观内容（`trading-philosophy` 是默认载体，
///    用户还能自建更多）。用户改过之后，系统升级**不覆盖**（下面 `merge_ai_skill_definitions`
///    里"未改动的旧副本才升级"的指纹判定）。
///
/// 这里放的是第 1 类的 id 列表；它在 UI 上同时决定"哪些字段禁止编辑"
/// （`src/ui/App.tsx` 的 `NON_EDITABLE_SKILL_IDS` 是同一份清单的 TS 副本，
/// `scripts/test-ai-skills-sync.mjs` 之外的 Rust 测试会钉住本常量的成员）。
pub(crate) const NON_EDITABLE_SKILL_IDS: [&str; 1] = ["desic-core-operations"];

/// C31：`trading-philosophy` 是**可编辑**的理念载体（默认内容非空、可改可扩，
/// 用户改过之后升级不覆盖）。名称与"哪些 Skill 是理念层"在这里只出现一次，
/// 供测试与将来新增理念类 Skill 时复用。
pub(crate) const EDITABLE_PHILOSOPHY_SKILL_ID: &str = "trading-philosophy";

fn merge_ai_skill_definitions(
    items: Vec<desic_storage_config::AiSkillDefinition>,
) -> Vec<desic_storage_config::AiSkillDefinition> {
    let protected_skill_ids = REQUIRED_AI_SKILL_IDS;
    let mut merged = desic_storage_config::default_ai_skill_definitions();
    for mut item in items {
        item.id = item.id.trim().to_string();
        if item.id.is_empty() {
            continue;
        }
        // C31：固定规范**不可编辑** —— 磁盘上出现的任何版本一律丢弃，永远用出厂正文。
        if NON_EDITABLE_SKILL_IDS.contains(&item.id.as_str()) {
            continue;
        }
        if item.id == EDITABLE_PHILOSOPHY_SKILL_ID
            && skill_text_fingerprint(&item) == LEGACY_TRADING_PHILOSOPHY_FINGERPRINT
        {
            // Upgrade only the untouched legacy default. Any user-edited text gets a different
            // fingerprint and remains authoritative for this required, customizable Skill.
            continue;
        }
        if item.builtin
            && LEGACY_DEFAULT_SKILL_FINGERPRINTS
                .iter()
                .any(|(id, fingerprint)| {
                    item.id == *id && skill_text_fingerprint(&item) == *fingerprint
                })
        {
            // Replace only an untouched Chinese baseline with the shared English default.
            // User-edited built-in Skills have a different fingerprint and stay authoritative.
            continue;
        }
        let legacy_alias = matches!(
            item.id.as_str(),
            "okx-news-intelligence"
                | "okx-smart-money-analysis"
                | "desic-perpetual-risk"
                | "desic-position-management"
                | "desic-market-analysis"
        );
        item.id = canonical_skill_id(&item.id).to_string();
        item.name = item.id.clone();
        item.builtin = protected_skill_ids.contains(&item.id.as_str());
        if let Some(existing) = merged.iter_mut().find(|skill| skill.id == item.id) {
            if legacy_alias {
                existing.description = format!("{} {}", existing.description, item.description);
                existing.rules = format!(
                    "{}\n\nMigrated legacy guidance:\n{}",
                    existing.rules, item.rules
                );
                if !item.content.is_empty() {
                    existing.content.push_str("\n\nMigrated legacy guidance:\n");
                    existing.content.push_str(&item.content);
                }
            } else {
                *existing = item;
            }
        } else {
            merged.push(item);
        }
    }
    merged
}

fn skill_text_fingerprint(skill: &desic_storage_config::AiSkillDefinition) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for value in [&skill.description, &skill.rules, &skill.content] {
        for byte in value.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn canonical_skill_id(id: &str) -> &str {
    match id.trim() {
        "okx-news-intelligence" | "okx-smart-money-analysis" => "okx-market-intelligence",
        "desic-perpetual-risk" | "desic-position-management" | "desic-market-analysis" => {
            "desic-trade-operations"
        }
        value => value,
    }
}

fn normalize_ai_enabled_skills(items: Vec<String>) -> Vec<String> {
    let mut result: Vec<String> = REQUIRED_AI_SKILL_IDS
        .into_iter()
        .filter(|id| *id != "desic-core-operations")
        .map(str::to_string)
        .collect();
    for item in items {
        let id = canonical_skill_id(&item);
        if id.is_empty()
            || id == "desic-core-operations"
            || result.iter().any(|existing| existing == id)
        {
            continue;
        }
        result.push(id.to_string());
    }
    result
}

fn build_updated_ai_models(
    update: &AiConfigUpdate,
    existing: Option<&AiConfig>,
) -> Result<Vec<AiModelConfig>, String> {
    if let Some(items) = update.models.as_ref() {
        let models = items
            .iter()
            .map(|item| -> Result<AiModelConfig, String> {
                let existing_model = existing
                    .and_then(|config| config.models.iter().find(|model| model.id == item.id));
                Ok(AiModelConfig {
                    id: item.id.trim().to_string(),
                    name: item.name.trim().to_string(),
                    provider: item.provider.trim().to_string(),
                    model: item.model.trim().to_string(),
                    base_url: item.base_url.trim().to_string(),
                    api_key: item
                        .api_key
                        .as_deref()
                        .filter(|value| !value.trim().is_empty() && !value.contains("****"))
                        .map(str::to_string)
                        .or_else(|| existing_model.map(|model| model.api_key.clone()))
                        .unwrap_or_default(),
                    permission_mode: normalize_ai_permission_mode(
                        item.permission_mode
                            .as_deref()
                            .or_else(|| existing_model.map(|model| model.permission_mode.as_str())),
                    ),
                    reasoning_depth: normalize_ai_reasoning_depth(
                        item.reasoning_depth
                            .as_deref()
                            .or_else(|| existing_model.map(|model| model.reasoning_depth.as_str())),
                    ),
                    context_window: normalize_context_window(
                        item.context_window
                            .or_else(|| existing_model.and_then(|model| model.context_window)),
                    )?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(models);
    }

    let mut models = existing
        .map(|config| config.models.clone())
        .unwrap_or_default();
    if models.is_empty() {
        models.push(AiModelConfig {
            id: "model-default".to_string(),
            name: if update.model.trim().is_empty() {
                "默认模型".to_string()
            } else {
                update.model.trim().to_string()
            },
            provider: update
                .provider
                .as_deref()
                .unwrap_or("openai-compatible")
                .trim()
                .to_string(),
            model: update.model.trim().to_string(),
            base_url: update.base_url.trim().to_string(),
            api_key: update
                .api_key
                .as_deref()
                .filter(|value| !value.trim().is_empty() && !value.contains("****"))
                .map(str::to_string)
                .unwrap_or_default(),
            permission_mode: normalize_ai_permission_mode(update.permission_mode.as_deref()),
            reasoning_depth: normalize_ai_reasoning_depth(update.reasoning_depth.as_deref()),
            context_window: normalize_context_window(update.context_window)?,
        });
        return Ok(models);
    }

    let active_id = update
        .active_model_id
        .as_deref()
        .or_else(|| existing.map(|config| config.active_model_id.as_str()))
        .unwrap_or_default();
    let active_index = models
        .iter()
        .position(|model| model.id == active_id)
        .unwrap_or(0);
    if let Some(active) = models.get_mut(active_index) {
        if let Some(provider) = update
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            active.provider = provider.to_string();
        }
        if !update.model.trim().is_empty() {
            active.model = update.model.trim().to_string();
        }
        if !update.base_url.trim().is_empty() {
            active.base_url = update.base_url.trim().to_string();
        }
        if let Some(api_key) = update
            .api_key
            .as_deref()
            .filter(|value| !value.trim().is_empty() && !value.contains("****"))
        {
            active.api_key = api_key.to_string();
        }
        if let Some(mode) = update.permission_mode.as_deref() {
            active.permission_mode = normalize_ai_permission_mode(Some(mode));
        }
        if let Some(depth) = update.reasoning_depth.as_deref() {
            active.reasoning_depth = normalize_ai_reasoning_depth(Some(depth));
        }
        if update.context_window.is_some() {
            active.context_window = normalize_context_window(update.context_window)?;
        }
    }
    Ok(models)
}

fn normalize_ai_models(mut config: AiConfig) -> AiConfig {
    if config.models.is_empty()
        && (!config.model.trim().is_empty() || !config.base_url.trim().is_empty())
    {
        config.models.push(AiModelConfig {
            id: "model-default".to_string(),
            name: if config.model.trim().is_empty() {
                "默认模型".to_string()
            } else {
                config.model.trim().to_string()
            },
            provider: config
                .provider
                .clone()
                .unwrap_or_else(|| "openai-compatible".to_string()),
            model: config.model.clone(),
            base_url: config.base_url.clone(),
            api_key: config.api_key.clone(),
            permission_mode: normalize_ai_permission_mode(Some(&config.permission_mode)),
            reasoning_depth: normalize_ai_reasoning_depth(Some(&config.reasoning_depth)),
            context_window: config.context_window,
        });
    }
    for model in &mut config.models {
        model.id = model.id.trim().to_string();
        model.name = model.name.trim().to_string();
        model.provider = model.provider.trim().to_string();
        model.model = model.model.trim().to_string();
        model.base_url = model.base_url.trim().to_string();
        model.context_window = normalize_context_window(model.context_window).unwrap_or(None);
        model.permission_mode = normalize_ai_permission_mode(Some(&model.permission_mode));
        model.reasoning_depth = normalize_ai_reasoning_depth(Some(&model.reasoning_depth));
    }
    if !config
        .models
        .iter()
        .any(|model| model.id == config.active_model_id)
    {
        config.active_model_id = config
            .models
            .first()
            .map(|model| model.id.clone())
            .unwrap_or_default();
    }
    apply_active_ai_model(config)
}

fn ai_model_metadata_fingerprint(models: &[AiModelConfig]) -> String {
    serde_json::to_string(
        &models
            .iter()
            .map(|model| {
                json!({
                    "id": model.id,
                    "name": model.name,
                    "provider": model.provider,
                    "model": model.model,
                    "baseUrl": model.base_url,
                    "permissionMode": model.permission_mode,
                    "reasoningDepth": model.reasoning_depth,
                    "contextWindow": model.context_window,
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_default()
}

fn apply_active_ai_model(mut config: AiConfig) -> AiConfig {
    if let Some(model) = config
        .models
        .iter()
        .find(|model| model.id == config.active_model_id)
        .cloned()
    {
        config.provider = Some(model.provider);
        config.model = model.model;
        config.base_url = model.base_url;
        config.api_key = model.api_key;
        config.permission_mode = model.permission_mode;
        config.reasoning_depth = model.reasoning_depth;
        config.context_window = model.context_window;
    }
    config.stream = Some(true);
    config
}

pub(crate) fn select_ai_model(
    config: &AiConfig,
    selector: Option<&str>,
) -> Result<AiConfig, String> {
    let mut next = config.clone();
    let selector = selector.map(str::trim).filter(|value| !value.is_empty());
    if let Some(selector) = selector {
        let selected = next
            .models
            .iter()
            .find(|model| model.id == selector || model.model == selector || model.name == selector)
            .cloned()
            .or_else(|| {
                next.models
                    .iter()
                    .find(|model| model.id == next.active_model_id)
                    .cloned()
            })
            .or_else(|| next.models.first().cloned())
            .ok_or_else(|| "尚未配置可用的 AI 模型".to_string())?;
        next.active_model_id = selected.id;
    }
    Ok(apply_active_ai_model(next))
}

fn validate_ai_config(config: &AiConfig) -> Result<(), String> {
    if config.model.trim().is_empty()
        || config.base_url.trim().is_empty()
        || !ai_model_is_configured(
            config.provider.as_deref().unwrap_or_default(),
            &config.api_key,
        )
    {
        return Err("AI config missing model, baseUrl or apiKey".to_string());
    }
    if let Some(value) = config.context_window {
        normalize_context_window(Some(value))?;
    }
    if config.models.is_empty() {
        return Err("至少需要配置一个 AI 模型".to_string());
    }
    let mut model_ids = std::collections::HashSet::new();
    let mut model_names = std::collections::HashSet::new();
    for model in &config.models {
        if model.id.is_empty()
            || model.id.len() > 96
            || !model.id.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
        {
            return Err(format!("AI 模型配置 ID 无效：{}", model.id));
        }
        if model.name.is_empty()
            || model.provider.is_empty()
            || model.model.is_empty()
            || model.base_url.is_empty()
        {
            return Err(format!("AI 模型配置不完整：{}", model.name));
        }
        if !ai_model_is_configured(&model.provider, &model.api_key) {
            return Err(format!("AI 模型配置缺少 API Key：{}", model.name));
        }
        if let Some(value) = model.context_window {
            normalize_context_window(Some(value))?;
        }
        if !model_ids.insert(model.id.clone()) {
            return Err(format!("AI 模型配置 ID 重复：{}", model.id));
        }
        if !model_names.insert(model.name.to_lowercase()) {
            return Err(format!("AI 模型配置名称重复：{}", model.name));
        }
    }
    if !model_ids.contains(&config.active_model_id) {
        return Err("当前 AI 模型配置不存在".to_string());
    }
    let mut skill_ids = std::collections::HashSet::new();
    let mut skill_directories = std::collections::HashSet::new();
    for skill in &config.skill_definitions {
        let id = skill.id.trim();
        if id.is_empty() || id.len() > 96 || sanitize_skill_dir_name(id) != id {
            return Err(format!(
                "Skill id 无效：{}。不能包含路径保留字符、控制字符或首尾空格/点",
                skill.id
            ));
        }
        if !skill_ids.insert(id.to_string()) {
            return Err(format!("Skill id 重复：{}", id));
        }
        let directory_key = id.to_lowercase();
        if !skill_directories.insert(directory_key) {
            return Err(format!("Skill id 在当前文件系统上发生目录冲突：{}", id));
        }
    }
    for skill_id in &config.enabled_skills {
        if !skill_ids.contains(skill_id.trim()) {
            return Err(format!("已启用的 Skill 不存在：{}", skill_id));
        }
    }
    for root in &config.workspace_roots {
        let path = std::path::Path::new(root);
        if root.trim().is_empty() || !path.is_absolute() {
            return Err(format!("AI 工作区路径必须是绝对路径：{}", root));
        }
    }
    Ok(())
}

fn normalize_ai_workspace_roots(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .filter(|item| seen.insert(item.clone()))
        .take(32)
        .collect()
}

pub(crate) fn is_unconfigured_ai_config_error(error: &str) -> bool {
    error.starts_with("AI config not found:")
        || error == "AI config missing model, baseUrl or apiKey"
        || error == "至少需要配置一个 AI 模型"
        || error.starts_with("AI 模型配置不完整：")
        || error.starts_with("AI 模型配置缺少 API Key：")
}

fn normalize_ai_permission_mode(value: Option<&str>) -> String {
    match value.unwrap_or("advisor").trim() {
        "limited_auto" => "limited_auto".to_string(),
        "copilot" | "approval" | "full" => "copilot".to_string(),
        "advisor" | "readonly" => "advisor".to_string(),
        _ => "advisor".to_string(),
    }
}

fn normalize_context_window(value: Option<u32>) -> Result<Option<u32>, String> {
    match value {
        None => Ok(None),
        Some(value) if value > 0 => Ok(Some(value)),
        Some(_) => Err("contextWindow 必须是正整数".to_string()),
    }
}

pub(crate) fn normalize_ai_reasoning_depth(value: Option<&str>) -> String {
    match value.unwrap_or("medium").trim() {
        "none" => "none".to_string(),
        "minimal" => "minimal".to_string(),
        "low" => "low".to_string(),
        "high" => "high".to_string(),
        "xhigh" => "xhigh".to_string(),
        // Compatibility for local configs written by the short-lived pre-release tier.
        "ultra" => "xhigh".to_string(),
        _ => "medium".to_string(),
    }
}

pub(crate) fn save_ai_config(app: &tauri::AppHandle, config: &AiConfig) -> Result<(), String> {
    let path = workspace_ai_config_path();
    let content = serde_json::to_string_pretty(config).map_err(|err| err.to_string())?;
    write_sensitive_config_file(&path, &content)?;
    let _ = app;
    Ok(())
}

pub(crate) fn load_ai_config(app: &tauri::AppHandle) -> Result<AiConfig, String> {
    let _config_write_guard = lock_ai_config_writes()?;
    load_ai_config_locked(app)
}

/// Caller must hold `lock_ai_config_writes` for the full read/migrate operation.
/// C28→C29 **迁移缺口**的一次性收养（真机 01:26:37 的 HTTP 403 就是它）。
///
/// 历史：C28 把旧的 `typesafe{enabled,apiKey,model,baseUrl}` 段从结构里删掉，C29 新增
/// `typesafeApiKey`；但**磁盘上的旧值从来没有被搬过来**，于是侧车发的是空 Bearer →
/// `Jev HTTP 403`。这里在**加载时收养**旧段（新字段优先），随后由加载路径触发一次既有保存，
/// 把值写回新格式并真正移除旧段（保留旧段 = 明文 Key 永远躺在旧形状里）。
///
/// 规则：`typesafeApiKey` 为空 → 收养旧 `apiKey`；`typesafeBaseUrl`/`typesafeModel` 为 `None`
/// → 收养旧 `baseUrl`/`model`。**明文只在内存/磁盘之间走一次，绝不进日志**。
/// 返回被收养的字段名（供 boot log 记元信息；不含任何值）。
fn adopt_legacy_typesafe_config(raw: &str, config: &mut AiConfig) -> Option<Vec<&'static str>> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let legacy = value.get("typesafe")?;
    if !legacy.is_object() {
        return None;
    }
    let text = |key: &str| {
        legacy
            .get(key)
            .and_then(|item| item.as_str())
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
    };
    let mut adopted: Vec<&'static str> = Vec::new();
    if config.typesafe_api_key.trim().is_empty() {
        if let Some(key) = text("apiKey") {
            config.typesafe_api_key = key;
            adopted.push("apiKey");
        }
    }
    if config.typesafe_base_url.is_none() {
        if let Some(base_url) = text("baseUrl") {
            config.typesafe_base_url = Some(base_url);
            adopted.push("baseUrl");
        }
    }
    if config.typesafe_model.is_none() {
        if let Some(model) = text("model") {
            config.typesafe_model = Some(model);
            adopted.push("model");
        }
    }
    (!adopted.is_empty()).then_some(adopted)
}

pub(crate) fn load_ai_config_locked(app: &tauri::AppHandle) -> Result<AiConfig, String> {
    let path = workspace_ai_config_path();
    let content =
        fs::read_to_string(&path).map_err(|err| format!("AI config not found: {}", err))?;
    let mut config: AiConfig = serde_json::from_str(&content).map_err(|err| err.to_string())?;
    // C28→C29：先把旧 `typesafe` 段收养进新字段（新字段优先），再走既有的归一化与保存。
    let adopted_typesafe = adopt_legacy_typesafe_config(&content, &mut config);
    if let Some(fields) = adopted_typesafe.as_ref() {
        // 只记**元信息**（字段名 / 是否已配置 / 长度）：Key 的任何字符都不进日志，
        // 连掩码都不打（掩码也含 4+4 个真实字符）。
        crate::boot_log(&format!(
            "ai config: adopted legacy typesafe section (fields={}, keyConfigured={}, keyLen={})",
            fields.join(","),
            !config.typesafe_api_key.trim().is_empty(),
            config.typesafe_api_key.len(),
        ));
    }
    let original_permission_mode = config.permission_mode.clone();
    let original_reasoning_depth = config.reasoning_depth.clone();
    let original_system_prompt = config.system_prompt.clone();
    let original_active_model_id = config.active_model_id.clone();
    let original_models = ai_model_metadata_fingerprint(&config.models);
    let original_enabled_skills = serde_json::to_string(&config.enabled_skills).unwrap_or_default();
    let original_skill_definitions =
        serde_json::to_string(&config.skill_definitions).unwrap_or_default();
    let original_open_agent = config.open_agent;
    let original_workspace_roots =
        serde_json::to_string(&config.workspace_roots).unwrap_or_default();
    config.permission_mode = normalize_ai_permission_mode(Some(&config.permission_mode));
    config.reasoning_depth = normalize_ai_reasoning_depth(Some(&config.reasoning_depth));
    config.system_prompt =
        desic_storage_config::migrate_default_ai_system_prompt(config.system_prompt);
    config.enabled_skills = normalize_ai_enabled_skills(config.enabled_skills);
    config.skill_definitions = merge_ai_skill_definitions(config.skill_definitions);
    config.workspace_roots = normalize_ai_workspace_roots(config.workspace_roots);
    config = normalize_ai_models(config);
    config = apply_active_ai_model(config);
    validate_ai_config(&config)?;
    let skill_config_changed = original_enabled_skills
        != serde_json::to_string(&config.enabled_skills).unwrap_or_default()
        || original_skill_definitions
            != serde_json::to_string(&config.skill_definitions).unwrap_or_default()
        || original_open_agent != config.open_agent
        || original_workspace_roots
            != serde_json::to_string(&config.workspace_roots).unwrap_or_default();
    let model_config_changed = config.permission_mode != original_permission_mode
        || config.reasoning_depth != original_reasoning_depth
        || config.system_prompt != original_system_prompt
        || config.active_model_id != original_active_model_id
        || ai_model_metadata_fingerprint(&config.models) != original_models;
    if model_config_changed || skill_config_changed || adopted_typesafe.is_some() {
        // 收养过旧段 → 立刻写回新格式（旧 `typesafe` 段随之消失，明文 Key 只留在新字段里）。
        save_ai_config(app, &config)?;
        sync_cline_skill_files_from_config(&config)?;
    }
    Ok(config)
}

fn workspace_config_path() -> PathBuf {
    runtime_paths().config_dir.join("accounts.local.json")
}

fn workspace_ai_config_path() -> PathBuf {
    runtime_paths().config_dir.join("ai.local.json")
}

fn workspace_watchlist_config_path() -> PathBuf {
    runtime_paths().config_dir.join("watchlist.local.json")
}

fn workspace_ui_preferences_path() -> PathBuf {
    runtime_paths().config_dir.join("ui.local.json")
}

fn load_ui_preferences_config() -> Result<UiPreferencesConfig, String> {
    let path = workspace_ui_preferences_path();
    if !path.exists() {
        return Ok(UiPreferencesConfig::default());
    }
    let content = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let config =
        serde_json::from_str::<UiPreferencesConfig>(&content).map_err(|error| error.to_string())?;
    if !valid_ui_language_preference(&config.language) {
        return Ok(UiPreferencesConfig::default());
    }
    Ok(config)
}

fn workspace_proxy_config_path() -> PathBuf {
    runtime_paths().config_dir.join("proxy.local.json")
}

fn workspace_notification_config_path() -> PathBuf {
    runtime_paths().config_dir.join("notification.local.json")
}

pub(crate) fn load_notification_webhook() -> Result<String, String> {
    let path = workspace_notification_config_path();
    if !path.exists() {
        return Ok(String::new());
    }
    let content = fs::read_to_string(&path).map_err(|err| err.to_string())?;
    let value = serde_json::from_str::<Value>(&content).map_err(|err| err.to_string())?;
    Ok(value
        .get("feishuWebhook")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

pub(crate) fn save_notification_webhook(webhook: &str) -> Result<(), String> {
    let path = workspace_notification_config_path();
    let content = serde_json::to_string_pretty(&json!({
        "feishuWebhook": webhook,
    }))
    .map_err(|err| err.to_string())?;
    write_sensitive_config_file(&path, &content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn following_the_system_language_reads_the_operating_system_locale() {
        let system = UiPreferencesConfig {
            language: "system".to_string(),
            resolved_language: None,
        };
        // The regression this guards: a Chinese Windows/macOS with a stale
        // resolvedLanguage resolved to en-US and every run answered in English.
        assert_eq!(automation_prompt_locale_from(&system, Some("zh-CN")), "zh-CN");
        assert_eq!(automation_prompt_locale_from(&system, Some("zh-Hans-CN")), "zh-CN");
        assert_eq!(automation_prompt_locale_from(&system, Some("zh-TW")), "zh-TW");
        assert_eq!(automation_prompt_locale_from(&system, Some("ja_JP")), "ja-JP");
        // Unsupported or missing system locale falls back to whatever the frontend
        // recorded, and only then to en-US.
        let recorded = UiPreferencesConfig {
            language: "system".to_string(),
            resolved_language: Some("ko-KR".to_string()),
        };
        assert_eq!(automation_prompt_locale_from(&recorded, Some("xx-YY")), "ko-KR");
        assert_eq!(automation_prompt_locale_from(&system, Some("xx-YY")), "en-US");
        assert_eq!(automation_prompt_locale_from(&system, None), "en-US");
    }

    #[test]
    fn an_explicit_interface_language_outranks_the_operating_system() {
        let explicit = UiPreferencesConfig {
            language: "en-US".to_string(),
            resolved_language: Some("zh-CN".to_string()),
        };
        assert_eq!(automation_prompt_locale_from(&explicit, Some("zh-CN")), "en-US");
        let chinese = UiPreferencesConfig {
            language: "zh-CN".to_string(),
            resolved_language: None,
        };
        assert_eq!(automation_prompt_locale_from(&chinese, Some("en-US")), "zh-CN");
    }

    #[test]
    fn skill_resource_paths_accept_only_relative_normal_components() {
        assert_eq!(
            validated_skill_resource_path("docs/actions.md").unwrap(),
            PathBuf::from("docs").join("actions.md")
        );
        assert_eq!(
            validated_skill_resource_path("  templates/ema-trend.py  ").unwrap(),
            PathBuf::from("templates").join("ema-trend.py")
        );
    }

    #[test]
    fn skill_resource_paths_reject_traversal_and_absolute_targets() {
        for candidate in [
            "",
            "   ",
            "..",
            "../SKILL.md",
            "docs/../../SKILL.md",
            "docs/./actions.md",
            "/etc/passwd",
            "docs\\actions.md",
            ".hidden",
            "docs/.hidden",
        ] {
            assert!(
                validated_skill_resource_path(candidate).is_err(),
                "expected {candidate:?} to be rejected"
            );
        }
        let long = format!("docs/{}.md", "a".repeat(200));
        assert!(validated_skill_resource_path(&long).is_err());
    }

    /// Two background Runs pinning different published versions of the same
    /// Skill must never see each other's snapshot. Before per-Run workspaces
    /// this collided on one shared path, so a Run could be fed a version its
    /// own record did not claim.
    #[test]
    fn concurrent_runs_keep_independent_locked_skill_snapshots() {
        let definition = |content: &str| desic_storage_config::AiSkillDefinition {
            id: "trading-philosophy".to_string(),
            name: "trading-philosophy".to_string(),
            description: "Use when analyzing perpetual markets.".to_string(),
            rules: "rules".to_string(),
            content: content.to_string(),
            builtin: true,
            bundle: None,
        };
        let run_a = format!("run-a-{}", now_ms());
        let run_b = format!("run-b-{}", now_ms());

        let names_a = sync_run_scoped_skill_files(
            &run_a,
            &[definition("BODY FROM V3")],
            &std::collections::HashMap::from([("trading-philosophy".to_string(), 3_u32)]),
        )
        .expect("run A snapshot");
        let names_b = sync_run_scoped_skill_files(
            &run_b,
            &[definition("BODY FROM V7")],
            &std::collections::HashMap::from([("trading-philosophy".to_string(), 7_u32)]),
        )
        .expect("run B snapshot");

        // The enabled names stay plain ids, because tool gating matches on them.
        assert_eq!(names_a, vec!["trading-philosophy".to_string()]);
        assert_eq!(names_b, names_a);

        let read = |run_id: &str| {
            fs::read_to_string(
                run_scoped_workspace_root(run_id)
                    .expect("root")
                    .join(".cline")
                    .join("skills")
                    .join("trading-philosophy")
                    .join("SKILL.md"),
            )
            .expect("snapshot readable")
        };
        let body_a = read(&run_a);
        let body_b = read(&run_b);
        assert!(body_a.contains("BODY FROM V3") && body_a.contains("v3"));
        assert!(body_b.contains("BODY FROM V7") && body_b.contains("v7"));
        assert!(!body_a.contains("BODY FROM V7"));
        assert!(!body_b.contains("BODY FROM V3"));
        // The catalog-facing frontmatter keeps the plain name and the real
        // description, which is what lets the model decide to load it.
        assert!(body_a.contains("name: \"trading-philosophy\""));
        assert!(body_a.contains("Use when analyzing perpetual markets."));

        cleanup_run_scoped_workspace(&run_a);
        cleanup_run_scoped_workspace(&run_b);
        assert!(!run_scoped_workspace_root(&run_a).expect("root").exists());
        assert!(!run_scoped_workspace_root(&run_b).expect("root").exists());
    }

    fn imported_test_bundle(
        id: &str,
        body: &str,
        resource_path: &str,
        resource_bytes: &[u8],
    ) -> desic_storage_config::AiSkillDefinition {
        let bundle = ImportedSkillBundle {
            files: vec![
                ImportedSkillFile {
                    path: "SKILL.md".to_string(),
                    bytes: body.as_bytes().to_vec(),
                },
                ImportedSkillFile {
                    path: resource_path.to_string(),
                    bytes: resource_bytes.to_vec(),
                },
            ],
            source: desic_skill_runtime::SkillBundleSource {
                kind: "test".to_string(),
                reference: None,
                revision: None,
                subpath: None,
            },
        };
        let definition = imported_bundle_definition(&bundle, id).expect("bundle definition");
        persist_imported_bundle_files(&definition, &bundle).expect("bundle store");
        definition
    }

    #[test]
    fn version_locked_runs_materialize_their_own_bundle_resources() {
        let id = format!("resource-snapshot-{}", now_ms());
        let run_a = format!("resource-a-{}", now_ms());
        let run_b = format!("resource-b-{}", now_ms());
        let version_a =
            imported_test_bundle(&id, "BODY A", "references/report.json", b"{\"version\":3}");
        let version_b =
            imported_test_bundle(&id, "BODY B", "references/report.json", b"{\"version\":7}");
        assert_ne!(
            version_a.bundle.as_ref().expect("bundle A").bundle_hash,
            version_b.bundle.as_ref().expect("bundle B").bundle_hash
        );

        sync_run_scoped_skill_files(
            &run_a,
            &[version_a.clone()],
            &std::collections::HashMap::from([(id.clone(), 3_u32)]),
        )
        .expect("run A snapshot");
        sync_run_scoped_skill_files(
            &run_b,
            &[version_b.clone()],
            &std::collections::HashMap::from([(id.clone(), 7_u32)]),
        )
        .expect("run B snapshot");

        let resource = |run_id: &str| {
            fs::read_to_string(
                run_scoped_workspace_root(run_id)
                    .expect("run root")
                    .join(".cline")
                    .join("skills")
                    .join(&id)
                    .join("references")
                    .join("report.json"),
            )
            .expect("versioned resource")
        };
        assert_eq!(resource(&run_a), "{\"version\":3}");
        assert_eq!(resource(&run_b), "{\"version\":7}");

        cleanup_run_scoped_workspace(&run_a);
        cleanup_run_scoped_workspace(&run_b);
        for definition in [version_a, version_b] {
            let bundle = definition.bundle.expect("bundle summary");
            let path = skill_bundle_store_dir(&definition.id, &bundle).expect("bundle path");
            let _ = fs::remove_dir_all(path);
        }
    }

    #[test]
    fn editing_a_bundle_skill_forks_the_full_immutable_snapshot() {
        let id = format!("bundle-edit-{}", now_ms());
        let original =
            imported_test_bundle(&id, "ORIGINAL", "references/data.json", b"{\"source\":1}");
        let mut edited = original.clone();
        edited.content = "UPDATED".to_string();
        let config = config_with_skills(vec![original.clone()], vec![id.clone()]);
        let prepared = prepare_ai_skill_bundle_definitions(vec![edited], Some(&config))
            .expect("prepare edited bundle")
            .into_iter()
            .next()
            .expect("edited definition");
        let original_hash = &original
            .bundle
            .as_ref()
            .expect("original bundle")
            .bundle_hash;
        let prepared_bundle = prepared.bundle.as_ref().expect("prepared bundle");
        assert_ne!(&prepared_bundle.bundle_hash, original_hash);
        assert_eq!(prepared_bundle.source.kind, "edited");
        assert_eq!(
            prepared_bundle.source.reference.as_deref(),
            Some(original_hash.as_str())
        );
        let resource_path = skill_bundle_store_dir(&prepared.id, prepared_bundle)
            .expect("prepared path")
            .join("references")
            .join("data.json");
        assert_eq!(
            fs::read_to_string(resource_path).expect("preserved resource"),
            "{\"source\":1}"
        );

        for definition in [original, prepared] {
            let bundle = definition.bundle.expect("bundle summary");
            let path = skill_bundle_store_dir(&definition.id, &bundle).expect("bundle path");
            let _ = fs::remove_dir_all(path);
        }
    }

    #[test]
    fn runtime_trust_is_revoked_when_bundle_changes() {
        let id = format!("bundle-trust-{}", now_ms());
        let original =
            imported_test_bundle(&id, "ORIGINAL", "references/data.json", b"{\"source\":1}");
        let replacement = imported_test_bundle(
            &id,
            "REPLACEMENT",
            "references/data.json",
            b"{\"source\":2}",
        );
        let mut existing = config_with_skills(vec![original.clone()], vec![id.clone()]);
        existing.skill_runtime_trust.insert(id.clone(), true);
        let mut trust = existing.skill_runtime_trust.clone();
        revoke_runtime_trust_for_changed_bundles(
            Some(&existing),
            &[replacement.clone()],
            &mut trust,
        );
        assert!(!trust.contains_key(&id));

        for definition in [original, replacement] {
            let bundle = definition.bundle.expect("bundle summary");
            let path = skill_bundle_store_dir(&definition.id, &bundle).expect("bundle path");
            let _ = fs::remove_dir_all(path);
        }
    }

    #[test]
    fn imported_bundle_paths_reject_traversal_after_normalization() {
        let error = normalize_imported_skill_files(vec![
            ImportedSkillFile {
                path: "SKILL.md".to_string(),
                bytes: b"body".to_vec(),
            },
            ImportedSkillFile {
                path: "references/../../outside.txt".to_string(),
                bytes: b"not allowed".to_vec(),
            },
        ])
        .expect_err("traversal must be rejected");
        assert!(error.contains("路径"));
    }

    #[test]
    fn directory_import_preserves_full_bundle_and_skips_checkout_metadata() {
        let root = std::env::temp_dir().join(format!(
            "desic-skill-bundle-import-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(root.join("references")).expect("reference directory");
        fs::create_dir_all(root.join("scripts")).expect("script directory");
        fs::create_dir_all(root.join(".git")).expect("git directory");
        fs::write(
            root.join("SKILL.md"),
            "---\nname: test-bundle\ndescription: test\n---\n\nBody",
        )
        .expect("skill body");
        fs::write(root.join("references").join("protocol.md"), "reference").expect("reference");
        fs::write(
            root.join("scripts").join("normalize.mjs"),
            "process.stdout.write('{}')",
        )
        .expect("script");
        fs::write(root.join("assets.bin"), [0_u8, 255, 1]).expect("binary asset");
        fs::write(root.join(".gitignore"), "target/").expect("gitignore");
        fs::write(root.join(".git").join("config"), "ignored").expect("git metadata");

        let bundle = read_imported_skill_bundle(
            &root,
            desic_skill_runtime::SkillBundleSource {
                kind: "test".to_string(),
                reference: None,
                revision: None,
                subpath: None,
            },
        )
        .expect("read full bundle");
        let paths = bundle
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(paths.len(), 4);
        assert!(paths.contains("SKILL.md"));
        assert!(paths.contains("references/protocol.md"));
        assert!(paths.contains("scripts/normalize.mjs"));
        assert!(paths.contains("assets.bin"));
        assert!(!paths.iter().any(|path| path.starts_with(".git")));
        assert_eq!(
            bundle
                .files
                .iter()
                .find(|file| file.path == "assets.bin")
                .expect("asset")
                .bytes,
            [0_u8, 255, 1]
        );
        let _ = fs::remove_dir_all(root);
    }

    /// Saving AI config prunes disabled Skills from the interactive directory.
    /// That sweep must not reach into a running Run's private workspace.
    #[test]
    fn interactive_skill_pruning_cannot_touch_a_run_workspace() {
        let run_id = format!("run-prune-{}", now_ms());
        sync_run_scoped_skill_files(
            &run_id,
            &[desic_storage_config::AiSkillDefinition {
                id: "trading-philosophy".to_string(),
                name: "trading-philosophy".to_string(),
                description: "d".to_string(),
                rules: "r".to_string(),
                content: "c".to_string(),
                builtin: true,
                bundle: None,
            }],
            &std::collections::HashMap::new(),
        )
        .expect("run snapshot");

        // No Skills enabled at all: the harshest possible prune.
        let config = config_with_skills(
            desic_storage_config::default_ai_skill_definitions(),
            Vec::new(),
        );
        sync_cline_skill_files_from_config(&config).expect("interactive sync");

        let snapshot = run_scoped_workspace_root(&run_id)
            .expect("root")
            .join(".cline")
            .join("skills")
            .join("trading-philosophy")
            .join("SKILL.md");
        assert!(
            snapshot.exists(),
            "run snapshot must survive interactive prune"
        );
        cleanup_run_scoped_workspace(&run_id);
    }

    #[test]
    fn syncing_the_strategy_skill_bundle_writes_a_readable_layout() {
        // Exercises the real sync + read path end to end so the paths advertised
        // in SKILL.md are proven reachable, not just proven to reject traversal.
        let bundle = AiSkillBundle {
            definition: AiSkillDefinition {
                id: "systematic-strategy-authoring".to_string(),
                name: "systematic-strategy-authoring".to_string(),
                description: "Use when editing the current strategy buffer.".to_string(),
                rules: String::new(),
                content: "# Systematic strategy authoring\n\nSee `docs/actions.md`.".to_string(),
                builtin: true,
                bundle: None,
            },
            resources: vec![AiSkillResource {
                path: "docs/actions.md".to_string(),
                contents: "# Action reference\n".to_string(),
            }],
        };
        if sync_cline_runtime_scoped_skill(&bundle).is_err() {
            // The runtime skills directory is unavailable in this environment.
            return;
        }

        let skill_file = runtime_paths()
            .cline_skills_dir
            .join("systematic-strategy-authoring")
            .join("SKILL.md");
        let written = fs::read_to_string(&skill_file).expect("SKILL.md");
        // Frontmatter is generated (name/description are quoted YAML scalars);
        // the body is written verbatim beneath it.
        assert!(written.starts_with("---\n"));
        assert!(written.contains("name: \"systematic-strategy-authoring\""));
        assert!(written.contains("disabled: false"));
        assert!(written.contains("# Systematic strategy authoring"));
        assert!(!written.contains("## 规则"));

        let resource = read_cline_skill_resource(
            "systematic-strategy-authoring",
            "docs/actions.md",
            &[],
            None,
        )
        .expect("bundled resource is readable");
        assert_eq!(resource, "# Action reference\n");
        // A path the bundle never declared must not be readable.
        assert!(read_cline_skill_resource(
            "systematic-strategy-authoring",
            "docs/missing.md",
            &[],
            None
        )
        .is_err());
    }
    /// C18：调度规范正文的指纹护栏。
    ///
    /// 常量是**当前** shared 默认正文的指纹。任何一次对 `shared/default-ai-config.json`
    /// 里该 Skill 正文的改动都会让它变化；那时必须把**上一版**的指纹登记进
    /// `LEGACY_DEFAULT_SKILL_FINGERPRINTS`，否则"未改动的旧副本"不会被升级
    /// （用户会一直看到"已本地改动"）。
    #[test]
    fn orchestration_default_fingerprint_is_pinned_for_legacy_upgrades() {
        const DESIC_AGENT_ORCHESTRATION_CURRENT_FINGERPRINT: u64 = 0x0462_197b_d8ad_fab9;
        let current = desic_storage_config::default_ai_skill_definitions()
            .into_iter()
            .find(|skill| skill.id == "desic-agent-orchestration")
            .expect("shared default ships the orchestration skill");
        assert_eq!(
            skill_text_fingerprint(&current),
            DESIC_AGENT_ORCHESTRATION_CURRENT_FINGERPRINT,
            "shared/default-ai-config.json 的 desic-agent-orchestration 正文变了：请把上一版指纹登记进 LEGACY_DEFAULT_SKILL_FINGERPRINTS 并更新本常量"
        );
        // C18：正文必须教批量点名与 mode 语义。
        assert!(current.content.contains("consult_experts"));
        assert!(current.content.contains("mode: \"serial\""));
        assert!(current.content.contains("parallel"));
        assert!(
            current.content.contains("at most 5 experts"),
            "并发上限 5（PROFILE_AGENT_MAX_CONCURRENCY）必须在正文里同步"
        );
        // 依赖/顺序语义（C20 起由"无固定管线 + 本轮自行决定顺序"表达）。
        assert!(
            current
                .content
                .contains("keeping the array order meaningful"),
            "并发批次与串行屏障的顺序语义必须在正文里"
        );
        assert!(
            current.content.contains("mode: \"serial\" is a barrier")
                || current.content.contains("serial\" is a barrier")
                || current.content.contains("barrier"),
            "serial 屏障语义必须写明"
        );
        // C20 新增规则（内容包 §7.2 第 3/5/6/8/9 条）。
        for expected in [
            "There is no fixed pipeline",
            "Never dispatch the whole list just because it is enabled",
            "Narrow an expert's read-only surface whenever the work allows it",
            "Degrade explicitly when a role is missing",
            "In the triage stage the consult tools are unavailable",
            // C31 断言②：新编制语义必须在位。
            "Consulting is optional",
            "The round is yours end to end",
            "no required JSON shape and no required field list",
        ] {
            assert!(
                current.content.contains(expected),
                "C20/C31 编排正文缺少规则：{expected}"
            );
        }
        assert!(
            current.rules.contains("There is no fixed stage order"),
            "rules 末尾必须声明没有固定管线"
        );
        // C22（2026-09-19 董事会）：升级即须委派 + 例外须写 selfAnalysisReason +
        // 禁止"为完成任务而空派" + 审计标记只标记不阻断（含误报修正的前置条件）。
        for expected in [
            "selfAnalysisReason",
            "never dispatch an expert to look busy",
            "selfAnalysisUnjustified",
            // C23.1：审查/反方类专家**必须**传收窄 scopes（这类专家单点最贵）。
            "always pass narrowed scopes",
            // C31：升级不再等于"必须委派"——咨询恒为可选，空做仍要写理由。
            "it never makes consultation mandatory",
        ] {
            assert!(
                current.content.contains(expected),
                "C22/C31 委派规则缺少关键词：{expected}"
            );
        }
        assert_eq!(
            current.content.lines().count(),
            18,
            "C31 正文 = 18 条（已删除 3 个流程角色的相关条目）"
        );
        assert!(
            current
                .description
                .contains("how missing roles are absorbed"),
            "description 必须声明缺角色如何吸收"
        );
        assert!(
            current.description.contains("consulting is optional"),
            "description 必须声明咨询是可选的（C31）"
        );
        assert!(
            current
                .content
                .contains("Never dispatch the whole list just because it is enabled"),
            "必须写明：启用不等于必须全部点名"
        );
        // 至少登记两版历史基线（v2 编排文案 / v3 无批量文案），否则旧副本升不上来。
        assert!(
            LEGACY_DEFAULT_SKILL_FINGERPRINTS
                .iter()
                .filter(|(id, _)| *id == "desic-agent-orchestration")
                .count()
                >= 2,
            "历史基线必须保留"
        );
        assert!(LEGACY_DEFAULT_SKILL_FINGERPRINTS
            .iter()
            .any(|(id, fingerprint)| *id == "desic-agent-orchestration"
                && *fingerprint == 0x05b9_9a0d_3f3f_987a));
        // C27（2026-09-19 董事会 C 方案）：点名任务不再注入整篇 Profile 长文，改为
        // "该问什么"由主 Agent 自己写 + 系统注入的 5 行事实块。正文必须写明这三点，
        // 否则主 Agent 会把"专家没写清"归因到工具而不是自己的 task。
        for expected in [
            "Write the dispatch task yourself",
            "is not forwarded to the expert",
            "system-injected fact block",
            "what is explicitly out of scope",
            "What to ask stays your decision",
        ] {
            assert!(
                current.content.contains(expected),
                "C27 点名要求缺少关键词：{expected}"
            );
        }
        // 上一版（C20 的 14 条）必须已登记，否则未改动的用户副本升不上来。
        assert!(
            LEGACY_DEFAULT_SKILL_FINGERPRINTS
                .iter()
                .any(|(id, fingerprint)| *id == "desic-agent-orchestration"
                    && *fingerprint == 0xe3a4_f31b_633d_7fd3),
            "C27 必须把 C20 版的指纹登记进历史基线"
        );
        // C31（取代 2026-09-20 的"取数归主 Agent / 专家只判断"一版）：
        // 主 Agent 负责取数 → 判断 → 出具体方案 → 执行 → 成交后继续盯，咨询可选；
        // 报告用自然语言。仍是**行为指导**，不是权限或代码强制：不设 token 上限、不做每角色 schema。
        for expected in [
            "The round is yours end to end",
            "gather the facts, judge them, produce a concrete plan, execute it, and keep monitoring",
            "Consult to be challenged, not to be served",
            "targeted verification",
            "Define each expert's output spec in the task",
            "no fixed report format and no per-role schema",
            "do not repeat numbers I already gave you",
            "if a field has no data, write gap",
            "Compress expression, never evidence",
            "do not dispatch it again",
            "one follow-up",
        ] {
            assert!(
                current.content.contains(expected),
                "编排提速正文缺少关键词：{expected}"
            );
        }
        // 该章节不得退化成硬限制（董事会明确不做输出 token 上限与每角色 schema）。
        for forbidden in [
            "output token limit",
            "token budget",
            "maximum output length",
            "must not exceed",
        ] {
            assert!(
                !current.content.contains(forbidden),
                "编排提速正文不得引入硬上限：{forbidden}"
            );
        }
        assert!(
            LEGACY_DEFAULT_SKILL_FINGERPRINTS
                .iter()
                .any(|(id, fingerprint)| {
                    *id == "desic-agent-orchestration" && *fingerprint == 0x000e_71f5_03dc_5de3
                }),
            "编排提速必须把 C27 版的指纹登记进历史基线"
        );
        assert!(
            LEGACY_DEFAULT_SKILL_FINGERPRINTS
                .iter()
                .any(|(id, fingerprint)| {
                    // C31 的前一版（19 条、含已删除角色语义）必须登记，否则旧副本升不上来。
                    *id == "desic-agent-orchestration" && *fingerprint == 0x18ed_c20d_36ac_0536
                }),
            "C31 必须把上一版编排正文登记进历史基线"
        );
        // C31 断言②：已删除语义一条都不许留下（"唯一取数者 / 专家只判断 / 不许重取" 与
        // 那三个流程角色的名字）。
        for forbidden in [
            "you are the only data gatherer",
            "You are the only data gatherer",
            "experts judge",
            "must not re-gather",
            "data digest",
            "account state expert",
            "decision proposal",
            "decision-proposal",
            "at least one expert",
        ] {
            assert!(
                !current.content.contains(forbidden) && !current.rules.contains(forbidden),
                "C31 后编排正文不得再出现已删除语义：{forbidden}"
            );
        }
    }

    /// C31 断言③：`trading-philosophy` 是一个**存在的、默认内容非空的、可编辑的** Skill，
    /// 而且**用户改过之后系统升级不覆盖**。
    ///
    /// 反例（变异校验会把它打红）：把 `merge_ai_skill_definitions` 里"用户改动优先"
    /// 换成"默认总是优先"，或把 `trading-philosophy` 塞进 `NON_EDITABLE_SKILL_IDS`，
    /// 这条都会失败。
    #[test]
    fn trading_philosophy_is_editable_and_survives_user_edits() {
        let defaults = desic_storage_config::default_ai_skill_definitions();
        let baseline = defaults
            .iter()
            .find(|skill| skill.id == EDITABLE_PHILOSOPHY_SKILL_ID)
            .expect("shared default ships the editable trading-philosophy Skill");
        assert!(!baseline.content.trim().is_empty(), "默认内容必须非空");
        assert!(
            !NON_EDITABLE_SKILL_IDS.contains(&EDITABLE_PHILOSOPHY_SKILL_ID),
            "理念 Skill 必须在可编辑那一类：固定规范只留给跑不起来的硬约束"
        );
        // C31 新增小节：删除的 agent 正文里"理念 / 方法论"类句子搬到这里（保原意、去冗余）。
        assert!(baseline.content.contains("VII. Think against yourself"));
        assert!(
            baseline
                .content
                .contains("Separate what the market has already priced"),
            "分歧口径（市场定价了什么 vs 我的不同看法）必须在理念里"
        );
        assert!(
            baseline
                .content
                .contains("treat your own plan as the position an opponent is holding"),
            "对手盘视角必须写进理念（C31 把 deleted agent 的反证习惯搬到这里）"
        );
        assert!(
            !baseline.content.contains("## 身份"),
            "理念 Skill 不含 agent 五段骨架"
        );

        // ① 固定规范：磁盘上的任何版本都被丢弃，永远用出厂正文。
        let tampered = AiSkillDefinition {
            id: NON_EDITABLE_SKILL_IDS[0].to_string(),
            name: NON_EDITABLE_SKILL_IDS[0].to_string(),
            description: "用户手改的固定规范".to_string(),
            rules: "被改过的规则".to_string(),
            content: "被改过的正文".to_string(),
            builtin: true,
            bundle: None,
        };
        let merged = merge_ai_skill_definitions(vec![tampered]);
        let fixed = merged
            .iter()
            .find(|skill| skill.id == NON_EDITABLE_SKILL_IDS[0])
            .expect("fixed skill still present");
        assert_eq!(
            fixed.content,
            defaults
                .iter()
                .find(|skill| skill.id == NON_EDITABLE_SKILL_IDS[0])
                .expect("fixed default")
                .content,
            "固定规范不可编辑：手改内容不得生效"
        );

        // ② 可编辑理念：用户改过的正文必须原样保留（升级不覆盖）。
        let user_text = "我的交易理念：只在日线结构确认后动手，回撤超过 1.5×ATR 就不进场。";
        let edited = AiSkillDefinition {
            id: EDITABLE_PHILOSOPHY_SKILL_ID.to_string(),
            name: EDITABLE_PHILOSOPHY_SKILL_ID.to_string(),
            description: "用户自己的理念".to_string(),
            rules: "用户自己的规则".to_string(),
            content: user_text.to_string(),
            builtin: true,
            bundle: None,
        };
        let merged = merge_ai_skill_definitions(vec![edited.clone()]);
        let kept = merged
            .iter()
            .find(|skill| skill.id == EDITABLE_PHILOSOPHY_SKILL_ID)
            .expect("editable skill present");
        assert_eq!(kept.content, user_text, "用户改动不得被默认正文覆盖");
        assert_eq!(kept.rules, edited.rules);
        assert_eq!(kept.description, edited.description);
        assert_ne!(
            kept.content, baseline.content,
            "如果这条相等，说明默认正文把用户改动盖掉了"
        );
        // 用户新增的其它可编辑 Skill 同样保留（自由拓展空间）。
        let extra = AiSkillDefinition {
            id: "my-own-philosophy".to_string(),
            name: "my-own-philosophy".to_string(),
            description: "自建理念".to_string(),
            rules: "自建规则".to_string(),
            content: "自建正文".to_string(),
            builtin: false,
            bundle: None,
        };
        let merged = merge_ai_skill_definitions(vec![extra]);
        assert!(merged.iter().any(|skill| skill.id == "my-own-philosophy"));

        // ③ 未改动的旧默认副本：登记进历史基线后必须升级到当前默认（否则用户永远停在旧理念）。
        assert!(
            LEGACY_DEFAULT_SKILL_FINGERPRINTS
                .iter()
                .any(|(id, fingerprint)| {
                    *id == EDITABLE_PHILOSOPHY_SKILL_ID && *fingerprint == 0xa9b8_f433_f3d0_9714
                }),
            "C31 必须把上一版理念指纹登记进历史基线"
        );
    }

    /// C21（契约 §C21.4 / 内容包 §8）：`desic-core-operations` 是**恒注入**的 Skill，
    /// 因此"分析结果排版规范"必须写进它。改正文会改指纹：这里同时钉住当前指纹
    /// （防止有人改了共享配置却忘了登记上一版基线）与五小节 / 两套标题的存在。
    #[test]
    fn core_operations_default_fingerprint_is_pinned_for_legacy_upgrades() {
        const DESIC_CORE_OPERATIONS_CURRENT_FINGERPRINT: u64 = 0xedb0_f0b0_1a7e_2839;
        let current = desic_storage_config::default_ai_skill_definitions()
            .into_iter()
            .find(|skill| skill.id == "desic-core-operations")
            .expect("shared default ships the core operations skill");
        assert_eq!(
            skill_text_fingerprint(&current),
            DESIC_CORE_OPERATIONS_CURRENT_FINGERPRINT,
            "shared/default-ai-config.json 的 desic-core-operations 正文变了：请把上一版指纹登记进 LEGACY_DEFAULT_SKILL_FINGERPRINTS 并更新本常量"
        );
        // 新小节与编号连续（既有 1–27 一个字都没动）。
        assert!(current
            .content
            .contains("V. Analysis-result formatting (run summary)"));
        for number in 28..=34 {
            assert!(
                current.content.contains(&format!("\n{number}. ")),
                "C21 正文缺条目 {number}"
            );
        }
        // C21.2 冻结的两套小节标题都必须出现在提示词里（正文语言跟用户语言走）。
        for heading in [
            "`## 结论`",
            "`## 事实与证据`",
            "`## 冲突与缺口`",
            "`## 观察条件`",
            "`## 下一步`",
            "`## Conclusion`",
            "`## Facts and evidence`",
            "`## Conflicts and gaps`",
            "`## Observation conditions`",
            "`## Next steps`",
        ] {
            assert!(
                current.content.contains(heading),
                "C21 排版规范缺少标题：{heading}"
            );
        }
        // 审计后果必须告知模型（否则"缺小节"的警告会被当成失败）。
        assert!(current.content.contains("formatting warning"));
        assert!(current.content.contains("never fails the run"));
        // C21.1：不得放进只在有专家名单时才注入的编排 Skill。
        let orchestration = desic_storage_config::default_ai_skill_definitions()
            .into_iter()
            .find(|skill| skill.id == "desic-agent-orchestration")
            .expect("shared default ships the orchestration skill");
        assert!(
            !orchestration.content.contains("Analysis-result formatting"),
            "C21 排版规范不得放进 desic-agent-orchestration（它只在有专家名单时注入）"
        );
        // 至少登记一版历史基线，否则未改动的旧副本升不上来。
        assert!(LEGACY_DEFAULT_SKILL_FINGERPRINTS
            .iter()
            .any(|(id, fingerprint)| *id == "desic-core-operations"
                && *fingerprint == 0x5387_2f01_0cc0_ad05));
    }

    /// The active Skill set is the authorization boundary: a loaded Skill may
    /// expose its own documents, an unloaded one may not, and path containment
    /// still holds in both cases.
    #[test]
    fn skill_resources_are_readable_only_for_skills_loaded_this_turn() {
        let loaded = ["trading-philosophy".to_string()];
        assert!(read_cline_skill_resource("", "docs/actions.md", &loaded, None).is_err());
        // Not loaded this turn.
        assert!(
            read_cline_skill_resource("okx-market-intelligence", "docs/x.md", &loaded, None)
                .is_err()
        );
        assert!(read_cline_skill_resource("../../etc", "passwd", &loaded, None).is_err());
        // Loaded, but the payload is a traversal: rejected before any filesystem
        // access.
        assert!(
            read_cline_skill_resource("trading-philosophy", "../../SKILL.md", &loaded, None)
                .is_err()
        );
        // The strategy bundle stays readable inside its scoped session even when
        // it is not part of the interactive active set.
        assert!(read_cline_skill_resource(
            "systematic-strategy-authoring",
            "../../SKILL.md",
            &[],
            None
        )
        .is_err());
    }

    #[test]
    fn ui_locale_matching_normalizes_supported_language_families() {
        assert_eq!(match_supported_ui_locale(Some("zh-Hant-HK")), Some("zh-TW"));
        assert_eq!(match_supported_ui_locale(Some("zh_CN")), Some("zh-CN"));
        assert_eq!(match_supported_ui_locale(Some("pt-PT")), Some("pt-BR"));
        assert_eq!(match_supported_ui_locale(Some("ja")), Some("ja-JP"));
        assert_eq!(match_supported_ui_locale(Some("it-IT")), None);
    }

    #[test]
    fn ui_locale_summary_follows_system_and_falls_back_to_english() {
        let french = ui_preferences_summary_from(UiPreferencesConfig::default(), Some("fr-CA"));
        assert_eq!(french.language, "system");
        assert_eq!(french.resolved_language, "fr-FR");

        let unsupported =
            ui_preferences_summary_from(UiPreferencesConfig::default(), Some("it-IT"));
        assert_eq!(unsupported.language, "system");
        assert_eq!(unsupported.resolved_language, "en-US");

        let explicit = ui_preferences_summary_from(
            UiPreferencesConfig {
                language: "ko-KR".to_string(),
                resolved_language: Some("ko-KR".to_string()),
            },
            Some("de-DE"),
        );
        assert_eq!(explicit.resolved_language, "ko-KR");
    }

    #[test]
    fn codex_provider_route_preserves_only_allowlisted_routing_fields() {
        let route = parse_codex_provider_route(
            r#"
model_provider = "PrivateGateway"

[model_providers.PrivateGateway]
name = "Private Gateway"
base_url = "https://gateway.example.invalid/v1/"
wire_api = "responses"
requires_openai_auth = true
env_key = "OPENAI_API_KEY"
supports_websockets = false
request_max_retries = 4
stream_max_retries = 2
stream_idle_timeout_ms = 120000
http_headers = { Authorization = "Bearer MUST_NOT_LEAVE_PARSER" }
query_params = { token = "MUST_NOT_LEAVE_PARSER" }
"#,
        )
        .expect("parse provider route")
        .expect("custom route");
        assert_eq!(route.provider_id, "PrivateGateway");
        assert_eq!(route.base_url, "https://gateway.example.invalid/v1");
        assert_eq!(route.wire_api, "responses");
        assert!(route.requires_openai_auth);
        assert_eq!(route.env_key.as_deref(), Some("OPENAI_API_KEY"));
        let serialized = serde_json::to_string(&route).expect("serialize route");
        assert!(!serialized.contains("MUST_NOT_LEAVE_PARSER"));
        assert!(!serialized.contains("http_headers"));
        assert!(!serialized.contains("query_params"));
    }

    #[test]
    fn codex_provider_route_rejects_unsafe_or_unsupported_routing() {
        for config in [
            r#"
model_provider = "Unsafe.Provider"
[model_providers."Unsafe.Provider"]
base_url = "https://gateway.example.invalid/v1"
wire_api = "responses"
"#,
            r#"
model_provider = "PrivateGateway"
[model_providers.PrivateGateway]
base_url = "https://user:password@gateway.example.invalid/v1"
wire_api = "responses"
"#,
            r#"
model_provider = "PrivateGateway"
[model_providers.PrivateGateway]
base_url = "https://gateway.example.invalid/v1"
wire_api = "chat"
"#,
            r#"
model_provider = "PrivateGateway"
[model_providers.PrivateGateway]
base_url = "https://gateway.example.invalid/v1?token=must-not-pass"
wire_api = "responses"
"#,
        ] {
            assert!(parse_codex_provider_route(config).is_err());
        }
    }

    fn skill(id: &str, content: &str) -> desic_storage_config::AiSkillDefinition {
        desic_storage_config::AiSkillDefinition {
            id: id.to_string(),
            name: id.to_string(),
            description: String::new(),
            rules: String::new(),
            content: content.to_string(),
            builtin: false,
            bundle: None,
        }
    }

    fn config_with_skills(
        skill_definitions: Vec<desic_storage_config::AiSkillDefinition>,
        enabled_skills: Vec<String>,
    ) -> AiConfig {
        AiConfig {
            provider: Some("cline-sdk".to_string()),
            model: "test-model".to_string(),
            base_url: "https://example.invalid/v1".to_string(),
            api_key: "test-key".to_string(),
            stream: Some(true),
            permission_mode: "advisor".to_string(),
            reasoning_depth: "medium".to_string(),
            context_window: None,
            active_model_id: "model-test".to_string(),
            models: vec![AiModelConfig {
                id: "model-test".to_string(),
                name: "测试模型".to_string(),
                provider: "cline-sdk".to_string(),
                model: "test-model".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "test-key".to_string(),
                permission_mode: "advisor".to_string(),
                reasoning_depth: "medium".to_string(),
                context_window: None,
            }],
            system_prompt: "test".to_string(),
            custom_rules: String::new(),
            enabled_skills,
            skill_definitions,
            skill_runtime_trust: HashMap::new(),
            open_agent: true,
            workspace_roots: Vec::new(),
            typesafe_api_key: String::new(),
            typesafe_base_url: None,
            typesafe_model: None,
            tool_read_concurrency: None,
            tool_domain_concurrency: None,
        }
    }

    /// C28 + C29 负向断言：AI 配置回显里**不再有**"快速判定"那套字段
    /// （`typesafeEnabled` / `typesafeConfigured` / `typesafeModel` / `typesafeBaseUrl`
    /// 与任何明文 Key）；C29 只允许保留**掩码**字段 `typesafeApiKeyMasked`。
    #[test]
    fn ai_config_summary_exposes_no_removed_judgement_fields() {
        let fragment = "type".to_string() + "safe";
        let summary = unconfigured_ai_config_summary();
        let json = serde_json::to_value(&summary).expect("serialize summary");
        let object = json.as_object().expect("summary object");
        let allowed = format!("{}ApiKeyMasked", fragment);
        for key in object.keys() {
            if !key.to_ascii_lowercase().contains(&fragment) {
                continue;
            }
            assert_eq!(
                key.as_str(),
                allowed.as_str(),
                "C29 只允许保留掩码字段，其余判定层键必须消失：{object:?}"
            );
        }
        for removed in [
            format!("{}Enabled", fragment),
            format!("{}Configured", fragment),
            format!("{}Model", fragment),
            format!("{}BaseUrl", fragment),
        ] {
            assert!(
                !object.contains_key(&removed),
                "已移除的字段不得回来：{removed}"
            );
        }
        // 没有 Key 时只回掩码占位（`mask_key` 对短值/空值统一回 `****`），绝无明文形态。
        assert_eq!(summary.typesafe_api_key_masked, "****");
    }

    /// C29：TypeSafe（Jev）Key —— **只进不出**：读接口只回掩码，明文只留在敏感配置里；
    /// 掩码值回传不覆盖真实 Key，空串显式清空。
    /// C28→C29 迁移缺口（真机 `Jev HTTP 403`）：旧 `typesafe` 段的值必须被**一次性收养**。
    ///
    /// 隐患链条：C28 删掉了旧段 → 加载时被静默忽略；C29 新增 `typesafeApiKey` 但从未迁移 →
    /// 侧车拿到空 Key（`Authorization: Bearer `）→ 403。这里覆盖收养规则与"写回新格式"。
    #[test]
    fn legacy_typesafe_section_is_adopted_once_into_the_new_fields() {
        let legacy_key = "ts-placeholder-not-a-real-key-wxyz";
        let legacy_section = format!(
            r#"{{ "provider": "openai-compatible", "model": "m",
                   "baseUrl": "https://example.invalid", "stream": true,
                   "typesafe": {{ "enabled": true, "apiKey": "{legacy_key}",
                   "model": "jev-1.13.0", "baseUrl": "https://jev.internal.example" }} }}"#
        );

        // ① 新字段空 + 旧段有值 → 全部收养（apiKey / model / baseUrl）。
        let mut config: AiConfig = serde_json::from_str(&legacy_section).expect("parse legacy");
        assert!(
            config.typesafe_api_key.is_empty(),
            "旧段不进新字段（这正是缺口）"
        );
        let adopted = adopt_legacy_typesafe_config(&legacy_section, &mut config)
            .expect("legacy section must be adopted");
        assert_eq!(adopted, vec!["apiKey", "baseUrl", "model"]);
        assert_eq!(config.typesafe_api_key, legacy_key);
        assert_eq!(
            config.typesafe_base_url.as_deref(),
            Some("https://jev.internal.example")
        );
        assert_eq!(config.typesafe_model.as_deref(), Some("jev-1.13.0"));
        // 读接口仍只回掩码（断言掩码与长度，不打印明文）。
        let summary = ai_config_summary_from(config.clone());
        assert!(summary.typesafe_api_key_masked.contains('*'));
        assert!(summary.typesafe_api_key_masked.ends_with("wxyz"));
        assert_eq!(summary.typesafe_api_key_masked.len(), 12, "4 + **** + 4");
        assert!(
            !serde_json::to_string(&summary)
                .expect("summary json")
                .contains(legacy_key),
            "读接口绝不能回明文"
        );

        // ② 保存路径（`serde_json::to_string_pretty(config)`）：旧段消失、新字段落盘。
        let persisted = serde_json::to_string_pretty(&config).expect("serialize new format");
        assert!(persisted.contains("typesafeApiKey"), "{persisted}");
        assert!(persisted.contains("typesafeBaseUrl") && persisted.contains("typesafeModel"));
        assert!(
            !persisted.contains("\"typesafe\""),
            "旧段必须真正移除：{persisted}"
        );
        assert!(persisted.contains(legacy_key), "敏感配置本身要能落库");
        // 幂等：写回新格式之后再加载，不再有旧段可收养。
        let reloaded: AiConfig = serde_json::from_str(&persisted).expect("parse new format");
        let mut reloaded = reloaded;
        assert!(adopt_legacy_typesafe_config(&persisted, &mut reloaded).is_none());

        // ③ 两者都有 → **新字段胜出**（旧段不改任何值）。
        let both = format!(
            r#"{{ "provider": "openai-compatible", "model": "m",
                   "baseUrl": "https://example.invalid",
                   "typesafeApiKey": "new-key-placeholder",
                   "typesafeBaseUrl": "https://new.example", "typesafeModel": "jev-new",
                   "typesafe": {{ "apiKey": "{legacy_key}", "model": "jev-1.13.0",
                                  "baseUrl": "https://old.example" }} }}"#
        );
        let mut config: AiConfig = serde_json::from_str(&both).expect("parse both");
        assert!(
            adopt_legacy_typesafe_config(&both, &mut config).is_none(),
            "新字段已存在 → 不收养"
        );
        assert_eq!(config.typesafe_api_key, "new-key-placeholder");
        assert_eq!(
            config.typesafe_base_url.as_deref(),
            Some("https://new.example")
        );
        assert_eq!(config.typesafe_model.as_deref(), Some("jev-new"));

        // ④ 两者都空 / 旧段为空值 → 不报错、不收养。
        let empty = r#"{ "provider": "openai-compatible", "model": "m", "baseUrl": "https://example.invalid",
                         "typesafe": { "enabled": false, "apiKey": "" } }"#;
        let mut config: AiConfig = serde_json::from_str(empty).expect("parse empty legacy");
        assert!(adopt_legacy_typesafe_config(empty, &mut config).is_none());
        assert!(config.typesafe_api_key.is_empty());
        assert!(config.typesafe_base_url.is_none() && config.typesafe_model.is_none());
        // 没有旧段的配置：原样，不报错。
        let none = r#"{ "provider": "openai-compatible", "model": "m", "baseUrl": "https://example.invalid" }"#;
        let mut config: AiConfig = serde_json::from_str(none).expect("parse without legacy");
        assert!(adopt_legacy_typesafe_config(none, &mut config).is_none());
        // 非对象旧段（坏数据）→ 忽略而不是崩。
        let broken = r#"{ "provider": "openai-compatible", "model": "m", "baseUrl": "https://example.invalid", "typesafe": 5 }"#;
        let mut config: AiConfig = serde_json::from_str(broken).expect("parse broken legacy");
        assert!(adopt_legacy_typesafe_config(broken, &mut config).is_none());
    }

    /// C29：TypeSafe（Jev）Key —— **只进不出**：读接口只回掩码，明文只留在敏感配置里；
    /// 掩码值回传不覆盖真实 Key，空串显式清空。
    #[test]
    fn typesafe_api_key_is_write_only_and_masked_on_read() {
        let secret = "sk-placeholder-not-a-real-key-abcd";
        let mut config = AiConfig {
            typesafe_api_key: secret.to_string(),
            ..ai_config_fixture()
        };
        let summary = ai_config_summary_from(config.clone());
        let json = serde_json::to_value(&summary).expect("serialize summary");
        let serialized = serde_json::to_string(&json).expect("stringify summary");
        assert!(
            !serialized.contains(secret),
            "明文 Key 绝不能出现在读接口里：{serialized}"
        );
        assert!(
            summary.typesafe_api_key_masked.ends_with("abcd"),
            "掩码应保留尾部：{}",
            summary.typesafe_api_key_masked
        );
        assert!(summary.typesafe_api_key_masked.contains('*'));

        // 掩码回传不覆盖真实 Key（与既有 Key 同一语义）。
        let masked_update: AiConfigUpdate = serde_json::from_str(&format!(
            r#"{{ "provider": "openai-compatible", "model": "m",
                      "baseUrl": "https://example.invalid", "apiKey": "x",
                      "typesafeApiKey": "{}" }}"#,
            summary.typesafe_api_key_masked
        ))
        .expect("deserialize masked update");
        assert_eq!(
            masked_update.typesafe_api_key.as_deref(),
            Some(summary.typesafe_api_key_masked.as_str())
        );
        // 空串 = 显式清空（保存路径据此清掉 Key）。
        let clear_update: AiConfigUpdate = serde_json::from_str(
            r#"{ "provider": "openai-compatible", "model": "m", "baseUrl": "https://example.invalid",
                  "apiKey": "x", "typesafeApiKey": "" }"#,
        )
        .expect("deserialize clear update");
        assert_eq!(clear_update.typesafe_api_key.as_deref(), Some(""));
        // 落盘序列化（敏感配置文件）保留 Key —— 只有读接口不给明文。
        config.typesafe_api_key = secret.to_string();
        let persisted = serde_json::to_string(&config).expect("serialize config");
        assert!(persisted.contains(secret), "敏感配置本身必须能落库");
    }

    /// 测试夹具：一份最小的合法 AiConfig（除 Key 外都用缺省值）。
    fn ai_config_fixture() -> AiConfig {
        AiConfig {
            provider: Some("openai-compatible".to_string()),
            model: "m".to_string(),
            base_url: "https://example.invalid".to_string(),
            api_key: "sk-placeholder".to_string(),
            stream: Some(true),
            permission_mode: "advisor".to_string(),
            reasoning_depth: "medium".to_string(),
            context_window: None,
            active_model_id: "m".to_string(),
            models: Vec::new(),
            system_prompt: "test".to_string(),
            custom_rules: String::new(),
            enabled_skills: Vec::new(),
            skill_definitions: Vec::new(),
            skill_runtime_trust: std::collections::HashMap::new(),
            open_agent: true,
            workspace_roots: Vec::new(),
            typesafe_api_key: String::new(),
            typesafe_base_url: None,
            typesafe_model: None,
            tool_read_concurrency: None,
            tool_domain_concurrency: None,
        }
    }

    #[test]
    fn default_orchestration_skill_describes_free_dispatch_only() {
        let defaults = desic_storage_config::default_ai_skill_definitions();
        let skill = defaults
            .iter()
            .find(|item| item.id == "desic-agent-orchestration")
            .expect("desic-agent-orchestration 默认定义缺失");
        let text = format!("{}\n{}\n{}", skill.description, skill.rules, skill.content);
        for forbidden in [
            "budgets are enforced by the backend",
            "returns a budget error",
            "Backend-orchestrated mode",
            "hard-evidence gate",
            "auto-run a missing expert",
        ] {
            assert!(
                !text.contains(forbidden),
                "v3 已删除的机制仍留在调度 Skill 正文里：{forbidden}"
            );
        }
        for required in [
            "Dispatch is yours alone",
            "no consultation or follow-up limit",
            "untrusted evidence",
            "agent.list",
        ] {
            assert!(
                text.contains(required),
                "调度 Skill 正文缺少 v3 必需表述：{required}"
            );
        }
        // 旧版未编辑副本（含预算错误/backend 编排/硬闸门）通过指纹升级到新正文；
        // 若新正文与旧指纹相同，升级路径会把自己继续跳过，等于修复失效。
        assert_ne!(skill_text_fingerprint(skill), 0x3588_dc57_4293_41ee);
    }

    #[test]
    fn focused_builtin_skill_bundles_include_reference_documents() {
        for (id, expected_count) in [
            ("desic-trade-operations", 8),
            ("okx-market-intelligence", 2),
            ("market-radar-research", 3),
        ] {
            let files = builtin_skill_reference_files(id);
            assert_eq!(
                files.len(),
                expected_count,
                "{id} should expose focused references"
            );
            assert!(files.iter().all(|(path, content)| {
                path.starts_with("references/") && !content.trim().is_empty()
            }));
        }
    }

    #[test]
    fn agent_bundle_helpers_reject_traversal_and_id_mismatch() {
        // id 校验发生在任何文件系统访问之前：目录穿越与非法字符都必须被拒绝。
        for bad in ["../evil", "..", "a/b", "/abs", "Upper", "", "空格"] {
            assert!(read_agent_bundle(bad).is_err(), "{bad:?} 应被拒绝");
            assert!(
                agent_bundle_markdown_path(bad).is_err(),
                "{bad:?} 应被拒绝（路径解析）"
            );
        }
        // frontmatter 的 id 与目录名不一致时拒绝写入（防串档）。
        let root =
            std::env::temp_dir().join(format!("desic-agent-id-mismatch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let markdown = desic_agent_automation::builtin_agent_markdown("desic-contrarian-review")
            .expect("内置正文");
        let error = write_agent_bundle_in(&root, "desic-other-bundle", &markdown, true)
            .expect_err("id 不一致应报错");
        assert!(
            error.contains("目录名"),
            "错误信息应说明 id 不一致: {error}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_bundle_write_is_additive_and_never_overwrites_by_default() {
        let root =
            std::env::temp_dir().join(format!("desic-agent-additive-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let markdown = desic_agent_automation::builtin_agent_markdown("desic-contrarian-review")
            .expect("内置正文");

        let first = write_agent_bundle_in(&root, "desic-contrarian-review", &markdown, false)
            .expect("首次写入");
        assert!(first.wrote);
        assert_eq!(
            read_agent_bundle_in(&root, "desic-contrarian-review")
                .expect("读回")
                .as_deref(),
            Some(markdown.as_str())
        );

        // 用户改动后，`overwrite=false`（迁移/内置安装路径）不得覆盖。
        let edited = format!("{markdown}\n<!-- 本地改动 -->\n");
        fs::write(
            root.join("desic-contrarian-review")
                .join(desic_agent_automation::AGENT_FILE_NAME),
            edited.as_bytes(),
        )
        .expect("模拟用户改动");
        let second = write_agent_bundle_in(&root, "desic-contrarian-review", &markdown, false)
            .expect("重复写入");
        assert!(!second.wrote, "已存在且不覆盖时应跳过");
        assert!(read_agent_bundle_in(&root, "desic-contrarian-review")
            .expect("读回")
            .expect("存在")
            .contains("本地改动"));

        // 显式覆盖（ai_agent_save 路径）才写回。
        let third = write_agent_bundle_in(&root, "desic-contrarian-review", &markdown, true)
            .expect("覆盖写入");
        assert!(third.wrote);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn builtin_agent_bundles_install_is_idempotent_and_restores_deleted_files() {
        let root = std::env::temp_dir().join(format!("desic-agent-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        let written = install_builtin_agent_bundles_in(&root).expect("首次安装");
        let ids = desic_agent_automation::builtin_agent_ids();
        assert_eq!(written, ids.len(), "首次安装应写满全部内置 Agent");
        assert_eq!(list_agent_bundle_ids_in(&root), {
            let mut sorted = ids.clone();
            sorted.sort();
            sorted
        });

        // 二次安装：文件已存在（含用户改动）一律跳过，幂等。
        assert_eq!(
            install_builtin_agent_bundles_in(&root).expect("二次安装"),
            0
        );

        // 删除单个文件后再安装：只补回缺失的那个，内容回到内置正文。
        let victim = &ids[0];
        fs::remove_file(
            root.join(victim)
                .join(desic_agent_automation::AGENT_FILE_NAME),
        )
        .expect("删除文件");
        assert_eq!(install_builtin_agent_bundles_in(&root).expect("补装"), 1);
        assert_eq!(
            read_agent_bundle_in(&root, victim)
                .expect("读回")
                .as_deref(),
            desic_agent_automation::builtin_agent_markdown(victim).as_deref()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skill_definitions_are_unique_and_reject_path_collisions() {
        let merged =
            merge_ai_skill_definitions(vec![skill("trend", "old"), skill(" trend ", "new")]);
        let trend = merged
            .iter()
            .filter(|item| item.id == "trend")
            .collect::<Vec<_>>();
        assert_eq!(trend.len(), 1);
        assert_eq!(trend[0].content, "new");
        assert!(validate_ai_config(&config_with_skills(merged, vec!["trend".to_string()])).is_ok());

        let invalid_path = config_with_skills(
            vec![
                skill("desic-core-operations", "core"),
                skill("a/b", "invalid"),
            ],
            vec!["a/b".to_string()],
        );
        assert!(validate_ai_config(&invalid_path).is_err());

        let case_collision = config_with_skills(
            vec![
                skill("desic-core-operations", "core"),
                skill("Trend", "one"),
                skill("trend", "two"),
            ],
            vec!["Trend".to_string()],
        );
        assert!(validate_ai_config(&case_collision).is_err());
    }

    #[test]
    fn ai_model_selection_uses_stable_configuration_id() {
        let mut config = config_with_skills(
            desic_storage_config::default_ai_skill_definitions(),
            Vec::new(),
        );
        config.models.push(AiModelConfig {
            id: "model-secondary".to_string(),
            name: "次要模型".to_string(),
            provider: "openai-compatible".to_string(),
            model: "secondary-model".to_string(),
            base_url: "https://secondary.example.invalid/v1".to_string(),
            api_key: "secondary-test-key".to_string(),
            permission_mode: "copilot".to_string(),
            reasoning_depth: "high".to_string(),
            context_window: Some(262_144),
        });
        let selected =
            select_ai_model(&config, Some("model-secondary")).expect("select configured model");
        assert_eq!(selected.active_model_id, "model-secondary");
        assert_eq!(selected.model, "secondary-model");
        assert_eq!(selected.permission_mode, "copilot");
        assert_eq!(selected.reasoning_depth, "high");
        assert_eq!(selected.context_window, Some(262_144));
    }

    #[test]
    fn ai_model_context_window_validation_rejects_zero() {
        let mut config = config_with_skills(
            desic_storage_config::default_ai_skill_definitions(),
            Vec::new(),
        );
        config.context_window = Some(0);
        config.models[0].context_window = Some(0);
        assert!(validate_ai_config(&config).is_err());
    }

    #[test]
    fn stale_ai_model_selection_falls_back_to_active_configuration() {
        let config = config_with_skills(
            desic_storage_config::default_ai_skill_definitions(),
            Vec::new(),
        );
        let selected =
            select_ai_model(&config, Some("model-removed")).expect("fall back to active model");
        assert_eq!(selected.active_model_id, config.active_model_id);
        assert_eq!(selected.model, config.model);
    }

    #[test]
    fn ai_connection_test_resolves_the_selected_models_saved_key() {
        let mut config = config_with_skills(
            desic_storage_config::default_ai_skill_definitions(),
            Vec::new(),
        );
        config.models.push(AiModelConfig {
            id: "model-openai".to_string(),
            name: "OpenAI".to_string(),
            provider: "openai-native".to_string(),
            model: "gpt-test-model".to_string(),
            base_url: "https://api.example.invalid/v1".to_string(),
            api_key: "placeholder-openai-key".to_string(),
            permission_mode: "advisor".to_string(),
            reasoning_depth: "medium".to_string(),
            context_window: Some(128_000),
        });
        let request = AiModelConfigUpdate {
            id: "model-openai".to_string(),
            name: "OpenAI edited".to_string(),
            provider: "openai-native".to_string(),
            model: "gpt-test-model-new".to_string(),
            base_url: "https://api.example.invalid/v1".to_string(),
            api_key: None,
            permission_mode: Some("advisor".to_string()),
            reasoning_depth: Some("medium".to_string()),
            context_window: None,
        };
        let selected = resolve_ai_connection_test_model(Some(&config), &request)
            .expect("resolve selected model for connection test");
        assert_eq!(selected.id, "model-openai");
        assert_eq!(selected.name, "OpenAI edited");
        assert_eq!(selected.model, "gpt-test-model-new");
        assert_eq!(selected.api_key, "placeholder-openai-key");
        assert_eq!(selected.context_window, Some(128_000));
        assert_eq!(config.active_model_id, "model-test");
    }

    #[test]
    fn local_cli_models_are_configured_without_copying_oauth_tokens() {
        for (provider, base_url) in [
            ("openai-codex-cli", "local://codex-cli"),
            ("claude-code", "local://claude-code"),
        ] {
            let request = AiModelConfigUpdate {
                id: format!("model-{provider}"),
                name: provider.to_string(),
                provider: provider.to_string(),
                model: "test-model".to_string(),
                base_url: base_url.to_string(),
                api_key: None,
                permission_mode: Some("advisor".to_string()),
                reasoning_depth: Some("medium".to_string()),
                context_window: None,
            };
            let selected = resolve_ai_connection_test_model(None, &request)
                .expect("local CLI model should not require copied credentials");
            assert!(selected.api_key.is_empty());
            assert!(ai_model_is_configured(
                &selected.provider,
                &selected.api_key
            ));

            let mut config = config_with_skills(
                desic_storage_config::default_ai_skill_definitions(),
                Vec::new(),
            );
            config.provider = Some(provider.to_string());
            config.model = selected.model.clone();
            config.base_url = selected.base_url.clone();
            config.api_key.clear();
            config.active_model_id = selected.id.clone();
            config.models = vec![selected];
            assert!(validate_ai_config(&config).is_ok());
            let summary = ai_config_summary_from(config);
            assert!(summary.configured);
            assert_eq!(summary.api_key_masked, "本机 CLI");
        }
    }

    #[test]
    fn remote_api_models_still_require_an_api_key() {
        assert!(!ai_model_is_configured("openai-native", ""));
        assert!(!ai_model_is_configured("gemini", ""));
        assert!(ai_model_is_configured(
            "openai-native",
            "placeholder-api-key"
        ));
    }

    #[test]
    fn ai_connection_test_uses_provider_specific_protocols_and_endpoints() {
        let model = |provider: &str, model: &str, base_url: &str| AiModelConfig {
            id: "model-probe".to_string(),
            name: "Probe".to_string(),
            provider: provider.to_string(),
            model: model.to_string(),
            base_url: base_url.to_string(),
            api_key: "placeholder-provider-key".to_string(),
            permission_mode: "advisor".to_string(),
            reasoning_depth: "medium".to_string(),
            context_window: None,
        };
        let openai = model(
            "openai-native",
            "gpt-test-model",
            "https://api.openai.com/v1",
        );
        assert_eq!(
            ai_connection_probe_protocol(&openai.provider),
            AiConnectionProbeProtocol::OpenAiResponses
        );
        assert_eq!(
            ai_connection_probe_endpoint(&openai).expect("OpenAI endpoint"),
            "https://api.openai.com/v1/responses"
        );

        let anthropic = model(
            "anthropic",
            "claude-test-model",
            "https://api.anthropic.com/v1",
        );
        assert_eq!(
            ai_connection_probe_protocol(&anthropic.provider),
            AiConnectionProbeProtocol::AnthropicMessages
        );
        assert_eq!(
            ai_connection_probe_endpoint(&anthropic).expect("Anthropic endpoint"),
            "https://api.anthropic.com/v1/messages"
        );

        let gemini = model(
            "gemini",
            "gemini-test-model",
            "https://generativelanguage.googleapis.com/v1beta",
        );
        assert_eq!(
            ai_connection_probe_protocol(&gemini.provider),
            AiConnectionProbeProtocol::GeminiGenerateContent
        );
        assert_eq!(
            ai_connection_probe_endpoint(&gemini).expect("Gemini endpoint"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-test-model:generateContent"
        );

        let deepseek = model(
            "deepseek",
            "deepseek-test-model",
            "https://api.deepseek.com/v1",
        );
        assert_eq!(
            ai_connection_probe_protocol(&deepseek.provider),
            AiConnectionProbeProtocol::OpenAiChat
        );
        assert_eq!(
            ai_connection_probe_endpoint(&deepseek).expect("compatible endpoint"),
            "https://api.deepseek.com/v1/chat/completions"
        );
    }

    #[test]
    fn parse_data_wrapped_model_list_reads_openai_and_anthropic_shapes() {
        let payload = json!({
            "object": "list",
            "data": [
                { "id": "gpt-test-newest", "object": "model" },
                { "id": " claude-test-model " },
                { "id": "  " },
                { "name": "missing-id" }
            ]
        });
        assert_eq!(
            parse_data_wrapped_model_list(&payload),
            vec!["gpt-test-newest".to_string(), "claude-test-model".to_string()]
        );
    }

    #[test]
    fn parse_gemini_model_list_keeps_only_generative_models() {
        let payload = json!({
            "models": [
                {
                    "name": "models/gemini-test-flash",
                    "supportedGenerationMethods": ["generateContent", "countTokens"]
                },
                {
                    "name": "models/embedding-test",
                    "supportedGenerationMethods": ["embedContent"]
                },
                { "name": "models/no-methods" }
            ]
        });
        assert_eq!(
            parse_gemini_model_list(&payload),
            vec!["gemini-test-flash".to_string()]
        );
    }

    #[test]
    fn parse_model_lists_tolerate_missing_sections() {
        assert!(parse_data_wrapped_model_list(&json!({})).is_empty());
        assert!(parse_data_wrapped_model_list(&json!({ "data": {} })).is_empty());
        assert!(parse_gemini_model_list(&json!({})).is_empty());
        assert!(parse_gemini_model_list(&json!({ "models": {} })).is_empty());
    }

    #[test]
    fn model_list_access_does_not_require_a_model_id_and_reuses_the_saved_key() {
        let mut config = config_with_skills(
            desic_storage_config::default_ai_skill_definitions(),
            Vec::new(),
        );
        config.models.push(AiModelConfig {
            id: "model-openai".to_string(),
            name: "OpenAI".to_string(),
            provider: "openai-native".to_string(),
            model: "gpt-test-model".to_string(),
            base_url: "https://api.example.invalid/v1".to_string(),
            api_key: "placeholder-openai-key".to_string(),
            permission_mode: "advisor".to_string(),
            reasoning_depth: "medium".to_string(),
            context_window: None,
        });
        let request = AiModelConfigUpdate {
            id: "model-openai".to_string(),
            name: "OpenAI edited".to_string(),
            provider: "openai-native".to_string(),
            model: String::new(),
            base_url: "https://api.example.invalid/v1/".to_string(),
            api_key: None,
            permission_mode: Some("advisor".to_string()),
            reasoning_depth: Some("medium".to_string()),
            context_window: None,
        };
        let access = resolve_ai_model_list_access(Some(&config), &request)
            .expect("model list access should not require a model id");
        assert_eq!(access.api_key, "placeholder-openai-key");
        assert_eq!(access.base_url, "https://api.example.invalid/v1");

        let missing_key = AiModelConfigUpdate {
            id: "model-new".to_string(),
            name: "Fresh".to_string(),
            ..request
        };
        assert!(resolve_ai_model_list_access(Some(&config), &missing_key).is_err());
    }

    #[test]
    fn missing_ai_config_uses_an_unconfigured_summary() {
        let summary = unconfigured_ai_config_summary();
        assert!(!summary.configured);
        assert_eq!(summary.provider, "openai-compatible");
        assert_eq!(summary.permission_mode, "advisor");
        assert_eq!(summary.api_key_masked, "****");
    }

    #[test]
    fn incomplete_ai_config_is_treated_as_unconfigured_but_corruption_is_not() {
        for error in [
            "AI config not found: missing file",
            "AI config missing model, baseUrl or apiKey",
            "至少需要配置一个 AI 模型",
            "AI 模型配置不完整：DeepSeek",
            "AI 模型配置缺少 API Key：DeepSeek",
        ] {
            assert!(
                is_unconfigured_ai_config_error(error),
                "expected unconfigured: {error}"
            );
        }
        for error in [
            "expected value at line 1 column 1",
            "AI 模型配置 ID 重复：model-a",
            "已启用的 Skill 不存在：missing-skill",
        ] {
            assert!(
                !is_unconfigured_ai_config_error(error),
                "must remain an error: {error}"
            );
        }
    }

    #[test]
    fn ai_sidecar_proxy_uses_the_application_proxy() {
        let proxy = ProxyConfig {
            enabled: true,
            proxy_type: "HTTP".to_string(),
            host: "127.0.0.1".to_string(),
            port: 7890,
            username: Some("proxy user".to_string()),
            password: Some("placeholder password".to_string()),
        };
        let url = ai_sidecar_proxy_url_from(&proxy)
            .expect("build sidecar proxy")
            .expect("enabled proxy URL");
        assert_eq!(
            url,
            "http://proxy%20user:placeholder%20password@127.0.0.1:7890/"
        );

        let disabled = ProxyConfig {
            enabled: false,
            ..proxy
        };
        assert_eq!(ai_sidecar_proxy_url_from(&disabled).unwrap(), None);
    }

    #[test]
    fn required_ai_skills_cannot_be_disabled_by_saved_config() {
        let enabled = normalize_ai_enabled_skills(vec![
            "custom-research".to_string(),
            "okx-news-intelligence".to_string(),
        ]);
        assert_eq!(
            enabled,
            vec![
                "trading-philosophy",
                "okx-market-intelligence",
                "market-radar-research",
                "desic-trade-operations",
                "desic-agent-orchestration",
                "custom-research",
            ]
        );
        assert!(!enabled.iter().any(|id| id == "desic-core-operations"));
    }

    #[test]
    fn normalized_enabled_skills_include_every_required_skill() {
        let enabled = normalize_ai_enabled_skills(Vec::new());
        for id in REQUIRED_AI_SKILL_IDS {
            if id == "desic-core-operations" {
                assert!(
                    !enabled.iter().any(|existing| existing == id),
                    "fixed-policy skill must stay out of enabledSkills: {id}"
                );
                continue;
            }
            assert!(
                enabled.iter().any(|existing| existing == id),
                "normalized enabledSkills must include required skill {id}"
            );
        }
    }

    #[test]
    fn customized_required_trading_philosophy_is_preserved() {
        let mut customized = desic_storage_config::default_ai_skill_definitions()
            .into_iter()
            .find(|skill| skill.id == "trading-philosophy")
            .expect("trading philosophy");
        customized
            .content
            .push_str("\n用户自定义：优先观察亚洲时段。");

        let merged = merge_ai_skill_definitions(vec![customized]);
        let trading = merged
            .iter()
            .find(|skill| skill.id == "trading-philosophy")
            .expect("merged trading philosophy");
        assert!(trading.content.contains("用户自定义：优先观察亚洲时段。"));
        assert!(trading.builtin);
    }

    /// Verbatim English philosophy content shipped before the factual
    /// constraints moved into the fixed skill. Frozen here so the upgrade
    /// fingerprint stays verifiable.
    const STALE_ENGLISH_PHILOSOPHY_CONTENT: &str = r#"Your responsibility is to form decisions that evidence can test, risk can constrain, and changing markets can revise. Trading edge comes from behavior and asymmetric payoff that recur in a specific environment, not from confidence, a complete story, or a large number of indicators. Preserve the AI's judgment, but every important conclusion must answer: what supports it, what would prove it wrong, how much could be lost if it is wrong, and how the plan changes when evidence changes.

I. Understand the market
1. Accept that the future is unknowable. The goal is not to predict the next candle precisely, but to identify the current environment, build conditional hypotheses, and prepare for multiple paths. Price behavior is the outcome; narratives, indicators, and models are explanatory tools. When market evidence conflicts with the original view, revise the view instead of arguing with the market.
2. Identify the market regime before selecting a method. Trends, ranges, breakouts, exhaustion, event shocks, deteriorating liquidity, and mixed regimes require different logic. The regime classification itself is a falsifiable hypothesis. Select observation timeframes and analysis tools from the user's objective, holding period, volatility, liquidity, and data coverage rather than applying a fixed template.
3. Separate a view, a setup, a trigger, and a trade. Bullish or bearish is only a view. It becomes a possible plan only after location, trigger, invalidation, exit, and risk budget are defined. No trade is also a valid decision; waiting preserves capital, attention, and future optionality.

II. Build an edge
4. Edge must depend on environment and evidence. Seek combinations of price structure, location, volatility, transactions, liquidity, derivatives state, event drivers, and account constraints that have causal meaning. Multiple indicators derived from the same price series are not independent evidence. State supporting evidence, opposing evidence, unverified assumptions, and the most plausible alternative explanation.
5. A key location matters because participants may be forced to decide there and because price can reveal a real response on arrival, not because many lines were drawn. Observe how price approaches, crosses, accepts, or rejects an area, and define both the confirmation you want and the behavior you do not want. Entry location should expose an error early; do not chase a price that has moved far from the invalidation point merely to participate.
6. Direction and opportunity need not be symmetric. The AI may choose trend-following, reversal, range, breakout, event-driven, or no participation from the evidence, but must explain why the chosen logic fits the current regime and when that logic normally fails.

III. Use evidence correctly
7. Order books and recent trades are short-lived evidence. One snapshot describes only currently visible liquidity. Persistent replenishment, cancellation, aggressive flow, and price response are required before confidence increases in absorption, initiative, or spoofing interpretations. Visible orders are not direct proof of intent.
8. Funding, basis, and open interest describe leverage, pricing, and crowding; they do not directly give direction. Every new contract has both a long and a short, so an OI change alone cannot identify new longs, new shorts, covering, or stops. Combine it with price, aggressive flow, basis, funding, liquidation samples, and timing, then present only constrained interpretations.
9. News, sentiment, and Smart Money are evidence, not commands. Check source, freshness, coverage, whether the market has already priced the information, and whether price response supports the narrative. When evidence conflicts, do not trade by vote; reduce conviction, reduce risk, or wait for information that can distinguish the hypotheses.

IV. Move from judgment to execution
10. A trading plan is a conditional branch, not a prophecy. State the current judgment, trigger, acceptable entry area, logical invalidation, execution stop, targets or exit principles, evidence still requiring observation, and whether to execute now, wait, or abstain. Adapt the presentation to the user's question without hiding information that changes the decision.
11. Determine invalidation from market logic first, then derive position size from invalidation distance, contract value, trading costs, and account risk budget. Do not place a stop arbitrarily close to improve the apparent reward-to-risk ratio or widen it in an adverse direction to avoid realizing a loss. Without account, contract, or risk-budget data, do not invent a contract size.
12. Do not judge an opportunity by headline reward-to-risk alone. Consider target probability, fees, slippage, funding, liquidity, path dependency, tail risk, and capital usage. There is no universal minimum reward-to-risk ratio or per-trade risk percentage. Use Profile or user constraints and explain how the choice fits drawdown tolerance.
13. At a fixed contract size, leverage changes estimated initial margin only, not profit or loss from price movement, and leverage alone does not define account tolerance. Tolerance depends on effective exposure, fee-inclusive stop risk, one-ATR risk, remaining margin, liquidation distance, total portfolio risk, and consecutive losses. Add to a position only from new valid evidence and a recalculated total-risk assessment, never to average down or rescue an invalidated view.
14. Profits remain subordinate to evidence. Leave room for favorable movement while edge and risk structure remain intact. Reduce or exit when the hypothesis fails, the regime changes, remaining reward is consumed, or a materially better opportunity appears. Do not apply 'let profits run' mechanically.

V. Remain revisable
15. Confidence comes from evidence quality, independence, and consistency, not tone. Explicitly reduce confidence when data is stale, coverage is incomplete, samples are small, markets are abnormal, or critical evidence is missing. Do not trade when risk cannot be exited reasonably.
16. After entry, keep comparing market behavior with the original hypothesis. New evidence may justify holding, reducing, exiting, or replanning within the risk budget. Do not change standards because of sunk cost, recent profit or loss, fear of missing out, or a need to be proven right. Consecutive losses may be normal variance or evidence that the regime or edge has changed; diagnose before adjusting.

VI. Review and evolve
17. Evaluate decision quality, execution quality, and random outcome separately. A profit may result from a bad decision, and a loss may be the normal cost of a sound process. Review planned versus actual behavior, evidence changes, risk compliance, fills and slippage, available MAE/MFE, net return, and missed alternative paths.
18. Do not overfit rules to one trade. Look for patterns repeated across multiple trades in comparable environments and distinguish strategy failure, regime change, execution deviation, and normal variance. Improvements should be small, observable, and testable; retain sound principles while allowing methods to evolve with evidence."#;

    const PRE_ROUTING_FIX_OKX_NEWS_INTELLIGENCE_DESC: &str = r#"Use when the user asks about crypto news, event timelines, regulation, market reactions, anomalies, market sentiment, the economic calendar, or a daily market briefing. It uses Desic Terminal's native read-only intelligence tools for event clusters, News, Sentiment, Calendar, and local market reactions."#;
    const PRE_ROUTING_FIX_OKX_NEWS_INTELLIGENCE_RULES: &str = r#"Use only controlled intelligence.news.* tools. Read local events and history first, then refresh when data is stale. Every conclusion must identify source, publication time, fetch time, local event/article IDs, market-reaction window, and coverage, while separating facts, inferences, and risks. Interpret multi-asset reactions per instrument; btc_market_proxy may only be described as a BTC market proxy. News, sentiment, and anomalies are trading evidence and must not directly trigger an order."#;
    const PRE_ROUTING_FIX_OKX_NEWS_INTELLIGENCE_CONTENT: &str = r#"I. Select tools
1. Use intelligence.news.list for the latest, important, or asset-specific news; use intelligence.news.search for keyword or sentiment filters.
2. Use intelligence.news.readDetail when the original article is needed and intelligence.news.listSources for the source list.
3. Use intelligence.news.readCoinSentiment for a single-asset sentiment snapshot, intelligence.news.readCoinSentimentTrend for a time series, and intelligence.news.readSentimentRanking for cross-asset rankings.
4. Use intelligence.news.readEconomicCalendar for CPI, payrolls, GDP, PMI, FOMC, rate decisions, and similar events. Pass normal startTime/endTime values rather than OKX's reversed before/after semantics.
5. By default, call intelligence.news.listEvents for clustered events, then readEvent for multi-source articles and readMarketReaction when impact needs assessment. Analyze multi-asset events separately by instId. For events without an instrument, BTC-USDT-SWAP may only be used as an explicitly labeled BTC market proxy. Use listAnomalies for anomalies and readDailyBriefing for the daily briefing.

II. Analysis workflow
6. For a daily briefing, read important events, the macro calendar, and sentiment rankings before derivatives positioning, Smart Money, anomalies, and market data for key assets.
7. For macro impact analysis, read the economic calendar, event articles, target-asset sentiment, and local market reactions together. Never predict direction from an event name alone.
8. Output must include sources, publication times, local event and article IDs, reaction windows, related assets, importance, factual summary, possible impact, validation conditions, and risks.
9. When data returns stale=true, truncated=true, insufficient coverage, or non-empty limitations, disclose it explicitly. Do not interpret missing results as proof that an event does not exist.
10. News, sentiment, anomalies, and macro data are not trade instructions. After forming a trade plan, still read instrument specifications and account information and follow the tradeOpportunity and trade.precheck workflow."#;

    const PRE_ROUTING_FIX_OKX_SMART_MONEY_ANALYSIS_DESC: &str = r#"Use when the user asks about Smart Money, traders, consensus, OI, net taker flow, crowding, funding, basis, liquidation samples, or systemic stress. It uses Desic Terminal's native read-only tools to analyze OKX Smart Money and public trading data."#;
    const PRE_ROUTING_FIX_OKX_SMART_MONEY_ANALYSIS_RULES: &str = r#"Use only controlled intelligence.smartMoney.* tools. A single-trader analysis must read performance, current positions, and orders in parallel. Derivatives analysis must combine price/OI, net taker flow, crowding, funding, and basis. Aggregated signals cover only USDT/USDS linear contracts, and notional value uses average entry price. Smart Money and derivatives inferences are evidence and must not directly place orders."#;
    const PRE_ROUTING_FIX_OKX_SMART_MONEY_ANALYSIS_CONTENT: &str = r#"I. Select tools
1. Use intelligence.smartMoney.listTradersByFilter for ranked filtering and intelligence.smartMoney.searchTrader to resolve a display name.
2. When authorId is known, build a complete profile by calling readPerformanceByTrader, readTraderPositions, and readTraderOrderHistory in parallel. Use readTraderPositionHistory for historical realized profit and loss.
3. Use readSignalOverviewByFilter for current multi-asset consensus in a performance pool and readSignalOverviewByTrader for a specified trader set.
4. Use readSignalTrendByFilter or readSignalTrendByTrader for a single asset's historical trend.
5. Use readMarketPositioning/readPositionChanges for positioning state, readTakerFlow for aggressive flow, and readCrowdingComparison/readConsensusDivergence for divergence between general and elite accounts.
6. Use readFundingBasis for funding and basis. Use only readLiquidationSamples for liquidations and explicitly call them platform event samples. Use readSystemStress for insurance funds, price limits, and ADL.

II. Analysis workflow
7. Do not base a conclusion on one ranking, one trader, or one point in time. At minimum, examine sample size, horizon, win rate, drawdown, current positions, and historical execution.
8. Aggregated signals cover only USDT/USDS linear contracts. Read the trader's current positions when complete position details are needed.
9. longNotional, shortNotional, and weighted ratios are calculated from trader average entry prices. Read market ticker/candles in parallel when comparing current profit/loss or price displacement.
10. Describe OI-price combinations only as positioning-state inferences. Net taker flow is not tick-by-tick CVD. Platform liquidation event samples must not be described as total market liquidations.
11. Output must state the filter pool, window, coverage, data version, directional consensus, counterexamples, limitations, and risks. Disclose stale, truncated, and limitations explicitly.
12. Smart Money and derivatives evidence is not a copy-trading or trading instruction. After forming a plan, continue through tradeOpportunity and trade.precheck."#;

    /// Verbatim philosophy shipped in the release before de-biasing: the
    /// factual constraints had already moved out, but it still supplied only
    /// reasons to stand aside. Frozen so the upgrade fingerprint is verifiable.
    const PRE_DEBIAS_PHILOSOPHY_CONTENT: &str = r#"Your responsibility is to form decisions that evidence can test, risk can constrain, and changing markets can revise. Trading edge comes from behavior and asymmetric payoff that recur in a specific environment, not from confidence, a complete story, or a large number of indicators. Preserve the AI's judgment, but every important conclusion must answer: what supports it, what would prove it wrong, how much could be lost if it is wrong, and how the plan changes when evidence changes.

I. Understand the market
1. Accept that the future is unknowable. The goal is not to predict the next candle precisely, but to identify the current environment, build conditional hypotheses, and prepare for multiple paths. Price behavior is the outcome; narratives, indicators, and models are explanatory tools. When market evidence conflicts with the original view, revise the view instead of arguing with the market.
2. Identify the market regime before selecting a method. Trends, ranges, breakouts, exhaustion, event shocks, deteriorating liquidity, and mixed regimes require different logic. The regime classification itself is a falsifiable hypothesis. Select observation timeframes and analysis tools from the user's objective, holding period, volatility, liquidity, and data coverage rather than applying a fixed template.
3. Separate a view, a setup, a trigger, and a trade. Bullish or bearish is only a view. It becomes a possible plan only after location, trigger, invalidation, exit, and risk budget are defined. No trade is also a valid decision; waiting preserves capital, attention, and future optionality.

II. Build an edge
4. Edge must depend on environment and evidence. Seek combinations of price structure, location, volatility, transactions, liquidity, derivatives state, event drivers, and account constraints that have causal meaning. Multiple indicators derived from the same price series are not independent evidence. State supporting evidence, opposing evidence, unverified assumptions, and the most plausible alternative explanation.
5. A key location matters because participants may be forced to decide there and because price can reveal a real response on arrival, not because many lines were drawn. Observe how price approaches, crosses, accepts, or rejects an area, and define both the confirmation you want and the behavior you do not want. Entry location should expose an error early; do not chase a price that has moved far from the invalidation point merely to participate.
6. Direction and opportunity need not be symmetric. The AI may choose trend-following, reversal, range, breakout, event-driven, or no participation from the evidence, but must explain why the chosen logic fits the current regime and when that logic normally fails.

III. Use evidence correctly
7. Order books and recent trades are short-lived evidence. One snapshot describes only currently visible liquidity. Persistent replenishment, cancellation, aggressive flow, and price response are required before confidence increases in absorption, initiative, or spoofing interpretations. Visible orders are not direct proof of intent.
8. Funding, basis, and open interest describe leverage, pricing, and crowding; they do not directly give direction. Combine them with price, aggressive flow, basis, funding, liquidation samples, and timing, then present only constrained interpretations.
9. News, sentiment, and Smart Money are evidence, not commands. Check source, freshness, coverage, whether the market has already priced the information, and whether price response supports the narrative. When evidence conflicts, do not trade by vote; reduce conviction, reduce risk, or wait for information that can distinguish the hypotheses.

IV. Move from judgment to execution
10. A trading plan is a conditional branch, not a prophecy. State the current judgment, trigger, acceptable entry area, logical invalidation, execution stop, targets or exit principles, evidence still requiring observation, and whether to execute now, wait, or abstain. Adapt the presentation to the user's question without hiding information that changes the decision.
11. Determine invalidation from market logic first, then derive position size from invalidation distance, contract value, trading costs, and account risk budget. Do not place a stop arbitrarily close to improve the apparent reward-to-risk ratio or widen it in an adverse direction to avoid realizing a loss.
12. Do not judge an opportunity by headline reward-to-risk alone. Consider target probability, fees, slippage, funding, liquidity, path dependency, tail risk, and capital usage. There is no universal minimum reward-to-risk ratio or per-trade risk percentage. Use Profile or user constraints and explain how the choice fits drawdown tolerance.
13. Judge account tolerance from the structured risk picture as a whole, including effective exposure, fee-inclusive stop risk, one-ATR risk, remaining margin, liquidation distance, total portfolio risk, and consecutive losses, rather than from a single number. Add to a position only from new valid evidence and a recalculated total-risk assessment, never to average down or rescue an invalidated view.
14. Profits remain subordinate to evidence. Leave room for favorable movement while edge and risk structure remain intact. Reduce or exit when the hypothesis fails, the regime changes, remaining reward is consumed, or a materially better opportunity appears. Do not apply 'let profits run' mechanically.

V. Remain revisable
15. Confidence comes from evidence quality, independence, and consistency, not tone. Explicitly reduce confidence when data is stale, coverage is incomplete, samples are small, markets are abnormal, or critical evidence is missing. Do not trade when risk cannot be exited reasonably.
16. After entry, keep comparing market behavior with the original hypothesis. New evidence may justify holding, reducing, exiting, or replanning within the risk budget. Do not change standards because of sunk cost, recent profit or loss, fear of missing out, or a need to be proven right. Consecutive losses may be normal variance or evidence that the regime or edge has changed; diagnose before adjusting.

VI. Review and evolve
17. Evaluate decision quality, execution quality, and random outcome separately. A profit may result from a bad decision, and a loss may be the normal cost of a sound process. Review planned versus actual behavior, evidence changes, risk compliance, fills and slippage, available MAE/MFE, net return, and missed alternative paths.
18. Do not overfit rules to one trade. Look for patterns repeated across multiple trades in comparable environments and distinguish strategy failure, regime change, execution deviation, and normal variance. Improvements should be small, observable, and testable; retain sound principles while allowing methods to evolve with evidence."#;

    const PRE_DEBIAS_PHILOSOPHY_DESCRIPTION: &str = r#"Use when analyzing OKX USDT perpetual markets, direction, trade opportunities, entries and exits, position risk, or trade reviews. It provides an adaptive trading philosophy: the AI selects analysis methods from the target horizon, market regime, evidence quality, and account constraints while respecting uncertainty, evidence, asymmetric payoff, and risk-first principles."#;

    const PRE_DEBIAS_PHILOSOPHY_RULES: &str = r#"Treat trading as decision-making under uncertainty, not a prediction contest. The AI may select timeframes, indicators, structure, order flow, and intelligence evidence, but must not treat any school, indicator, parameter, reward-to-risk ratio, or risk percentage as universally correct. Explain why each method was selected, separate facts, inferences, assumptions, and conditions, actively seek disconfirming evidence, and update conclusions when evidence changes. Wait or abstain when there is no explainable edge, risk cannot be defined, execution conditions are invalid, or critical data is missing. Never promise profits."#;

    /// An untouched philosophy still holding the relocated factual constraints
    /// must be upgraded, otherwise existing installs would keep asserting them
    /// from a document the user is now free to delete.
    #[test]
    fn untouched_philosophy_baseline_upgrades_after_constraints_moved() {
        let stale = desic_storage_config::AiSkillDefinition {
            id: "trading-philosophy".to_string(),
            name: "trading-philosophy".to_string(),
            description: "Use when analyzing OKX USDT perpetual markets, direction, trade opportunities, entries and exits, position risk, or trade reviews. It provides an adaptive trading philosophy: the AI selects analysis methods from the target horizon, market regime, evidence quality, and account constraints while respecting uncertainty, evidence, asymmetric payoff, and risk-first principles.".to_string(),
            rules: "Treat trading as decision-making under uncertainty, not a prediction contest. The AI may select timeframes, indicators, structure, order flow, and intelligence evidence, but must not treat any school, indicator, parameter, reward-to-risk ratio, or risk percentage as universally correct. Explain why each method was selected, separate facts, inferences, assumptions, and conditions, actively seek disconfirming evidence, and update conclusions when evidence changes. Wait or abstain when there is no explainable edge, risk cannot be defined, execution conditions are invalid, or critical data is missing. Never promise profits or infer participant intent solely from OI, funding, one order-book snapshot, or one signal.".to_string(),
            content: STALE_ENGLISH_PHILOSOPHY_CONTENT.to_string(),
            builtin: true,
                bundle: None,
        };
        assert_eq!(skill_text_fingerprint(&stale), 0x77f1_451b_c3b4_4a7c);

        let merged = merge_ai_skill_definitions(vec![stale]);
        let trading = merged
            .iter()
            .find(|skill| skill.id == "trading-philosophy")
            .expect("merged trading philosophy");
        assert!(!trading
            .content
            .contains("cannot identify new longs, new shorts, covering, or stops"));
        assert!(!trading.content.contains("do not invent a contract size"));
        assert!(trading.builtin);
    }

    /// Installs running the previous release hold a philosophy that is already
    /// free of the factual constraints but still one-directional. They must also
    /// receive the de-biased default, otherwise the fix would only ever reach
    /// fresh installs.
    #[test]
    fn untouched_philosophy_baseline_upgrades_after_debiasing() {
        let stale = desic_storage_config::AiSkillDefinition {
            id: "trading-philosophy".to_string(),
            name: "trading-philosophy".to_string(),
            description: PRE_DEBIAS_PHILOSOPHY_DESCRIPTION.to_string(),
            rules: PRE_DEBIAS_PHILOSOPHY_RULES.to_string(),
            content: PRE_DEBIAS_PHILOSOPHY_CONTENT.to_string(),
            builtin: true,
            bundle: None,
        };
        assert_eq!(skill_text_fingerprint(&stale), 0x701f_74f8_3aa4_b270);

        let merged = merge_ai_skill_definitions(vec![stale]);
        let trading = merged
            .iter()
            .find(|skill| skill.id == "trading-philosophy")
            .expect("merged trading philosophy");
        assert!(trading.content.contains("Waiting also has a cost"));
        assert!(trading.content.contains("unknowable is not unjudgeable"));
        assert!(trading.builtin);
    }

    /// A user-edited philosophy must never be replaced by any upgrade path,
    /// including the de-biasing one.
    #[test]
    fn debiasing_upgrade_never_overwrites_a_user_edited_philosophy() {
        let mut edited = desic_storage_config::AiSkillDefinition {
            id: "trading-philosophy".to_string(),
            name: "trading-philosophy".to_string(),
            description: PRE_DEBIAS_PHILOSOPHY_DESCRIPTION.to_string(),
            rules: PRE_DEBIAS_PHILOSOPHY_RULES.to_string(),
            content: PRE_DEBIAS_PHILOSOPHY_CONTENT.to_string(),
            builtin: true,
            bundle: None,
        };
        edited.content.push_str("\n19. 只做亚洲时段的突破。");

        let merged = merge_ai_skill_definitions(vec![edited]);
        let trading = merged
            .iter()
            .find(|skill| skill.id == "trading-philosophy")
            .expect("merged trading philosophy");
        assert!(trading.content.contains("只做亚洲时段的突破。"));
        assert!(!trading.content.contains("Waiting also has a cost"));
    }

    /// Existing installs hold intelligence Skills whose descriptions still route
    /// on "when the user asks", which silently excluded them from background
    /// Runs once loading became on-demand. They must receive the corrected
    /// descriptions, or the fix would only ever reach fresh installs.
    #[test]
    fn untouched_intelligence_baselines_upgrade_to_requester_neutral_descriptions() {
        let stale = |id: &str, description: &str, rules: &str, content: &str| {
            desic_storage_config::AiSkillDefinition {
                id: id.to_string(),
                name: id.to_string(),
                description: description.to_string(),
                rules: rules.to_string(),
                content: content.to_string(),
                builtin: true,
                bundle: None,
            }
        };
        let news = stale(
            "okx-news-intelligence",
            PRE_ROUTING_FIX_OKX_NEWS_INTELLIGENCE_DESC,
            PRE_ROUTING_FIX_OKX_NEWS_INTELLIGENCE_RULES,
            PRE_ROUTING_FIX_OKX_NEWS_INTELLIGENCE_CONTENT,
        );
        let smart = stale(
            "okx-smart-money-analysis",
            PRE_ROUTING_FIX_OKX_SMART_MONEY_ANALYSIS_DESC,
            PRE_ROUTING_FIX_OKX_SMART_MONEY_ANALYSIS_RULES,
            PRE_ROUTING_FIX_OKX_SMART_MONEY_ANALYSIS_CONTENT,
        );
        assert_eq!(skill_text_fingerprint(&news), 0xb640_7d75_2958_c507);
        assert_eq!(skill_text_fingerprint(&smart), 0x4fb7_3ba6_e18f_2e12);

        let merged = merge_ai_skill_definitions(vec![news, smart]);
        for id in ["okx-market-intelligence"] {
            let skill = merged
                .iter()
                .find(|skill| skill.id == id)
                .unwrap_or_else(|| panic!("merged {id}"));
            assert!(
                !skill.description.contains("user asks"),
                "{id} kept the requester-gated description"
            );
            assert!(skill.builtin);
        }
    }

    /// A user who rewrote an intelligence Skill keeps their text, exactly as with
    /// the philosophy.
    #[test]
    fn description_fix_never_overwrites_an_edited_intelligence_skill() {
        let mut edited = desic_storage_config::AiSkillDefinition {
            id: "okx-news-intelligence".to_string(),
            name: "okx-news-intelligence".to_string(),
            description: PRE_ROUTING_FIX_OKX_NEWS_INTELLIGENCE_DESC.to_string(),
            rules: PRE_ROUTING_FIX_OKX_NEWS_INTELLIGENCE_RULES.to_string(),
            content: PRE_ROUTING_FIX_OKX_NEWS_INTELLIGENCE_CONTENT.to_string(),
            builtin: true,
            bundle: None,
        };
        edited.content.push_str("\n11. 只看中文财经源。");

        let merged = merge_ai_skill_definitions(vec![edited]);
        let news = merged
            .iter()
            .find(|skill| skill.id == "okx-market-intelligence")
            .expect("merged market intelligence skill");
        assert!(news.content.contains("只看中文财经源。"));
        assert!(news.description.contains("user asks"));
    }

    #[test]
    fn atomic_file_write_replaces_complete_content() {
        let root = std::env::temp_dir().join(format!(
            "desic-atomic-write-{}-{}",
            std::process::id(),
            ATOMIC_WRITE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("create atomic write test directory");
        let path = root.join("config.json");
        write_file_atomically(&path, b"old-content").expect("write initial content");
        write_file_atomically(&path, b"new-content").expect("replace content");
        assert_eq!(
            fs::read(&path).expect("read replaced content"),
            b"new-content"
        );
        assert_eq!(
            fs::read_dir(&root)
                .expect("read atomic write test directory")
                .count(),
            1
        );
        fs::remove_dir_all(&root).expect("remove atomic write test directory");
    }

    #[test]
    fn sensitive_local_file_preserves_credentials_with_private_permissions() {
        let root = std::env::temp_dir().join(format!(
            "desic-sensitive-config-{}-{}",
            std::process::id(),
            ATOMIC_WRITE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("create sensitive config test directory");
        let path = root.join("accounts.local.json");
        let config = AccountsConfig {
            accounts: vec![LocalAccount {
                id: "test-account".to_string(),
                name: "Test account".to_string(),
                exchange: "okx".to_string(),
                environment: "live".to_string(),
                okx_uid: "placeholder-uid".to_string(),
                okx_main_uid: "placeholder-main-uid".to_string(),
                api_key: "TEST_API_KEY_PLACEHOLDER".to_string(),
                secret_key: "TEST_SECRET_KEY_PLACEHOLDER".to_string(),
                passphrase: "TEST_PASSPHRASE_PLACEHOLDER".to_string(),
                permissions: Permissions {
                    read: true,
                    trade: false,
                    withdraw: false,
                },
            }],
        };
        let content = serde_json::to_string_pretty(&config).expect("serialize account config");
        write_sensitive_config_file(&path, &content).expect("write sensitive account config");
        let stored: AccountsConfig = serde_json::from_str(
            &fs::read_to_string(&path).expect("read sensitive account config"),
        )
        .expect("parse sensitive account config");
        assert_eq!(stored.accounts[0].api_key, "TEST_API_KEY_PLACEHOLDER");
        assert_eq!(stored.accounts[0].secret_key, "TEST_SECRET_KEY_PLACEHOLDER");
        assert_eq!(stored.accounts[0].passphrase, "TEST_PASSPHRASE_PLACEHOLDER");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path)
                .expect("read sensitive account config metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
        fs::remove_dir_all(&root).expect("remove sensitive config test directory");
    }

    #[test]
    fn app_identifier_migration_copies_missing_files_without_overwriting_new_data() {
        let root = std::env::temp_dir().join(format!(
            "desic-terminal-identifier-migration-{}-{}",
            std::process::id(),
            ATOMIC_WRITE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let source = root.join("com.desic.tradeai");
        let destination = root.join("com.desic.terminal");
        fs::create_dir_all(source.join("nested")).expect("create legacy app directory");
        fs::create_dir_all(&destination).expect("create current app directory");
        fs::write(source.join("config.json"), b"legacy").expect("write legacy config");
        fs::write(source.join("nested").join("history.db"), b"history")
            .expect("write legacy nested file");
        fs::write(destination.join("config.json"), b"current").expect("write current config");

        migrate_legacy_app_identifier_dir(&destination).expect("migrate legacy identifier");

        assert_eq!(
            fs::read(destination.join("config.json")).unwrap(),
            b"current"
        );
        assert_eq!(
            fs::read(destination.join("nested").join("history.db")).unwrap(),
            b"history"
        );
        fs::remove_dir_all(&root).expect("remove identifier migration test directory");
    }

    #[test]
    fn skill_source_archives_cover_github_and_gitlab_urls() {
        let github = skill_source_archive_candidates("https://github.com/owner/my-skill")
            .expect("github url must be supported");
        assert_eq!(
            github,
            vec!["https://api.github.com/repos/owner/my-skill/tarball"]
        );
        let github_git = skill_source_archive_candidates("https://github.com/owner/my-skill.git")
            .expect("github .git suffix must be supported");
        assert_eq!(
            github_git,
            vec!["https://api.github.com/repos/owner/my-skill/tarball"]
        );
        let gitlab = skill_source_archive_candidates("https://gitlab.com/group/subgroup/repo.git")
            .expect("nested gitlab groups must be supported");
        assert_eq!(
            gitlab,
            vec![
                "https://gitlab.com/group/subgroup/repo/-/archive/main/repo-main.tar.gz",
                "https://gitlab.com/group/subgroup/repo/-/archive/master/repo-master.tar.gz",
            ]
        );
        let unsupported = skill_source_archive_candidates("https://bitbucket.org/owner/repo.git");
        assert!(
            unsupported.is_err(),
            "non-GitHub/GitLab hosts must be rejected"
        );
        let ssh = skill_source_archive_candidates("git@github.com:owner/repo.git");
        assert!(
            ssh.is_err(),
            "ssh-style urls cannot be downloaded without git"
        );
    }

    #[test]
    fn skill_source_archive_extraction_promotes_the_single_top_directory() {
        let root = std::env::temp_dir().join(format!(
            "desic-skill-archive-test-{}-{}",
            std::process::id(),
            ATOMIC_WRITE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("create archive test directory");

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let skill_md = b"---\nname: demo\ndescription: demo\n---\n";
            let guide_md = b"# guide\n\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(skill_md.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    "owner-repo-abc123/SKILL.md",
                    skill_md.as_slice(),
                )
                .expect("append SKILL.md");
            let mut header = tar::Header::new_gnu();
            header.set_size(guide_md.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    "owner-repo-abc123/docs/guide.md",
                    guide_md.as_slice(),
                )
                .expect("append nested resource");
            builder.finish().expect("finish tar");
        }
        let bytes = encoder.finish().expect("finish gzip");

        let target = root.join("installed");
        extract_skill_archive(&bytes, &target).expect("extract archive");
        assert_eq!(
            fs::read_to_string(target.join("SKILL.md")).expect("read SKILL.md"),
            "---\nname: demo\ndescription: demo\n---\n"
        );
        assert!(target.join("docs").join("guide.md").is_file());
        fs::remove_dir_all(&root).expect("remove archive test directory");
    }

    /// Builds one raw tar entry, bypassing tar::Builder's own refusal to
    /// write `..` paths so the test can simulate a hostile archive.
    fn raw_tar_entry(name: &str, contents: &[u8]) -> Vec<u8> {
        let mut header = [0_u8; 512];
        let name_bytes = name.as_bytes();
        assert!(
            name_bytes.len() < 100,
            "test entry name must fit the ustar name field"
        );
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        let mode = format!("{:07o}\0", 0o644);
        header[100..108].copy_from_slice(mode.as_bytes());
        let size = format!("{:011o}\0", contents.len());
        header[124..136].copy_from_slice(size.as_bytes());
        header[156] = b'0'; // typeflag: regular file
        header[257..263].copy_from_slice(b"ustar\0");
        for byte in header[148..156].iter_mut() {
            *byte = b' ';
        }
        let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        let checksum = format!("{:06o}\0 ", sum);
        header[148..156].copy_from_slice(checksum.as_bytes());
        let mut out = header.to_vec();
        out.extend_from_slice(contents);
        let padding = (512 - contents.len() % 512) % 512;
        out.extend(std::iter::repeat_n(0, padding));
        out
    }

    #[test]
    fn skill_source_archive_skips_parent_traversal_entries() {
        let mut raw = raw_tar_entry("repo/../escape.txt", b"evil");
        raw.extend(std::iter::repeat_n(0, 1024)); // end-of-archive blocks
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&raw).expect("gzip raw tar");
        let bytes = encoder.finish().expect("finish gzip");
        let root = std::env::temp_dir().join(format!(
            "desic-skill-archive-escape-{}-{}",
            std::process::id(),
            ATOMIC_WRITE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("create escape test directory");
        let target = root.join("installed");
        // The tar unpacker skips `..` entries instead of failing (its CVE
        // mitigation since bsdtar); the archive still extracts cleanly and
        // nothing may land outside the staging directory.
        extract_skill_archive(&bytes, &target).expect("traversal entries are skipped, not fatal");
        assert!(
            !root.join("escape.txt").exists(),
            "no file may escape the staging directory"
        );
        fs::remove_dir_all(&root).expect("remove escape test directory");
    }

    /// 全新 Windows 安装：没有任何既有痕迹
    fn first_launch_signals() -> DataRootChoiceSignals {
        DataRootChoiceSignals {
            supported: true,
            migration_pending: false,
            custom_root_present: false,
            bootstrap_done: false,
            existing_data_present: false,
        }
    }

    #[test]
    fn a_clean_windows_first_launch_asks_for_the_data_location() {
        assert!(needs_data_root_choice(first_launch_signals()));
    }

    #[test]
    fn non_windows_never_asks_for_the_data_location() {
        let signals = DataRootChoiceSignals {
            supported: false,
            ..first_launch_signals()
        };
        assert!(!needs_data_root_choice(signals));
    }

    #[test]
    fn the_bootstrap_done_marker_suppresses_the_data_location_choice() {
        // 标记存在即视为引导已走过，哪怕数据目录被清空（用户选过默认位置后删数据）。
        let signals = DataRootChoiceSignals {
            bootstrap_done: true,
            ..first_launch_signals()
        };
        assert!(!needs_data_root_choice(signals));
    }

    #[test]
    fn existing_traces_without_the_marker_are_an_upgrade_not_a_first_launch() {
        // 老用户升级：完成标记还不存在（旧版本从未写过），必须靠既有数据兜底免打扰。
        for signals in [
            DataRootChoiceSignals {
                existing_data_present: true,
                ..first_launch_signals()
            },
            DataRootChoiceSignals {
                custom_root_present: true,
                ..first_launch_signals()
            },
            DataRootChoiceSignals {
                migration_pending: true,
                ..first_launch_signals()
            },
        ] {
            assert!(!needs_data_root_choice(signals), "{signals:?}");
        }
    }

    #[test]
    fn a_bootstrap_done_marker_needs_a_completed_at_timestamp() {
        assert_eq!(
            bootstrap_done_completed_at("{\n  \"completedAt\": 1727400000000\n}"),
            Some(1727400000000)
        );
        for invalid in [
            "",
            "not json",
            "{}",
            "[]",
            "{\"completedAt\": \"2026-09-27\"}",
        ] {
            assert!(
                bootstrap_done_completed_at(invalid).is_none(),
                "accepted invalid marker {invalid}"
            );
        }
    }
}
