import {
  ArrowUp,
  Check,
  Clock,
  Copy,
  FileText,
  Folder,
  FoldVertical,
  FolderTree,
  GitBranch,
  Image as ImageIcon,
  Loader2,
  Pencil,
  Sparkles,
  Square,
  TerminalSquare,
  TriangleAlert,
  X,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { api, pickAttachments, pickFolderAttachment } from "../lib/api";
import {
  clearComposerDraft,
  composerDraftKey,
  readComposerDraft,
  writeComposerDraft,
} from "../lib/composerDrafts";
import { isImage, resolveImageDataUrl, thumbnailUrl } from "../lib/images";
import { log } from "../lib/logger";
import { modShortcut } from "../lib/platform";
import { commandItems, findTrigger, mention, SPACE } from "../lib/composerMenu";
import { fuzzyFilter, fuzzyScore } from "../lib/fuzzy";
import { contextFraction } from "../lib/transcript";
import { modelWindowFor } from "../lib/types";
import { HARNESSED, selectNextAgent, selectNextModel, useEgant, usesChatUi } from "../store";
import { AgentPicker, agentName, AGENT_ACCENT, AGENT_PROVIDER } from "./AgentPicker";
import { ComposerMenu, type MenuItem } from "./ComposerMenu";
import { ComposerPlusMenu, type PlusView } from "./ComposerPlusMenu";
import { Markdown } from "./Markdown";
import { ModeInfo } from "./ModeInfo";
import { ProviderGlyph } from "./ProviderLogo";
import { SessionModelPicker } from "./SessionModelPicker";
import { UsageMeter } from "./UsageMeter";
import { formatModelTitle } from "./UsageSettings";

/** How full the context window gets before the footer offers to compact it —
 * about where Claude's own CLI starts warning that it will. */
const COMPACT_OFFER_AT = 0.8;

/** How many rows a `/` or `@` menu offers at most. */
const MENU_LIMIT = 150;

/** How long a folder's file list serves the `@` menu before it is fetched
 * again — long enough for one message, short enough to see a file the agent
 * just wrote. */
const FILES_FRESH_MS = 15_000;

/** A clipboard image between paste and send: shown as a thumbnail chip while
 * it's written to a temp file, then carried as an `@path` mention once that
 * resolves. `error` means the write failed — the chip stays so the user can
 * see it and remove it, but it never joins the message. */
type PastedImage = {
  id: string;
  /** Small object URL the chip draws — never the original, whose full bitmap
   * would be decoded to paint 44px. `null` until it's made. */
  thumb: string | null;
  /** Object URL over the original bytes, for the full-size view. Absent for an
   * image that arrived as a path: that one is read from disk when opened. */
  full?: string;
  /** Where a dropped image already lives on disk. */
  sourcePath?: string;
  path: string | null;
  error: boolean;
};

/** Object URLs pin their bytes until revoked, so every chip's pair is let go
 * of when the chip is — removed, sent, or the composer unmounts. */
function releaseImage(img: PastedImage) {
  if (img.thumb) URL.revokeObjectURL(img.thumb);
  if (img.full) URL.revokeObjectURL(img.full);
}

/** The one control that drives the window, in the two shapes it takes.
 *
 * `hero` is the launch screen's: a tall box with its chips on a row beneath.
 * The default is the conversation's, laid out the way Claude Code Desktop's
 * is: a single-line pill — attach, text, the model badge, send — over a quiet
 * row saying where the session runs and how full its context is. Same glass,
 * same keys, because it is the same control in both places. */
export function Composer({
  sessionId,
  hero,
  autoFocus,
}: {
  /** Null on the launch screen before a folder is open: the send path creates
   * the session it needs. */
  sessionId: number | null;
  hero?: boolean;
  autoFocus?: boolean;
}) {
  const transcript = useEgant((s) => (sessionId == null ? undefined : s.transcripts[sessionId]));
  const session = useEgant((s) => s.snapshot?.sessions.find((x) => x.id === sessionId));
  const send = useEgant((s) => s.send);
  const sendOnLaunch = useEgant((s) => s.sendOnLaunch);
  const interrupt = useEgant((s) => s.interrupt);
  const focusComposerToken = useEgant((s) => s.focusComposerToken);
  const snapshot = useEgant((s) => s.snapshot);
  const composerAgentPick = useEgant((s) => s.composerAgent);
  const composerModelPick = useEgant((s) => s.composerModel);
  const defaultModels = useEgant((s) => s.defaultModels);
  const claudeUsage = useEgant((s) => s.claudeUsage);
  const fetchClaudeUsage = useEgant((s) => s.fetchClaudeUsage);
  const codexUsage = useEgant((s) => s.codexUsage);
  const fetchCodexUsage = useEgant((s) => s.fetchCodexUsage);
  const antigravityUsage = useEgant((s) => s.antigravityUsage);
  const fetchAntigravityUsage = useEgant((s) => s.fetchAntigravityUsage);
  const opencodeUsage = useEgant((s) => s.opencodeUsage);
  const fetchOpencodeUsage = useEgant((s) => s.fetchOpencodeUsage);
  const catalog = useEgant((s) => s.catalog);
  const chatUiAgents = useEgant((s) => s.chatUiAgents);
  const askCliLaunch = useEgant((s) => s.askCliLaunch);
  const queue = useEgant((s) => (sessionId == null ? undefined : s.queues[sessionId]));
  const unqueueMessage = useEgant((s) => s.unqueueMessage);
  const sendQueuedNow = useEgant((s) => s.sendQueuedNow);
  const attachedContext = useEgant((s) => s.attachedContext);
  const attachedContextLoading = useEgant((s) => s.attachedContextLoading);
  const attachedContextSource = useEgant((s) => s.attachedContextSource);
  const attachContextFromSession = useEgant((s) => s.attachContextFromSession);
  const clearAttachedContext = useEgant((s) => s.clearAttachedContext);
  const draggingSession = useEgant((s) => s.draggingSession);

  // A prompt that has not been sent survives leaving this conversation: it is
  // kept under the session (or the launch screen) it was typed in, and read
  // back when that composer returns.
  const draftKey = composerDraftKey(sessionId);
  const [text, setText] = useState(() => readComposerDraft(draftKey));
  const [isDragOverSession, setIsDragOverSession] = useState(false);
  const [isHoveringDropNative, setIsHoveringDrop] = useState(false);
  const sessionDropHot = useEgant((s) => s.sessionDropHot);
  const isHoveringDrop = isHoveringDropNative || sessionDropHot;
  const dragCountRef = useRef(0);
  const [showContextPreview, setShowContextPreview] = useState(false);
  const [plusView, setPlusView] = useState<PlusView | null>(null);

  const allSessions = useEgant((s) => s.snapshot?.sessions ?? []);
  const availableHandoverSessions = useMemo(
    () => allSessions.filter((s) => s.id !== sessionId),
    [allSessions, sessionId],
  );
  // Where the caret sits, for the `/` and `@` menus: what it is in decides
  // which one (if either) is open.
  const [caret, setCaret] = useState(0);
  const [menuIndex, setMenuIndex] = useState(0);
  /** The trigger Esc closed the menu on, so it stays closed until the caret
   * moves to another one. */
  const [dismissed, setDismissed] = useState<string | null>(null);
  const [files, setFiles] = useState<{ root: string; list: string[]; at: number } | null>(null);
  const createSession = useEgant((s) => s.createSession);
  const requestPicker = useEgant((s) => s.requestPicker);
  const openLibrary = useEgant((s) => s.openLibrary);
  const installedSkills = useEgant((s) => s.installedSkills);
  const fetchSkills = useEgant((s) => s.fetchSkills);
  const [pastedImages, setPastedImages] = useState<PastedImage[]>([]);
  const pastedRef = useRef(pastedImages);
  pastedRef.current = pastedImages;
  useEffect(() => () => pastedRef.current.forEach(releaseImage), []);
  const [previewImage, setPreviewImage] = useState<string | null>(null);
  const areaRef = useRef<HTMLTextAreaElement>(null);
  const wrapRef = useRef<HTMLDivElement>(null);
  // Measured on the composer's own box, not the window: a wide window with
  // the workspace panel dragged out squeezes it exactly the way a narrow
  // window would. Two steps down from the full row:
  // - `compact`: the badge drops its effort label and the footer its
  //   "Local checkout" words — the icons (and their tooltips) still say it.
  // - `narrow`: the text box and the toolbar stop sharing a row (Zeron's
  //   answer to the squeeze), so the text gets the full width above it
  //   instead of either one being crushed.
  const [width, setWidth] = useState(Infinity);
  useEffect(() => {
    const el = wrapRef.current;
    if (!el || hero) return;
    const observer = new ResizeObserver(([entry]) => {
      if (entry) setWidth(entry.contentRect.width);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, [hero]);
  const compact = width < 560;
  const narrow = width < 420;

  useEffect(() => {
    if (autoFocus) areaRef.current?.focus();
  }, [autoFocus]);

  useEffect(() => {
    void fetchSkills();
  }, [fetchSkills]);

  // The lightbox is the only thing Esc needs to close here — the textarea
  // itself has no escape behavior to conflict with.
  useEffect(() => {
    if (!previewImage) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setPreviewImage(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [previewImage]);

  useEffect(() => {
    if (focusComposerToken > 0) areaRef.current?.focus();
  }, [focusComposerToken]);

  // Grows with the message rather than scrolling a one-line box.
  useEffect(() => {
    const area = areaRef.current;
    if (!area) return;
    area.style.height = "auto";
    area.style.height = `${Math.min(area.scrollHeight, 240)}px`;
  }, [text]);

  // Keeps the draft under the key it was typed for. Declared before the swap
  // below so a session change can never file the old text under the new key.
  const draftKeyRef = useRef(draftKey);
  const textRef = useRef(text);
  textRef.current = text;
  useEffect(() => {
    writeComposerDraft(draftKeyRef.current, text);
  }, [text]);
  // One last write on the way out, when the transcript unmounts the box
  // before the effect above has had its turn.
  useEffect(() => () => writeComposerDraft(draftKeyRef.current, textRef.current), []);
  // The composer can also be pointed at another session without unmounting
  // (both transcripts already in memory). Flush what was typed here, then
  // bring in the other conversation's draft. Images belong to the message
  // being composed, not to the next conversation, so they do not follow.
  useEffect(() => {
    if (draftKeyRef.current === draftKey) return;
    writeComposerDraft(draftKeyRef.current, textRef.current);
    draftKeyRef.current = draftKey;
    setText(readComposerDraft(draftKey));
    pastedRef.current.forEach(releaseImage);
    setPastedImages([]);
    setPreviewImage(null);
    setCaret(0);
  }, [draftKey]);

  const busy = transcript?.state === "running" || transcript?.state === "awaiting_permission";
  // A session the agent exited from — or one just restored from disk on
  // launch — still has a live conversation behind it as long as the CLI
  // recorded a session id: sending into it asks the backend to resume that
  // id (`claude --resume`, `codex exec resume <thread>`, `opencode run -s`,
  // `cursor-agent --resume`)
  // rather than starting over. Only a session that never got that far (it
  // failed before its first reply) has truly nothing left to continue.
  const resumable = (session?.ended ?? false) && transcript?.sessionId != null;
  const ended = (session?.ended ?? false) && !resumable;
  const hasText = text.trim().length > 0;
  // The catalog's window for the running model — what the meter measures
  // against until (and unless) the backend names the real one. Warmed by the
  // model picker, so this is usually already here rather than a fetch.
  const modelCatalog = useEgant((s) => {
    const a = s.snapshot?.sessions.find((x) => x.id === sessionId)?.agent;
    return a ? s.modelCache[a] : undefined;
  });
  const modelWindow = modelWindowFor(
    modelCatalog,
    transcript?.model ?? session?.modelOverride ?? null,
  );
  // Claude's own `/compact`, offered once the window is mostly full: it
  // summarizes the conversation so far and carries on from the summary. Only
  // for Claude — the one agent whose compaction egant can see happen — and
  // only between turns; the divider it leaves is what shows it worked.
  const canCompact =
    session?.agent === "claude" &&
    transcript != null &&
    !busy &&
    !ended &&
    transcript.usage.contextTokens > 0 &&
    contextFraction(transcript.usage, modelWindow) >= COMPACT_OFFER_AT;
  // The `/` and `@` menus: in a conversation or on the launch screen.
  const trigger = findTrigger(text, caret);
  const triggerKey = trigger ? `${trigger.kind}:${trigger.start}` : null;
  const menuOpen = trigger != null && triggerKey !== dismissed;

  const activeSkill = useMemo(() => {
    if (!text.includes("/")) return null;
    const startMatch = text.trimStart().match(/^\/([a-zA-Z0-9_-]+)/);
    if (startMatch) {
      const skill = installedSkills.find((s) => s.id.toLowerCase() === startMatch[1].toLowerCase());
      if (skill) return skill;
    }
    for (const word of text.split(/\s+/)) {
      if (word.startsWith("/")) {
        const candidate = word.slice(1).replace(/[^a-zA-Z0-9_-]/g, "");
        const skill = installedSkills.find((s) => s.id.toLowerCase() === candidate.toLowerCase());
        if (skill) return skill;
      }
    }
    return null;
  }, [text, installedSkills]);

  useEffect(() => {
    if (trigger?.kind === "command" && installedSkills.length === 0) {
      void fetchSkills();
    }
  }, [trigger?.kind, installedSkills.length, fetchSkills]);
  const cwd = session?.cwd ?? null;
  const commands = useMemo(
    () => (session ? commandItems(session.agent, transcript?.commands) : commandItems("claude", undefined)),
    [session?.agent, transcript?.commands],
  );
  const menuItems = useMemo((): MenuItem[] => {
    if (!menuOpen || !trigger) return [];
    if (trigger.kind === "command") {
      const q = trigger.query.trim().toLowerCase();
      if (!q) {
        const skillItems: MenuItem[] = installedSkills.map((skill) => ({ kind: "skill", skill }));
        const cmdItems: MenuItem[] = commands.map((command) => ({ kind: "command", command }));
        return [...skillItems, ...cmdItems].slice(0, MENU_LIMIT);
      }

      type Scored = { item: MenuItem; score: number };
      const scored: Scored[] = [];

      for (const skill of installedSkills) {
        const idScore = fuzzyScore(q, skill.id);
        const nameScore = skill.name !== skill.id ? fuzzyScore(q, skill.name) : null;
        const descScore = skill.description ? fuzzyScore(q, skill.description) : null;
        let best = -Infinity;
        if (idScore != null) best = Math.max(best, idScore);
        if (nameScore != null) best = Math.max(best, nameScore - 1);
        if (descScore != null) best = Math.max(best, descScore - 3);
        if (best > -Infinity) {
          scored.push({ item: { kind: "skill", skill }, score: best });
        }
      }

      for (const command of commands) {
        const nameScore = fuzzyScore(q, command.name);
        const descScore = command.description ? fuzzyScore(q, command.description) : null;
        let best = -Infinity;
        if (nameScore != null) best = Math.max(best, nameScore);
        if (descScore != null) best = Math.max(best, descScore - 3);
        if (best > -Infinity) {
          scored.push({ item: { kind: "command", command }, score: best });
        }
      }

      scored.sort((a, b) => b.score - a.score);
      return scored.slice(0, MENU_LIMIT).map((s) => s.item);
    }
    if (!files || files.root !== cwd) return [];
    return fuzzyFilter(files.list, trigger.query, (path) => path, MENU_LIMIT).map((path) => ({
      kind: "file",
      path,
    }));
  }, [menuOpen, trigger?.kind, trigger?.query, commands, installedSkills, files, cwd]);
  const menuStatus =
    trigger?.kind === "mention" && (!files || files.root !== cwd)
      ? "Listing files…"
      : trigger?.kind === "mention"
        ? "No file matches"
        : "No skill or command matches";

  // The `@` menu's files, fetched as it opens — and again once they are old
  // enough to be missing what the agent just wrote.
  const mentionOpen = menuOpen && trigger?.kind === "mention";
  useEffect(() => {
    if (!mentionOpen || cwd == null) return;
    if (files && files.root === cwd && Date.now() - files.at < FILES_FRESH_MS) return;
    let live = true;
    api
      .listFiles(cwd)
      .then((list) => {
        if (live) setFiles({ root: cwd, list, at: Date.now() });
      })
      .catch((error: unknown) => log.warn("composer", `couldn't list files in ${cwd}: ${String(error)}`));
    return () => {
      live = false;
    };
  }, [mentionOpen, cwd, files]);

  // A new query starts at the top of the list.
  useEffect(() => setMenuIndex(0), [trigger?.kind, trigger?.query]);

  /** Puts `replacement` where the trigger's word is, and the caret after it. */
  const replaceTrigger = (replacement: string) => {
    const tr = trigger ?? findTrigger(text, caret);
    if (!tr) return;
    const rest = text.slice(tr.end);
    const next = text.slice(0, tr.start) + replacement + (replacement === "" ? rest.trimStart() : rest);
    const at = tr.start + replacement.length;
    setText(next);
    setCaret(at);
    requestAnimationFrame(() => {
      areaRef.current?.focus();
      areaRef.current?.setSelectionRange(at, at);
    });
  };

  const pick = (item: MenuItem) => {
    if (item.kind === "file") {
      const rest = text.slice(trigger?.end ?? 0);
      replaceTrigger(rest.startsWith(" ") ? mention(item.path) : `${mention(item.path)} `);
      return;
    }
    if (item.kind === "skill") {
      const rest = text.slice(trigger?.end ?? 0);
      replaceTrigger(rest.startsWith(" ") ? `/${item.skill.id}` : `/${item.skill.id} `);
      return;
    }
    const { command } = item;
    switch (command.run) {
      case "insert": {
        const rest = text.slice(trigger?.end ?? 0);
        replaceTrigger(rest.startsWith(" ") ? `/${command.name}` : `/${command.name} `);
        return;
      }
      case "skills":
        replaceTrigger("");
        openLibrary("skills");
        return;
      case "model":
      case "mode":
        replaceTrigger("");
        if (sessionId != null) requestPicker(sessionId, command.run);
        return;
      case "clear":
        replaceTrigger("");
        void createSession();
        return;
    }
  };

  // The agent is fixed when the session starts; the model and effort under
  // it are what the badge switches.
  const agents = useEgant((s) => s.agents);
  const openSettings = useEgant((s) => s.openSettings);
  const agent = session?.agent ?? null;
  const mode = session?.permissionMode ?? "auto";

  // Before a session exists, the composer already knows which agent the next
  // message would start — so a sign-in problem can be flagged before the
  // user hits send and gets a failed session for their trouble, instead of
  // silently promising a model this device isn't actually logged into.
  const nextAgentId =
    sessionId == null ? selectNextAgent(snapshot, composerAgentPick, agents) : null;
  const nextAgentStatus = nextAgentId ? agents.find((a) => a.id === nextAgentId) : undefined;
  const currentAgentStatus = agent ? agents.find((a) => a.id === agent) : undefined;

  const hasAnyConnectedModel = agents.some(
    (a) => HARNESSED.includes(a.id) && a.installed && a.connected,
  );

  // The agent the next session would start *as a CLI* rather than as chat —
  // either one egant has no harness for, or one whose chat UI the picker's
  // toggle has been turned off for. There is no message to compose for it:
  // its own prompt is the composer, so this box hands over to the terminal
  // instead of pretending it will send something.
  const cliAgent =
    nextAgentId && !usesChatUi(catalog, chatUiAgents, nextAgentId) ? nextAgentId : null;
  const connectionNotice =
    nextAgentStatus == null || cliAgent != null
      ? // A CLI-only agent has no login state egant tracks (`pi` is never
        // "connected"), so the sign-in warning would be permanent and wrong.
        // Whether the binary is there is the launch dialog's business.
        null
      : !nextAgentStatus.installed
        ? `${nextAgentStatus.name} isn't installed on this device.`
        : !nextAgentStatus.connected
          ? `${nextAgentStatus.name} isn't connected on this device — sign in before sending.`
          : null;

  const sessionNotice =
    sessionId != null && currentAgentStatus != null && !currentAgentStatus.connected
      ? `${currentAgentStatus.name} isn't connected — sign in before sending.`
      : null;
  const cliAgentName = cliAgent
    ? (catalog.find((c) => c.id === cliAgent)?.name ?? agentName(agents, cliAgent))
    : "";

  // Only Claude has a usage endpoint to poll. Fetches once whenever the
  // composer starts pointing at Claude (a fresh launch screen, a switch in
  // the picker, or an existing Claude session mounting), then every five
  // minutes while it keeps pointing there — same cadence community
  // status-line tools use to avoid hammering the endpoint.
  const claudeActive = (sessionId == null ? nextAgentId : agent) === "claude";
  useEffect(() => {
    if (!claudeActive) return;
    void fetchClaudeUsage();
    const timer = setInterval(() => void fetchClaudeUsage(), 5 * 60_000);
    return () => clearInterval(timer);
  }, [claudeActive, fetchClaudeUsage]);

  const opencodeActive = (sessionId == null ? nextAgentId : agent) === "opencode";
  useEffect(() => {
    if (!opencodeActive) return;
    void fetchOpencodeUsage();
    const timer = setInterval(() => void fetchOpencodeUsage(), 5 * 60_000);
    return () => clearInterval(timer);
  }, [opencodeActive, fetchOpencodeUsage]);

  const codexActive = (sessionId == null ? nextAgentId : agent) === "codex";
  useEffect(() => {
    if (!codexActive) return;
    void fetchCodexUsage();
    const timer = setInterval(() => void fetchCodexUsage(), 5 * 60_000);
    return () => clearInterval(timer);
  }, [codexActive, fetchCodexUsage]);

  const antigravityActive = (sessionId == null ? nextAgentId : agent) === "antigravity";
  useEffect(() => {
    if (!antigravityActive) return;
    void fetchAntigravityUsage();
    const timer = setInterval(() => void fetchAntigravityUsage(), 5 * 60_000);
    return () => clearInterval(timer);
  }, [antigravityActive, fetchAntigravityUsage]);

  // Pasted images ride along as real attachments — each backend attaches
  // them the way it actually supports (a vision block for Claude, `-i` for
  // Codex, `-f` for opencode) — but only once each has actually landed on
  // disk; one still saving blocks the send rather than going out without it.
  const imagesSaving = pastedImages.some((img) => img.path == null && !img.error);
  const readyImages = pastedImages.filter((img) => img.path != null);
  const hasContext = attachedContext != null || attachedContextSource != null;
  const hasContent = hasText || pastedImages.length > 0 || hasContext;

  const submit = () => {
    // In CLI mode the button is the way into the terminal, not a send.
    if (cliAgent) {
      askCliLaunch(cliAgent);
      return;
    }
    // If no models are connected on launch, redirect to agent tab instead of failing
    if (
      (hero || sessionId == null) &&
      (!hasAnyConnectedModel || (nextAgentStatus && !nextAgentStatus.installed))
    ) {
      openSettings("agents", nextAgentId ?? undefined);
      return;
    }
    if (!hasContent || ended || imagesSaving || attachedContextLoading) return;
    const paths = readyImages.map((img) => img.path as string);
    if (hero || sessionId == null) void sendOnLaunch(text, paths);
    else void send(sessionId, text, paths);
    clearComposerDraft(draftKey);
    setText("");
    pastedImages.forEach(releaseImage);
    setPastedImages([]);
    requestAnimationFrame(() => areaRef.current?.focus());
  };

  const attach = async () => {
    const paths = await pickAttachments().catch(() => [] as string[]);
    if (paths.length === 0) return;
    const imageFiles: string[] = [];
    const nonImageFiles: string[] = [];
    for (const p of paths) {
      if (isImage(p)) {
        imageFiles.push(p);
      } else {
        nonImageFiles.push(p);
      }
    }
    if (nonImageFiles.length > 0) {
      const mention = nonImageFiles.map((p) => `@${p}`).join(" ");
      setText((prev) => (prev.trim() === "" ? `${mention} ` : `${prev.trimEnd()} ${mention} `));
    }
    for (const p of imageFiles) {
      const id = `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
      setPastedImages((prev) => [
        ...prev,
        { id, thumb: null, sourcePath: p, path: p, error: false },
      ]);
      // Read once to make the small chip image, then let the full-size data
      // URL go: it's read again from disk only if the chip is opened.
      resolveImageDataUrl(p)
        .then((dataUrl) => (dataUrl ? thumbnailUrl(dataUrl) : null))
        .then((thumb) => adoptThumb(id, thumb))
        .catch((error: unknown) => {
          log.error("composer", `couldn't load image preview: ${String(error)}`, error);
        });
    }
    areaRef.current?.focus();
  };

  const attachFolder = async () => {
    const dir = await pickFolderAttachment().catch(() => null);
    if (!dir) return;
    const folder = mention(dir);
    setText((prev) => (prev.trim() === "" ? `${folder} ` : `${prev.trimEnd()} ${folder} `));
    areaRef.current?.focus();
  };

  /** The "+" menu's "Slash commands": types a `/` at the caret, which is what
   * opens the `/` menu — a new word when the caret is mid-word. */
  const openSlashMenu = () => {
    const at = areaRef.current?.selectionStart ?? text.length;
    const before = text.slice(0, at);
    const lead = before === "" || SPACE.test(before[before.length - 1]!) ? "" : " ";
    const next = `${before}${lead}/${text.slice(at)}`;
    const pos = before.length + lead.length + 1;
    setText(next);
    setCaret(pos);
    setDismissed(null);
    requestAnimationFrame(() => {
      areaRef.current?.focus();
      areaRef.current?.setSelectionRange(pos, pos);
    });
  };

  // A pasted image becomes a thumbnail chip immediately (from the clipboard's
  // own bytes) and a real `@path` mention once the write to disk resolves —
  // the CLIs only understand file paths, never inline clipboard data.
  const addPastedImage = (file: File) => {
    const id = `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    // The chip is up before anything is decoded or written; the preview and
    // the temp file both land on their own.
    setPastedImages((prev) => [
      ...prev,
      { id, thumb: null, full: URL.createObjectURL(file), path: null, error: false },
    ]);
    void thumbnailUrl(file).then((thumb) => adoptThumb(id, thumb));
    api
      .savePastedImage(file)
      .then((path) => {
        setPastedImages((prev) => prev.map((img) => (img.id === id ? { ...img, path } : img)));
      })
      .catch((error: unknown) => {
        log.error("composer", `couldn't save pasted image: ${String(error)}`, error);
        setPastedImages((prev) =>
          prev.map((img) => (img.id === id ? { ...img, error: true } : img)),
        );
      });
  };

  /** Hands a finished thumbnail to its chip — or frees it at once when the chip
   * was removed or sent while it was being made. */
  const adoptThumb = (id: string, thumb: string | null) => {
    if (!thumb) return;
    if (!pastedRef.current.some((img) => img.id === id)) {
      URL.revokeObjectURL(thumb);
      return;
    }
    setPastedImages((prev) => prev.map((img) => (img.id === id ? { ...img, thumb } : img)));
  };

  const removePastedImage = (id: string) => {
    const gone = pastedImages.find((img) => img.id === id);
    if (gone) releaseImage(gone);
    setPastedImages((prev) => prev.filter((img) => img.id !== id));
  };

  const previewPastedImage = async (img: PastedImage) => {
    if (img.error) return;
    if (img.full) {
      setPreviewImage(img.full);
      return;
    }
    const dataUrl = img.sourcePath ? await resolveImageDataUrl(img.sourcePath) : null;
    setPreviewImage(dataUrl ?? img.thumb);
  };

  const handlePaste = (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
    const items = Array.from(e.clipboardData?.items ?? []);
    const images = items.filter((item) => item.kind === "file" && item.type.startsWith("image/"));
    if (images.length === 0) return;
    // A clipboard image often carries a text/html fallback alongside it (a
    // screenshot copied from a browser, say) — once there's an image, that's
    // the paste; the text side would only dump alt text or markup into the box.
    e.preventDefault();
    for (const item of images) {
      const file = item.getAsFile();
      if (file) addPastedImage(file);
    }
  };

  const handleDrop = (e: React.DragEvent) => {
    dragCountRef.current = 0;
    setIsDragOverSession(false);
    setIsHoveringDrop(false);

    e.preventDefault();
    e.stopPropagation();

    let dragging = useEgant.getState().draggingSession;
    if (!dragging) {
      const sessionData =
        e.dataTransfer.getData("application/x-egant-session") ||
        e.dataTransfer.getData("text/plain");
      if (sessionData) {
        try {
          const parsed = JSON.parse(sessionData);
          if (parsed && typeof parsed.id === "number") {
            dragging = {
              id: parsed.id,
              title: parsed.title,
              agent: parsed.agent,
              model: parsed.model ?? null,
            };
          }
        } catch (err) {
          log.error("composer", `invalid session drop data: ${String(err)}`, err);
        }
      }
    }

    if (dragging) {
      useEgant.getState().setDraggingSession(null);
      void attachContextFromSession(dragging);
      return;
    }

    const files = Array.from(e.dataTransfer?.files ?? []);
    const imageFiles = files.filter(
      (file) => file.type.startsWith("image/") || isImage(file.name),
    );
    if (imageFiles.length > 0) {
      for (const file of imageFiles) {
        addPastedImage(file);
      }
    }
  };

  const handleDragEnter = (e: React.DragEvent) => {
    dragCountRef.current++;
    const dragging = useEgant.getState().draggingSession;
    if (
      dragging ||
      e.dataTransfer?.types?.includes("application/x-egant-session") ||
      e.dataTransfer?.types?.includes("text/plain")
    ) {
      e.preventDefault();
      setIsDragOverSession(true);
    }
  };

  const handleDragOver = (e: React.DragEvent) => {
    const dragging = useEgant.getState().draggingSession;
    if (
      dragging ||
      e.dataTransfer?.types?.includes("application/x-egant-session") ||
      e.dataTransfer?.types?.includes("text/plain")
    ) {
      e.preventDefault();
      e.dataTransfer.dropEffect = "copy";
      if (!isDragOverSession) setIsDragOverSession(true);
      return;
    }
    if (e.dataTransfer?.types?.includes("Files")) {
      e.preventDefault();
      e.dataTransfer.dropEffect = "copy";
    }
  };

  const handleDragLeave = (e: React.DragEvent) => {
    if (e.currentTarget.contains(e.relatedTarget as Node)) return;
    dragCountRef.current--;
    if (dragCountRef.current <= 0) {
      dragCountRef.current = 0;
      setIsDragOverSession(false);
      setIsHoveringDrop(false);
    }
  };

  const showDropTarget = Boolean(draggingSession || isDragOverSession);

  const dropOverlay = showDropTarget ? (
    <div
      onDragEnter={(e) => {
        e.preventDefault();
        e.stopPropagation();
        setIsHoveringDrop(true);
      }}
      onDragOver={(e) => {
        e.preventDefault();
        e.stopPropagation();
        e.dataTransfer.dropEffect = "copy";
        if (!isHoveringDrop) setIsHoveringDrop(true);
      }}
      onDragLeave={(e) => {
        e.preventDefault();
        e.stopPropagation();
        setIsHoveringDrop(false);
      }}
      onDrop={(e) => {
        setIsHoveringDrop(false);
        handleDrop(e);
      }}
      className={`pointer-events-auto absolute inset-0 z-30 flex items-center justify-center rounded-2xl border-2 border-dashed transition-all cursor-copy ${
        isHoveringDrop
          ? "border-[var(--accent)] bg-[var(--card)]/95 shadow-xl scale-[1.01]"
          : "border-[var(--accent)]/70 bg-[var(--card)]/85"
      } backdrop-blur-xs`}
    >
      <div className="flex items-center gap-2.5 px-4 text-sm font-medium text-[var(--accent)] select-none">
        <Sparkles size={18} className="shrink-0 animate-pulse" />
        <span className="truncate">
          {draggingSession
            ? `Drop to attach context from "${draggingSession.title}"`
            : "Drop to attach context handover"}
        </span>
      </div>
    </div>
  ) : null;

  const area = (
    <textarea
      ref={areaRef}
      value={text}
      rows={hero ? 3 : 1}
      disabled={ended || cliAgent != null}
      style={{ pointerEvents: showDropTarget ? "none" : undefined }}
      onChange={(e) => {
        setText(e.target.value);
        setCaret(e.target.selectionStart ?? e.target.value.length);
      }}
      onSelect={(e) => setCaret(e.currentTarget.selectionStart ?? 0)}
      onPaste={handlePaste}
      onKeyDown={(e) => {
        // An open menu has the keys first: arrows walk it, Enter or Tab take
        // the highlighted row, Esc closes it and leaves the text alone.
        if (menuOpen && !e.nativeEvent.isComposing) {
          if (e.key === "Escape") {
            e.preventDefault();
            setDismissed(triggerKey);
            return;
          }
          if (menuItems.length > 0) {
            if (e.key === "ArrowDown" || e.key === "ArrowUp") {
              e.preventDefault();
              const step = e.key === "ArrowDown" ? 1 : -1;
              setMenuIndex((i) => (i + step + menuItems.length) % menuItems.length);
              return;
            }
            if ((e.key === "Enter" && !e.shiftKey) || e.key === "Tab") {
              e.preventDefault();
              pick(menuItems[Math.min(menuIndex, menuItems.length - 1)]!);
              return;
            }
          }
        }
        // Plain Enter sends without inserting a newline; shift-Enter still
        // breaks the line.
        if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
          e.preventDefault();
          submit();
        }
      }}
      placeholder={
        activeSkill
          ? `Instruct ${activeSkill.name || activeSkill.id}…`
          : trigger?.kind === "command"
            ? "Type skill name or select from list…"
            : !hasAnyConnectedModel && (hero || sessionId == null)
              ? "Connect a model to start chatting…"
              : cliAgent
                ? `${cliAgentName} runs in its own terminal`
                : busy
                  ? "Queue a message…"
                  : "Do anything…"
      }
      className="block max-h-[240px] w-full resize-none bg-transparent text-[15px] leading-6 text-[var(--ink)] outline-none placeholder:text-[var(--muted)] disabled:opacity-50"
    />
  );

  // A pasted image's chip, the way Claude Code Desktop shows it: a small
  // thumbnail above the text rather than a `@path` string inline — the
  // mention only appears in the message that actually goes out on send.
  const imageRow =
    pastedImages.length > 0 ? (
      <div className="mb-2 flex flex-wrap items-center gap-2">
        {pastedImages.map((img) => (
          <div key={img.id} className="group relative h-11 w-11 shrink-0">
            <button
              type="button"
              title={img.error ? "Couldn't save this image" : "Click to view"}
              onClick={() => void previewPastedImage(img)}
              className={`h-11 w-11 cursor-pointer overflow-hidden rounded-lg border bg-[var(--card)] ${
                img.error ? "border-[var(--danger)]/50" : "border-[var(--border)]"
              }`}
            >
              {img.thumb ? (
                <img
                  src={img.thumb}
                  alt="Attached preview"
                  className={`h-full w-full object-cover ${img.error ? "opacity-40" : ""}`}
                />
              ) : (
                <div className="flex h-full w-full items-center justify-center bg-[var(--hover)] text-[var(--muted)]">
                  <ImageIcon size={16} />
                </div>
              )}
              {img.path == null && !img.error && (
                <span className="absolute inset-0 flex items-center justify-center bg-black/35">
                  <Loader2 size={14} strokeWidth={2.5} className="animate-spin text-white" />
                </span>
              )}
            </button>
            <button
              type="button"
              title="Remove"
              onClick={() => removePastedImage(img.id)}
              className="absolute -right-1.5 -top-1.5 flex h-4 w-4 cursor-pointer items-center justify-center rounded-full border border-[var(--border)] bg-[var(--stage)] text-[var(--muted)] opacity-0 hover:text-[var(--ink)] group-hover:opacity-100"
            >
              <X size={10} strokeWidth={2.5} />
            </button>
          </div>
        ))}
      </div>
    ) : null;

  // Messages sent while the agent works wait here, oldest first, until the
  // turn ends — then the backend sends the next one. Each can go out now
  // (stopping the turn), come back into the box to be edited, or be dropped.
  // Editing is left off one that carries images, which the box can't hold.
  const editQueued = async (queuedId: number) => {
    if (sessionId == null) return;
    const queuedText = await unqueueMessage(sessionId, queuedId);
    if (queuedText == null) return;
    setText((prev) => (prev.trim() ? `${queuedText}\n${prev}` : queuedText));
    requestAnimationFrame(() => areaRef.current?.focus());
  };
  const queueRow =
    sessionId != null && queue && queue.length > 0 ? (
      <div className="mb-1.5 flex flex-col gap-1 px-1">
        {queue.map((queued) => (
          <div
            key={queued.id}
            className="row-in flex min-w-0 items-center gap-2 rounded-xl border border-[var(--border)] bg-[var(--card)] py-1.5 pr-1.5 pl-3 text-[12.5px]"
          >
            <Clock size={12} strokeWidth={2} className="shrink-0 text-[var(--faint)]" />
            <span className="min-w-0 flex-1 truncate text-[var(--muted)]" title={queued.text}>
              {queued.text}
            </span>
            {queued.imageCount > 0 && (
              <span className="shrink-0 text-[11px] text-[var(--faint)]">
                +{queued.imageCount} image{queued.imageCount === 1 ? "" : "s"}
              </span>
            )}
            <button
              type="button"
              title={busy ? "Send now — stops the current turn first" : "Send now"}
              onClick={() => void sendQueuedNow(sessionId, queued.id)}
              className="shrink-0 cursor-pointer rounded-md px-1.5 py-0.5 text-[11px] text-[var(--muted)] hover:bg-[var(--hover)] hover:text-[var(--ink)]"
            >
              Send now
            </button>
            {queued.imageCount === 0 && (
              <button
                type="button"
                title="Edit — back into the box"
                onClick={() => void editQueued(queued.id)}
                className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded-md text-[var(--faint)] hover:bg-[var(--hover)] hover:text-[var(--ink)]"
              >
                <Pencil size={12} strokeWidth={2} />
              </button>
            )}
            <button
              type="button"
              title="Remove from the queue"
              onClick={() => void unqueueMessage(sessionId, queued.id)}
              className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded-md text-[var(--faint)] hover:bg-[var(--hover)] hover:text-[var(--ink)]"
            >
              <X size={12} strokeWidth={2} />
            </button>
          </div>
        ))}
      </div>
    ) : null;

  // Full-size, on demand — the chip only hints at what was pasted. Portaled
  // to the body: the composer's own `backdrop-filter` would otherwise clip a
  // `fixed` overlay to its own bounds instead of the full viewport.
  const lightbox = previewImage
    ? createPortal(
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 p-10"
          onMouseDown={() => setPreviewImage(null)}
        >
          <img
            src={previewImage}
            alt="Pasted image preview"
            className="max-h-full max-w-full rounded-lg object-contain shadow-2xl"
            onMouseDown={(e) => e.stopPropagation()}
          />
          <button
            type="button"
            title="Close"
            onClick={() => setPreviewImage(null)}
            className="absolute right-6 top-6 flex h-8 w-8 cursor-pointer items-center justify-center rounded-full bg-black/40 text-white hover:bg-black/60"
          >
            <X size={16} strokeWidth={2.5} />
          </button>
        </div>,
        document.body,
      )
    : null;

  const activeSkillRow = activeSkill ? (
    <div className="mb-2 flex flex-wrap items-center gap-2 px-1">
      <div className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)]/15 border border-[var(--accent)]/30 px-2.5 py-1 text-xs font-medium text-[var(--ink)] shadow-xs">
        <span className="text-[var(--muted)]">Skill:</span>
        <strong className="text-[var(--accent)] font-semibold">/{activeSkill.id}</strong>
        <button
          type="button"
          title="Remove skill"
          onClick={() => {
            const pattern = new RegExp(`(^|\\s)\\/` + activeSkill.id.replace(/[-/\\^$*+?.()|[\]{}]/g, "\\$&") + `(\\s|$)`, "i");
            const next = text.replace(pattern, " ").trim();
            setText(next);
            setCaret(0);
            areaRef.current?.focus();
          }}
          className="ml-1 -mr-0.5 flex h-3.5 w-3.5 cursor-pointer items-center justify-center rounded-full hover:bg-[var(--hover)] text-[var(--muted)] hover:text-[var(--ink)]"
        >
          <X size={10} strokeWidth={2.5} />
        </button>
      </div>
      {activeSkill.description && (
        <span className="truncate text-[11.5px] text-[var(--muted)] max-w-[340px]" title={activeSkill.description}>
          {activeSkill.description}
        </span>
      )}
    </div>
  ) : null;

  const sourceAgent = attachedContext?.agent || attachedContextSource?.agent || "claude";
  const sourceModel = attachedContext?.model || attachedContextSource?.model || sourceAgent;
  const sourceTitle = attachedContext?.title || attachedContextSource?.title || "Previous Chat";

  const attachedContextRow = (attachedContextSource || attachedContext) ? (
    <div className="mb-2 flex flex-wrap items-center justify-between gap-2 rounded-xl border border-[var(--border)] bg-[var(--card)]/90 px-3 py-1.5 text-xs shadow-xs">
      <div className="flex min-w-0 items-center gap-2">
        <ProviderGlyph
          provider={AGENT_PROVIDER[sourceAgent] ?? sourceAgent}
          size={16}
          color={AGENT_ACCENT[sourceAgent]}
        />
        <div className="flex min-w-0 items-center gap-1.5 truncate">
          <span className="font-semibold text-[var(--ink)]">
            {formatModelTitle(sourceModel)}
          </span>
          <span className="text-[var(--faint)]">•</span>
          <span
            className="truncate text-[var(--muted)]"
            title={sourceTitle}
          >
            Context from "{sourceTitle}"
          </span>
        </div>
      </div>

      <div className="flex shrink-0 items-center gap-2">
        {attachedContextLoading ? (
          <span className="flex items-center gap-1.5 font-medium text-amber-400">
            <Loader2 size={12} className="animate-spin" />
            <span>AI Synthesizing context.md...</span>
          </span>
        ) : (
          <div className="flex items-center gap-2">
            <span className="flex items-center gap-1 font-medium text-[var(--diff-add-fg)]">
              <Check size={12} strokeWidth={2.5} />
              <span>context.md ready</span>
            </span>
            {attachedContext?.markdown && (
              <button
                type="button"
                onClick={() => setShowContextPreview(true)}
                className="flex cursor-pointer items-center gap-1 rounded-md bg-[var(--hover)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink)] hover:bg-[var(--selected)]"
              >
                <FileText size={11} />
                Preview
              </button>
            )}
          </div>
        )}
        <button
          type="button"
          title="Remove attached context"
          onClick={clearAttachedContext}
          className="flex h-5 w-5 cursor-pointer items-center justify-center rounded-full text-[var(--muted)] hover:bg-[var(--hover)] hover:text-[var(--ink)]"
        >
          <X size={12} strokeWidth={2.5} />
        </button>
      </div>
    </div>
  ) : null;

  const contextPreviewModal =
    showContextPreview && attachedContext
      ? createPortal(
          <div
            className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 p-6"
            onClick={() => setShowContextPreview(false)}
          >
            <div
              className="flex max-h-[85vh] w-full max-w-2xl flex-col rounded-2xl border border-[var(--border)] bg-[var(--surface)] p-6 shadow-2xl"
              onClick={(e) => e.stopPropagation()}
            >
              <div className="mb-4 flex items-center justify-between border-b border-[var(--border)] pb-3">
                <div className="flex items-center gap-2.5">
                  <ProviderGlyph
                    provider={AGENT_PROVIDER[attachedContext.agent] ?? attachedContext.agent}
                    size={20}
                    color={AGENT_ACCENT[attachedContext.agent]}
                  />
                  <div>
                    <h3 className="text-sm font-semibold text-[var(--ink)]">
                      Context Handover · {formatModelTitle(attachedContext.model || attachedContext.agent)}
                    </h3>
                    <p className="text-xs text-[var(--muted)]">Source session: {attachedContext.title}</p>
                  </div>
                </div>
                <button
                  type="button"
                  onClick={() => setShowContextPreview(false)}
                  className="flex h-7 w-7 cursor-pointer items-center justify-center rounded-lg text-[var(--muted)] hover:bg-[var(--hover)] hover:text-[var(--ink)]"
                >
                  <X size={15} />
                </button>
              </div>
              <div className="flex-1 overflow-y-auto pr-1 text-sm text-[var(--ink)] leading-relaxed">
                <Markdown text={attachedContext.markdown} />
              </div>
              <div className="mt-4 flex items-center justify-between border-t border-[var(--border)] pt-3 text-xs text-[var(--muted)]">
                <span className="truncate max-w-[420px]">
                  {attachedContext.filePath ? `File: ${attachedContext.filePath}` : "In-memory handover"}
                </span>
                <button
                  type="button"
                  onClick={() => void navigator.clipboard?.writeText(attachedContext.markdown)}
                  className="flex cursor-pointer items-center gap-1.5 rounded-md bg-[var(--hover)] px-2.5 py-1 text-xs text-[var(--ink)] hover:bg-[var(--selected)]"
                >
                  <Copy size={12} /> Copy Markdown
                </button>
              </div>
            </div>
          </div>,
          document.body,
        )
      : null;

  const plusMenu = (
    <ComposerPlusMenu
      view={plusView}
      onView={setPlusView}
      sessions={availableHandoverSessions}
      hasContext={hasContext}
      align={hero || sessionId == null ? "right" : "left"}
      onAddFiles={() => void attach()}
      onAddFolder={() => void attachFolder()}
      onSlash={openSlashMenu}
      onPassContext={(s) =>
        void attachContextFromSession({
          id: s.id,
          title: s.title,
          agent: s.agent,
          model: s.modelOverride || s.model || null,
        })
      }
      onOpenMcp={() => openLibrary("mcp")}
      onOpenSkills={() => openLibrary("skills")}
    />
  );

  const sendButton = busy ? (
    <button
      type="button"
      title={`Stop the turn · ${modShortcut("⎋")}`}
      onClick={() => {
        if (sessionId != null) void interrupt(sessionId);
      }}
      className="flex h-8 w-8 shrink-0 cursor-pointer items-center justify-center rounded-full bg-[#f2f2f5] text-[#0c0c0e] hover:opacity-85"
    >
      <Square size={12} strokeWidth={2} fill="currentColor" />
    </button>
  ) : (
    // Always the same light disc, the way the reference draws it even over
    // an empty box — `submit` is what refuses an empty or ended send. In CLI
    // mode it opens the terminal instead, which needs no message.
    <button
      type="button"
      title={cliAgent ? `Open the ${cliAgentName} CLI` : "Send · ⏎"}
      aria-disabled={!cliAgent && (!hasContent || ended)}
      onClick={submit}
      className="flex h-8 w-8 shrink-0 cursor-pointer items-center justify-center rounded-full bg-[#f2f2f5] text-[#0c0c0e] hover:opacity-85"
    >
      {cliAgent ? (
        <TerminalSquare size={15} strokeWidth={2.5} />
      ) : (
        <ArrowUp size={16} strokeWidth={2.5} />
      )}
    </button>
  );

  if (hero || sessionId == null) {
    return (
      <div className="relative w-full min-w-0">
        {menuOpen && !(trigger?.kind === "command" && menuItems.length === 0) && (
          <ComposerMenu
            items={menuItems}
            index={Math.min(menuIndex, Math.max(0, menuItems.length - 1))}
            status={menuStatus}
            onHover={setMenuIndex}
            onPick={pick}
          />
        )}
        <div
          ref={wrapRef}
          data-context-drop
          onDragEnter={handleDragEnter}
          onDragOver={handleDragOver}
          onDragLeave={handleDragLeave}
          onDrop={handleDrop}
          className={`composer relative w-full rounded-2xl px-5 py-4 ${
            showDropTarget ? "ring-2 ring-[var(--accent)] bg-[var(--card)]" : ""
          }`}
        >
          {dropOverlay}
          {hasAnyConnectedModel && connectionNotice ? (
            <div className="mb-3 flex items-center justify-between gap-3 rounded-lg border border-amber-400/25 bg-amber-400/10 px-3 py-2 text-[12px] text-amber-200">
              <span className="flex min-w-0 items-center gap-1.5">
                <TriangleAlert size={13} strokeWidth={2} className="shrink-0" />
                <span className="truncate">{connectionNotice}</span>
              </span>
              <button
                type="button"
                onClick={() => openSettings("agents", nextAgentId ?? undefined)}
                className="shrink-0 cursor-pointer font-medium underline underline-offset-2 hover:text-amber-100"
              >
                Connect models
              </button>
            </div>
          ) : null}
          {attachedContextRow}
          {activeSkillRow}
          {imageRow}
          {area}
          {/* Picker left, actions right — the launch picker chooses what the
            next session starts with (agent, model, effort). */}
          <div className="mt-3 flex min-w-0 items-center justify-between gap-2.5">
            <div className="min-w-0">
              <AgentPicker />
            </div>
            <div className="flex shrink-0 items-center gap-2">
              {!cliAgent && (
                <UsageMeter
                  usage={{
                    inputTokens: 0,
                    outputTokens: 0,
                    cacheCreationTokens: 0,
                    cacheReadTokens: 0,
                    totalTokens: 0,
                    contextTokens: 0,
                    contextWindow: 0,
                    turns: 0,
                  }}
                  costUsd={0}
                  claudeUsage={claudeActive ? claudeUsage : null}
                  codexUsage={codexActive ? codexUsage : null}
                  antigravityUsage={antigravityActive ? antigravityUsage : null}
                  opencodeUsage={opencodeActive ? opencodeUsage : null}
                  showPercent
                  model={
                    nextAgentId
                      ? selectNextModel(composerModelPick, defaultModels, nextAgentId) || null
                      : null
                  }
                  onRefresh={
                    antigravityActive
                      ? () => fetchAntigravityUsage(true)
                      : claudeActive
                        ? fetchClaudeUsage
                        : codexActive
                          ? fetchCodexUsage
                          : opencodeActive
                            ? fetchOpencodeUsage
                            : undefined
                  }
                />
              )}
              {plusMenu}
              {sendButton}
            </div>
          </div>
          {lightbox}
          {contextPreviewModal}
        </div>
      </div>
    );
  }

  // Where this session runs — fixed once it starts, so these are labels, not
  // menus. A worktree session is named for what it is; the branch is the
  // worktree's own, or whatever the project folder was on.
  const worktree = session?.worktree ?? null;
  const branch = worktree?.branch ?? session?.branch ?? null;

  return (
    <div ref={wrapRef} className="w-full min-w-0">
      {sessionNotice && (
        <div className="mb-2 flex items-center justify-between gap-3 rounded-lg border border-amber-400/25 bg-amber-400/10 px-3 py-2 text-[12px] text-amber-200">
          <span className="flex min-w-0 items-center gap-1.5">
            <TriangleAlert size={13} strokeWidth={2} className="shrink-0" />
            <span className="truncate">{sessionNotice}</span>
          </span>
          <button
            type="button"
            onClick={() => openSettings("agents", agent ?? undefined)}
            className="shrink-0 cursor-pointer font-medium underline underline-offset-2 hover:text-amber-100"
          >
            Connect models
          </button>
        </div>
      )}
      {queueRow}
      {/* One DOM for both widths — only classes change — so the text box is
        never remounted (and never loses focus or its caret) as the column is
        dragged across the breakpoint. */}
      <div className="relative">
        {/* A `/` that matches no command is most likely a path being typed:
          say nothing rather than "no match" under every keystroke. */}
        {menuOpen && !(trigger?.kind === "command" && menuItems.length === 0) && (
          <ComposerMenu
            items={menuItems}
            index={Math.min(menuIndex, Math.max(0, menuItems.length - 1))}
            status={menuStatus}
            onHover={setMenuIndex}
            onPick={pick}
          />
        )}
        <div
          data-context-drop
          onDragEnter={handleDragEnter}
          onDragOver={handleDragOver}
          onDragLeave={handleDragLeave}
          onDrop={handleDrop}
          className={`composer relative flex w-full flex-wrap items-end gap-x-2 rounded-[26px] py-2 pr-2 pl-2 ${
            narrow ? "gap-y-1" : ""
          } ${showDropTarget ? "ring-2 ring-[var(--accent)]" : ""}`}
        >
          {dropOverlay}
          {attachedContextRow && (
            <div className="order-first basis-full px-2 pt-1">{attachedContextRow}</div>
          )}
          {activeSkillRow && <div className="order-first basis-full px-2 pt-1">{activeSkillRow}</div>}
          {imageRow && <div className="order-first basis-full px-2 pt-1">{imageRow}</div>}
          <div className={narrow ? "order-2 flex items-center gap-1" : "order-1 flex items-center gap-1"}>
            {plusMenu}
          </div>
          <div
            className={`order-1 min-w-0 py-1 ${narrow ? "w-full basis-full px-2.5" : "flex-1 pr-1"}`}
          >
            {area}
          </div>
          <div
            className={`order-2 flex min-w-0 items-center justify-end gap-1.5 ${
              narrow ? "flex-1" : "max-w-[46%] shrink-0"
            }`}
          >
            {agent != null && (
              <SessionModelPicker sessionId={sessionId} agent={agent} compact={compact && !narrow} />
            )}
            {sendButton}
          </div>
        </div>
      </div>
      <div
        data-composer-footer
        className="flex min-w-0 items-center justify-between gap-3 px-4 pt-2.5 text-[13px] text-[var(--muted)] select-none"
      >
        <div className="flex min-w-0 items-center gap-4">
          <span
            title={
              worktree
                ? `Running in its own worktree at ${worktree.path} (cut from ${worktree.base})`
                : `Running in the project folder — ${session?.cwd ?? ""}`
            }
            className="flex min-w-0 shrink-0 items-center gap-1.5"
          >
            {worktree ? (
              <FolderTree size={15} strokeWidth={1.8} className="shrink-0" />
            ) : (
              <Folder size={15} strokeWidth={1.8} className="shrink-0" />
            )}
            {!compact && (
              <span className="whitespace-nowrap">{worktree ? "Worktree" : "Local checkout"}</span>
            )}
          </span>
          {branch && (
            <span title={`On ${branch}`} className="flex min-w-0 items-center gap-1.5">
              <GitBranch size={14} strokeWidth={1.8} className="shrink-0" />
              <span className="truncate">{branch}</span>
            </span>
          )}
        </div>
        <div className="flex shrink-0 items-center gap-1">
          {canCompact && (
            <button
              type="button"
              title="Compact the conversation: Claude summarizes it so far and carries on from the summary, freeing up context. The transcript here stays as it is."
              onClick={() => void send(sessionId, "/compact")}
              className="flex shrink-0 cursor-pointer items-center gap-1.5 rounded-full px-2 py-0.5 hover:bg-[var(--hover)] hover:text-[var(--ink)]"
            >
              <FoldVertical size={14} strokeWidth={1.8} className="shrink-0" />
              {!compact && <span className="whitespace-nowrap">Compact</span>}
            </button>
          )}
          {agent != null && <ModeInfo sessionId={sessionId} agent={agent} mode={mode} />}
          <UsageMeter
            usage={
              transcript?.usage ?? {
                inputTokens: 0,
                outputTokens: 0,
                cacheCreationTokens: 0,
                cacheReadTokens: 0,
                totalTokens: 0,
                contextTokens: 0,
                contextWindow: 0,
                turns: 0,
              }
            }
            costUsd={transcript?.totalCostUsd ?? 0}
            claudeUsage={claudeActive ? claudeUsage : null}
            codexUsage={codexActive ? codexUsage : null}
            antigravityUsage={antigravityActive ? antigravityUsage : null}
            opencodeUsage={opencodeActive ? opencodeUsage : null}
            showPercent
            modelWindow={modelWindow}
            model={transcript?.model ?? session?.modelOverride ?? null}
            onRefresh={
              antigravityActive
                ? () => fetchAntigravityUsage(true)
                : claudeActive
                  ? fetchClaudeUsage
                  : codexActive
                    ? fetchCodexUsage
                    : opencodeActive
                      ? fetchOpencodeUsage
                      : undefined
            }
          />
        </div>
      </div>
      {lightbox}
      {contextPreviewModal}
    </div>
  );
}
