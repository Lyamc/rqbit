import { create } from "zustand";

/**
 * Client-side action queue.
 *
 * Bulk actions and adds are handed to this queue instead of blocking the UI:
 * they run one at a time, report progress, and can be reordered, paused or
 * stopped from the Task Center in the header. Finished tasks (and background
 * actions reported by the server) stay in a rolling log.
 */

export type TaskKind =
  | "add"
  | "remove"
  | "pause"
  | "resume"
  | "restart"
  | "fix"
  | "cleanup"
  | "server"
  | "other";

export type TaskStatus =
  "queued" | "running" | "paused" | "done" | "failed" | "cancelled";

export type TaskSeverity = "info" | "warning" | "error";

export interface ActionTask {
  id: string;
  kind: TaskKind;
  title: string;
  detail?: string;
  status: TaskStatus;
  /** Items finished so far. */
  done: number;
  /** Items in total; 0 means indeterminate. */
  total: number;
  /** Current step ("Opening files"), or the final outcome. */
  message?: string;
  error?: string;
  severity?: TaskSeverity;
  /** Reported by the server (events), not run by this queue. */
  background: boolean;
  createdAt: number;
  startedAt?: number;
  finishedAt?: number;
}

export interface TaskContext {
  signal: AbortSignal;
  /** Total number of items, for the progress bar. */
  setTotal: (total: number) => void;
  progress: (done: number, total?: number, message?: string) => void;
  /** Replace the step shown under the title. */
  message: (message: string) => void;
  /**
   * Call between items: waits while the queue (or this task) is paused and
   * throws if the task was stopped.
   */
  checkpoint: () => Promise<void>;
}

export interface TaskSpec {
  kind: TaskKind;
  title: string;
  detail?: string;
  total?: number;
  run: (ctx: TaskContext) => Promise<string | void>;
}

interface Runtime {
  spec: TaskSpec;
  abort: AbortController;
  paused: boolean;
  cancelled: boolean;
  /** Resumed by pause/resume/stop or the global queue pause toggle. */
  waiters: Array<() => void>;
}

const HISTORY_KEY = "rqbit-task-log-v1";
const SEEN_KEY = "rqbit-task-seen-v1";
const HISTORY_LIMIT = 100;

const runtimes = new Map<string, Runtime>();
let runningId: string | null = null;

const uid = () =>
  typeof crypto !== "undefined" && "randomUUID" in crypto
    ? crypto.randomUUID()
    : `t-${Date.now()}-${Math.random().toString(36).slice(2)}`;

const errorText = (e: unknown): string =>
  (e as any)?.text ?? (e instanceof Error ? e.message : String(e));

class TaskStopped extends Error {
  constructor() {
    super("Stopped");
    this.name = "TaskStopped";
  }
}

function loadHistory(): ActionTask[] {
  try {
    const raw = window.localStorage.getItem(HISTORY_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw) as ActionTask[];
    if (!Array.isArray(parsed)) return [];
    return parsed
      .filter((t) => t && typeof t.id === "string")
      .map((t) => ({ ...t, background: !!t.background }))
      .slice(0, HISTORY_LIMIT);
  } catch {
    return [];
  }
}

function loadSeen(): number {
  try {
    return Number(window.localStorage.getItem(SEEN_KEY) ?? 0) || 0;
  } catch {
    return 0;
  }
}

function saveHistory(history: ActionTask[]) {
  try {
    window.localStorage.setItem(
      HISTORY_KEY,
      JSON.stringify(history.slice(0, HISTORY_LIMIT)),
    );
  } catch {
    // Storage full or disabled: the log simply isn't persisted.
  }
}

function wake(rt: Runtime) {
  const waiters = rt.waiters.splice(0);
  for (const w of waiters) w();
}

function wakeAll() {
  for (const rt of runtimes.values()) wake(rt);
}

interface TaskStore {
  active: ActionTask[];
  history: ActionTask[];
  /** Global queue pause: running tasks stop between items, queued ones wait. */
  paused: boolean;
  panelOpen: boolean;
  /** Last time the user opened the panel; failures after it are new. */
  seenAt: number;

  setPanelOpen: (open: boolean) => void;
  markSeen: () => void;
  enqueue: (spec: TaskSpec) => string;
  pauseTask: (id: string) => void;
  resumeTask: (id: string) => void;
  stopTask: (id: string) => void;
  moveTask: (id: string, delta: -1 | 1) => void;
  pauseAll: () => void;
  resumeAll: () => void;
  clearFinished: () => void;
  /** Read-only entry for an action the server performed itself. */
  pushBackground: (ev: {
    seq: number;
    kind: string;
    severity: TaskSeverity;
    message: string;
    time?: string;
    torrentName?: string;
  }) => void;
  /** A note about something that was not queued (kept in the same log). */
  pushNotice: (notice: {
    title: string;
    message?: string;
    severity?: TaskSeverity;
  }) => void;
}

export const useTaskStore = create<TaskStore>((set, get) => {
  const tick = () => {
    if (runningId || get().paused) return;
    const next = get().active.find((t) => t.status === "queued");
    if (!next) return;
    void execute(next.id);
  };

  const update = (id: string, patch: Partial<ActionTask>) =>
    set((s) => ({
      active: s.active.map((t) => (t.id === id ? { ...t, ...patch } : t)),
    }));

  const finish = (
    id: string,
    status: TaskStatus,
    opts: { message?: string; error?: string } = {},
  ) => {
    const task = get().active.find((t) => t.id === id);
    if (!task) return;
    const finished: ActionTask = {
      ...task,
      status,
      message: opts.error ? opts.error : (opts.message ?? task.message),
      error: opts.error,
      finishedAt: Date.now(),
    };
    set((s) => {
      const history = [finished, ...s.history].slice(0, HISTORY_LIMIT);
      saveHistory(history);
      return {
        active: s.active.filter((t) => t.id !== id),
        history,
      };
    });
  };

  const execute = async (id: string) => {
    const rt = runtimes.get(id);
    if (!rt) return;
    runningId = id;
    update(id, { status: "running", startedAt: Date.now() });

    const checkpoint = async () => {
      while (true) {
        if (rt.cancelled) throw new TaskStopped();
        if (!get().paused && !rt.paused) return;
        await new Promise<void>((resolve) => rt.waiters.push(resolve));
      }
    };

    const ctx: TaskContext = {
      signal: rt.abort.signal,
      setTotal: (total) => update(id, { total }),
      progress: (done, total, message) =>
        update(id, {
          done,
          ...(total === undefined ? {} : { total }),
          ...(message === undefined ? {} : { message }),
        }),
      message: (message) => update(id, { message }),
      checkpoint,
    };

    let result: string | void = undefined;
    let error: unknown;
    try {
      result = await rt.spec.run(ctx);
    } catch (e) {
      error = e;
    }

    runtimes.delete(id);
    runningId = null;
    if (rt.cancelled) {
      finish(id, "cancelled", { message: "Stopped" });
    } else if (error !== undefined) {
      finish(id, "failed", { error: errorText(error) });
    } else {
      finish(id, "done", {
        message: typeof result === "string" ? result : undefined,
      });
    }
    tick();
  };

  return {
    active: [],
    history: loadHistory(),
    paused: false,
    panelOpen: false,
    seenAt: loadSeen(),

    setPanelOpen: (open) => {
      set({ panelOpen: open });
      if (open) get().markSeen();
    },

    markSeen: () => {
      const now = Date.now();
      try {
        window.localStorage.setItem(SEEN_KEY, String(now));
      } catch {
        // ignore
      }
      set({ seenAt: now });
    },

    enqueue: (spec) => {
      const id = uid();
      const task: ActionTask = {
        id,
        kind: spec.kind,
        title: spec.title,
        detail: spec.detail,
        status: "queued",
        done: 0,
        total: spec.total ?? 0,
        background: false,
        createdAt: Date.now(),
      };
      runtimes.set(id, {
        spec,
        abort: new AbortController(),
        paused: false,
        cancelled: false,
        waiters: [],
      });
      set((s) => ({ active: [...s.active, task] }));
      tick();
      return id;
    },

    pauseTask: (id) => {
      const rt = runtimes.get(id);
      const task = get().active.find((t) => t.id === id);
      if (!rt || rt.cancelled || task?.status !== "queued") return;
      rt.paused = true;
      wake(rt);
      update(id, { status: "paused" });
    },

    resumeTask: (id) => {
      const rt = runtimes.get(id);
      const task = get().active.find((t) => t.id === id);
      if (!rt || rt.cancelled || task?.status !== "paused") return;
      rt.paused = false;
      wake(rt);
      update(id, { status: "queued" });
      tick();
    },

    stopTask: (id) => {
      const rt = runtimes.get(id);
      if (!rt) return;
      rt.cancelled = true;
      rt.abort.abort();
      wake(rt);
      if (runningId !== id) {
        runtimes.delete(id);
        finish(id, "cancelled", { message: "Stopped" });
      }
    },

    moveTask: (id, delta) =>
      set((s) => {
        const from = s.active.findIndex((t) => t.id === id);
        if (from < 0) return {};
        const to = from + delta;
        if (to < 0 || to >= s.active.length) return {};
        // Never move across the running task: it stays first.
        if (s.active[to].status === "running") return {};
        const active = [...s.active];
        [active[from], active[to]] = [active[to], active[from]];
        return { active };
      }),

    pauseAll: () => {
      set({ paused: true });
      wakeAll();
    },

    resumeAll: () => {
      set({ paused: false });
      wakeAll();
      tick();
    },

    clearFinished: () => {
      set({ history: [] });
      saveHistory([]);
    },

    pushBackground: ({ seq, kind, severity, message, time, torrentName }) => {
      const id = `event-${seq}`;
      const state = get();
      if (state.history.some((t) => t.id === id)) return;
      const entry: ActionTask = {
        id,
        kind: "server",
        title: backgroundTitle(kind),
        detail: torrentName || undefined,
        status: severity === "error" ? "failed" : "done",
        severity,
        done: 1,
        total: 1,
        message,
        background: true,
        createdAt: time ? Date.parse(time) || Date.now() : Date.now(),
        finishedAt: time ? Date.parse(time) || Date.now() : Date.now(),
      };
      const history = [entry, ...state.history].slice(0, HISTORY_LIMIT);
      set({ history });
      saveHistory(history);
    },

    pushNotice: ({ title, message, severity: sev }) => {
      const severity = sev ?? "info";
      const now = Date.now();
      const entry: ActionTask = {
        id: `notice-${uid()}`,
        kind: "other",
        title,
        status: severity === "error" ? "failed" : "done",
        severity,
        done: 1,
        total: 1,
        message,
        background: false,
        createdAt: now,
        finishedAt: now,
      };
      set((s) => {
        const history = [entry, ...s.history].slice(0, HISTORY_LIMIT);
        saveHistory(history);
        return { history };
      });
    },
  };
});

const EVENT_TITLES: Record<string, string> = {
  repair_run: "Repaired files",
  repair_file: "Repaired a file",
  piece_retry_scheduled: "Retrying a piece",
  needs_attention: "Needs attention",
  io_error: "Disk I/O error",
  disk_full: "Disk full",
  disk_space_available: "Disk space available",
  damage_detected: "Damage detected",
  adoption: "Adopted files",
  torrent_error: "Torrent error",
  recheck: "Rechecked a torrent",
  metadata_resolved: "Metadata resolved",
  metadata_failed: "Metadata failed",
  torrent_removed: "Torrent removed",
  remove_failed: "Remove failed",
  rule_fired: "Rule fired",
  queue_rotation: "Seed slot rotation",
  torrent_moved: "Torrent moved",
  move_failed: "Move failed",
  category_changed: "Category changed",
  cleanup_scan: "Cleanup scan",
  cleanup_deleted: "Cleanup: deleted",
  cleanup_quarantined: "Cleanup: quarantined",
  cleanup_restored: "Cleanup: restored",
  cleanup_purged: "Cleanup: purged",
};

function backgroundTitle(kind: string): string {
  return EVENT_TITLES[kind] ?? kind.replace(/_/g, " ");
}

/** Whether there is anything the user may want to look at right now. */
export function taskBadgeCount(active: ActionTask[]): number {
  return active.filter((t) =>
    ["running", "queued", "paused"].includes(t.status),
  ).length;
}
