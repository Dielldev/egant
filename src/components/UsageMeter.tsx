import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { AlertTriangle, RefreshCw } from "lucide-react";
import { shouldOpenLeftward, shouldOpenUpward } from "../lib/popover";
import {
  contextFraction,
  contextWindow,
  formatCost,
  formatTokens,
} from "../lib/transcript";
import type {
  AntigravityBucket,
  AntigravityUsage,
  ClaudeUsage,
  CodexUsage,
  OpencodeUsageStats,
  SessionUsage,
} from "../lib/types";
import {
  formatResetIn,
  hasUsageData,
  isUsageCritical,
  roundPercent,
} from "../lib/usageLimits";
import { useNow } from "./useNow";
import { useEgant } from "../store";

interface NormalizedLimit {
  key: string;
  label: string;
  group?: string;
  shortLabel?: "5h" | "Wk";
  percent: number;
  resetsAt: string | number | null;
  subtext?: string | null;
}

function codexLabel(seconds: number | null): { label: string; shortLabel?: "5h" | "Wk" } {
  if (seconds == null || seconds <= 0) return { label: "Usage limit" };
  if (seconds <= 6 * 3600) return { label: "5-hour limit", shortLabel: "5h" };
  if (seconds <= 8 * 86400) return { label: "Weekly limit", shortLabel: "Wk" };
  return { label: `${Math.round(seconds / 86400)}-day limit` };
}

function bucketWindowKind(bucket: AntigravityBucket): "5h" | "Wk" | undefined {
  const lower = `${bucket.window} ${bucket.id} ${bucket.name}`.toLowerCase();
  if (lower.includes("5h") || lower.includes("five") || lower.includes("5-hour") || lower.includes("5 hour")) {
    return "5h";
  }
  if (lower.includes("weekly") || lower.includes("7d") || lower.includes("seven_day")) {
    return "Wk";
  }
  return undefined;
}

function bucketWindowLabel(bucket: AntigravityBucket, kind?: "5h" | "Wk"): string {
  if (kind === "5h") return "5-hour limit";
  if (kind === "Wk") return "Weekly limit";
  return bucket.name.replace(/\s*Remaining$/i, "").trim() || "Quota limit";
}

function isAntigravityThirdPartyModel(model?: string | null): boolean {
  if (!model) return false;
  const lower = model.toLowerCase();
  return lower.startsWith("claude") || lower.startsWith("gpt");
}

function bucketMatchesActiveModel(bucket: AntigravityBucket, model?: string | null): boolean {
  const thirdParty = isAntigravityThirdPartyModel(model);
  const idLower = bucket.id.toLowerCase();
  const groupLower = bucket.group.toLowerCase();
  const is3pBucket =
    idLower.startsWith("3p") || groupLower.includes("claude") || groupLower.includes("gpt");
  return thirdParty ? is3pBucket : !is3pBucket;
}

function buildPlanLimits(
  claudeUsage: ClaudeUsage | null,
  codexUsage: CodexUsage | null | undefined,
  antigravityUsage: AntigravityUsage | null | undefined,
  model?: string | null,
): { all: NormalizedLimit[]; primaryFiveHour?: NormalizedLimit; primaryWeekly?: NormalizedLimit } {
  const limits: NormalizedLimit[] = [];
  if (claudeUsage) {
    if (claudeUsage.fiveHour) {
      limits.push({
        key: "claude-5h",
        label: "5-hour limit",
        shortLabel: "5h",
        percent: roundPercent(claudeUsage.fiveHour),
        resetsAt: claudeUsage.fiveHour.resetsAt,
      });
    }
    if (claudeUsage.sevenDay) {
      limits.push({
        key: "claude-7d",
        label: "Weekly limit",
        shortLabel: "Wk",
        percent: roundPercent(claudeUsage.sevenDay),
        resetsAt: claudeUsage.sevenDay.resetsAt,
      });
    }
    if (claudeUsage.sevenDaySonnet) {
      limits.push({
        key: "claude-sonnet",
        label: "Weekly (Sonnet)",
        percent: roundPercent(claudeUsage.sevenDaySonnet),
        resetsAt: claudeUsage.sevenDaySonnet.resetsAt,
      });
    }
  }
  if (codexUsage) {
    if (codexUsage.primary) {
      const meta = codexLabel(codexUsage.primary.windowSeconds);
      limits.push({
        key: "codex-primary",
        label: meta.label,
        shortLabel: meta.shortLabel,
        percent: Math.min(100, Math.max(0, Math.round(codexUsage.primary.usedPercent))),
        resetsAt: codexUsage.primary.resetsAtEpoch,
        subtext: codexUsage.plan ? `ChatGPT ${codexUsage.plan}` : null,
      });
    }
    if (codexUsage.secondary) {
      const meta = codexLabel(codexUsage.secondary.windowSeconds);
      limits.push({
        key: "codex-secondary",
        label: meta.label,
        shortLabel: meta.shortLabel,
        percent: Math.min(100, Math.max(0, Math.round(codexUsage.secondary.usedPercent))),
        resetsAt: codexUsage.secondary.resetsAtEpoch,
      });
    }
  }
  if (antigravityUsage) {
    if (antigravityUsage.buckets.length > 0) {
      // Put the group matching the active session's model first (e.g. Gemini
      // Models for Gemini 4, Claude and GPT models for Claude Opus 5.5).
      const ordered = [...antigravityUsage.buckets].sort((a, b) => {
        const aMatch = bucketMatchesActiveModel(a, model) ? 0 : 1;
        const bMatch = bucketMatchesActiveModel(b, model) ? 0 : 1;
        return aMatch - bMatch;
      });
      for (const bucket of ordered) {
        const kind = bucketWindowKind(bucket);
        limits.push({
          key: `agy-${bucket.id || `${bucket.group}-${bucket.name}`}`,
          group: bucket.group && bucket.group !== "Antigravity" ? bucket.group : undefined,
          label: bucketWindowLabel(bucket, kind),
          shortLabel: kind,
          percent: Math.min(100, Math.max(0, Math.round(bucket.usedPercent))),
          resetsAt: bucket.resetsAt,
        });
      }
      // Pick the active model group's 5h and weekly limits for the inline footer pills.
      const activeGroup = ordered[0]?.group;
      const activeLimits = activeGroup
        ? limits.filter((l) => l.group === activeGroup)
        : limits;
      return {
        all: limits,
        primaryFiveHour:
          activeLimits.find((l) => l.shortLabel === "5h") ??
          limits.find((l) => l.shortLabel === "5h"),
        primaryWeekly:
          activeLimits.find((l) => l.shortLabel === "Wk") ??
          limits.find((l) => l.shortLabel === "Wk"),
      };
    }
    if (antigravityUsage.fiveHour) {
      limits.push({
        key: "agy-5h",
        label: "5-hour limit",
        shortLabel: "5h",
        percent: roundPercent(antigravityUsage.fiveHour),
        resetsAt: antigravityUsage.fiveHour.resetsAt,
      });
    }
    if (antigravityUsage.weekly) {
      limits.push({
        key: "agy-weekly",
        label: "Weekly limit",
        shortLabel: "Wk",
        percent: roundPercent(antigravityUsage.weekly),
        resetsAt: antigravityUsage.weekly.resetsAt,
      });
    }
  }
  return {
    all: limits,
    primaryFiveHour: limits.find((l) => l.shortLabel === "5h"),
    primaryWeekly: limits.find((l) => l.shortLabel === "Wk"),
  };
}

function pillTone(percent: number): string {
  if (isUsageCritical(percent)) return "text-[var(--danger)]";
  if (percent >= 75) return "text-[var(--attention)]";
  return "text-[var(--faint)]";
}

function barTone(percent: number): string {
  if (isUsageCritical(percent)) return "bg-[var(--danger)]";
  if (percent >= 75) return "bg-[var(--attention)]";
  return "bg-[var(--muted)]";
}

export function UsageMeter({
  usage,
  costUsd,
  claudeUsage,
  codexUsage,
  antigravityUsage,
  opencodeUsage,
  showPercent,
  modelWindow,
  model,
  onRefresh,
}: {
  usage: SessionUsage;
  costUsd: number;
  /** `null` for a non-Claude session, or before the first fetch lands. */
  claudeUsage: ClaudeUsage | null;
  /** `null` for a non-Codex session, or before the first fetch lands. */
  codexUsage?: CodexUsage | null;
  /** `null` for a non-Antigravity session, or before the first fetch lands. */
  antigravityUsage?: AntigravityUsage | null;
  /** OpenCode usage and quota status if OpenCode is active. */
  opencodeUsage?: OpencodeUsageStats | null;
  /** Prints the ring's figure beside it — the composer's footer, where the
   * meter sits alone and has the room to say what it's showing. */
  showPercent?: boolean;
  /** The catalog's window for the running model — what the reading is
   * measured against until (and unless) the backend names the real one. */
  modelWindow?: number;
  /** Active model id, so multi-group providers (Antigravity) highlight the
   * quota bucket that actually applies to this conversation. */
  model?: string | null;
  /** Explicit refresh action for the popover's refresh button. */
  onRefresh?: () => Promise<void> | void;
}) {
  const [open, setOpen] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [openUpward, setOpenUpward] = useState(true);
  const [openLeftward, setOpenLeftward] = useState(false);
  const [anchor, setAnchor] = useState<{
    top: number;
    bottom: number;
    left: number;
    right: number;
  } | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const now = useNow(30_000);
  const openSettings = useEgant((s) => s.openSettings);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (
        rootRef.current?.contains(target) ||
        menuRef.current?.contains(target)
      )
        return;
      setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey);
    };
  }, [open]);

  const {
    all: planLimits,
    primaryFiveHour: fiveHourLimit,
    primaryWeekly: weeklyLimit,
  } = buildPlanLimits(claudeUsage, codexUsage, antigravityUsage, model);
  const hasContext = usage.totalTokens > 0 || usage.contextTokens > 0;
  const hasLimits = hasUsageData(claudeUsage) || planLimits.length > 0;
  const hasOpencode = Boolean(opencodeUsage?.installed);
  if (!hasContext && !hasLimits && !hasOpencode) return null;

  const contextFractionValue = hasContext ? contextFraction(usage, modelWindow ?? 0) : 0;
  const contextPercent = hasContext
    ? Math.max(1, Math.round(contextFractionValue * 100))
    : null;
  const window_ = contextWindow(usage, modelWindow ?? 0);

  const primaryGroupLimits = [fiveHourLimit, weeklyLimit].filter(
    (l): l is NormalizedLimit => l != null,
  );
  const limitsWorst =
    primaryGroupLimits.length > 0
      ? Math.max(...primaryGroupLimits.map((l) => l.percent))
      : planLimits.length > 0
        ? Math.max(...planLimits.map((l) => l.percent))
        : null;

  const ringPercent = contextPercent ?? limitsWorst ?? (opencodeUsage?.freeLimitReached ? 100 : 0);
  const radius = 5;
  const circumference = 2 * Math.PI * radius;

  // Group multi-group limits (Antigravity: Gemini Models / Claude and GPT models)
  // while keeping single-group providers (Claude, Codex) flat.
  const distinctGroups = Array.from(
    new Set(planLimits.map((l) => l.group).filter((g): g is string => Boolean(g))),
  );
  const groupedLimits =
    distinctGroups.length > 0
      ? distinctGroups.map((group) => ({
          group,
          items: planLimits.filter((l) => l.group === group),
        }))
      : null;

  const handleRefresh = async () => {
    if (!onRefresh || refreshing) return;
    setRefreshing(true);
    try {
      await onRefresh();
    } finally {
      setRefreshing(false);
    }
  };

  return (
    <div ref={rootRef} className="relative shrink-0">
      <button
        type="button"
        title={
          contextPercent != null
            ? `${usage.contextTokens.toLocaleString()} of ${window_.toLocaleString()} tokens in context`
            : opencodeUsage
              ? opencodeUsage.freeLimitReached
                ? "OpenCode — Free usage limit reached"
                : "OpenCode usage and statistics"
              : "Plan usage — click for reset times"
        }
        onClick={() => {
          if (!open) {
            const rect = rootRef.current?.getBoundingClientRect();
            if (rect) {
              setAnchor({
                top: rect.top,
                bottom: rect.bottom,
                left: rect.left,
                right: rect.right,
              });
            }
            setOpenUpward(shouldOpenUpward(rootRef, 320));
            setOpenLeftward(shouldOpenLeftward(rootRef, 276));
          }
          setOpen((o) => !o);
        }}
        className={`flex cursor-pointer items-center rounded-full py-0.5 hover:bg-[var(--hover)] hover:text-[var(--ink)] ${
          showPercent
            ? "gap-1.5 px-1.5 text-[13px] text-[var(--muted)]"
            : "px-1 text-[11px] text-[var(--faint)]"
        }`}
      >
        <svg
          width={showPercent ? 15 : 13}
          height={showPercent ? 15 : 13}
          viewBox="0 0 13 13"
          className="shrink-0"
        >
          <circle
            cx="6.5"
            cy="6.5"
            r={radius}
            fill="none"
            stroke="currentColor"
            strokeWidth="1.5"
            opacity="0.3"
          />
          {/* Rotated so the arc starts at twelve o'clock rather than three. */}
          <circle
            cx="6.5"
            cy="6.5"
            r={radius}
            fill="none"
            stroke="currentColor"
            strokeWidth="1.5"
            strokeLinecap="round"
            strokeDasharray={`${((ringPercent / 100) * circumference).toFixed(2)} ${circumference.toFixed(2)}`}
            transform="rotate(-90 6.5 6.5)"
          />
        </svg>
        {showPercent && (
          <span className="flex items-center gap-1.5 tabular-nums whitespace-nowrap">
            {contextPercent != null && <span>{contextPercent}%</span>}
            {fiveHourLimit != null && (
              <span className={`text-[11.5px] ${pillTone(fiveHourLimit.percent)}`}>
                {contextPercent != null ? "· " : ""}5h {fiveHourLimit.percent}%
              </span>
            )}
            {weeklyLimit != null && (
              <span className={`text-[11.5px] ${pillTone(weeklyLimit.percent)}`}>
                {contextPercent != null || fiveHourLimit != null ? "· " : ""}Wk{" "}
                {weeklyLimit.percent}%
              </span>
            )}
            {contextPercent == null &&
              fiveHourLimit == null &&
              weeklyLimit == null && (
                <span>{ringPercent}%</span>
              )}
          </span>
        )}
      </button>
      {open &&
        anchor &&
        createPortal(
          <>
            <div
              className="fixed inset-0 z-40 cursor-default"
              onClick={() => setOpen(false)}
            />
            <div
              ref={menuRef}
              style={{
                position: "fixed",
                width: 276,
                transformOrigin: `${openUpward ? "bottom" : "top"} ${openLeftward ? "right" : "left"}`,
                ...(openUpward
                  ? { bottom: window.innerHeight - anchor.top + 8 }
                  : { top: anchor.bottom + 8 }),
                ...(openLeftward
                  ? { right: window.innerWidth - anchor.right }
                  : { left: anchor.left }),
              }}
              className={`menu z-50 rounded-xl p-3 text-xs ${
                openUpward ? "menu-pop-up" : "menu-pop"
              }`}
            >
              {contextPercent != null && (
                <>
                  <div className="mb-2 flex items-baseline justify-between gap-2">
                    <span className="font-medium text-[var(--ink)]">
                      Context window
                    </span>
                    <span className="tabular-nums text-[var(--muted)]">
                      {formatTokens(usage.contextTokens)} /{" "}
                      {formatTokens(window_)} ({contextPercent}%)
                    </span>
                  </div>
                  <div className="h-1.5 w-full overflow-hidden rounded-full bg-[var(--bubble)]">
                    <div
                      className={`h-full rounded-full ${barTone(contextPercent)}`}
                      style={{ width: `${contextPercent}%` }}
                    />
                  </div>
                </>
              )}

              {hasLimits && (
                <div
                  className={
                    contextPercent != null
                      ? "mt-3 border-t border-[var(--border)] pt-3"
                      : ""
                  }
                >
                  <div className="mb-2 flex items-center justify-between gap-2">
                    <span className="font-medium text-[var(--ink)]">
                      Plan usage limits
                    </span>
                    {onRefresh && (
                      <button
                        type="button"
                        title="Refresh usage limits"
                        onClick={() => void handleRefresh()}
                        disabled={refreshing}
                        className="flex cursor-pointer items-center rounded p-1 text-[var(--faint)] hover:bg-[var(--hover)] hover:text-[var(--ink)] disabled:opacity-50"
                      >
                        <RefreshCw size={11} className={refreshing ? "animate-spin" : ""} />
                      </button>
                    )}
                  </div>
                  {groupedLimits ? (
                    <div className="space-y-3">
                      {groupedLimits.map((section, gIdx) => (
                        <div
                          key={section.group}
                          className={
                            gIdx > 0 ? "border-t border-[var(--border)] pt-2.5" : ""
                          }
                        >
                          <div className="mb-1.5 flex items-center justify-between gap-2">
                            <span className="text-[11px] font-medium text-[var(--muted)] truncate">
                              {section.group}
                            </span>
                            {gIdx === 0 && groupedLimits.length > 1 && (
                              <span className="rounded bg-[var(--bubble)] px-1.5 py-0.5 text-[9.5px] font-medium text-[var(--muted)]">
                                Active
                              </span>
                            )}
                          </div>
                          {section.items.map((limit, idx) => (
                            <LimitRow
                              key={limit.key}
                              label={limit.label}
                              percent={limit.percent}
                              resetsAt={limit.resetsAt}
                              subtext={limit.subtext}
                              now={now}
                              spaced={idx > 0}
                            />
                          ))}
                        </div>
                      ))}
                    </div>
                  ) : (
                    planLimits.map((limit, idx) => (
                      <LimitRow
                        key={limit.key}
                        label={limit.label}
                        percent={limit.percent}
                        resetsAt={limit.resetsAt}
                        subtext={limit.subtext}
                        now={now}
                        spaced={idx > 0}
                      />
                    ))
                  )}
                </div>
              )}

              {opencodeUsage && (
                <div
                  className={
                    contextPercent != null || hasLimits
                      ? "mt-3 border-t border-[var(--border)] pt-3"
                      : ""
                  }
                >
                  <div className="mb-2 flex items-center justify-between">
                    <span className="font-medium text-[var(--ink)]">
                      OpenCode usage &amp; quota
                    </span>
                    <span className="text-[10px] text-[var(--faint)]">opencode.db</span>
                  </div>
                  {opencodeUsage.freeLimitReached ? (
                    <div className="mb-2 rounded-md border border-[var(--border)] bg-[var(--hover)] p-2 text-[11px] text-[var(--ink)]">
                      <div className="font-semibold text-[var(--ink)] flex items-center gap-1">
                        <AlertTriangle size={12} className="text-[var(--muted)]" /> Free tier limit reached
                      </div>
                      <div className="text-[10px] text-[var(--muted)] mt-0.5">
                        Free tier quota is exhausted. Subscribe or add keys.
                      </div>
                    </div>
                  ) : opencodeUsage.hasAuth ? (
                    <div className="mb-2 text-[11px] text-[var(--muted)]">
                      Provider account active
                    </div>
                  ) : (
                    <div className="mb-2 text-[11px] text-[var(--muted)]">
                      OpenCode Zen free tier active
                    </div>
                  )}
                  <StatRow
                    label="Sessions"
                    value={opencodeUsage.totalSessions.toLocaleString()}
                  />
                  <StatRow
                    label="Messages"
                    value={opencodeUsage.totalMessages.toLocaleString()}
                  />
                  <StatRow
                    label="Lifetime tokens"
                    value={formatTokens(opencodeUsage.totalTokens)}
                  />
                </div>
              )}

              {hasContext && (
                <div
                  className={
                    contextPercent != null || hasLimits
                      ? "mt-3 border-t border-[var(--border)] pt-3"
                      : ""
                  }
                >
                  <div className="mb-1.5 font-medium text-[var(--ink)]">
                    This session
                    <span className="ml-1.5 font-normal text-[var(--faint)]">
                      {usage.turns} {usage.turns === 1 ? "turn" : "turns"}
                    </span>
                  </div>
                  <StatRow
                    label="Input"
                    value={formatTokens(usage.inputTokens)}
                  />
                  <StatRow
                    label="Output"
                    value={formatTokens(usage.outputTokens)}
                  />
                  {usage.cacheCreationTokens > 0 && (
                    <StatRow
                      label="Cache write"
                      value={formatTokens(usage.cacheCreationTokens)}
                    />
                  )}
                  <StatRow
                    label="Cache read"
                    value={formatTokens(usage.cacheReadTokens)}
                  />
                  <div className="mt-1.5 border-t border-[var(--border)] pt-1.5">
                    <StatRow
                      label="Total"
                      value={formatTokens(usage.totalTokens)}
                      strong
                    />
                    {costUsd > 0 && (
                      <StatRow
                        label="Cost"
                        value={formatCost(costUsd)}
                        strong
                      />
                    )}
                  </div>
                </div>
              )}

              <div className="mt-3 border-t border-[var(--border)] pt-2 text-center">
                <button
                  type="button"
                  onClick={() => {
                    setOpen(false);
                    openSettings("usage");
                  }}
                  className="w-full cursor-pointer rounded-md py-1 text-[11px] font-medium text-[var(--muted)] hover:bg-[var(--hover)] hover:text-[var(--ink)] transition-colors"
                >
                  View full usage in settings →
                </button>
              </div>
            </div>
          </>,
          document.body,
        )}
    </div>
  );
}

function LimitRow({
  label,
  percent,
  resetsAt,
  subtext,
  now,
  spaced,
}: {
  label: string;
  percent: number;
  resetsAt: string | number | null;
  subtext?: string | null;
  now: number;
  spaced?: boolean;
}) {
  const resetLabel = formatResetIn(resetsAt, now);
  return (
    <div className={spaced ? "mt-2.5" : ""}>
      <div className="flex items-baseline justify-between gap-2">
        <span className="text-[var(--muted)] truncate">{label}</span>
        <span className="font-medium text-[var(--ink)] tabular-nums shrink-0">
          {percent}%
        </span>
      </div>
      <div className="mt-1 h-1.5 w-full overflow-hidden rounded-full bg-[var(--bubble)]">
        <div
          className={`h-full rounded-full transition-all duration-300 ${barTone(percent)}`}
          style={{ width: `${percent}%` }}
        />
      </div>
      {(resetLabel || subtext) && (
        <div className="mt-1 text-[10.5px] text-[var(--faint)] truncate">
          {resetLabel || subtext}
        </div>
      )}
    </div>
  );
}

function StatRow({
  label,
  value,
  strong,
}: {
  label: string;
  value: string;
  strong?: boolean;
}) {
  return (
    <div className="flex items-baseline justify-between py-0.5">
      <span className="text-[var(--faint)]">{label}</span>
      <span className={`tabular-nums ${strong ? "text-[var(--ink)]" : "text-[var(--muted)]"}`}>
        {value}
      </span>
    </div>
  );
}
