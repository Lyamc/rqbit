// The store is a module singleton and reads localStorage when it loads, so
// provide a tiny shim before importing it.
export {};
const mem = new Map<string, string>();
(globalThis as any).window = {
  localStorage: {
    getItem: (k: string) => (mem.has(k) ? mem.get(k)! : null),
    setItem: (k: string, v: string) => void mem.set(k, v),
    removeItem: (k: string) => void mem.delete(k),
  },
};

const { useTaskStore } = await import("../stores/taskStore");
const s = () => useTaskStore.getState();
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

let n = 0;
const check = (c: boolean, m: string) => {
  n++;
  if (!c) throw new Error("FAIL: " + m);
};

// Tasks run one at a time, in order, and end up in the log.
{
  const order: string[] = [];
  s().enqueue({
    kind: "other",
    title: "first",
    run: async () => {
      order.push("first");
      await sleep(5);
    },
  });
  s().enqueue({
    kind: "other",
    title: "second",
    run: async () => {
      order.push("second");
    },
  });
  await sleep(30);
  check(order.join(",") === "first,second", "tasks run in order");
  check(s().active.length === 0, "the queue drains");
  check(
    s().history.some((t) => t.title === "first" && t.status === "done"),
    "finished tasks are kept in the log",
  );
}

// Pausing the queue stops a task between its items (checkpoints).
{
  const order: string[] = [];
  s().enqueue({
    kind: "other",
    title: "pausable",
    total: 2,
    run: async (ctx) => {
      order.push("one");
      s().pauseAll();
      ctx.progress(1, 2);
      await ctx.checkpoint();
      order.push("two");
      ctx.progress(2, 2);
    },
  });
  await sleep(10);
  check(order.join(",") === "one", "paused before the next item");
  check(
    s().active.some((t) => t.title === "pausable" && t.status === "running"),
    "the task waits instead of finishing",
  );
  s().resumeAll();
  await sleep(20);
  check(order.join(",") === "one,two", "resumed at the checkpoint");
  check(
    s().history.some((t) => t.title === "pausable" && t.status === "done"),
    "finishes after resume",
  );
}

// Stopping a running task aborts it and records a cancellation.
{
  s().enqueue({
    kind: "other",
    title: "stoppable",
    run: async (ctx) => {
      await new Promise<void>((resolve) => {
        ctx.signal.addEventListener("abort", () => resolve(), { once: true });
      });
      await ctx.checkpoint();
    },
  });
  await sleep(5);
  const id = s().active.find((t) => t.title === "stoppable")!.id;
  s().stopTask(id);
  await sleep(10);
  check(!s().active.some((t) => t.id === id), "stopped task leaves the queue");
  check(
    s().history.some((t) => t.id === id && t.status === "cancelled"),
    "stopped task is logged as cancelled",
  );
}

// Queued tasks can be reordered.
{
  let release!: () => void;
  const gate = new Promise<void>((r) => (release = r));
  s().enqueue({ kind: "other", title: "blocker", run: () => gate });
  s().enqueue({ kind: "other", title: "A", run: async () => {} });
  s().enqueue({ kind: "other", title: "B", run: async () => {} });
  await sleep(5);
  const queued = () =>
    s()
      .active.filter((t) => t.status !== "running")
      .map((t) => t.title);
  check(queued().join(",") === "A,B", "queued in insertion order");
  const b = s().active.find((t) => t.title === "B")!;
  s().moveTask(b.id, -1);
  check(queued().join(",") === "B,A", "moveTask reorders the queue");
  release();
  await sleep(20);
}

// Background (server) entries share the log, which is capped and persisted.
{
  for (let i = 0; i < 105; i++) {
    s().pushBackground({
      seq: 1000 + i,
      kind: "rule_fired",
      severity: "info",
      message: `rule ${i}`,
    });
  }
  check(s().history.length === 100, "the log is capped at 100 entries");
  check(
    (mem.get("rqbit-task-log-v1") ?? "").includes("rule 104"),
    "the log is persisted",
  );
  const before = s().history.length;
  s().pushBackground({
    seq: 1000,
    kind: "rule_fired",
    severity: "info",
    message: "duplicate",
  });
  check(s().history.length === before, "duplicate events are ignored");
  s().clearFinished();
  check(s().history.length === 0, "clearFinished empties the log");
  check(mem.get("rqbit-task-log-v1") === "[]", "cleared log is persisted");
}

console.log(`taskQueue: ${n}/${n} checks passed`);
