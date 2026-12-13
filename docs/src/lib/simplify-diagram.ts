import type { CatalogWorkflow } from "./catalog";

export type NodeKind =
  | "acp"
  | "llm"
  | "decide"
  | "exec"
  | "http"
  | "mcp"
  | "human"
  | "outcome"
  | "stopped"
  | "step";

export type ServiceIcon =
  | NodeKind
  | "claude"
  | "openai"
  | "gemini"
  | "agy"
  | "github"
  | "git"
  | "gmail"
  | "postgres"
  | "discord"
  | "gdrive"
  | "gdocs"
  | "gcalendar"
  | "telegram"
  | "whatsapp"
  | "search";

export interface SimplifiedNode {
  id: string;
  label: string;
  kind: NodeKind;
  icon: ServiceIcon;
  roleLabel?: string;
  parallelGroup?: string;
  parallelLabel?: string;
  isInitial?: boolean;
  isFinal?: boolean;
  rank: number;
  lane: number; // centered float lane, e.g. -1, 0, 1
}

export interface SimplifiedEdge {
  from: string;
  to: string;
  label?: string;
  isLoopBack?: boolean;
  isHuman?: boolean;
}

export interface ParallelGroupBox {
  id: string;
  label: string;
  memberIds: string[];
  rank: number;
  minLane: number;
  maxLane: number;
}

export interface SimplifiedGraph {
  workflowId: string;
  title: string;
  description: string;
  nodes: SimplifiedNode[];
  edges: SimplifiedEdge[];
  parallelGroups: ParallelGroupBox[];
  stats: {
    rawNodes: number;
    rawEdges: number;
    simplifiedNodes: number;
    simplifiedEdges: number;
  };
}

interface RawEdge {
  from: string;
  to: string;
  label: string;
}

interface ParsedBlock {
  id: string;
  parent: string | null;
  isParallel: boolean;
  children: Set<string>;
  childBlocks: string[];
  initialChild: string | null;
}

const IGNORED_TERMINAL_RE = /^(failed|error|aborted|cancelled|canceled|timed_out|timeout_failed)$/i;
const IGNORED_EVENT_RE = /^(ABORT|CANCEL|TIMEOUT|ERROR)$/i;
const IMPLICIT_GUARDS = new Set(["lambda", "http_ok", "has_diff", "ok", "valid", "valid_choice", "success", "submitted_problem"]);

function humanizeId(id: string): string {
  const special: Record<string, string> = {
    awaiting_human: "Human in the Loop",
    awaiting_plan_approval: "Human Plan Approval",
    gather_problem: "Describe Problem",
    loading_diff: "Load Diff",
    posting_review: "Post Review",
    running_checks: "Run Checks",
    capturing_diff: "Capture Diff",
    classify_message: "Classify",
    fetch_message: "Fetch Message",
    list_messages: "List Messages",
    load_labels: "Load Labels",
    create_label: "Create Label",
    apply_label: "Apply Label",
    next_message: "Next Message",
    agy: "Antigravity",
    claude: "Claude",
    codex: "Codex",
    pr: "PR",
    sql: "SQL",
    rag: "RAG",
  };
  if (special[id]) return special[id];
  return id
    .replace(/_run$/, "")
    .split("_")
    .filter(Boolean)
    .map((w) => {
      const upper = w.toUpperCase();
      if (["PR", "SQL", "API", "LLM", "MCP", "ACP", "RAG", "URL", "PDF"].includes(upper)) {
        return upper;
      }
      if (w === "agy") return "Antigravity";
      return w.charAt(0).toUpperCase() + w.slice(1);
    })
    .join(" ");
}

function humanizeGuardOrEvent(raw: string): string {
  const clean = raw.trim();
  if (!clean) return "";
  const map: Record<string, string> = {
    tests_passed: "Tests pass",
    can_retry: "Retry",
    approved: "Approved",
    confident_existing: "Confident",
    confident: "New label",
    already_triaged: "Already triaged",
    queue_empty: "Queue empty",
    existing_choice: "Use existing",
    is_consensus: "Consensus",
    has_quorum: "Quorum",
    APPROVE: "Approve",
    APPROVE_LABEL: "Approve",
    REQUEST_CHANGES: "Request changes",
    REQUEST_REVISIONS: "Revise",
    COMMENT: "Comment",
    RETRY: "Retry",
    SKIP_MESSAGE: "Skip",
    SELECT_OPTION: "Select option",
    SUBMIT_PROBLEM: "Submit",
  };
  if (map[clean]) return map[clean];
  return clean
    .toLowerCase()
    .split("_")
    .filter(Boolean)
    .map((w, i) => (i === 0 ? w.charAt(0).toUpperCase() + w.slice(1) : w))
    .join(" ");
}

function parseMermaidStatechart(diagram: string): {
  blocks: Map<string, ParsedBlock>;
  edges: RawEdge[];
  rootInitial: string | null;
  finalIds: Set<string>;
} {
  const blocks = new Map<string, ParsedBlock>();
  const edges: RawEdge[] = [];
  const finalIds = new Set<string>();
  let rootInitial: string | null = null;

  const stack: string[] = [];
  const lines = diagram.split(/\r?\n/);

  for (const rawLine of lines) {
    const line = rawLine.trim();
    if (!line || line === "stateDiagram-v2") continue;

    if (line === "--") {
      const top = stack[stack.length - 1];
      if (top) {
        const blk = blocks.get(top);
        if (blk) blk.isParallel = true;
      }
      continue;
    }

    const blockStart = line.match(/^state\s+([A-Za-z0-9_]+)\s*\{$/);
    if (blockStart) {
      const id = blockStart[1];
      const parent = stack.length > 0 ? stack[stack.length - 1] : null;
      blocks.set(id, {
        id,
        parent,
        isParallel: false,
        children: new Set(),
        childBlocks: [],
        initialChild: null,
      });
      if (parent) {
        blocks.get(parent)?.childBlocks.push(id);
      }
      stack.push(id);
      continue;
    }

    if (line === "}") {
      stack.pop();
      continue;
    }

    const trans = line.match(/^(\[\*\]|[A-Za-z0-9_]+)\s*-->\s*(\[\*\]|[A-Za-z0-9_]+)(?:\s*:\s*(.+))?$/);
    if (trans) {
      const from = trans[1];
      const to = trans[2];
      const label = (trans[3] ?? "").trim();

      if (from === "[*]") {
        const top = stack[stack.length - 1];
        if (top) {
          const blk = blocks.get(top);
          if (blk && !blk.initialChild) blk.initialChild = to;
        } else if (!rootInitial) {
          rootInitial = to;
        }
      } else if (to === "[*]") {
        finalIds.add(from);
      } else {
        edges.push({ from, to, label });
      }
      continue;
    }

    const invokeDecl = line.match(/^([A-Za-z0-9_]+)\s*:/);
    if (invokeDecl) {
      const top = stack[stack.length - 1];
      if (top) blocks.get(top)?.children.add(invokeDecl[1]);
    }
  }

  return { blocks, edges, rootInitial, finalIds };
}

function parseEdgeMeta(rawLabel: string): {
  isError: boolean;
  isIgnoredEvent: boolean;
  isHuman: boolean;
  displayLabel: string;
} {
  if (!rawLabel) {
    return { isError: false, isIgnoredEvent: false, isHuman: false, displayLabel: "" };
  }

  // Strip trailing `/ assign ...`
  const withoutAssign = rawLabel.replace(/\s*\/\s*assign\s+.+$/i, "").trim();

  // Extract optional `[guard]`
  const guardMatch = withoutAssign.match(/\[([^\]]+)\]/);
  const guard = guardMatch ? guardMatch[1].trim() : "";
  const eventPart = withoutAssign.replace(/\s*\[[^\]]+\]\s*/, "").trim();

  if (eventPart.startsWith("error.invoke.") || eventPart.startsWith("error.")) {
    return { isError: true, isIgnoredEvent: false, isHuman: false, displayLabel: "" };
  }

  if (IGNORED_EVENT_RE.test(eventPart)) {
    return { isError: false, isIgnoredEvent: true, isHuman: false, displayLabel: "" };
  }

  const isInternal =
    eventPart.startsWith("done.invoke.") ||
    eventPart === "always" ||
    eventPart === "onDone" ||
    eventPart.startsWith("after(") ||
    eventPart === "";

  const isHuman = !isInternal && /^[A-Z][A-Z0-9_]*$/.test(eventPart);

  let displayLabel = "";
  if (guard && !IMPLICIT_GUARDS.has(guard)) {
    displayLabel = humanizeGuardOrEvent(guard);
  } else if (isHuman) {
    displayLabel = humanizeGuardOrEvent(eventPart);
  } else if (eventPart.startsWith("after(")) {
    displayLabel = "Timer";
  }

  return { isError: false, isIgnoredEvent: false, isHuman, displayLabel };
}

function resolveServiceIcon(
  id: string,
  kind: NodeKind,
  workflow: CatalogWorkflow,
): { icon: ServiceIcon; roleLabel?: string } {
  const lower = id.toLowerCase();
  const secretNames = new Set((workflow.inspection.secrets ?? []).map((s) => s.name));
  const model = String(workflow.inspection.context_defaults?.model ?? "").toLowerCase();
  const capDetails = new Set(
    (workflow.inspection.capabilities ?? []).flatMap((c: any) => (c.details ?? []) as string[]),
  );

  // 1. Specific ACP coding agents
  if (kind === "acp") {
    if (lower === "claude" || lower.startsWith("claude_")) {
      return { icon: "claude", roleLabel: "Claude Code" };
    }
    if (lower === "codex" || lower.startsWith("codex_")) {
      return { icon: "openai", roleLabel: "Codex" };
    }
    if (lower === "agy" || lower.startsWith("agy_")) {
      return { icon: "agy", roleLabel: "Antigravity" };
    }
    return { icon: "acp" };
  }

  // 2. Specific LLM providers (from default model)
  if (kind === "llm") {
    if (model.startsWith("gpt-") || model.startsWith("o1") || model.startsWith("o3")) {
      return { icon: "openai", roleLabel: "OpenAI" };
    }
    if (model.startsWith("claude-")) {
      return { icon: "claude", roleLabel: "Claude" };
    }
    if (model.startsWith("gemini-")) {
      return { icon: "gemini", roleLabel: "Gemini" };
    }
    return { icon: "llm" };
  }

  // 3. Specific CLI / Exec services (Git, GitHub, Postgres, Discord, Telegram)
  if (kind === "exec") {
    if (secretNames.has("POSTGRES_CONNECTION_URL") && /schema|query|sql|read_only|postgres/i.test(lower)) {
      return { icon: "postgres", roleLabel: "Postgres" };
    }
    if (secretNames.has("DISCORD_WEBHOOK_URL") && /discord/i.test(lower)) {
      return { icon: "discord", roleLabel: "Discord" };
    }
    if ((secretNames.has("GH_TOKEN") || capDetails.has("gh")) && /review|pr|contributor|github/i.test(lower)) {
      return { icon: "github", roleLabel: "GitHub" };
    }
    if (capDetails.has("git") && /diff|commit|patch|worktree|branch|git/i.test(lower)) {
      return { icon: "git", roleLabel: "Git" };
    }
    if (secretNames.has("TELEGRAM_BOT_TOKEN") && /poll|reply|voice|telegram/i.test(lower)) {
      return { icon: "telegram", roleLabel: "Telegram" };
    }
    return { icon: "exec" };
  }

  // 4. Specific HTTP / API services (Gmail, Drive, Docs, Calendar, WhatsApp)
  if (kind === "http") {
    if (secretNames.has("GMAIL_ACCESS_TOKEN")) {
      return { icon: "gmail", roleLabel: "Gmail" };
    }
    if (secretNames.has("GOOGLE_CALENDAR_ACCESS_TOKEN") && /avail|calendar|slot/i.test(lower)) {
      return { icon: "gcalendar", roleLabel: "Calendar" };
    }
    if (secretNames.has("GOOGLE_DRIVE_ACCESS_TOKEN") && /doc|drive|fetch/i.test(lower)) {
      return { icon: "gdrive", roleLabel: "Google Drive" };
    }
    if (secretNames.has("GOOGLE_DOCS_ACCESS_TOKEN") && /doc/i.test(lower)) {
      return { icon: "gdocs", roleLabel: "Google Docs" };
    }
    if (secretNames.has("WHATSAPP_ACCESS_TOKEN") && /reply|media|whatsapp/i.test(lower)) {
      return { icon: "whatsapp", roleLabel: "WhatsApp" };
    }
    return { icon: "http" };
  }

  // 5. Specific MCP tools (Search, etc.)
  if (kind === "mcp") {
    if (capDetails.has("mcp.serpapi.com") || secretNames.has("SERPAPI_API_KEY") || /search/i.test(lower)) {
      return { icon: "search", roleLabel: "Web Search" };
    }
    return { icon: "mcp" };
  }

  return { icon: kind };
}

export function simplifyWorkflow(workflow: CatalogWorkflow): SimplifiedGraph {
  const diagram = workflow.inspection.diagram ?? "";
  const { blocks, edges: rawEdges, rootInitial, finalIds } = parseMermaidStatechart(diagram);

  // Driver lookup from inspection.capabilities
  const driverByState = new Map<string, NodeKind>();
  for (const cap of workflow.inspection.capabilities ?? []) {
    const kind = (cap as any).kind as string | undefined;
    const states = ((cap as any).states ?? []) as string[];
    if (!kind) continue;
    const mapped: NodeKind =
      kind === "acp" ||
      kind === "llm" ||
      kind === "decide" ||
      kind === "exec" ||
      kind === "http" ||
      kind === "mcp"
        ? kind
        : "step";
    for (const s of states) {
      driverByState.set(s, mapped);
    }
  }

  // Identify parallel containers and their branch regions (preserve branches visually!)
  const parallelContainers = new Map<
    string,
    { label: string; branches: { id: string; innerState: string; kind: NodeKind }[] }
  >();
  const hiddenInternalStates = new Set<string>();

  for (const [id, blk] of blocks.entries()) {
    if (!blk.isParallel) continue;
    const branches: { id: string; innerState: string; kind: NodeKind }[] = [];
    for (const regionId of blk.childBlocks) {
      const region = blocks.get(regionId);
      if (!region) continue;
      const innerState = region.initialChild ?? Array.from(region.children)[0] ?? regionId;
      const kind = driverByState.get(innerState) ?? driverByState.get(regionId) ?? "acp";
      branches.push({ id: regionId, innerState, kind });

      // Mark internal *_run / *_done states as collapsed into the branch node
      hiddenInternalStates.add(innerState);
      for (const c of region.children) hiddenInternalStates.add(c);
      hiddenInternalStates.add(`${regionId}_done`);
    }
    if (branches.length > 0) {
      parallelContainers.set(id, { label: humanizeId(id), branches });
    }
  }

  // Transparent non-parallel compound wrappers (e.g. `loop` -> `building`)
  const compoundRedirect = new Map<string, string>();
  for (const [id, blk] of blocks.entries()) {
    if (blk.isParallel) continue;
    // Skip parallel branch region blocks themselves
    if (blk.parent && parallelContainers.has(blk.parent)) continue;
    if (blk.initialChild) {
      compoundRedirect.set(id, blk.initialChild);
    }
  }

  const resolveSingle = (stateId: string): string => {
    let cur = stateId;
    const seen = new Set<string>();
    while (compoundRedirect.has(cur) && !seen.has(cur)) {
      seen.add(cur);
      cur = compoundRedirect.get(cur)!;
    }
    return cur;
  };

  // Identify human-wait states that would only have 1 forward edge unless we keep their direct CANCEL/ABORT exit
  const rawHumanNonCancelTargets = new Map<string, Set<string>>();
  const rawHumanCancelEdges: RawEdge[] = [];
  for (const re of rawEdges) {
    if (hiddenInternalStates.has(re.from) || hiddenInternalStates.has(re.to)) continue;
    if (compoundRedirect.has(re.from)) continue;
    const meta = parseEdgeMeta(re.label);
    if (meta.isError) continue;
    const isHitlState = /awaiting|human|approval/i.test(re.from);
    if (!isHitlState) continue;
    if (meta.isIgnoredEvent) {
      rawHumanCancelEdges.push(re);
    } else if (!IGNORED_TERMINAL_RE.test(re.to)) {
      if (!rawHumanNonCancelTargets.has(re.from)) rawHumanNonCancelTargets.set(re.from, new Set());
      rawHumanNonCancelTargets.get(re.from)!.add(re.to);
    }
  }
  const keepHitlCancelFor = new Set<string>();
  for (const re of rawHumanCancelEdges) {
    const fwdCount = rawHumanNonCancelTargets.get(re.from)?.size ?? 0;
    if (fwdCount <= 1) keepHitlCancelFor.add(re.from);
  }

  // Build expected-case edges (ignore technical error handling; keep HITL cancel/reject if it's the only alternate branch)
  const edgeAccumulator = new Map<
    string,
    { from: string; to: string; labels: string[]; isHuman: boolean }
  >();

  for (const re of rawEdges) {
    // Skip internal parallel branch transitions (e.g. security_run -> security_done)
    if (hiddenInternalStates.has(re.from) || hiddenInternalStates.has(re.to)) continue;

    // Ignore error edges; keep HITL cancel/abort only when needed to show a 2nd human outcome
    const meta = parseEdgeMeta(re.label);
    if (meta.isError) continue;

    const allowHitlCancel = meta.isIgnoredEvent && keepHitlCancelFor.has(re.from);
    if (meta.isIgnoredEvent && !allowHitlCancel) continue;
    if (!allowHitlCancel && (IGNORED_TERMINAL_RE.test(re.to) || IGNORED_TERMINAL_RE.test(re.from))) {
      continue;
    }

    // Skip edges originating from a flattened compound wrapper (typically ABORT/TIMEOUT)
    if (compoundRedirect.has(re.from)) continue;

    const displayLabel = allowHitlCancel
      ? humanizeGuardOrEvent(re.label.replace(/\s*\/\s*assign\s+.+$/i, "").trim())
      : meta.displayLabel;
    const edgeIsHuman = allowHitlCancel ? true : meta.isHuman;

    const fromIds = parallelContainers.has(re.from)
      ? parallelContainers.get(re.from)!.branches.map((b) => b.id)
      : [resolveSingle(re.from)];

    const toIds = parallelContainers.has(re.to)
      ? parallelContainers.get(re.to)!.branches.map((b) => b.id)
      : [resolveSingle(re.to)];

    for (const f of fromIds) {
      for (const t of toIds) {
        if (f === t) continue;
        const key = `${f}-->${t}`;
        const existing = edgeAccumulator.get(key);
        if (!existing) {
          edgeAccumulator.set(key, {
            from: f,
            to: t,
            labels: displayLabel ? [displayLabel] : [],
            isHuman: edgeIsHuman,
          });
        } else {
          if (displayLabel && !existing.labels.includes(displayLabel)) {
            existing.labels.push(displayLabel);
          }
          if (edgeIsHuman) existing.isHuman = true;
        }
      }
    }
  }

  // Collect reachable nodes from initial
  const initialNodes = rootInitial
    ? parallelContainers.has(rootInitial)
      ? parallelContainers.get(rootInitial)!.branches.map((b) => b.id)
      : [resolveSingle(rootInitial)]
    : [];

  const outgoing = new Map<string, string[]>();
  for (const e of edgeAccumulator.values()) {
    if (!outgoing.has(e.from)) outgoing.set(e.from, []);
    outgoing.get(e.from)!.push(e.to);
  }

  const reachable = new Set<string>();
  const queue = [...initialNodes];
  for (const n of queue) reachable.add(n);
  while (queue.length > 0) {
    const cur = queue.shift()!;
    for (const nxt of outgoing.get(cur) ?? []) {
      if (!reachable.has(nxt)) {
        reachable.add(nxt);
        queue.push(nxt);
      }
    }
  }

  // Filter edges to reachable nodes
  const finalEdges: SimplifiedEdge[] = [];
  const hasHumanOutgoing = new Set<string>();

  for (const acc of edgeAccumulator.values()) {
    if (!reachable.has(acc.from) || !reachable.has(acc.to)) continue;
    if (acc.isHuman) hasHumanOutgoing.add(acc.from);
    let label = "";
    if (acc.labels.length === 1) {
      label = acc.labels[0];
    } else if (acc.labels.length === 2) {
      label = acc.labels.join(" / ");
    } else if (acc.labels.length >= 3) {
      // Avoid redundant "Human decision" — keep concise action label or omit when obvious
      label = acc.isHuman ? "Proceed" : acc.labels.slice(0, 2).join(" / ");
    }
    finalEdges.push({
      from: acc.from,
      to: acc.to,
      label: label || undefined,
      isHuman: acc.isHuman,
    });
  }

  // Deduplicate identical labels across parallel fan-out / fan-in edges (show once on middle branch)
  for (const [gid, pg] of parallelContainers.entries()) {
    const branchIds = pg.branches.map((b) => b.id).filter((id) => reachable.has(id));
    if (branchIds.length < 2) continue;
    // Sort branches in display order so the middle branch holds the shared label
    const sortedBranches = [...branchIds].sort((a, b) => a.localeCompare(b));
    const midBranch = sortedBranches[Math.floor(sortedBranches.length / 2)];
    for (const e of finalEdges) {
      if (branchIds.includes(e.to) && e.to !== midBranch) {
        e.label = undefined;
      }
      if (branchIds.includes(e.from) && e.from !== midBranch) {
        e.label = undefined;
      }
    }
  }

  // Build node map with kinds
  const parallelLookup = new Map<string, { groupId: string; groupLabel: string; kind: NodeKind }>();
  for (const [gid, pg] of parallelContainers.entries()) {
    for (const b of pg.branches) {
      parallelLookup.set(b.id, { groupId: gid, groupLabel: pg.label, kind: b.kind });
    }
  }

  const nodeMap = new Map<string, SimplifiedNode>();
  for (const id of reachable) {
    const pInfo = parallelLookup.get(id);
    const isFinal = finalIds.has(id) && !(outgoing.get(id)?.some((t) => reachable.has(t)));
    let kind: NodeKind = "step";
    if (pInfo) {
      kind = pInfo.kind;
    } else if (driverByState.has(id)) {
      kind = driverByState.get(id)!;
    } else if (hasHumanOutgoing.has(id) || /human|approval|gather_/i.test(id)) {
      kind = "human";
    } else if (isFinal) {
      kind = IGNORED_TERMINAL_RE.test(id) ? "stopped" : "outcome";
    }

    const svc = resolveServiceIcon(id, kind, workflow);

    nodeMap.set(id, {
      id,
      label: humanizeId(id),
      kind,
      icon: svc.icon,
      roleLabel: svc.roleLabel,
      parallelGroup: pInfo?.groupId,
      parallelLabel: pInfo?.groupLabel,
      isInitial: initialNodes.includes(id),
      isFinal,
      rank: 0,
      lane: 0,
    });
  }

  // Detect back-edges using DFS from initial nodes so ranking is acyclic
  const stateColor = new Map<string, 0 | 1 | 2>(); // 0=unvisited, 1=visiting, 2=done
  const backEdgeKeys = new Set<string>();
  const adj = new Map<string, string[]>();
  for (const e of finalEdges) {
    if (!adj.has(e.from)) adj.set(e.from, []);
    adj.get(e.from)!.push(e.to);
  }

  const dfs = (u: string) => {
    stateColor.set(u, 1);
    for (const v of adj.get(u) ?? []) {
      const c = stateColor.get(v) ?? 0;
      if (c === 1) {
        backEdgeKeys.add(`${u}-->${v}`);
      } else if (c === 0) {
        dfs(v);
      }
    }
    stateColor.set(u, 2);
  };
  for (const start of initialNodes) {
    if ((stateColor.get(start) ?? 0) === 0) dfs(start);
  }
  for (const id of nodeMap.keys()) {
    if ((stateColor.get(id) ?? 0) === 0) dfs(id);
  }

  // Longest-path rank assignment on the DAG (ignoring back-edges)
  const rank = new Map<string, number>();
  for (const id of nodeMap.keys()) rank.set(id, 0);

  for (let iter = 0; iter < nodeMap.size; iter++) {
    let changed = false;
    for (const e of finalEdges) {
      if (backEdgeKeys.has(`${e.from}-->${e.to}`)) continue;
      const rFrom = rank.get(e.from) ?? 0;
      const rTo = rank.get(e.to) ?? 0;
      if (rFrom + 1 > rTo) {
        rank.set(e.to, rFrom + 1);
        changed = true;
      }
    }
    // Keep parallel group members aligned on the same rank
    for (const [, pg] of parallelContainers.entries()) {
      const members = pg.branches.map((b) => b.id).filter((id) => rank.has(id));
      if (members.length === 0) continue;
      const maxR = Math.max(...members.map((m) => rank.get(m) ?? 0));
      for (const m of members) {
        if ((rank.get(m) ?? 0) < maxR) {
          rank.set(m, maxR);
          changed = true;
        }
      }
    }
    if (!changed) break;
  }

  // Group nodes by rank and assign centered lanes
  const byRank = new Map<number, SimplifiedNode[]>();
  for (const node of nodeMap.values()) {
    node.rank = rank.get(node.id) ?? 0;
    if (!byRank.has(node.rank)) byRank.set(node.rank, []);
    byRank.get(node.rank)!.push(node);
  }

  for (const [, list] of byRank.entries()) {
    // Keep parallel group members contiguous and outcomes on the main spine
    list.sort((a, b) => {
      if (a.parallelGroup && b.parallelGroup && a.parallelGroup === b.parallelGroup) {
        return a.id.localeCompare(b.id);
      }
      if (a.kind === "outcome" && b.kind !== "outcome") return -1;
      if (b.kind === "outcome" && a.kind !== "outcome") return 1;
      if (a.kind === "stopped" && b.kind !== "stopped") return 1;
      if (b.kind === "stopped" && a.kind !== "stopped") return -1;
      if (a.kind === "human" && b.kind !== "human") return 1;
      if (b.kind === "human" && a.kind !== "human") return -1;
      return a.id.localeCompare(b.id);
    });
    const mid = (list.length - 1) / 2;
    list.forEach((n, idx) => {
      n.lane = idx - mid;
    });
  }

  // Mark loop-back edges based on final ranks
  for (const e of finalEdges) {
    const rFrom = nodeMap.get(e.from)?.rank ?? 0;
    const rTo = nodeMap.get(e.to)?.rank ?? 0;
    e.isLoopBack = rTo <= rFrom || backEdgeKeys.has(`${e.from}-->${e.to}`);
  }

  // Build parallel group boxes
  const parallelGroups: ParallelGroupBox[] = [];
  for (const [gid, pg] of parallelContainers.entries()) {
    const members = pg.branches
      .map((b) => nodeMap.get(b.id))
      .filter((n): n is SimplifiedNode => Boolean(n));
    if (members.length < 2) continue;
    parallelGroups.push({
      id: gid,
      label: pg.label,
      memberIds: members.map((m) => m.id),
      rank: members[0].rank,
      minLane: Math.min(...members.map((m) => m.lane)),
      maxLane: Math.max(...members.map((m) => m.lane)),
    });
  }

  const rawTotal = workflow.inspection.state_stats?.total ?? nodeMap.size;

  return {
    workflowId: workflow.id,
    title: workflow.title,
    description: workflow.description,
    nodes: Array.from(nodeMap.values()).sort((a, b) => a.rank - b.rank || a.lane - b.lane),
    edges: finalEdges,
    parallelGroups,
    stats: {
      rawNodes: rawTotal,
      rawEdges: rawEdges.length,
      simplifiedNodes: nodeMap.size,
      simplifiedEdges: finalEdges.length,
    },
  };
}

/**
 * Append Starness Constellation-consistent classDef styling to a raw Mermaid stateDiagram-v2
 * so toggling from Simplified Constellation -> High-Fidelity Statechart preserves exact role colors.
 */
export function styleHighFidelityMermaid(workflow: CatalogWorkflow): string {
  const diagram = (workflow.inspection.diagram ?? "").trim();
  if (!diagram) return "";

  const { blocks, finalIds } = parseMermaidStatechart(diagram);
  const blockIds = new Set(blocks.keys());

  const driverByState = new Map<string, NodeKind>();
  for (const cap of workflow.inspection.capabilities ?? []) {
    const kind = (cap as any).kind as string | undefined;
    const states = ((cap as any).states ?? []) as string[];
    if (!kind) continue;
    const mapped: NodeKind =
      kind === "acp" ||
      kind === "llm" ||
      kind === "decide" ||
      kind === "exec" ||
      kind === "http" ||
      kind === "mcp"
        ? kind
        : "step";
    for (const s of states) driverByState.set(s, mapped);
  }

  const allIds = new Set<string>([
    ...((workflow.inspection.state_stats as any)?.ids ?? []),
    ...driverByState.keys(),
    ...finalIds,
  ]);

  const classMap: Record<NodeKind, string> = {
    acp: "snAcp",
    llm: "snLlm",
    decide: "snDecide",
    exec: "snExec",
    http: "snHttp",
    mcp: "snMcp",
    human: "snHuman",
    outcome: "snOutcome",
    stopped: "snStopped",
    step: "",
  };

  const assignments: string[] = [];
  for (const id of allIds) {
    if (!id || blockIds.has(id)) continue;
    let kind: NodeKind = "step";
    if (driverByState.has(id)) {
      kind = driverByState.get(id)!;
    } else if (/awaiting|human|approval|gather_/i.test(id)) {
      kind = "human";
    } else if (finalIds.has(id)) {
      kind = IGNORED_TERMINAL_RE.test(id) ? "stopped" : "outcome";
    }
    const cls = classMap[kind];
    if (cls) assignments.push(`    class ${id} ${cls}`);
  }

  if (assignments.length === 0) return diagram;

  const defs = [
    "    classDef snAcp fill:#0c4a6e,stroke:#38bdf8,color:#f8fafc,stroke-width:1.6px",
    "    classDef snLlm fill:#312e81,stroke:#818cf8,color:#f8fafc,stroke-width:1.6px",
    "    classDef snDecide fill:#422006,stroke:#facc15,color:#fefce8,stroke-width:1.6px",
    "    classDef snExec fill:#134e4a,stroke:#2dd4bf,color:#f8fafc,stroke-width:1.6px",
    "    classDef snHttp fill:#1e3a8a,stroke:#60a5fa,color:#f8fafc,stroke-width:1.6px",
    "    classDef snMcp fill:#581c87,stroke:#c084fc,color:#f8fafc,stroke-width:1.6px",
    "    classDef snHuman fill:#4a044e,stroke:#e879f9,color:#fdf4ff,stroke-width:1.8px",
    "    classDef snOutcome fill:#064e3b,stroke:#34d399,color:#ecfdf5,stroke-width:1.6px",
    "    classDef snStopped fill:#0f172a,stroke:#64748b,color:#94a3b8,stroke-width:1.2px",
  ];

  return `${diagram}\n\n${defs.join("\n")}\n${assignments.join("\n")}`;
}
