import {
  AlertTriangle,
  ArrowUpRight,
  Check,
  Clock,
  Copy,
  Download,
  LogIn,
  RefreshCw,
  ShieldCheck,
  Terminal,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import { api } from "../lib/api";
import type {
  AgentStatus,
  AntigravityUsage,
  ClaudeUsage,
  CodexUsage,
  OpencodeUsageStats,
} from "../lib/types";
import { formatResetIn, isUsageCritical, roundPercent } from "../lib/usageLimits";
import { useEgant } from "../store";
import { ProviderLogo } from "./ProviderLogo";
import { DevicePill, Dot, SectionHead } from "./SettingsKit";
import { useNow } from "./useNow";

/** Polling interval and timeout while waiting for an external CLI auth flow */
const CONNECT_POLL_MS = 2_500;
const CONNECT_TIMEOUT_MS = 120_000;

const CONNECT_HINTS: Record<string, string> = {
  claude: "Check your browser — a Claude Code sign-in tab has opened.",
  codex: "Check your browser — a Codex sign-in tab has opened.",
  opencode: "Check the Terminal window that opened and follow the provider picker.",
  antigravity: "Check the Terminal window that opened to sign in with Google.",
  cursor: "Check your browser — a Cursor sign-in tab should have opened.",
};

interface ProviderMeta {
  id: string;
  name: string;
  vendor: string;
  description: string;
  defaultPlan: string;
  cliHint: string;
}

const PROVIDERS: ProviderMeta[] = [
  {
    id: "antigravity",
    name: "Antigravity",
    vendor: "antigravity",
    description: "Google Antigravity CLI with Gemini 4 & Claude models.",
    defaultPlan: "Google Account",
    cliHint: "agy",
  },
  {
    id: "claude",
    name: "Claude Code",
    vendor: "claude",
    description: "Anthropic Claude Code CLI with Opus, Sonnet & Haiku.",
    defaultPlan: "Claude Pro",
    cliHint: "claude auth login",
  },
  {
    id: "codex",
    name: "Codex",
    vendor: "openai",
    description: "OpenAI Codex CLI signed in via ChatGPT credentials.",
    defaultPlan: "ChatGPT",
    cliHint: "codex login",
  },
  {
    id: "opencode",
    name: "OpenCode",
    vendor: "opencode",
    description: "Multi-provider open-source CLI with free community models.",
    defaultPlan: "Community Tier",
    cliHint: "opencode auth login",
  },
  {
    id: "cursor",
    name: "Cursor",
    vendor: "cursor",
    description: "Cursor Agent CLI for local edits and execution.",
    defaultPlan: "Cursor Account",
    cliHint: "cursor-agent login",
  },
];

interface QuotaItem {
  key: string;
  label: string;
  percent: number;
  resetsAt: string | number | null;
}

interface QuotaGroup {
  title?: string;
  items: QuotaItem[];
}

function claudeQuotas(usage: ClaudeUsage | null): QuotaGroup[] {
  if (!usage) return [];
  const items: QuotaItem[] = [];
  if (usage.fiveHour) {
    items.push({
      key: "5h",
      label: "5-hour limit",
      percent: roundPercent(usage.fiveHour),
      resetsAt: usage.fiveHour.resetsAt,
    });
  }
  if (usage.sevenDay) {
    items.push({
      key: "7d",
      label: "Weekly limit",
      percent: roundPercent(usage.sevenDay),
      resetsAt: usage.sevenDay.resetsAt,
    });
  }
  if (usage.sevenDaySonnet) {
    items.push({
      key: "sonnet",
      label: "Weekly · Sonnet",
      percent: roundPercent(usage.sevenDaySonnet),
      resetsAt: usage.sevenDaySonnet.resetsAt,
    });
  }
  return items.length > 0 ? [{ items }] : [];
}

function codexQuotas(usage: CodexUsage | null): QuotaGroup[] {
  if (!usage) return [];
  const items: QuotaItem[] = [];
  if (usage.primary) {
    const secs = usage.primary.windowSeconds;
    items.push({
      key: "primary",
      label: secs && secs <= 6 * 3600 ? "5-hour limit" : "Plan limit",
      percent: Math.min(100, Math.max(0, Math.round(usage.primary.usedPercent))),
      resetsAt: usage.primary.resetsAtEpoch,
    });
  }
  if (usage.secondary) {
    const secs = usage.secondary.windowSeconds;
    items.push({
      key: "secondary",
      label: secs && secs <= 8 * 86400 ? "Weekly limit" : "Secondary limit",
      percent: Math.min(100, Math.max(0, Math.round(usage.secondary.usedPercent))),
      resetsAt: usage.secondary.resetsAtEpoch,
    });
  }
  return items.length > 0 ? [{ items }] : [];
}

function antigravityQuotas(usage: AntigravityUsage | null): QuotaGroup[] {
  if (!usage) return [];
  if (usage.buckets.length > 0) {
    const map = new Map<string, QuotaItem[]>();
    for (const bucket of usage.buckets) {
      const groupName = bucket.group && bucket.group !== "Antigravity" ? bucket.group : "Antigravity";
      const lower = `${bucket.window} ${bucket.id} ${bucket.name}`.toLowerCase();
      const label =
        lower.includes("5h") || lower.includes("five")
          ? "5-hour limit"
          : lower.includes("weekly") || lower.includes("7d")
            ? "Weekly limit"
            : bucket.name.replace(/\s*Remaining$/i, "").trim() || "Quota";
      const list = map.get(groupName) ?? [];
      list.push({
        key: bucket.id || `${groupName}-${label}`,
        label,
        percent: Math.min(100, Math.max(0, Math.round(bucket.usedPercent))),
        resetsAt: bucket.resetsAt,
      });
      map.set(groupName, list);
    }
    return Array.from(map.entries()).map(([title, items]) => ({
      title: map.size > 1 ? title : undefined,
      items,
    }));
  }
  const items: QuotaItem[] = [];
  if (usage.fiveHour) {
    items.push({
      key: "5h",
      label: "5-hour limit",
      percent: roundPercent(usage.fiveHour),
      resetsAt: usage.fiveHour.resetsAt,
    });
  }
  if (usage.weekly) {
    items.push({
      key: "weekly",
      label: "Weekly limit",
      percent: roundPercent(usage.weekly),
      resetsAt: usage.weekly.resetsAt,
    });
  }
  return items.length > 0 ? [{ items }] : [];
}

export function AccountsSection() {
  const machine = useEgant((s) => s.snapshot?.machineName ?? "Local device");
  const agents = useEgant((s) => s.agents);
  const fetchAgents = useEgant((s) => s.fetchAgents);
  const verifyAgents = useEgant((s) => s.verifyAgents);
  const refresh = useEgant((s) => s.refresh);
  const openSettings = useEgant((s) => s.openSettings);
  const claudeUsage = useEgant((s) => s.claudeUsage);
  const fetchClaudeUsage = useEgant((s) => s.fetchClaudeUsage);
  const codexUsage = useEgant((s) => s.codexUsage);
  const fetchCodexUsage = useEgant((s) => s.fetchCodexUsage);
  const antigravityUsage = useEgant((s) => s.antigravityUsage);
  const fetchAntigravityUsage = useEgant((s) => s.fetchAntigravityUsage);
  const opencodeUsage = useEgant((s) => s.opencodeUsage);
  const fetchOpencodeUsage = useEgant((s) => s.fetchOpencodeUsage);

  const [spinning, setSpinning] = useState(false);
  const now = useNow(30_000);

  useEffect(() => {
    void verifyAgents();
    void fetchClaudeUsage();
    void fetchCodexUsage();
    void fetchAntigravityUsage();
    void fetchOpencodeUsage();
  }, [verifyAgents, fetchClaudeUsage, fetchCodexUsage, fetchAntigravityUsage, fetchOpencodeUsage]);

  const statusOf = (id: string) => agents.find((a) => a.id === id);

  const refreshAll = async () => {
    setSpinning(true);
    try {
      await Promise.all([
        refresh(),
        fetchAgents(),
        fetchClaudeUsage(),
        fetchCodexUsage(),
        fetchAntigravityUsage(true),
        fetchOpencodeUsage(),
        ...PROVIDERS.map((p) => api.checkAgentLogin(p.id).catch(() => null)),
      ]);
      await fetchAgents();
    } finally {
      setSpinning(false);
    }
  };

  const connectedCount = PROVIDERS.filter((p) => statusOf(p.id)?.connected).length;

  const credentialsWhere =
    typeof navigator !== "undefined" && /Linux/i.test(navigator.userAgent || "")
      ? "libsecret and local CLI configs"
      : "system Keychain and local CLI configs";

  const quotaFor = (id: string): ReactNode => {
    if (id === "antigravity") {
      return <QuotaPanel groups={antigravityQuotas(antigravityUsage)} now={now} />;
    }
    if (id === "claude") {
      return <QuotaPanel groups={claudeQuotas(claudeUsage)} now={now} />;
    }
    if (id === "codex") {
      return <QuotaPanel groups={codexQuotas(codexUsage)} now={now} />;
    }
    if (id === "opencode" && opencodeUsage) {
      return <OpencodeMetaStrip usage={opencodeUsage} />;
    }
    return null;
  };

  return (
    <div className="space-y-6 pb-8">
      <SectionHead
        title="Accounts"
        count={`${connectedCount} of ${PROVIDERS.length} connected`}
        sub={`CLI logins on this machine. Credentials stay locally in your ${credentialsWhere} — egant never stores or transmits tokens externally.`}
        right={
          <>
            <button
              type="button"
              onClick={() => void refreshAll()}
              disabled={spinning}
              className="flex cursor-pointer items-center gap-1.5 text-[13px] text-[var(--muted)] hover:text-[var(--ink)] disabled:opacity-50"
            >
              <RefreshCw
                size={13}
                strokeWidth={2}
                className={spinning ? "animate-spin" : ""}
              />
              {spinning ? "Checking…" : "Refresh"}
            </button>
            <DevicePill name={machine} />
          </>
        }
      />

      <div className="space-y-3">
        {PROVIDERS.map((provider) => (
          <AccountCard
            key={provider.id}
            meta={provider}
            status={statusOf(provider.id)}
            quota={quotaFor(provider.id)}
            onSuccess={refreshAll}
          />
        ))}
      </div>

      <div className="flex flex-wrap items-center justify-between gap-3 pt-1 text-[12px] text-[var(--faint)]">
        <span className="flex items-center gap-1.5">
          <ShieldCheck size={14} strokeWidth={2} className="shrink-0 text-[var(--muted)]" />
          Local-only authentication via installed CLIs
        </span>
        <button
          type="button"
          onClick={() => openSettings("usage")}
          className="flex cursor-pointer items-center gap-1 text-[var(--muted)] hover:text-[var(--ink)]"
        >
          View full usage breakdown
          <ArrowUpRight size={13} strokeWidth={2} />
        </button>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Account Row / Card
// ---------------------------------------------------------------------------

function AccountCard({
  meta,
  status,
  quota,
  onSuccess,
}: {
  meta: ProviderMeta;
  status?: AgentStatus;
  quota?: ReactNode;
  onSuccess: () => Promise<void>;
}) {
  const fetchAgents = useEgant((s) => s.fetchAgents);
  const fetchCatalog = useEgant((s) => s.fetchCatalog);

  const [connecting, setConnecting] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [copied, setCopied] = useState(false);
  const [note, setNote] = useState<string | null>(null);
  const pollToken = useRef(0);

  useEffect(
    () => () => {
      pollToken.current += 1;
    },
    [],
  );

  const isInstalled = status?.installed ?? false;
  const isConnected = status?.connected ?? false;
  const email = status?.email ?? null;
  const accountName = status?.accountName ?? null;
  const plan = status?.plan ?? meta.defaultPlan;
  const version = status?.version ?? null;

  const copyEmail = () => {
    if (!email) return;
    void navigator.clipboard.writeText(email);
    setCopied(true);
    setTimeout(() => setCopied(false), 1800);
  };

  const onInstall = async () => {
    setInstalling(true);
    setNote(`Installing ${meta.name} CLI…`);
    try {
      const outcome = await api.installAgent(meta.id);
      if (!outcome.success) {
        setNote(`Installation failed: ${outcome.output || "Unknown error"}`);
        return;
      }
      setNote(null);
      await fetchCatalog();
      await fetchAgents();
      await onSuccess();
    } catch (e) {
      setNote(e instanceof Error ? e.message : String(e));
    } finally {
      setInstalling(false);
    }
  };

  const onConnect = async () => {
    const token = ++pollToken.current;
    setNote(null);
    try {
      await api.connectAgent(meta.id);
    } catch (e) {
      setNote(e instanceof Error ? e.message : String(e));
      return;
    }
    setConnecting(true);
    setNote(
      CONNECT_HINTS[meta.id] ??
        "Follow the prompts in the opened window to finish signing in.",
    );

    const deadline = Date.now() + CONNECT_TIMEOUT_MS;
    const poll = async () => {
      if (pollToken.current !== token) return;
      let fresh: AgentStatus | null = null;
      try {
        fresh = await api.checkAgentLogin(meta.id);
      } catch {
        // Transient error while auth flow is in progress.
      }
      if (pollToken.current !== token) return;
      if (fresh?.connected) {
        setConnecting(false);
        setNote(null);
        await fetchAgents();
        await onSuccess();
        return;
      }
      if (Date.now() < deadline) {
        setTimeout(() => void poll(), CONNECT_POLL_MS);
      } else {
        setConnecting(false);
        setNote("Sign-in timed out. Try again or check the terminal window.");
      }
    };
    setTimeout(() => void poll(), CONNECT_POLL_MS);
  };

  return (
    <div className="overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--card)] transition-colors">
      <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3.5">
        <div className="flex min-w-0 flex-1 items-center gap-3.5">
          <ProviderLogo provider={meta.vendor} size={32} />

          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-[13.5px] font-semibold text-[var(--ink)]">
                {meta.name}
              </span>
              {isConnected ? (
                <span className="inline-flex items-center gap-1.5 rounded-full border border-[var(--border)] bg-[var(--hover)] px-2 py-0.5 text-[10.5px] font-medium text-[var(--ink)]">
                  <span className="h-1.5 w-1.5 rounded-full bg-[var(--diff-add-fg)]" />
                  Connected
                </span>
              ) : isInstalled ? (
                <span className="rounded-full border border-[var(--border)] bg-[var(--hover)] px-2 py-0.5 text-[10.5px] font-medium text-[var(--muted)]">
                  Not signed in
                </span>
              ) : (
                <span className="rounded-full border border-[var(--border)] bg-[var(--hover)] px-2 py-0.5 text-[10.5px] font-medium text-[var(--faint)]">
                  Not installed
                </span>
              )}
              {isConnected && plan && (
                <span className="rounded-md border border-[var(--border)] bg-[var(--hover)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)]">
                  {plan}
                </span>
              )}
              {version && (
                <span className="font-mono text-[10.5px] text-[var(--faint)]">
                  v{version}
                </span>
              )}
            </div>

            <div className="mt-1 flex flex-wrap items-center gap-1 text-[12px] text-[var(--muted)]">
              {isConnected ? (
                email ? (
                  <>
                    {accountName && accountName !== email && (
                      <>
                        <span className="font-medium text-[var(--ink)]">{accountName}</span>
                        <Dot />
                      </>
                    )}
                    <span className="truncate">{email}</span>
                    <button
                      type="button"
                      onClick={copyEmail}
                      title="Copy email"
                      className="ml-0.5 cursor-pointer rounded p-0.5 text-[var(--faint)] hover:bg-[var(--hover)] hover:text-[var(--ink)]"
                    >
                      {copied ? <Check size={11} /> : <Copy size={11} />}
                    </button>
                  </>
                ) : (
                  <span>{accountName || meta.description}</span>
                )
              ) : isInstalled ? (
                <span>
                  {meta.description} Run{" "}
                  <code className="rounded bg-[var(--bubble)] px-1 py-0.5 font-mono text-[11px] text-[var(--ink)]">
                    {meta.cliHint}
                  </code>{" "}
                  or click Sign in.
                </span>
              ) : (
                <span>{meta.description}</span>
              )}
            </div>
          </div>
        </div>

        {/* Action */}
        <div className="flex shrink-0 items-center gap-2">
          {!isInstalled ? (
            <button
              type="button"
              disabled={installing}
              onClick={() => void onInstall()}
              className="flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border)] bg-[var(--hover)] px-3 py-1.5 text-[12px] font-medium text-[var(--ink)] hover:bg-[var(--selected)] disabled:opacity-50"
            >
              <Download size={13} className={installing ? "animate-bounce" : ""} />
              <span>{installing ? "Installing…" : "Install"}</span>
            </button>
          ) : isConnected ? (
            <button
              type="button"
              disabled={connecting}
              onClick={() => void onConnect()}
              className="flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border)] px-2.5 py-1.5 text-[12px] text-[var(--muted)] hover:bg-[var(--hover)] hover:text-[var(--ink)] disabled:opacity-50"
            >
              <RefreshCw size={12} className={connecting ? "animate-spin" : ""} />
              <span>{connecting ? "Signing in…" : "Reconnect"}</span>
            </button>
          ) : (
            <button
              type="button"
              disabled={connecting}
              onClick={() => void onConnect()}
              className="flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--ink)] px-3 py-1.5 text-[12px] font-medium text-[var(--stage)] hover:opacity-90 disabled:opacity-50"
            >
              {connecting ? (
                <RefreshCw size={12} className="animate-spin" />
              ) : (
                <LogIn size={12} strokeWidth={2.2} />
              )}
              <span>{connecting ? "Signing in…" : "Sign in"}</span>
            </button>
          )}
        </div>
      </div>

      {/* Live usage windows (only shown when connected & reported) */}
      {isConnected && quota}

      {/* Auth / install feedback */}
      {note && (
        <div
          className={`flex items-start gap-2 border-t border-[var(--border)] bg-[var(--hover)] px-4 py-2.5 text-[12px] leading-relaxed ${
            connecting || installing ? "text-[var(--muted)]" : "text-[var(--attention)]"
          }`}
        >
          {connecting || installing ? (
            <RefreshCw size={13} className="mt-0.5 shrink-0 animate-spin text-[var(--muted)]" />
          ) : (
            <AlertTriangle size={13} className="mt-0.5 shrink-0 text-[var(--attention)]" />
          )}
          <span>{note}</span>
        </div>
      )}
    </div>
  );
}

function QuotaPanel({ groups, now }: { groups: QuotaGroup[]; now: number }) {
  if (groups.length === 0) return null;

  return (
    <div className="border-t border-[var(--border)] bg-[var(--hover)] px-4 py-3 space-y-3">
      {groups.map((group, idx) => (
        <div key={group.title ?? idx} className="space-y-2">
          {group.title && (
            <div className="text-[11px] font-medium text-[var(--faint)]">
              {group.title}
            </div>
          )}
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            {group.items.map((item) => {
              const reset = formatResetIn(item.resetsAt, now);
              const barColor = isUsageCritical(item.percent)
                ? "bg-[var(--danger)]"
                : item.percent >= 75
                  ? "bg-[var(--attention)]"
                  : "bg-[var(--muted)]";
              return (
                <div key={item.key} className="min-w-0 space-y-1.5">
                  <div className="flex items-baseline justify-between gap-2 text-[11.5px]">
                    <span className="truncate text-[var(--muted)]">{item.label}</span>
                    <span className="shrink-0 font-semibold tabular-nums text-[var(--ink)]">
                      {item.percent}%
                      <span className="ml-0.5 font-normal text-[var(--faint)]">used</span>
                    </span>
                  </div>
                  <div className="h-1.5 w-full overflow-hidden rounded-full bg-[var(--bubble)]">
                    <div
                      className={`h-full rounded-full transition-all duration-300 ${barColor}`}
                      style={{ width: `${item.percent}%` }}
                    />
                  </div>
                  <div className="flex items-center gap-1 text-[10.5px] text-[var(--faint)]">
                    {reset ? (
                      <>
                        <Clock size={10} className="shrink-0" />
                        <span className="truncate">{reset}</span>
                      </>
                    ) : (
                      <span>{item.percent === 0 ? "Full capacity available" : "Active window"}</span>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      ))}
    </div>
  );
}

function OpencodeMetaStrip({ usage }: { usage: OpencodeUsageStats }) {
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 border-t border-[var(--border)] bg-[var(--hover)] px-4 py-2.5 text-[11.5px] text-[var(--muted)]">
      <span className="inline-flex items-center gap-1.5">
        <Terminal size={12} className="text-[var(--faint)]" />
        <strong className="font-medium text-[var(--ink)] tabular-nums">
          {usage.totalSessions.toLocaleString()}
        </strong>{" "}
        sessions
      </span>
      <span className="text-[var(--faint)]">·</span>
      <span>
        <strong className="font-medium text-[var(--ink)] tabular-nums">
          {usage.totalMessages.toLocaleString()}
        </strong>{" "}
        messages
      </span>
      <span className="text-[var(--faint)]">·</span>
      <span className={usage.freeLimitReached ? "text-[var(--attention)]" : "text-[var(--faint)]"}>
        {usage.freeLimitReached
          ? "Free tier limit reached"
          : usage.hasAuth
            ? "Provider account active"
            : "Community free tier"}
      </span>
    </div>
  );
}
