import { ArrowDownToLine, ChevronDown, ChevronLeft, ChevronRight, FileSearch, FolderOpen, ScanLine } from "lucide-react";
import { useEffect, useId, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { formatLocalizedDate, formatLocalizedNumber } from "../i18n/runtime";
import { invokeDesktop } from "../lib/tauri";
import {
  YUSHANG_MAX_BYTES, YUSHANG_MAX_SYMBOL_LENGTH, YUSHANG_SECTIONS, YushangReplayError,
  yushangBuildReplay, yushangDecodeDiagnostics, yushangIsContract, yushangIsRange, yushangParseDiagnostics,
  type YushangDiagnosticsBundle, type YushangDiagnosticsExport, type YushangDiagnosticsPreview,
  type YushangDiagnosticsRequest, type YushangReplay, type YushangReplayFinding, type YushangSection,
} from "../lib/yushangReplay";
import "./yushangDiagnostics.css";

type YushangText = readonly [string, string];
type YushangTranslate = (yushangText: YushangText) => string;
type YushangType = "all" | "trade" | "pnl" | "startup";
type YushangPeriod = "day" | "week" | "custom";
type YushangMessage = { text: YushangText; detail?: string };
const YUSHANG_DAY_MS = 24 * 60 * 60 * 1000;
const YUSHANG_TICKET_MS = 10 * 60 * 1000;
const YUSHANG_ZONE = "+08:00";
const YUSHANG_TYPES: readonly YushangType[] = ["all", "trade", "pnl", "startup"];
const YUSHANG_PERIODS: readonly YushangPeriod[] = ["day", "week", "custom"];
const YUSHANG_TYPE_SECTIONS: Readonly<Record<YushangType, readonly YushangSection[]>> = {
  all: YUSHANG_SECTIONS,
  trade: ["attempt", "order", "fill", "episode"],
  pnl: ["attempt", "order", "fill", "episode", "review"],
  startup: ["kline"],
};
const YUSHANG_TYPE_NAMES: Record<YushangType, YushangText> = {
  all: ["全部", "All"], trade: ["交易", "Trading"], pnl: ["盈亏", "P&L"], startup: ["启动", "Startup"],
};
const YUSHANG_PERIOD_NAMES: Record<YushangPeriod, YushangText> = {
  day: ["最近 24 小时", "Last 24 hours"], week: ["最近 7 天", "Last 7 days"], custom: ["自定义", "Custom"],
};
const YUSHANG_SECTION_NAMES: Record<YushangSection, YushangText> = {
  attempt: ["执行与改单审计", "Attempts and amendment audit"], order: ["委托", "Orders"], fill: ["成交", "Fills"],
  episode: ["持仓周期", "Position episodes"], review: ["复盘记录", "Reviews"], run: ["运行记录", "Runs"], kline: ["K 线同步", "Candle sync"],
};
const YUSHANG_FINDING_NAMES: Record<YushangReplayFinding["code"], YushangText> = {
  attribution_unrecorded: ["成交未记录归属", "Fill attribution not recorded"],
  fee_only: ["可见盈亏仅体现手续费", "Visible P&L reflects fees only"],
  net_official_difference: ["本地净额与交易所记录不同", "Local and exchange-reported net differ"],
  net_components_difference: ["本地净额与组成项合计不同", "Local net differs from its components"],
  amend_rejected: ["记录显示改单被拒绝", "Amendment recorded as rejected"],
  amend_failed: ["记录显示改单失败", "Amendment recorded as failed"],
  amend_unconfirmed: ["改单被拦截或结果尚未确认", "Amendment blocked or not confirmed"],
  amend_attachment: ["普通改单记录包含附属保护单标识", "Ordinary amendment contains an attached protection ID"],
  startup_timing: ["已记录阶段耗时", "Recorded phase timings"],
  startup_failed: ["记录显示启动或同步步骤失败", "Startup or sync step recorded as failed"],
  kline_gaps: ["记录显示 K 线缺失或无效", "Candle gaps or invalid rows recorded"],
  fields_unrecorded: ["缺少核对字段", "Fields needed for comparison are missing"],
};
const YUSHANG_FINDING_NOTES: Partial<Record<YushangReplayFinding["code"], YushangText>> = {
  attribution_unrecorded: ["本包未附带归属，不等于没有归属或属于某种下单渠道。", "The bundle carries no attribution for this fill. It does not identify an order source."],
  fee_only: ["这条记录看起来仅反映费用；请与完整成交、资金费或交易所记录核对。", "This record appears to reflect fees only. Compare it with full fills, funding, or exchange records."],
  amend_unconfirmed: ["先核对交易所订单状态。审计和执行记录可能描述同一次操作，不代表重复提交。", "Check the order at the exchange. Audit and execution entries can refer to the same operation."],
  amend_attachment: ["核对普通委托和策略委托的匿名关联号。单凭标识无法判定保护是否失效。", "Compare aliases between ordinary and strategy orders. An ID alone cannot establish that protection was lost."],
  net_components_difference: ["用带符号的盈亏、手续费、资金费和罚金相加。", "Comparison sums signed P&L, fee, funding and penalty."],
  startup_timing: ["耗时单位为毫秒；阶段可能重叠，不推断瓶颈。", "Durations are in milliseconds. Phases may overlap; no bottleneck is inferred."],
  fields_unrecorded: ["字段未记录，不按零处理。", "Unrecorded fields are not treated as zero."],
};
const YUSHANG_LEVELS: Record<YushangReplayFinding["level"], YushangText> = {
  check: ["待核对", "Check"], observed: ["实测", "Observed"], coverage: ["证据缺口", "Evidence gap"],
};
const YUSHANG_INVALID_RANGE: YushangText = ["起始必须早于结束，时间跨度最长 31 天。", "Start must precede end by no more than 31 days."];
const YUSHANG_INVALID_SYMBOL: YushangText = ["请输入有效合约，例如 BTC-USDT-SWAP；留空表示全部。", "Enter a contract such as BTC-USDT-SWAP, or leave blank for all."];
const YUSHANG_DESKTOP_ONLY: YushangText = ["请在桌面端生成和导出预览；当前页面仍可回放本地文件。", "Preview and export require the desktop app. Local file replay is still available here."];
const YUSHANG_PARSE_MESSAGES: Record<YushangReplayError["code"], YushangText> = {
  bytes: ["文件超过 4 MiB。请缩短时间或减少证据分类。", "The bundle exceeds 4 MiB. Use a shorter range or fewer evidence categories."],
  encoding: ["文件不是有效的 UTF-8。", "The file is not valid UTF-8."],
  json: ["文件不是有效的 JSON。", "The file is not valid JSON."],
  schema: ["只支持 desic-diagnostics/1 诊断包。", "Only desic-diagnostics/1 bundles are supported."],
  shape: ["字段类型、长度或名称不符合诊断协议。", "A field name, type or length does not match the diagnostics schema."],
  range: YUSHANG_INVALID_RANGE,
  sections: ["需要至少一个受支持、互不重复的证据分类。", "Include at least one supported evidence category without duplicates."],
  events: ["事件必须为列表，最多 20,000 条。", "Events must be an array of at most 20,000 entries."],
};

function yushangDateInput(yushangEpoch: number) {
  return new Date(yushangEpoch + 8 * 60 * 60 * 1000).toISOString().slice(0, 16);
}

function yushangReadDate(yushangValue: string) {
  if (!/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/u.test(yushangValue)) return NaN;
  const yushangEpoch = Date.parse(`${yushangValue}:00${YUSHANG_ZONE}`);
  return Number.isFinite(yushangEpoch) && yushangDateInput(yushangEpoch) === yushangValue ? yushangEpoch : NaN;
}

function yushangDisplayTime(yushangEpoch: number) {
  return formatLocalizedDate(yushangEpoch, { year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23" });
}

function yushangExplainError(yushangError: unknown, yushangFallback: YushangText): YushangMessage {
  return yushangError instanceof YushangReplayError
    ? { text: yushangError.code === "range" && yushangError.field ? ["事件时间超出诊断时间窗。", "An event timestamp is outside the bundle's range."] : YUSHANG_PARSE_MESSAGES[yushangError.code], detail: yushangError.field }
    : { text: yushangFallback };
}

function yushangMatchesRequest(yushangBundle: YushangDiagnosticsBundle, yushangRequest: YushangDiagnosticsRequest) {
  return yushangBundle.fromMs === yushangRequest.fromMs && yushangBundle.toMs === yushangRequest.toMs
    && yushangBundle.symbol === yushangRequest.symbol && yushangBundle.sections.length === yushangRequest.sections.length
    && yushangRequest.sections.every((yushangSection) => yushangBundle.sections.includes(yushangSection));
}

export function YushangDiagnostics({ watchlist: yushangWatchlist }: { watchlist: string[] }) {
  const { i18n: yushangI18n } = useTranslation();
  const yushangChinese = (yushangI18n.resolvedLanguage ?? yushangI18n.language ?? "en").startsWith("zh");
  const yushangT: YushangTranslate = (yushangText) => yushangText[yushangChinese ? 0 : 1];
  const yushangId = useId();
  const [yushangType, yushangSetType] = useState<YushangType>("all");
  const [yushangPeriod, yushangSetPeriod] = useState<YushangPeriod>("day");
  const [yushangSections, yushangSetSections] = useState<readonly YushangSection[]>(YUSHANG_SECTIONS);
  const [yushangSymbol, yushangSetSymbol] = useState("");
  const [yushangCustom, yushangSetCustom] = useState(() => {
    const yushangNow = Date.now();
    return { from: yushangDateInput(yushangNow - YUSHANG_DAY_MS), to: yushangDateInput(yushangNow) };
  });
  const [yushangPreview, yushangSetPreview] = useState<(YushangDiagnosticsPreview & { yushangBundle: YushangDiagnosticsBundle; yushangBytes: number }) | null>(null);
  const [yushangPreviewBusy, yushangSetPreviewBusy] = useState(false);
  const [yushangExportBusy, yushangSetExportBusy] = useState(false);
  const [yushangTicketState, yushangSetTicketState] = useState<"available" | "used" | "expired">("available");
  const [yushangError, yushangSetError] = useState<YushangMessage | null>(null);
  const [yushangExport, yushangSetExport] = useState<YushangDiagnosticsExport | null>(null);
  const [yushangReplay, yushangSetReplay] = useState<{ yushangData: YushangReplay; yushangName?: string; yushangKey: number } | null>(null);
  const [yushangImportError, yushangSetImportError] = useState<YushangMessage | null>(null);
  const [yushangImportBusy, yushangSetImportBusy] = useState(false);
  const yushangInputRef = useRef<HTMLInputElement>(null);
  const yushangGeneration = useRef(0);
  const yushangImportGeneration = useRef(0);
  const yushangExportLock = useRef(false);
  const yushangPreviewLock = useRef(false);
  const yushangMounted = useRef(false);
  useEffect(() => {
    yushangMounted.current = true;
    return () => {
      yushangMounted.current = false;
      yushangGeneration.current += 1;
      yushangImportGeneration.current += 1;
    };
  }, []);
  useEffect(() => {
    if (!yushangPreview || yushangTicketState !== "available") return;
    const yushangExpiry = window.setTimeout(() => yushangSetTicketState("expired"), YUSHANG_TICKET_MS);
    return () => window.clearTimeout(yushangExpiry);
  }, [yushangPreview, yushangTicketState]);

  function yushangResetPreview() {
    yushangGeneration.current += 1;
    yushangSetPreview(null);
    yushangSetError(null);
    yushangSetExport(null);
    yushangSetReplay((yushangCurrent) => yushangCurrent?.yushangName ? yushangCurrent : null);
  }

  const yushangContract = yushangSymbol.trim().toUpperCase();
  const yushangBadSymbol = yushangContract !== "" && !yushangIsContract(yushangContract);
  const yushangFrom = yushangReadDate(yushangCustom.from);
  const yushangTo = yushangReadDate(yushangCustom.to);
  const yushangBadRange = yushangPeriod === "custom" && !yushangIsRange(yushangFrom, yushangTo);

  async function yushangGenerate(yushangSubmit: FormEvent<HTMLFormElement>) {
    yushangSubmit.preventDefault();
    if (yushangPreviewLock.current || yushangExportLock.current || yushangBadSymbol || yushangBadRange || !yushangSections.length) return;
    yushangResetPreview();
    const yushangRequestGeneration = yushangGeneration.current;
    yushangPreviewLock.current = true;
    yushangSetPreviewBusy(true);
    const yushangNow = Date.now();
    const yushangRequest: YushangDiagnosticsRequest = {
      fromMs: yushangPeriod === "custom" ? yushangFrom : yushangNow - YUSHANG_DAY_MS * (yushangPeriod === "week" ? 7 : 1),
      toMs: yushangPeriod === "custom" ? yushangTo : yushangNow,
      symbol: yushangContract,
      sections: YUSHANG_SECTIONS.filter((yushangSection) => yushangSections.includes(yushangSection)),
    };
    const yushangBadResponse: YushangText = ["预览响应与请求不符，请重新生成。", "The preview response does not match the request. Generate a new preview."];
    try {
      const yushangResponse = await invokeDesktop<YushangDiagnosticsPreview>("yushang_diagnostics_preview", { request: yushangRequest }, { quiet: true });
      if (yushangRequestGeneration !== yushangGeneration.current) return;
      if (yushangResponse === null) {
        yushangSetError({ text: YUSHANG_DESKTOP_ONLY });
        return;
      }
      if (typeof yushangResponse.ticket !== "string" || !/^[a-f0-9]{32}$/u.test(yushangResponse.ticket) || typeof yushangResponse.content !== "string") {
        yushangSetError({ text: yushangBadResponse });
        return;
      }
      const yushangBundle = yushangParseDiagnostics(yushangResponse.content);
      if (!yushangMatchesRequest(yushangBundle, yushangRequest)) {
        yushangSetError({ text: yushangBadResponse });
        return;
      }
      yushangSetTicketState("available");
      yushangSetPreview({ ticket: yushangResponse.ticket, content: yushangResponse.content, yushangBundle, yushangBytes: new TextEncoder().encode(yushangResponse.content).byteLength });
    } catch (yushangFailure) {
      if (yushangRequestGeneration === yushangGeneration.current) yushangSetError(yushangExplainError(yushangFailure, ["生成预览失败，请稍后重试。", "Could not generate a preview. Try again."]));
    } finally {
      // The backend keeps one ticket. Finish any pending preview before issuing a replacement.
      yushangPreviewLock.current = false;
      if (yushangMounted.current) yushangSetPreviewBusy(false);
    }
  }

  async function yushangExportPreview() {
    if (!yushangPreview || yushangTicketState !== "available" || yushangExportLock.current) return;
    const yushangRequestGeneration = yushangGeneration.current;
    yushangExportLock.current = true;
    yushangSetTicketState("used");
    yushangSetExportBusy(true);
    yushangSetError(null);
    yushangSetExport(null);
    try {
      const yushangSaved = await invokeDesktop<YushangDiagnosticsExport>("yushang_diagnostics_export", { ticket: yushangPreview.ticket }, { quiet: true });
      if (yushangRequestGeneration !== yushangGeneration.current) return;
      if (yushangSaved === null) yushangSetError({ text: YUSHANG_DESKTOP_ONLY });
      else if (typeof yushangSaved.path !== "string" || !yushangSaved.path.trim() || yushangSaved.sizeBytes !== yushangPreview.yushangBytes) {
        yushangSetError({ text: ["导出回执与预览不符。文件可能已经生成，分享前请核对；重试需重新预览。", "The export receipt did not match the preview. A file may exist; verify it before sharing. Generate a new preview to retry."] });
      } else yushangSetExport(yushangSaved);
    } catch {
      if (yushangRequestGeneration === yushangGeneration.current) yushangSetError({ text: ["导出未完成。请重新生成预览后再试。", "Export did not complete. Generate a new preview and try again."] });
    } finally {
      yushangExportLock.current = false;
      if (yushangRequestGeneration === yushangGeneration.current) yushangSetExportBusy(false);
    }
  }

  async function yushangImport(yushangFile: File) {
    const yushangRequestGeneration = ++yushangImportGeneration.current;
    yushangSetReplay(null);
    yushangSetImportError(null);
    yushangSetImportBusy(true);
    try {
      if (yushangFile.size > YUSHANG_MAX_BYTES) throw new YushangReplayError("bytes");
      const yushangBuffer = await yushangFile.arrayBuffer();
      if (yushangRequestGeneration !== yushangImportGeneration.current) return;
      const yushangBundle = yushangParseDiagnostics(yushangDecodeDiagnostics(new Uint8Array(yushangBuffer)));
      yushangSetReplay({ yushangData: yushangBuildReplay(yushangBundle), yushangName: yushangFile.name, yushangKey: yushangRequestGeneration });
    } catch (yushangFailure) {
      if (yushangRequestGeneration === yushangImportGeneration.current) yushangSetImportError(yushangExplainError(yushangFailure, ["读取文件失败。", "Could not read the file."]));
    } finally {
      if (yushangRequestGeneration === yushangImportGeneration.current) yushangSetImportBusy(false);
    }
  }

  function yushangUsePreview(yushangBundle: YushangDiagnosticsBundle) {
    const yushangKey = ++yushangImportGeneration.current;
    yushangSetImportBusy(false);
    yushangSetImportError(null);
    yushangSetReplay({ yushangData: yushangBuildReplay(yushangBundle), yushangKey });
  }

  return (
    <details className="yushangDiagnostics" data-i18n-skip>
      <summary className="yushangDiagnostics-summary">
        <ScanLine size={18} aria-hidden="true" />
        <div><strong>{yushangT(["本地故障诊断", "Local diagnostics"])}</strong><span>{yushangT(["预览脱敏证据，逐步回放事件", "Preview redacted evidence and replay events step by step"])}</span></div>
        <ChevronDown className="yushangDiagnostics-chevron" size={16} aria-hidden="true" />
      </summary>
      <div className="yushangDiagnostics-body">
        <form onSubmit={(yushangEvent) => void yushangGenerate(yushangEvent)} noValidate>
          <fieldset className="yushangDiagnostics-filters" disabled={yushangExportBusy} aria-label={yushangT(["诊断筛选", "Diagnostics filters"])}>
            <div className="yushangDiagnostics-filterGrid">
              <fieldset>
                <legend>{yushangT(["诊断类型", "Diagnostic type"])}</legend>
                <div className="yushangDiagnostics-options">
                  {YUSHANG_TYPES.map((yushangChoice) => <label key={yushangChoice} className="yushangDiagnostics-choice">
                    <input type="radio" name={`${yushangId}-type`} checked={yushangChoice === yushangType} onChange={() => {
                      yushangResetPreview(); yushangSetType(yushangChoice); yushangSetSections(YUSHANG_TYPE_SECTIONS[yushangChoice]);
                    }} /><span>{yushangT(YUSHANG_TYPE_NAMES[yushangChoice])}</span>
                  </label>)}
                </div>
              </fieldset>
              <fieldset>
                <legend>{yushangT(["时间范围", "Time range"])}</legend>
                <div className="yushangDiagnostics-options">
                  {YUSHANG_PERIODS.map((yushangChoice) => <label key={yushangChoice} className="yushangDiagnostics-choice">
                    <input type="radio" name={`${yushangId}-period`} checked={yushangChoice === yushangPeriod} onChange={() => {
                      yushangResetPreview(); yushangSetPeriod(yushangChoice);
                    }} /><span>{yushangT(YUSHANG_PERIOD_NAMES[yushangChoice])}</span>
                  </label>)}
                </div>
              </fieldset>
              {yushangPeriod === "custom" && <fieldset className="yushangDiagnostics-dates">
                <legend>{yushangT(["自定义时间（UTC+08:00，最长 31 天）", "Custom range (UTC+08:00, up to 31 days)"])}</legend>
                <div className="yushangDiagnostics-filterGrid">
                  {(["from", "to"] as const).map((yushangField) => <label className="yushangDiagnostics-field" key={yushangField}>
                    <span>{yushangField === "from" ? yushangT(["开始", "Start"]) : yushangT(["结束", "End"])}</span>
                    <input type="datetime-local" value={yushangCustom[yushangField]} aria-invalid={yushangBadRange}
                      aria-describedby={yushangBadRange ? `${yushangId}-range-error` : undefined}
                      onChange={(yushangEvent) => {
                        yushangResetPreview(); yushangSetCustom({ ...yushangCustom, [yushangField]: yushangEvent.currentTarget.value });
                      }} />
                  </label>)}
                </div>
                {yushangBadRange && <p id={`${yushangId}-range-error`} className="yushangDiagnostics-error">{yushangT(YUSHANG_INVALID_RANGE)}</p>}
              </fieldset>}
              <label className="yushangDiagnostics-field">
                <span>{yushangT(["合约", "Contract"])}</span>
                <input type="text" list={`${yushangId}-watchlist`} value={yushangSymbol} maxLength={YUSHANG_MAX_SYMBOL_LENGTH}
                  placeholder={yushangT(["全部合约", "All contracts"])} autoComplete="off" spellCheck={false} autoCapitalize="characters"
                  aria-invalid={yushangBadSymbol} aria-describedby={`${yushangId}-symbol-tip`}
                  onChange={(yushangEvent) => { yushangResetPreview(); yushangSetSymbol(yushangEvent.currentTarget.value); }} />
                <small id={`${yushangId}-symbol-tip`} className={yushangBadSymbol ? "yushangDiagnostics-error" : undefined}>
                  {yushangBadSymbol ? yushangT(YUSHANG_INVALID_SYMBOL) : yushangT(["留空为全部；也可输入非自选合约。", "Blank includes all contracts. You can enter one outside your watchlist."])}
                </small>
              </label>
              <datalist id={`${yushangId}-watchlist`}>
                {[...new Set(yushangWatchlist)].filter(yushangIsContract).map((yushangItem) => <option key={yushangItem} value={yushangItem} />)}
              </datalist>
              <fieldset>
                <legend>{yushangT(["证据分类", "Evidence categories"])}</legend>
                <div className="yushangDiagnostics-options yushangDiagnostics-checks">
                  {YUSHANG_TYPE_SECTIONS[yushangType].map((yushangSection) => <label key={yushangSection}>
                    <input type="checkbox" checked={yushangSections.includes(yushangSection)} onChange={() => {
                      yushangResetPreview();
                      yushangSetSections(yushangSections.includes(yushangSection) ? yushangSections.filter((yushangItem) => yushangItem !== yushangSection) : [...yushangSections, yushangSection]);
                    }} />{yushangT(YUSHANG_SECTION_NAMES[yushangSection])}
                  </label>)}
                </div>
                {!yushangSections.length && <p className="yushangDiagnostics-error">{yushangT(["请至少选择一类证据。", "Select at least one evidence category."])}</p>}
              </fieldset>
            </div>
            <div className="yushangDiagnostics-actionBar">
              <p>{yushangT(["脱敏包仍含时间、合约、金额和匿名关联号。分享前请检查；不会自动上传。", "The redacted bundle can still contain timestamps, contracts, amounts and anonymous correlation IDs. Review it before sharing. Nothing is uploaded automatically."])}</p>
              <button className="yushangDiagnostics-primary" type="submit" disabled={yushangPreviewBusy || yushangBadRange || yushangBadSymbol || !yushangSections.length}>
                <FileSearch size={15} aria-hidden="true" />{yushangPreviewBusy ? yushangT(["生成预览中…", "Preparing preview…"]) : yushangT(["生成本地预览", "Generate local preview"])}
              </button>
            </div>
          </fieldset>
        </form>
        {yushangPreviewBusy && <p role="status" className="yushangDiagnostics-muted">{yushangT(["正在读取所选本地证据。", "Reading the selected local evidence."])}</p>}
        {yushangError && <p className="yushangDiagnostics-error" role="alert">{yushangT(yushangError.text)} {yushangError.detail && <code>{yushangError.detail}</code>}</p>}
        {yushangPreview && <section className="yushangDiagnostics-preview" aria-label={yushangT(["脱敏预览", "Redacted preview"])}>
          <div className="yushangDiagnostics-sectionHead">
            <strong>{yushangT(["脱敏预览", "Redacted preview"])}</strong>
            <span>{formatLocalizedNumber(yushangPreview.yushangBundle.events.length)} {yushangT(["条事件", "events"])} · {formatLocalizedNumber(yushangPreview.yushangBytes)} {yushangT(["字节", "bytes"])}</span>
          </div>
          {yushangPreview.yushangBundle.truncated && <p className="yushangDiagnostics-warning">{yushangT(["预览已截断，不覆盖完整时间段；可缩小筛选范围后重新生成。", "Preview is truncated. Narrow the filters to get fuller coverage."])}</p>}
          <textarea readOnly spellCheck={false} aria-label={yushangT(["完整预览 JSON（只读）", "Complete preview JSON (read only)"])} value={yushangPreview.content} rows={7} />
          <div className="yushangDiagnostics-buttons">
            <button type="button" onClick={() => yushangUsePreview(yushangPreview.yushangBundle)}>{yushangT(["回放这份预览", "Replay this preview"])}</button>
            <button type="button" className="yushangDiagnostics-primary" disabled={yushangExportBusy || yushangTicketState !== "available"} onClick={() => void yushangExportPreview()}>
              <ArrowDownToLine size={15} aria-hidden="true" />{yushangExportBusy ? yushangT(["导出中…", "Exporting…"]) : yushangT(["导出这份 JSON", "Export this JSON"])}
            </button>
          </div>
          {yushangTicketState === "available" && <p className="yushangDiagnostics-muted">{yushangT(["预览可在 10 分钟内导出一次。", "This preview can be exported once within 10 minutes."])}</p>}
          {yushangTicketState === "expired" && <p role="status" className="yushangDiagnostics-warning">{yushangT(["预览导出已过期，请重新生成。", "Export access expired. Generate a new preview."])}</p>}
          {yushangExport && <p role="status">{yushangT(["已保存到本机：", "Saved locally:"])} <code>{yushangExport.path}</code></p>}
        </section>}
        <section className="yushangDiagnostics-replay" aria-label={yushangT(["只读事件回放", "Read-only event replay"])}>
          <div className="yushangDiagnostics-sectionHead">
            <div><strong>{yushangT(["只读事件回放", "Read-only event replay"])}</strong><p>{yushangT(["加载一份本地 JSON。只检查记录与可核对差异，不执行交易，也不推断交易所因果。", "Load one local JSON file. Replay inspects recorded evidence and differences; it never trades or infers exchange causation."])}</p></div>
            <input type="file" ref={yushangInputRef} accept=".json,application/json" hidden onChange={(yushangEvent) => {
              const yushangFile = yushangEvent.currentTarget.files?.[0];
              yushangEvent.currentTarget.value = "";
              if (yushangFile) void yushangImport(yushangFile);
            }} />
            <button type="button" onClick={() => yushangInputRef.current?.click()}>
              <FolderOpen size={15} aria-hidden="true" />{yushangT(["加载 JSON", "Load JSON"])}
            </button>
          </div>
          {yushangImportBusy && <p role="status" className="yushangDiagnostics-muted">{yushangT(["正在验证文件…", "Validating file…"])}</p>}
          {yushangImportError && <p role="alert" className="yushangDiagnostics-error">{yushangT(yushangImportError.text)} {yushangImportError.detail && <code>{yushangImportError.detail}</code>}</p>}
          {yushangReplay && <YushangReplayPanel key={yushangReplay.yushangKey} yushangData={yushangReplay.yushangData} yushangName={yushangReplay.yushangName} yushangT={yushangT} />}
        </section>
      </div>
    </details>
  );
}

function YushangReplayPanel({ yushangData, yushangName, yushangT }: { yushangData: YushangReplay; yushangName?: string; yushangT: YushangTranslate }) {
  const [yushangStepIndex, yushangSetStepIndex] = useState(1);
  const { bundle: yushangBundle, steps: yushangSteps, findingSteps: yushangFindingSteps } = yushangData;
  const yushangCurrent = yushangSteps[yushangStepIndex - 1];
  let yushangLow = 0;
  let yushangHigh = yushangFindingSteps.length;
  while (yushangLow < yushangHigh) {
    const yushangMiddle = Math.floor((yushangLow + yushangHigh) / 2);
    if (yushangFindingSteps[yushangMiddle] < yushangStepIndex) yushangLow = yushangMiddle + 1;
    else yushangHigh = yushangMiddle;
  }
  const yushangPrevFinding = yushangFindingSteps[yushangLow - 1];
  const yushangNextFinding = yushangFindingSteps[yushangFindingSteps[yushangLow] === yushangStepIndex ? yushangLow + 1 : yushangLow];
  const yushangStart = Math.max(0, Math.min(yushangStepIndex - 3, yushangSteps.length - 6));
  return <>
    <p className="yushangDiagnostics-meta">
      <strong>{yushangName || yushangT(["本地预览", "Local preview"])}</strong>
      <span>{yushangDisplayTime(yushangBundle.fromMs)} — {yushangDisplayTime(yushangBundle.toMs)} · UTC+08:00</span>
      <span>{yushangBundle.symbol || yushangT(["全部合约", "All contracts"])} · {formatLocalizedNumber(yushangSteps.length)} {yushangT(["条事件", "events"])} · {formatLocalizedNumber(yushangData.checkCount)} {yushangT(["项待核对", "checks"])} · {formatLocalizedNumber(yushangData.coverageCount)} {yushangT(["处证据缺口", "evidence gaps"])}</span>
    </p>
    {yushangBundle.truncated && <p className="yushangDiagnostics-warning">{yushangT(["证据包已截断；未出现的事件不能视为没有发生。", "The bundle is truncated. Events absent from it may still have occurred."])}</p>}
    {!yushangCurrent ? <p>{yushangT(["这份文件在所选范围内没有记录事件。", "This file contains no recorded events in the selected range."])}</p> : <>
      <div className="yushangDiagnostics-stepBar">
        <span role="status">{yushangT(["事件", "Step"])} {formatLocalizedNumber(yushangStepIndex)} / {formatLocalizedNumber(yushangSteps.length)}</span>
        <div className="yushangDiagnostics-buttons">
          <button type="button" disabled={yushangStepIndex <= 1} onClick={() => yushangSetStepIndex(yushangStepIndex - 1)}><ChevronLeft size={14} aria-hidden="true" />{yushangT(["上一事件", "Previous event"])}</button>
          <button type="button" disabled={yushangStepIndex >= yushangSteps.length} onClick={() => yushangSetStepIndex(yushangStepIndex + 1)}>{yushangT(["下一事件", "Next event"])}<ChevronRight size={14} aria-hidden="true" /></button>
          <button type="button" disabled={yushangPrevFinding === undefined} onClick={() => yushangPrevFinding !== undefined && yushangSetStepIndex(yushangPrevFinding)}>{yushangT(["上一发现", "Previous finding"])}</button>
          <button type="button" disabled={yushangNextFinding === undefined} onClick={() => yushangNextFinding !== undefined && yushangSetStepIndex(yushangNextFinding)}>{yushangT(["下一发现", "Next finding"])}</button>
        </div>
      </div>
      <div className="yushangDiagnostics-timeline">
        <ol start={yushangStart + 1} aria-label={yushangT(["事件时间线", "Event timeline"])}>
          {yushangSteps.slice(yushangStart, yushangStart + 6).map((yushangStep) => <li key={yushangStep.index}>
            <button type="button" aria-current={yushangStep.index === yushangStepIndex ? "step" : undefined} onClick={() => yushangSetStepIndex(yushangStep.index)}>
              <span className="yushangDiagnostics-index">#{yushangStep.index}</span>
              <span><strong>{yushangT(YUSHANG_SECTION_NAMES[yushangStep.event.kind])}</strong>
                <small>{yushangStep.event.symbol || yushangDisplayTime(yushangStep.event.atMs)}</small></span>
              {!!yushangStep.findings.length && <small className="yushangDiagnostics-count" title={yushangT(["发现数", "Findings"])}>{yushangStep.findings.length}</small>}
            </button>
          </li>)}
        </ol>
        <div className="yushangDiagnostics-evidence">
          <div className="yushangDiagnostics-sectionHead"><strong>{yushangT(YUSHANG_SECTION_NAMES[yushangCurrent.event.kind])}</strong><span>{yushangDisplayTime(yushangCurrent.event.atMs)}</span></div>
          {!!yushangCurrent.findings.length && <ul className="yushangDiagnostics-findings">
            {yushangCurrent.findings.map((yushangFinding) => <li key={yushangFinding.code}>
              <div><small className={`yushangDiagnostics-${yushangFinding.level}`}>{yushangT(YUSHANG_LEVELS[yushangFinding.level])}</small> <strong>{yushangT(YUSHANG_FINDING_NAMES[yushangFinding.code])}</strong></div>
              {YUSHANG_FINDING_NOTES[yushangFinding.code] && <p>{yushangT(YUSHANG_FINDING_NOTES[yushangFinding.code]!)}</p>}
              {yushangFinding.fields && <code>{yushangFinding.fields.map((yushangField) => {
                const yushangValue = yushangCurrent.event[yushangField];
                return yushangValue === undefined || yushangValue === "" ? yushangField : `${yushangField}: ${yushangValue}`;
              }).join(" · ")}</code>}
              {yushangFinding.difference !== undefined && <dl className="yushangDiagnostics-comparison">
                <div><dt>{yushangT(["本地净额", "Local net"])}</dt><dd>{yushangFinding.actual}</dd></div>
                <div><dt>{yushangT(["对照值", "Reference"])}</dt><dd>{yushangFinding.expected}</dd></div>
                <div><dt>{yushangT(["差额", "Difference"])}</dt><dd>{Number(yushangFinding.difference.toPrecision(12))}</dd></div>
              </dl>}
              {yushangFinding.relatedStep !== undefined && <button type="button" onClick={() => yushangSetStepIndex(yushangFinding.relatedStep!)}>{yushangT(["查看相同关联号的记录", "Inspect record with matching ID"])} #{yushangFinding.relatedStep}</button>}
            </li>)}
          </ul>}
          <pre tabIndex={0} aria-label={yushangT(["当前事件原始字段", "Current event fields"])}>{JSON.stringify(yushangCurrent.event, null, 2)}</pre>
        </div>
      </div>
    </>}
  </>;
}
