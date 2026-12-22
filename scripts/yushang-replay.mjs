import { constants as yushangFsConstants } from "node:fs";
import { open as yushangOpen } from "node:fs/promises";
import {
  YUSHANG_MAX_BYTES,
  YUSHANG_MAX_EVENTS,
  YushangReplayError,
  yushangBuildReplay,
  yushangDecodeDiagnostics,
  yushangParseDiagnostics,
} from "../src/lib/yushangReplay.ts";

const YUSHANG_USAGE = `Usage: node --experimental-strip-types scripts/yushang-replay.mjs [--findings | --step N] [--json] <file.json | ->
Read one local UTF-8 diagnostics bundle (or stdin with -); no app, network or trade commands.
Limits: ${YUSHANG_MAX_BYTES} bytes, ${YUSHANG_MAX_EVENTS} events. Same-timestamp events retain input order.
  --findings  Show only steps with checks, measured observations, or evidence gaps
  --step N    Inspect one 1-based step in chronological order
  --json      Emit machine-readable replay evidence`;

function yushangGetOptions(yushangArgs) {
  let yushangFile;
  let yushangStep;
  let yushangFindings = false;
  let yushangJson = false;
  let yushangEndFlags = false;
  for (let yushangIndex = 0; yushangIndex < yushangArgs.length; yushangIndex += 1) {
    const yushangArg = yushangArgs[yushangIndex];
    if (!yushangEndFlags && yushangArg === "--") yushangEndFlags = true;
    else if (!yushangEndFlags && yushangArg === "--step" && yushangStep === undefined) {
      const yushangStepArg = yushangArgs[++yushangIndex];
      if (!/^[1-9][0-9]{0,4}$/u.test(yushangStepArg ?? "")) throw new Error("usage");
      yushangStep = Number(yushangStepArg);
    } else if (!yushangEndFlags && yushangArg === "--findings" && !yushangFindings) yushangFindings = true;
    else if (!yushangEndFlags && yushangArg === "--json" && !yushangJson) yushangJson = true;
    else if (!yushangFile && (yushangEndFlags || yushangArg === "-" || !yushangArg.startsWith("-"))) yushangFile = yushangArg;
    else throw new Error("usage");
  }
  if (!yushangFile || (yushangFindings && yushangStep !== undefined)) throw new Error("usage");
  return { file: yushangFile, step: yushangStep, findings: yushangFindings, json: yushangJson };
}

async function yushangReadFile(yushangFile) {
  if (yushangFile === "-") {
    const yushangChunks = [];
    let yushangSize = 0;
    for await (const yushangChunk of process.stdin) {
      yushangSize += yushangChunk.byteLength;
      if (yushangSize > YUSHANG_MAX_BYTES) throw new YushangReplayError("bytes");
      yushangChunks.push(yushangChunk);
    }
    return Buffer.concat(yushangChunks, yushangSize);
  }
  // Nonblocking open avoids waiting on a named pipe before verifying the handle.
  const yushangHandle = await yushangOpen(yushangFile, yushangFsConstants.O_RDONLY | (yushangFsConstants.O_NONBLOCK ?? 0));
  try {
    const yushangStat = await yushangHandle.stat();
    if (!yushangStat.isFile()) throw new Error("not_file");
    if (yushangStat.size > YUSHANG_MAX_BYTES) throw new YushangReplayError("bytes");
    const yushangBuffer = Buffer.alloc(YUSHANG_MAX_BYTES + 1);
    let yushangLength = 0;
    while (yushangLength < yushangBuffer.byteLength) {
      const { bytesRead: yushangRead } = await yushangHandle.read(yushangBuffer, yushangLength, yushangBuffer.byteLength - yushangLength);
      if (!yushangRead) break;
      yushangLength += yushangRead;
    }
    if (yushangLength > YUSHANG_MAX_BYTES) throw new YushangReplayError("bytes");
    return yushangBuffer.subarray(0, yushangLength);
  } finally {
    await yushangHandle.close();
  }
}

export async function yushangRunCli(yushangArgs) {
  if (yushangArgs.length === 1 && ["--help", "-h"].includes(yushangArgs[0])) {
    process.stdout.write(`${YUSHANG_USAGE}\n`);
    return 0;
  }
  try {
    const yushangOptions = yushangGetOptions(yushangArgs);
    const yushangReplay = yushangBuildReplay(yushangParseDiagnostics(yushangDecodeDiagnostics(await yushangReadFile(yushangOptions.file))));
    const { events: yushangEvents, ...yushangMetadata } = yushangReplay.bundle;
    if (yushangOptions.step !== undefined && yushangOptions.step > yushangReplay.steps.length) throw new Error("step_out_of_range");
    const yushangSteps = yushangOptions.step !== undefined ? [yushangReplay.steps[yushangOptions.step - 1]]
      : yushangOptions.findings ? yushangReplay.findingSteps.map((yushangIndex) => yushangReplay.steps[yushangIndex - 1]) : yushangReplay.steps;
    const yushangSummary = { eventCount: yushangEvents.length, checkCount: yushangReplay.checkCount, coverageCount: yushangReplay.coverageCount };
    if (yushangOptions.json) {
      process.stdout.write(`${JSON.stringify({ ...yushangMetadata, ...yushangSummary, steps: yushangSteps }, null, 2)}\n`);
    } else {
      const yushangFrom = new Date(yushangMetadata.fromMs).toISOString();
      const yushangTo = new Date(yushangMetadata.toMs).toISOString();
      const yushangLines = [
        `${yushangMetadata.schema}  ${yushangFrom} — ${yushangTo}  ${yushangMetadata.symbol || "all contracts"}`,
        `${yushangSummary.eventCount} events · ${yushangSummary.checkCount} checks · ${yushangSummary.coverageCount} evidence gaps`,
        "Read-only observations. Missing context is not zero and does not establish exchange causation.",
      ];
      if (yushangMetadata.truncated) yushangLines.push("Bundle is truncated; the selected range is not fully covered.");
      if (!yushangSteps.length) yushangLines.push(yushangOptions.findings ? "No findings in this bundle." : "No events in this bundle.");
      for (const yushangStep of yushangSteps) {
        const yushangEvent = yushangStep.event;
        yushangLines.push(`\n#${yushangStep.index} ${new Date(yushangEvent.atMs).toISOString()} ${yushangEvent.kind}${yushangEvent.symbol ? ` ${yushangEvent.symbol}` : ""}`);
        yushangLines.push(JSON.stringify(yushangEvent));
        for (const yushangFinding of yushangStep.findings) yushangLines.push(`  ${JSON.stringify(yushangFinding)}`);
      }
      process.stdout.write(`${yushangLines.join("\n")}\n`);
    }
    return 0;
  } catch (yushangError) {
    if (yushangError instanceof YushangReplayError) process.stderr.write(`Invalid diagnostics: ${yushangError.message}\n`);
    else if (yushangError instanceof Error && yushangError.message === "usage") process.stderr.write(`${YUSHANG_USAGE}\n`);
    else if (yushangError instanceof Error && yushangError.message === "step_out_of_range") process.stderr.write("Step is outside the event timeline.\n");
    else process.stderr.write("Could not read one local diagnostics file or stdin.\n");
    return 1;
  }
}

if (import.meta.main) process.exitCode = await yushangRunCli(process.argv.slice(2));
