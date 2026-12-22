export const YUSHANG_SECTIONS = ["attempt", "order", "fill", "episode", "review", "run", "kline"] as const;
export const YUSHANG_SCHEMA = "desic-diagnostics/1";
export const YUSHANG_MAX_BYTES = 4 * 1024 * 1024;
export const YUSHANG_MAX_EVENTS = 20_000;
export const YUSHANG_MAX_RANGE_MS = 31 * 24 * 60 * 60 * 1000;
export const YUSHANG_MAX_SYMBOL_LENGTH = 64;
const YUSHANG_MAX_TIMESTAMP = 253402300799999; // 9999-12-31T23:59:59.999Z
const YUSHANG_MAX_TEXT = 160;
const YUSHANG_NONPRINTING = /[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069]/u;
const YUSHANG_TEXT_FIELDS = ["account", "status", "op", "order", "client", "algo", "algoClient", "run", "profile", "episode", "opportunity", "code", "source", "transport"] as const;
const YUSHANG_MONEY_FIELDS = ["pnl", "fee", "net", "funding", "penalty", "officialNet"] as const;
const YUSHANG_DURATION_FIELDS = ["elapsedMs", "scanMs", "fetchMs", "writeMs"] as const;
const YUSHANG_COUNT_FIELDS = ["missing", "invalid", "fetched", "inserted", "expected", "requests"] as const;
const YUSHANG_BOOLEAN_FIELDS = ["attached", "closing"] as const;
const YUSHANG_ROOT_KEYS = new Set(["schema", "version", "createdAt", "fromMs", "toMs", "symbol", "sections", "truncated", "events"]);
const YUSHANG_EVENT_KEYS = new Set(["kind", "atMs", "symbol", "environment", ...YUSHANG_TEXT_FIELDS, ...YUSHANG_MONEY_FIELDS, ...YUSHANG_DURATION_FIELDS, ...YUSHANG_COUNT_FIELDS, ...YUSHANG_BOOLEAN_FIELDS]);
const YUSHANG_SECTION_SET: ReadonlySet<unknown> = new Set(YUSHANG_SECTIONS);
const YUSHANG_LINK_FIELDS = ["order", "client", "algo", "algoClient"] as const;
const YUSHANG_ACCOUNTING_COMPONENTS = ["pnl", "fee", "funding", "penalty"] as const;
const YUSHANG_ATTRIBUTION_FIELDS = ["episode", "opportunity", "run", "profile"] as const;
const YUSHANG_AMENDMENTS = new Set(["amend", "amend_order", "amend_algo", "amend_algo_order", "okx_amend_order", "okx_amend_algo_order"]);
const YUSHANG_FAILURE_STATES = new Set(["failed", "failure", "error", "timeout", "timed_out", "order_failed"]);

export type YushangSection = (typeof YUSHANG_SECTIONS)[number];
export type YushangDiagnosticsRequest = Readonly<{
  fromMs: number;
  toMs: number;
  symbol: string;
  sections: readonly YushangSection[];
}>;
export type YushangDiagnosticsPreview = Readonly<{ ticket: string; content: string }>;
export type YushangDiagnosticsExport = Readonly<{ path: string; sizeBytes: number }>;
export type YushangDiagnosticEvent = Readonly<{
  kind: YushangSection;
  atMs: number;
  symbol?: string;
  environment?: "live" | "demo";
} & Partial<Record<(typeof YUSHANG_TEXT_FIELDS)[number], string>>
  & Partial<Record<(typeof YUSHANG_MONEY_FIELDS | typeof YUSHANG_DURATION_FIELDS | typeof YUSHANG_COUNT_FIELDS)[number], number>>
  & Partial<Record<(typeof YUSHANG_BOOLEAN_FIELDS)[number], boolean>>>;
export type YushangDiagnosticsBundle = YushangDiagnosticsRequest & Readonly<{
  schema: typeof YUSHANG_SCHEMA;
  version: string;
  createdAt: number;
  truncated: boolean;
  events: readonly YushangDiagnosticEvent[];
}>;
export type YushangReplayErrorCode = "bytes" | "encoding" | "json" | "schema" | "shape" | "range" | "sections" | "events";
export class YushangReplayError extends Error {
  readonly code: YushangReplayErrorCode;
  readonly field?: string;

  constructor(yushangCode: YushangReplayErrorCode, yushangField?: string) {
    super(yushangField ? `${yushangCode}: ${yushangField}` : yushangCode);
    this.name = "YushangReplayError";
    this.code = yushangCode;
    this.field = yushangField;
  }
}

type YushangFindingBase = Readonly<{
  code: "attribution_unrecorded" | "fee_only" | "net_official_difference" | "net_components_difference" | "amend_rejected" | "amend_failed" | "amend_unconfirmed" | "amend_attachment" | "startup_timing" | "startup_failed" | "kline_gaps" | "fields_unrecorded";
  level: "check" | "observed" | "coverage";
  fields?: readonly (keyof YushangDiagnosticEvent)[];
  relatedStep?: number;
  expected?: number;
  actual?: number;
  difference?: number;
}>;
export type YushangReplayFinding = YushangFindingBase;
export type YushangReplayStep = Readonly<{
  index: number; // 1-based chronological step; original order breaks equal-time ties
  event: YushangDiagnosticEvent;
  findings: readonly YushangReplayFinding[];
}>;
export type YushangReplay = Readonly<{
  bundle: YushangDiagnosticsBundle;
  steps: readonly YushangReplayStep[];
  findingSteps: readonly number[];
  checkCount: number;
  coverageCount: number;
}>;

export function yushangIsContract(yushangValue: unknown): yushangValue is string {
  return typeof yushangValue === "string" && yushangValue.length <= YUSHANG_MAX_SYMBOL_LENGTH && /^[A-Z0-9]+(?:-[A-Z0-9]+)+$/u.test(yushangValue);
}

function yushangIsTimestamp(yushangValue: unknown): yushangValue is number {
  return typeof yushangValue === "number" && Number.isSafeInteger(yushangValue) && yushangValue >= 0 && yushangValue <= YUSHANG_MAX_TIMESTAMP;
}

export function yushangIsRange(yushangFrom: unknown, yushangTo: unknown): boolean {
  return yushangIsTimestamp(yushangFrom) && yushangIsTimestamp(yushangTo)
    && yushangFrom < yushangTo && yushangTo - yushangFrom <= YUSHANG_MAX_RANGE_MS;
}

function yushangIsRecord(yushangValue: unknown): yushangValue is Record<string, unknown> {
  return typeof yushangValue === "object" && yushangValue !== null && !Array.isArray(yushangValue);
}

function yushangIsText(yushangValue: unknown): yushangValue is string {
  return typeof yushangValue === "string" && yushangValue.length <= YUSHANG_MAX_TEXT && !YUSHANG_NONPRINTING.test(yushangValue);
}

export function yushangDecodeDiagnostics(yushangBytes: Uint8Array): string {
  if (yushangBytes.byteLength > YUSHANG_MAX_BYTES) throw new YushangReplayError("bytes");
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(yushangBytes);
  } catch {
    throw new YushangReplayError("encoding");
  }
}

// JSON.parse keeps the last of duplicate keys. Reject ambiguous evidence rather than silently
// choosing a value. The schema only permits root → event array → event object nesting.
function yushangCheckKeys(yushangText: string) {
  const yushangStack: (Set<string> | null)[] = [];
  for (let yushangOffset = 0; yushangOffset < yushangText.length; yushangOffset += 1) {
    const yushangChar = yushangText[yushangOffset];
    if (yushangChar === "{" || yushangChar === "[") {
      if (yushangStack.length >= 3) throw new YushangReplayError("shape", "nested value");
      yushangStack.push(yushangChar === "{" ? new Set<string>() : null);
    } else if (yushangChar === "}" || yushangChar === "]") {
      yushangStack.pop();
    } else if (yushangChar === '"') {
      const yushangStart = yushangOffset;
      while (yushangText[++yushangOffset] !== '"') {
        if (yushangText[yushangOffset] === "\\") yushangOffset += 1;
      }
      let yushangNext = yushangOffset + 1;
      while (/[ \t\n\r]/u.test(yushangText[yushangNext] ?? "")) yushangNext += 1;
      if (yushangText[yushangNext] === ":") {
        const yushangKeys = yushangStack[yushangStack.length - 1];
        const yushangKey = JSON.parse(yushangText.slice(yushangStart, yushangOffset + 1)) as string;
        if (yushangKeys?.has(yushangKey)) throw new YushangReplayError("shape", "duplicate key");
        yushangKeys?.add(yushangKey);
      }
    }
  }
}

export function yushangParseDiagnostics(yushangText: string): YushangDiagnosticsBundle {
  if (yushangText.length > YUSHANG_MAX_BYTES || new TextEncoder().encode(yushangText).byteLength > YUSHANG_MAX_BYTES) {
    throw new YushangReplayError("bytes");
  }
  let yushangValue: unknown;
  try {
    yushangValue = JSON.parse(yushangText.replace(/^\uFEFF/u, ""));
  } catch {
    // Native JSON parse errors may quote private file content.
    throw new YushangReplayError("json");
  }
  if (!yushangIsRecord(yushangValue) || yushangValue.schema !== YUSHANG_SCHEMA) throw new YushangReplayError("schema");
  if (Object.keys(yushangValue).some((yushangKey) => !YUSHANG_ROOT_KEYS.has(yushangKey))) throw new YushangReplayError("shape", "root");
  if (!yushangIsText(yushangValue.version) || !yushangValue.version.trim()) throw new YushangReplayError("shape", "version");
  if (!yushangIsTimestamp(yushangValue.createdAt)) throw new YushangReplayError("shape", "createdAt");
  if (!yushangIsRange(yushangValue.fromMs, yushangValue.toMs)) throw new YushangReplayError("range");
  if (yushangValue.symbol !== "" && !yushangIsContract(yushangValue.symbol)) throw new YushangReplayError("shape", "symbol");
  if (typeof yushangValue.truncated !== "boolean") throw new YushangReplayError("shape", "truncated");
  const { sections: yushangSections, events: yushangEvents } = yushangValue;
  if (!Array.isArray(yushangSections) || yushangSections.length < 1 || yushangSections.length > YUSHANG_SECTIONS.length
    || yushangSections.some((yushangKind) => !YUSHANG_SECTION_SET.has(yushangKind)) || new Set(yushangSections).size !== yushangSections.length) {
    throw new YushangReplayError("sections");
  }
  if (!Array.isArray(yushangEvents) || yushangEvents.length > YUSHANG_MAX_EVENTS) throw new YushangReplayError("events");
  const yushangRequested = new Set<unknown>(yushangSections);
  const yushangFrom = yushangValue.fromMs as number;
  const yushangTo = yushangValue.toMs as number;
  for (let yushangIndex = 0; yushangIndex < yushangEvents.length; yushangIndex += 1) {
    const yushangEvent: unknown = yushangEvents[yushangIndex];
    const yushangPath = `events[${yushangIndex}]`;
    if (!yushangIsRecord(yushangEvent) || Object.keys(yushangEvent).some((yushangKey) => !YUSHANG_EVENT_KEYS.has(yushangKey))) {
      throw new YushangReplayError("shape", yushangPath);
    }
    if (!yushangRequested.has(yushangEvent.kind)) throw new YushangReplayError("shape", `${yushangPath}.kind`);
    if (!yushangIsTimestamp(yushangEvent.atMs) || yushangEvent.atMs < yushangFrom || yushangEvent.atMs > yushangTo) {
      throw new YushangReplayError("range", `${yushangPath}.atMs`);
    }
    if ("symbol" in yushangEvent && (!yushangIsContract(yushangEvent.symbol) || (yushangValue.symbol && yushangEvent.symbol !== yushangValue.symbol))) {
      throw new YushangReplayError("shape", `${yushangPath}.symbol`);
    }
    if ("environment" in yushangEvent && yushangEvent.environment !== "live" && yushangEvent.environment !== "demo") {
      throw new YushangReplayError("shape", `${yushangPath}.environment`);
    }
    for (const yushangField of YUSHANG_TEXT_FIELDS) {
      if (yushangField in yushangEvent && !yushangIsText(yushangEvent[yushangField])) throw new YushangReplayError("shape", `${yushangPath}.${yushangField}`);
    }
    for (const yushangField of YUSHANG_MONEY_FIELDS) {
      const yushangAmount = yushangEvent[yushangField];
      if (yushangField in yushangEvent && (typeof yushangAmount !== "number" || !Number.isFinite(yushangAmount) || Math.abs(yushangAmount) > Number.MAX_SAFE_INTEGER)) {
        throw new YushangReplayError("shape", `${yushangPath}.${yushangField}`);
      }
    }
    for (const yushangField of YUSHANG_DURATION_FIELDS) {
      const yushangDuration = yushangEvent[yushangField];
      if (yushangField in yushangEvent && (typeof yushangDuration !== "number" || !Number.isFinite(yushangDuration) || yushangDuration < 0 || yushangDuration > Number.MAX_SAFE_INTEGER)) {
        throw new YushangReplayError("shape", `${yushangPath}.${yushangField}`);
      }
    }
    for (const yushangField of YUSHANG_COUNT_FIELDS) {
      const yushangCount = yushangEvent[yushangField];
      if (yushangField in yushangEvent && (typeof yushangCount !== "number" || !Number.isSafeInteger(yushangCount) || yushangCount < 0)) {
        throw new YushangReplayError("shape", `${yushangPath}.${yushangField}`);
      }
    }
    for (const yushangField of YUSHANG_BOOLEAN_FIELDS) {
      if (yushangField in yushangEvent && typeof yushangEvent[yushangField] !== "boolean") throw new YushangReplayError("shape", `${yushangPath}.${yushangField}`);
    }
  }
  yushangCheckKeys(yushangText);
  return yushangValue as YushangDiagnosticsBundle;
}

function yushangMoneyDiffers(yushangLeft: number, yushangRight: number): boolean {
  return Math.abs(yushangLeft - yushangRight) > Math.max(1e-8, 8 * Number.EPSILON * Math.max(Math.abs(yushangLeft), Math.abs(yushangRight)));
}

function yushangKey(yushangEvent: YushangDiagnosticEvent, yushangField: (typeof YUSHANG_LINK_FIELDS)[number]) {
  const yushangId = yushangEvent[yushangField];
  if (!yushangId || !yushangEvent.account || !yushangEvent.environment || !yushangEvent.symbol) return undefined;
  // The producer assigns all four ID columns the same ref-N namespace. Legacy
  // identifiers outside that namespace only match in their original column.
  return JSON.stringify([yushangEvent.account, yushangEvent.environment, yushangEvent.symbol, /^ref-[0-9]+$/u.test(yushangId) ? "ref" : yushangField, yushangId]);
}

function yushangRelatedStep(yushangMatches: readonly number[], yushangIndex: number) {
  let yushangLow = 0;
  let yushangHigh = yushangMatches.length;
  while (yushangLow < yushangHigh) {
    const yushangMiddle = Math.floor((yushangLow + yushangHigh) / 2);
    if (yushangMatches[yushangMiddle] < yushangIndex) yushangLow = yushangMiddle + 1;
    else yushangHigh = yushangMiddle;
  }
  return yushangMatches[yushangLow - 1] ?? yushangMatches[yushangLow];
}

function yushangToken(yushangValue: string | undefined) {
  return yushangValue?.trim().toLowerCase().replace(/[- ]/gu, "_") ?? "";
}

export function yushangBuildReplay(yushangBundle: YushangDiagnosticsBundle): YushangReplay {
  const yushangOrdered = [...yushangBundle.events].sort((yushangA, yushangB) => yushangA.atMs - yushangB.atMs);
  const yushangEvidence = new Map<string, number[]>();
  yushangOrdered.forEach((yushangEvent, yushangOffset) => {
    if (yushangEvent.kind !== "attempt" && yushangEvent.kind !== "order") return;
    for (const yushangField of YUSHANG_LINK_FIELDS) {
      const yushangIdentity = yushangKey(yushangEvent, yushangField);
      if (yushangIdentity === undefined) continue;
      const yushangMatches = yushangEvidence.get(yushangIdentity);
      if (yushangMatches) yushangMatches.push(yushangOffset + 1);
      else yushangEvidence.set(yushangIdentity, [yushangOffset + 1]);
    }
  });
  const yushangFindingSteps: number[] = [];
  let yushangCheckCount = 0;
  let yushangCoverageCount = 0;
  const yushangSteps = yushangOrdered.map((yushangEvent, yushangOffset): YushangReplayStep => {
    const yushangIndex = yushangOffset + 1;
    const yushangFindings: YushangReplayFinding[] = [];
    const yushangUnrecorded = new Set<keyof YushangDiagnosticEvent>();
    const yushangOp = yushangToken(yushangEvent.op);
    const yushangStatus = yushangToken(yushangEvent.status);
    const yushangKind = yushangEvent.kind;

    if (yushangKind === "fill" && YUSHANG_ATTRIBUTION_FIELDS.every((yushangField) => !yushangEvent[yushangField])) {
      // Identity match only in the same known scope. No time/price heuristics or inferred attribution.
      let yushangRelated: number | undefined;
      for (const yushangField of YUSHANG_LINK_FIELDS) {
        const yushangIdentity = yushangKey(yushangEvent, yushangField);
        const yushangMatches = yushangIdentity === undefined ? undefined : yushangEvidence.get(yushangIdentity);
        if (!yushangMatches) continue;
        const yushangMatch = yushangRelatedStep(yushangMatches, yushangIndex);
        if (yushangMatch < yushangIndex) {
          yushangRelated = yushangRelated === undefined || yushangRelated > yushangIndex ? yushangMatch : Math.max(yushangRelated, yushangMatch);
        } else if (yushangRelated === undefined || yushangRelated > yushangIndex) {
          yushangRelated = Math.min(yushangRelated ?? yushangMatch, yushangMatch);
        }
      }
      yushangFindings.push({ code: "attribution_unrecorded", level: "coverage", fields: YUSHANG_ATTRIBUTION_FIELDS, relatedStep: yushangRelated });
    }
    if (yushangKind === "order" || yushangKind === "attempt") {
      if (YUSHANG_AMENDMENTS.has(yushangOp)) {
        if (yushangOp === "amend_order" && yushangEvent.attached) {
          yushangFindings.push({ code: "amend_attachment", level: "check", fields: ["op", "client", "transport"] });
        }
        if (["unknown", "reconciling", "blocked", "submitting"].includes(yushangStatus)) {
          yushangFindings.push({ code: "amend_unconfirmed", level: "check", fields: ["status", "transport"] });
        } else if (yushangStatus === "rejected") yushangFindings.push({ code: "amend_rejected", level: "check" });
        else if (YUSHANG_FAILURE_STATES.has(yushangStatus)) yushangFindings.push({ code: "amend_failed", level: "check" });
        else if (!yushangStatus) yushangUnrecorded.add("status");
      }
    }

    const { pnl: yushangPnl, fee: yushangFee, net: yushangNet, officialNet: yushangOfficial } = yushangEvent;
    const yushangClosing = yushangKind === "episode" || yushangKind === "review" || (yushangKind === "fill" && yushangEvent.closing === true);
    if (yushangClosing && yushangEvent.closing !== false) {
      if (yushangPnl === undefined) yushangUnrecorded.add("pnl");
      if (yushangFee === undefined) yushangUnrecorded.add("fee");
      if (yushangKind !== "fill" && yushangNet === undefined) yushangUnrecorded.add("net");
      if (yushangFee !== undefined && yushangFee !== 0 && (
        (yushangNet !== undefined && !yushangMoneyDiffers(yushangNet, yushangFee))
        || (yushangNet === undefined && yushangPnl === 0 && !yushangEvent.funding && !yushangEvent.penalty)
      )) yushangFindings.push({ code: "fee_only", level: "check" });
    }
    if (yushangOfficial !== undefined && yushangNet !== undefined && yushangMoneyDiffers(yushangNet, yushangOfficial)) {
      yushangFindings.push({ code: "net_official_difference", level: "check", actual: yushangNet, expected: yushangOfficial, difference: yushangNet - yushangOfficial });
    }
    if (yushangNet !== undefined && yushangClosing && yushangEvent.closing !== false) {
      const yushangParts = YUSHANG_ACCOUNTING_COMPONENTS.map((yushangField) => yushangEvent[yushangField]);
      if (yushangParts.every((yushangPart): yushangPart is number => yushangPart !== undefined)) {
        const yushangSum = yushangParts.reduce((yushangTotal, yushangPart) => yushangTotal + yushangPart, 0);
        if (yushangMoneyDiffers(yushangNet, yushangSum)) yushangFindings.push({ code: "net_components_difference", level: "check", actual: yushangNet, expected: yushangSum, difference: yushangNet - yushangSum });
      } else if (yushangKind !== "fill") {
        for (const yushangField of YUSHANG_ACCOUNTING_COMPONENTS) {
          if (yushangEvent[yushangField] === undefined) yushangUnrecorded.add(yushangField);
        }
      }
    }

    if (yushangKind === "kline") {
      const yushangMeasured = YUSHANG_DURATION_FIELDS.filter((yushangField) => yushangEvent[yushangField] !== undefined);
      if (yushangMeasured.length) yushangFindings.push({ code: "startup_timing", level: "observed", fields: yushangMeasured });
      else yushangUnrecorded.add("elapsedMs");
      if (YUSHANG_FAILURE_STATES.has(yushangStatus)) yushangFindings.push({ code: "startup_failed", level: "check" });
      if ((yushangEvent.missing ?? 0) > 0 || (yushangEvent.invalid ?? 0) > 0) {
        const yushangRecorded = (["missing", "invalid"] as const).filter((yushangField) => yushangEvent[yushangField] !== undefined);
        yushangFindings.push({ code: "kline_gaps", level: "check", fields: yushangRecorded });
      }
    }

    if (yushangUnrecorded.size) yushangFindings.push({ code: "fields_unrecorded", level: "coverage", fields: [...yushangUnrecorded] });
    if (yushangFindings.length) yushangFindingSteps.push(yushangIndex);
    yushangCheckCount += yushangFindings.filter((yushangFinding) => yushangFinding.level === "check").length;
    yushangCoverageCount += yushangFindings.filter((yushangFinding) => yushangFinding.level === "coverage").length;
    return { index: yushangIndex, event: yushangEvent, findings: yushangFindings };
  });
  return { bundle: yushangBundle, steps: yushangSteps, findingSteps: yushangFindingSteps, checkCount: yushangCheckCount, coverageCount: yushangCoverageCount };
}
