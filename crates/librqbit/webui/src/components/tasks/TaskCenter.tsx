import { useContext, useEffect, useRef } from "react";
import {
  BsArrowDown,
  BsArrowUp,
  BsCheckCircle,
  BsClockHistory,
  BsExclamationTriangle,
  BsListTask,
  BsPauseFill,
  BsPlayFill,
  BsServer,
  BsSlashCircle,
  BsXLg,
} from "react-icons/bs";
import { APIContext } from "../../context";
import { IconButton } from "../buttons/IconButton";
import {
  ActionTask,
  useTaskStore,
  taskBadgeCount,
} from "../../stores/taskStore";

const EVENTS_CURSOR_KEY = "rqbit-task-events-cursor";

function loadCursor(): number | null {
  try {
    const v = window.localStorage.getItem(EVENTS_CURSOR_KEY);
    if (v === null) return null;
    const n = parseInt(v, 10);
    return Number.isNaN(n) ? null : n;
  } catch {
    return null;
  }
}

function saveCursor(seq: number) {
  try {
    window.localStorage.setItem(EVENTS_CURSOR_KEY, String(seq));
  } catch {
    // ignore
  }
}

const spinner = (
  <span className="inline-block w-3 h-3 rounded-full border-2 border-divider border-t-primary-bg animate-spin" />
);

function StatusIcon({ task }: { task: ActionTask }) {
  if (task.background) {
    return task.severity === "error" ? (
      <BsExclamationTriangle className="w-3.5 h-3.5 text-red-500" />
    ) : (
      <BsServer
        className={`w-3.5 h-3.5 ${
          task.severity === "warning" ? "text-amber-500" : "text-tertiary"
        }`}
      />
    );
  }
  if (task.severity === "warning" && task.status === "done") {
    return <BsExclamationTriangle className="w-3.5 h-3.5 text-amber-500" />;
  }
  switch (task.status) {
    case "running":
      return spinner;
    case "queued":
    case "paused":
      return (
        <BsClockHistory
          className={`w-3.5 h-3.5 ${
            task.status === "paused" ? "text-amber-500" : "text-tertiary"
          }`}
        />
      );
    case "failed":
      return <BsExclamationTriangle className="w-3.5 h-3.5 text-red-500" />;
    case "cancelled":
      return <BsSlashCircle className="w-3.5 h-3.5 text-tertiary" />;
    case "done":
      return <BsCheckCircle className="w-3.5 h-3.5 text-green-500" />;
  }
}

const iconButton =
  "p-1 rounded hover:bg-surface-raised text-secondary disabled:opacity-40 disabled:pointer-events-none";

function ActiveRow({
  task,
  index,
  count,
}: {
  task: ActionTask;
  index: number;
  count: number;
}) {
  const { pauseTask, resumeTask, stopTask, moveTask } = useTaskStore();
  const pct = task.total > 0 ? (100 * task.done) / task.total : 0;
  const pending = task.status === "queued" || task.status === "paused";
  return (
    <div className="rounded border border-divider p-2">
      <div className="flex items-start gap-2">
        <span className="mt-0.5 shrink-0">
          <StatusIcon task={task} />
        </span>
        <div className="min-w-0 grow">
          <div className="text-sm font-medium truncate" title={task.title}>
            {task.title}
          </div>
          {task.detail && (
            <div className="text-xs text-tertiary truncate">{task.detail}</div>
          )}
          {task.total > 0 && (
            <div className="mt-1 flex items-center gap-2">
              <div className="h-1.5 grow bg-divider rounded-full overflow-hidden">
                <div
                  className="h-full bg-primary-bg transition-all"
                  style={{ width: `${pct}%` }}
                />
              </div>
              <span className="text-[11px] text-tertiary tabular-nums">
                {task.done}/{task.total}
              </span>
            </div>
          )}
        </div>
        <div className="flex items-center shrink-0 -mr-1">
          {pending && (
            <>
              <button
                className={iconButton}
                title="Move up"
                disabled={index === 0}
                onClick={() => moveTask(task.id, -1)}
              >
                <BsArrowUp className="w-3 h-3" />
              </button>
              <button
                className={iconButton}
                title="Move down"
                disabled={index === count - 1}
                onClick={() => moveTask(task.id, 1)}
              >
                <BsArrowDown className="w-3 h-3" />
              </button>
            </>
          )}
          {pending &&
            (task.status === "paused" ? (
              <button
                className={iconButton}
                title="Resume task"
                onClick={() => resumeTask(task.id)}
              >
                <BsPlayFill className="w-3 h-3" />
              </button>
            ) : (
              <button
                className={iconButton}
                title="Pause task"
                onClick={() => pauseTask(task.id)}
              >
                <BsPauseFill className="w-3 h-3" />
              </button>
            ))}
          <button
            className={`${iconButton} hover:text-red-500`}
            title="Stop task"
            onClick={() => stopTask(task.id)}
          >
            <BsXLg className="w-3 h-3" />
          </button>
        </div>
      </div>
      {task.message && (
        <div
          className="mt-1 ml-5 text-xs text-tertiary truncate"
          title={task.message}
        >
          {task.message}
        </div>
      )}
    </div>
  );
}

function HistoryRow({ task }: { task: ActionTask }) {
  const when = task.finishedAt ?? task.createdAt;
  const time = new Date(when).toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
  });
  return (
    <div className="flex items-start gap-2 px-1 py-1">
      <span className="mt-0.5 shrink-0">
        <StatusIcon task={task} />
      </span>
      <div className="min-w-0 grow">
        <div className="flex items-baseline gap-2">
          <span
            className="text-xs font-medium truncate grow"
            title={task.title}
          >
            {task.title}
          </span>
          <span className="text-[11px] text-tertiary shrink-0 tabular-nums">
            {time}
          </span>
        </div>
        {task.message && (
          <div
            className={`text-[11px] truncate ${
              task.status === "failed" ? "text-red-500" : "text-tertiary"
            }`}
            title={task.message}
          >
            {task.message}
          </div>
        )}
        {task.detail && (
          <div className="text-[11px] text-tertiary truncate">
            {task.detail}
          </div>
        )}
      </div>
    </div>
  );
}

export const TaskCenter = () => {
  const API = useContext(APIContext);
  const active = useTaskStore((s) => s.active);
  const history = useTaskStore((s) => s.history);
  const paused = useTaskStore((s) => s.paused);
  const panelOpen = useTaskStore((s) => s.panelOpen);
  const seenAt = useTaskStore((s) => s.seenAt);
  const setPanelOpen = useTaskStore((s) => s.setPanelOpen);
  const pauseAll = useTaskStore((s) => s.pauseAll);
  const resumeAll = useTaskStore((s) => s.resumeAll);
  const clearFinished = useTaskStore((s) => s.clearFinished);
  const pushBackground = useTaskStore((s) => s.pushBackground);

  const rootRef = useRef<HTMLDivElement>(null);
  const badge = taskBadgeCount(active);
  const unseen = history.some(
    (t) => t.status === "failed" && (t.finishedAt ?? 0) > seenAt,
  );

  // Reflect server-side background work (rules, repairs, cleanup, removals) in
  // the same rolling log. The cursor is persisted so nothing is shown twice.
  useEffect(() => {
    if (!API.getEvents) return;
    let cancelled = false;
    let cursor = loadCursor();
    let timer: number | undefined;

    const poll = async () => {
      if (cancelled || document.visibilityState !== "visible") return;
      try {
        const page = await API.getEvents!(
          cursor === null ? { limit: 25 } : { since_seq: cursor, limit: 100 },
        );
        if (cancelled) return;
        const events = [...page.events].sort((a, b) => a.seq - b.seq);
        for (const ev of events) {
          pushBackground({
            seq: ev.seq,
            kind: ev.kind,
            severity: ev.severity,
            message: ev.message,
            time: ev.time,
            torrentName: ev.torrent_name,
          });
        }
        const nextCursor = page.latest_seq;
        if (cursor === null || nextCursor > cursor) {
          cursor = nextCursor;
          saveCursor(nextCursor);
        }
      } catch {
        // Older server / transient error: try again on the next tick.
      }
    };

    void poll();
    timer = window.setInterval(poll, 15_000);
    return () => {
      cancelled = true;
      if (timer !== undefined) window.clearInterval(timer);
    };
  }, [API, pushBackground]);

  useEffect(() => {
    if (!panelOpen) return;
    const onDown = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        setPanelOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setPanelOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [panelOpen, setPanelOpen]);

  const recent = history.slice(0, 40);

  return (
    <div className="relative" ref={rootRef}>
      <div className="relative">
        <IconButton
          onClick={() => setPanelOpen(!panelOpen)}
          title="Tasks and recent actions"
        >
          <BsListTask />
        </IconButton>
        {(badge > 0 || unseen) && (
          <span
            className={`absolute -top-0.5 -right-0.5 min-w-4 h-4 px-1 rounded-full text-[10px] leading-4 text-center font-semibold text-white pointer-events-none ${
              unseen ? "bg-red-500" : "bg-primary-bg"
            }`}
          >
            {badge > 0 ? badge : "!"}
          </span>
        )}
      </div>

      {panelOpen && (
        <div className="absolute right-0 top-full mt-2 z-50 w-[26rem] max-w-[calc(100vw-1rem)] max-h-[75vh] flex flex-col rounded-lg border border-divider bg-surface shadow-xl">
          <div className="flex items-center gap-2 px-3 py-2 border-b border-divider">
            <span className="font-medium text-sm">Tasks</span>
            <span className="text-xs text-tertiary">
              {badge > 0 ? `${badge} active` : "idle"}
            </span>
            <span className="grow" />
            <button
              className="text-xs px-2 py-1 rounded border border-divider hover:bg-surface-raised"
              onClick={() => (paused ? resumeAll() : pauseAll())}
              title={
                paused
                  ? "Continue running the queue"
                  : "Pause the queue after the current item"
              }
            >
              {paused ? "Resume all" : "Pause all"}
            </button>
            <button
              className="text-xs px-2 py-1 rounded border border-divider hover:bg-surface-raised disabled:opacity-40"
              onClick={clearFinished}
              disabled={history.length === 0}
              title="Clear the finished/background log"
            >
              Clear
            </button>
          </div>

          <div className="overflow-y-auto p-2">
            {active.length === 0 ? (
              <p className="text-xs text-tertiary px-1 py-2">
                Nothing queued. Bulk actions and adds run here instead of
                blocking the page.
              </p>
            ) : (
              <div className="space-y-1.5">
                {active.map((t, i) => (
                  <ActiveRow
                    key={t.id}
                    task={t}
                    index={i}
                    count={active.length}
                  />
                ))}
              </div>
            )}

            <div className="mt-3 mb-1 px-1 text-[11px] uppercase tracking-wide text-tertiary">
              Recent
            </div>
            {recent.length === 0 ? (
              <p className="text-xs text-tertiary px-1 py-2">
                Actions appear here as they finish, including server-side work
                such as rules, repairs and cleanup.
              </p>
            ) : (
              <div className="divide-y divide-divider/60">
                {recent.map((t) => (
                  <HistoryRow key={t.id} task={t} />
                ))}
              </div>
            )}
          </div>
        </div>
      )}
    </div>
  );
};
