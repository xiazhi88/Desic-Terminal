import type { KlineSyncReport } from "../types";

export function yushangComplete(yushangReport: KlineSyncReport) {
  return yushangReport.status === "complete" && yushangReport.missing === 0 && yushangReport.invalid === 0
    && Number.isSafeInteger(yushangReport.expected) && yushangReport.expected > 0
    && yushangReport.existing === yushangReport.expected;
}

/** A nonempty response is not sufficient: every requested series must be present exactly once. */
export function yushangMissingSeries(yushangSymbols: string[], yushangIntervals: string[], yushangReports: KlineSyncReport[]) {
  const yushangKeys = new Set(yushangSymbols.flatMap(yushangSymbol => yushangIntervals.map(yushangBar => `${yushangSymbol} ${yushangBar}`)));
  const yushangUnexpected: string[] = [];
  for (const yushangReport of yushangReports) {
    const yushangKey = `${yushangReport.symbol} ${yushangReport.interval}`;
    if (!yushangKeys.delete(yushangKey)) yushangUnexpected.push(yushangKey);
  }
  return [...yushangKeys, ...yushangUnexpected];
}
