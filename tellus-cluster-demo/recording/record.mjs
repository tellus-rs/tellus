// Records a short video of Grafana while the cluster demo runs its chaos: one trace of a verifier
// probe across all five nodes, then the tellus dashboard through a partition and its recovery.
// Run it against a running demo stack, see the demo's README.

import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, rmSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const OUT = path.join(HERE, "out");
const GRAFANA = process.env.GRAFANA_URL ?? "http://localhost:3000";
const VERIFIER = process.env.VERIFIER_URL ?? "http://localhost:8081";
const DASHBOARD = JSON.parse(readFileSync(path.join(HERE, "..", "grafana", "tellus.json"), "utf8"));

const SIZE = { width: 1280, height: 720 };
const NODES = 5;
const SPEEDUP = 5;
const RECOVERED_HOLD_SECS = 2.5;
const BASELINE_SECS = 10;
const DETAILS_HOLD_SECS = 3;
const STEP_PAUSE_MILLIS = 1000;
const MOVE_STEPS = 30;
const REFRESH_SECS = 5;
const CLEAN_FALLBACK_SECS = 15;
const RANGE_SECS = 180;
const MAX_BYTES = 3 * 1024 * 1024;

// A deadline override shortens every wait at once, e.g. to see how a timeout fails.
const DEADLINE_OVERRIDE = process.env.RECORD_DEADLINE_SECS;
let forceBaselineFailure = process.env.RECORD_FORCE_BASELINE_FAILURE === "1";

function deadline(secs) {
  return Date.now() + 1000 * Number(DEADLINE_OVERRIDE ?? secs);
}

function log(message, fields = {}) {
  const rendered = Object.entries(fields)
    .map(([key, value]) => `${key}=${typeof value === "string" ? value : JSON.stringify(value)}`)
    .join(" ");
  console.log(`${new Date().toISOString()} ${message}${rendered ? ` ${rendered}` : ""}`);
}

function sleep(millis) {
  return new Promise((resolve) => setTimeout(resolve, millis));
}

async function smoke() {
  mkdirSync(OUT, { recursive: true });
  const browser = await chromium.launch();
  const context = await browser.newContext({
    viewport: SIZE,
    recordVideo: { dir: OUT, size: SIZE },
  });
  const page = await context.newPage();
  await page.goto("about:blank");
  await sleep(1000);
  const video = page.video();
  await context.close();
  const file = await video.path();
  const bytes = statSync(file).size;
  rmSync(file);
  await browser.close();
  if (bytes === 0) {
    throw new Error("the smoke recording is empty");
  }
  log("smoke test passed", { chromium: browser.version(), bytes });
}

async function record() {
  rmSync(OUT, { recursive: true, force: true });
  mkdirSync(OUT, { recursive: true });
  const events = await VerifierEvents.connect();
  const browser = await chromium.launch();
  try {
    const trace = await recordTrace(browser, events);
    const metrics = await recordMetrics(browser, events);
    edit(trace, metrics);
  } finally {
    events.close();
    await browser.close();
  }
}

// The verifier's `/events` stream: every message is a `Stamped { at, event }`, and a fresh
// connection replays the retained history behind its hello, so only events stamped after the
// hello count.
class VerifierEvents {
  static async connect() {
    const controller = new AbortController();
    const response = await fetch(`${VERIFIER}/events`, { signal: controller.signal });
    if (!response.ok) {
      throw new Error(`the verifier event stream answered ${response.status}`);
    }
    const events = new VerifierEvents(controller);
    events.#read(response.body);
    const hello = await events.#hello;
    log("verifier event stream open", { boundary: hello.at, started_at: hello.event.started_at });
    return events;
  }

  constructor(controller) {
    this.controller = controller;
    this.live = [];
    this.waiters = new Set();
    this.failure = null;
    this.closed = false;
    this.#hello = new Promise((resolve, reject) => {
      this.#resolveHello = resolve;
      this.#rejectHello = reject;
    });
  }

  #hello;
  #resolveHello;
  #rejectHello;

  close() {
    this.closed = true;
    this.controller.abort();
  }

  // The first live event after `after` (Unix milliseconds) satisfying `predicate`, failing once
  // `until` has passed or the stream is lost.
  next(what, predicate, { after = 0, until }) {
    const found = this.live.find((stamped) => stamped.at > after && predicate(stamped.event));
    if (found) {
      return Promise.resolve(found);
    }
    if (this.failure) {
      return Promise.reject(this.failure);
    }
    return new Promise((resolve, reject) => {
      const waiter = { what, predicate, after, resolve, reject };
      waiter.timer = setTimeout(() => {
        this.waiters.delete(waiter);
        reject(new Error(`timed out waiting for ${what}`));
      }, Math.max(0, until - Date.now()));
      this.waiters.add(waiter);
    });
  }

  async #read(body) {
    const decoder = new TextDecoder();
    let buffer = "";
    try {
      for await (const chunk of body) {
        buffer += decoder.decode(chunk, { stream: true });
        let end;
        while ((end = buffer.indexOf("\n\n")) >= 0) {
          this.#dispatch(buffer.slice(0, end));
          buffer = buffer.slice(end + 2);
        }
      }
      this.#fail(new Error("the verifier event stream ended"));
    } catch (error) {
      if (!this.closed) {
        this.#fail(new Error(`the verifier event stream was lost: ${error.message}`));
      }
    }
  }

  #dispatch(message) {
    const data = message
      .split("\n")
      .filter((line) => line.startsWith("data:"))
      .map((line) => line.slice(5).trimStart())
      .join("\n");
    if (!data) {
      return;
    }
    const stamped = JSON.parse(data);
    if (stamped.event.kind === "hello") {
      this.boundary = stamped.at;
      this.#resolveHello(stamped);
      return;
    }
    if (this.boundary === undefined || stamped.at <= this.boundary) {
      return;
    }
    this.live.push(stamped);
    for (const waiter of this.waiters) {
      if (stamped.at > waiter.after && waiter.predicate(stamped.event)) {
        clearTimeout(waiter.timer);
        this.waiters.delete(waiter);
        waiter.resolve(stamped);
      }
    }
  }

  #fail(error) {
    if (this.closed) {
      return;
    }
    this.failure = error;
    this.#rejectHello(error);
    for (const waiter of this.waiters) {
      clearTimeout(waiter.timer);
      waiter.reject(new Error(`${error.message} while waiting for ${waiter.what}`));
    }
    this.waiters.clear();
  }
}

const PROBE_QUERY = '{resource.service.name="tellus-verifier" && name="GET /probe"}';
const isChaos = (prefix) => (event) => event.kind === "chaos" && event.value.startsWith(prefix);
const isQuiet = isChaos("quiet");
const isFault = (event) => event.kind === "chaos" && event.value !== "quiet";
const isVerified = (event) => event.kind === "verified";

async function recordTrace(browser, events) {
  const verified = await events.next("a verification", isVerified, { until: deadline(300) });
  if (verified.event.violations !== 0) {
    throw new Error(`the verification found ${verified.event.violations} violations`);
  }
  const trace = await completeTrace(deadline(60));
  log("accepted trace", trace);

  const segment = await Segment.open(browser, "trace", { cursor: true });
  const { page } = segment;
  const until = deadline(120);
  const panes = {
    a: {
      datasource: "tempo",
      queries: [
        {
          refId: "A",
          datasource: { type: "tempo", uid: "tempo" },
          queryType: "traceql",
          query: PROBE_QUERY,
          tableType: "traces",
        },
      ],
      range: { from: "now-5m", to: "now" },
    },
  };
  await page.goto(`${GRAFANA}/explore?schemaVersion=1&orgId=1&kiosk&panes=${encodeURIComponent(JSON.stringify(panes))}`);
  await page.waitForLoadState("networkidle");
  await page.getByRole("button", { name: "Collapse outline" }).click();
  await page.getByRole("button", { name: "Collapse query row" }).click();
  await page.mouse.move(SIZE.width / 2, SIZE.height - 40);
  const traceLink = page.getByRole("link", { name: trace.traceId.replace(/^0+/, ""), exact: true });
  await waitFor(`the row of trace ${trace.traceId} in the search results`, until, async () => traceLink.isVisible());
  await sleep(STEP_PAUSE_MILLIS);
  const start = segment.mark("search results shown");

  await click(page, traceLink);
  const rows = page.locator('[data-testid="TimelineRowCell"]:has(button[role="switch"])');
  await waitFor("the trace view", until, async () => (await rows.count()) > 0);
  await page.waitForLoadState("networkidle");
  await pause(segment, "trace opened");
  await click(page, page.getByRole("button", { name: "Show more items" }).first());
  await click(page, page.getByRole("button", { name: "Close split pane" }).filter({ visible: true }).first());
  await pause(segment, "search pane closed");
  await click(page, page.getByRole("button", { name: "Collapse all" }));
  await waitFor("the collapsed span tree", until, async () => (await rows.count()) === 1);
  await pause(segment, "span tree collapsed");

  const toggle = (index) => rows.nth(index).locator('span[role="switch"]');
  await click(page, toggle(0));
  await waitFor("the probed node's span", until, async () => (await rows.count()) === 2);
  await pause(segment, "probed node shown");
  await click(page, toggle(1));
  await waitFor("the probe member spans", until, async () => (await rows.count()) === 2 + (NODES - 1));
  await pause(segment, "probe members shown");
  await scrollTo(page.getByText("Service & Operation", { exact: true }));
  await click(page, toggle(2));
  await waitFor("the receive span", until, async () => (await rows.count()) === 3 + (NODES - 1));
  const drilledDown = await pause(segment, "drilled down");

  await click(page, rows.nth(3).locator('button[role="switch"]'));
  const resource = page.getByRole("switch").filter({ hasText: /^Resource attributes/ });
  await waitFor("the span details", until, async () => resource.isVisible());
  await scrollTo(page.getByText("Service & Operation", { exact: true }));
  const resourceTable = page.getByText("Telemetry SDK", { exact: false });
  if (!(await resourceTable.isVisible())) {
    await click(page, resource);
  }
  await waitFor("the resource attributes", until, async () => resourceTable.isVisible());
  const shown = await resource.locator("xpath=..").innerText();
  const instance = shown.match(/service\.instance\.id\s*(\S+?)(?=service\.name|\s|$)/)?.[1];
  if (instance !== trace.branch.instance) {
    throw new Error(`the details show service.instance.id ${instance}, the drilled-down branch is ${trace.branch.instance}`);
  }
  const parked = await page.getByRole("button", { name: /Related logs/ }).filter({ visible: true }).last().boundingBox();
  await move(page, parked.x - 240, parked.y + parked.height / 2);
  segment.mark("details shown", { instance });
  await sleep(1000 * DETAILS_HOLD_SECS);
  if (!(await resourceTable.isVisible())) {
    throw new Error("the resource attributes folded while held");
  }
  const end = segment.mark("details held");
  const file = await segment.close();
  return { file, start, end, posterAt: drilledDown - start };
}

// Moves the cursor to the center of `locator` in steps a viewer can follow, then clicks.
async function click(page, locator) {
  await locator.waitFor({ state: "visible" });
  const box = await locator.boundingBox();
  await move(page, box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.up();
}

async function move(page, x, y) {
  await page.mouse.move(x, y, { steps: MOVE_STEPS });
  await sleep(200);
}

// Scrolls the nearest scrollable ancestor of `locator` until it sits at the top, animated.
async function scrollTo(locator) {
  const scrolled = await locator.evaluate(
    (element) =>
      new Promise((resolve) => {
        let container = element.parentElement;
        while (container && !(container.scrollHeight > container.clientHeight && /auto|scroll/.test(getComputedStyle(container).overflowY))) {
          container = container.parentElement;
        }
        if (!container) {
          resolve(false);
          return;
        }
        const from = container.scrollTop;
        const to = from + element.getBoundingClientRect().top - container.getBoundingClientRect().top;
        const started = performance.now();
        const frame = (now) => {
          const progress = Math.min(1, (now - started) / 700);
          container.scrollTop = from + (to - from) * (1 - (1 - progress) ** 3);
          if (progress < 1) {
            requestAnimationFrame(frame);
          } else {
            resolve(true);
          }
        };
        requestAnimationFrame(frame);
      }),
  );
  if (!scrolled) {
    throw new Error("found nothing to scroll the span tree with");
  }
  await sleep(300);
}

async function pause(segment, what) {
  await sleep(STEP_PAUSE_MILLIS);
  return segment.mark(what);
}

// A trace of a verifier probe in which the probed node asked all four other members, each
// answering from its worker: five distinct node instances. Traces 20 to 60 s old come first, since
// their batches have been exported; completeness is what accepts one.
async function completeTrace(until) {
  const query = PROBE_QUERY;
  for (;;) {
    const end = Math.floor(Date.now() / 1000);
    const search = await grafana(
      `/api/datasources/proxy/uid/tempo/api/search?q=${encodeURIComponent(query)}&start=${end - 300}&end=${end}&limit=50`,
    );
    const now = Date.now();
    const candidates = (search.traces ?? [])
      .map((trace) => ({ id: trace.traceID, age: now - Number(trace.startTimeUnixNano) / 1e6 }))
      .sort((a, b) => rank(a.age) - rank(b.age) || a.age - b.age);
    for (const candidate of candidates) {
      if (Date.now() > until) {
        break;
      }
      const complete = completeness(
        await grafana(`/api/datasources/proxy/uid/tempo/api/traces/${candidate.id}`),
      );
      if (complete) {
        return { traceId: candidate.id, ageSecs: Math.round(candidate.age / 1000), ...complete };
      }
    }
    if (Date.now() > until) {
      throw new Error("timed out waiting for a complete trace of a verifier probe");
    }
    await sleep(5000);
  }
}

function rank(age) {
  return age >= 20_000 && age <= 60_000 ? 0 : age > 60_000 ? 1 : 2;
}

function completeness(trace) {
  const spans = [];
  for (const batch of trace.batches ?? trace.resourceSpans ?? []) {
    const attributes = batch.resource?.attributes ?? [];
    const attribute = (key) => attributes.find((entry) => entry.key === key)?.value?.stringValue;
    const service = attribute("service.name");
    const instance = attribute("service.instance.id");
    for (const scope of batch.scopeSpans ?? batch.instrumentationLibrarySpans ?? []) {
      for (const span of scope.spans ?? []) {
        spans.push({
          id: span.spanId,
          parent: span.parentSpanId,
          name: span.name,
          start: BigInt(span.startTimeUnixNano ?? 0),
          service,
          instance,
        });
      }
    }
  }
  const children = (span) => spans.filter((candidate) => candidate.parent === span.id);
  const server = spans.find((span) => span.service === "tellus-node" && span.name === "GET /probe");
  if (!server?.instance) {
    return null;
  }
  const members = children(server)
    .filter((span) => span.name === "probe member")
    .sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
  const receives = members
    .map((member) =>
      children(member).find(
        (span) =>
          span.name === "receive" && span.service === "tellus-node" && span.instance && span.instance !== server.instance,
      ),
    )
    .filter(Boolean);
  const instances = new Set([server.instance, ...receives.map((span) => span.instance)]);
  if (members.length !== NODES - 1 || receives.length !== NODES - 1 || instances.size !== NODES) {
    return null;
  }
  return {
    probed: server.instance,
    instances: [...instances].sort(),
    branch: { receive: receives[0].id, instance: receives[0].instance },
  };
}

async function recordMetrics(browser, events) {
  const until = deadline(30 * 60);
  let after = events.boundary;
  for (;;) {
    const kill = await events.next("a kill", isChaos("kill"), { after, until });
    const quiet = await events.next("the quiet window after the kill", isQuiet, { after: kill.at, until });
    log("quiet window before the partition", { kill: kill.event.value, at: quiet.at });
    const segment = await Segment.open(browser, "metrics");
    const recorded = await recordPartition(segment, events, quiet.at, until);
    if (recorded) {
      return recorded;
    }
    rmSync(await segment.close(), { force: true });
    forceBaselineFailure = false;
    after = quiet.at;
  }
}

// Records the partition following the quiet window at `quietAt`, or answers null once that
// partition has started too soon after the dashboard showed a clean baseline.
async function recordPartition(segment, events, quietAt, until) {
  const { page } = segment;
  const refreshes = new Refreshes(page);

  let partition = null;
  const partitionStarted = events
    .next("the partition", isChaos("partition"), { after: quietAt, until })
    .then((stamped) => (partition = stamped));
  partitionStarted.catch(() => {});

  // A per-minute panel shows an event for a minute, so the left edge must come after the kill's.
  let cleanForSecs = 0;
  let from;
  for (;;) {
    const clean = await healthy("a clean baseline", until, () => partition !== null, {
      counters: true,
      cleanForSecs,
    });
    if (!clean) {
      log("partition started before a clean baseline, discarding the segment", { partition: partition.event.value });
      return null;
    }
    // The query step is the refresh interval, so a left edge on a step is an evaluation point.
    from = Math.floor(clean / (1000 * REFRESH_SECS)) * 1000 * REFRESH_SECS;
    log("clean point", { at: clean, from });
    const edgeEvents = [];
    for (const expr of perMinuteQueries()) {
      edgeEvents.push(...(await prometheus(expr, from)).filter((sample) => Number(sample.value[1]) !== 0));
    }
    if (edgeEvents.length > 0) {
      log("the per-minute queries show events at the left edge, looking for the next clean point", {
        series: edgeEvents.map((sample) => Object.values(sample.metric).join(" ")),
      });
      await sleep(1000);
      continue;
    }
    const opened = Date.now();
    const range = `from=${from}&to=${from + 1000 * RANGE_SECS}`;
    await page.goto(`${GRAFANA}/d/tellus-cluster?orgId=1&kiosk&${range}&refresh=${REFRESH_SECS}s`);
    let answers = await refreshes.completedAfter(opened, until);
    if (cleanForSecs > 0) {
      while (partition === null && !(await gaugesHealthySince(from))) {
        await sleep(1000);
      }
      if (partition !== null) {
        log("partition started before the baseline was visible, discarding the segment", {
          partition: partition.event.value,
        });
        return null;
      }
      await refreshes.completedAfter(Date.now(), until);
      log("baseline visible, checked through Prometheus", { from });
      break;
    }
    let baseline = alignedBaseline(answers);
    while (baseline?.clean && !baseline.visible && partition === null) {
      answers = await refreshes.completedAfter(Date.now(), until);
      baseline = alignedBaseline(answers);
    }
    if (baseline?.clean && !baseline.visible) {
      log("partition started before the baseline was visible, discarding the segment", {
        partition: partition.event.value,
      });
      return null;
    }
    if (baseline === null) {
      log("the aligned range queries cannot be inspected, falling back to a clean period", {
        secs: CLEAN_FALLBACK_SECS,
      });
      cleanForSecs = CLEAN_FALLBACK_SECS;
    } else if (baseline.clean) {
      log("aligned range queries clean and visible", { start: baseline.start, step_secs: baseline.stepSecs });
      break;
    } else {
      log("aligned range queries show events at the clean point, looking for the next one", {
        start: baseline.start,
        step_secs: baseline.stepSecs,
      });
    }
  }
  const readyAt = Date.now();
  const ready = segment.mark("clean baseline shown");
  await partitionStarted;
  if (partition.at - readyAt < 1000 * BASELINE_SECS) {
    log("partition started less than 10 s after the clean baseline was shown, discarding the segment", {
      partition: partition.event.value,
      after_ready_secs: ((partition.at - readyAt) / 1000).toFixed(2),
    });
    return null;
  }
  const start = Math.max(ready, segment.offsetOf(partition.at) - BASELINE_SECS);
  log("cut starts", { offset: start.toFixed(2), partition_offset: segment.offsetOf(partition.at).toFixed(2) });

  log("partition", { value: partition.event.value, at: partition.at });
  const quiet = await events.next("the quiet window after the partition", isQuiet, { after: partition.at, until });
  const verified = await events.next("the verification after the partition", isVerified, { after: quiet.at, until });
  if (verified.event.violations !== 0) {
    throw new Error(`the verification after the partition found ${verified.event.violations} violations`);
  }
  log("verified after the partition", { at: verified.at });

  await healthy("the recovered state", until, () => false);
  await refreshes.completedAfter(Date.now(), until);
  const recovered = segment.mark("recovered state shown");
  if (Date.now() > from + 1000 * RANGE_SECS) {
    log("the recovered state came after the end of the time range, discarding the segment");
    return null;
  }

  const holdSecs = RECOVERED_HOLD_SECS * SPEEDUP;
  const fault = events.next("the next fault", isFault, { after: verified.at, until: Date.now() + 1000 * holdSecs });
  let end;
  let reason;
  try {
    const next = await fault;
    end = Math.max(recovered, segment.offsetOf(next.at) - REFRESH_SECS);
    reason = `next fault ${next.event.value}`;
  } catch {
    end = recovered + holdSecs;
    reason = "time limit";
  }
  const freeze = Math.max(0, RECOVERED_HOLD_SECS - (end - recovered) / SPEEDUP);
  log("hold ended", { reason, end: end.toFixed(2), freeze_secs: freeze.toFixed(2) });
  const file = await segment.close();
  return { file, start, end, freeze };
}

// Polls until all five node instances have fresh samples reporting five members Up and none
// unreachable, through the dashboard's own queries, and with `counters` also until every
// per-minute panel's query returns no series. Answers the time of the query which confirmed it, or
// null once `abandon` holds first.
async function healthy(what, until, abandon, { counters = false, cleanForSecs = 0 } = {}) {
  const [members, unreachable] = [1, 2].map(
    (id) => DASHBOARD.panels.find((panel) => panel.id === id).targets[0].expr,
  );
  const perMinute = counters
    ? perMinuteQueries()
    : [];
  const forced = forceBaselineFailure && counters;
  let cleanSince = null;
  for (;;) {
    if (abandon()) {
      return null;
    }
    if (Date.now() > until) {
      throw new Error(`timed out waiting for ${what}`);
    }
    const queriedAt = Date.now();
    const up = (await prometheus(members)).filter((sample) => sample.metric.state === "up");
    const down = await prometheus(unreachable);
    const upOk = up.length === NODES && up.every((sample) => Number(sample.value[1]) === NODES);
    const downOk = down.length === NODES && down.every((sample) => Number(sample.value[1]) === 0);
    const events = [];
    for (const expr of perMinute) {
      events.push(...(await prometheus(expr)).filter((sample) => Number(sample.value[1]) !== 0));
    }
    const ok = upOk && downOk && events.length === 0 && !forced;
    cleanSince = ok ? (cleanSince ?? queriedAt) : null;
    if (ok && queriedAt - cleanSince >= 1000 * cleanForSecs) {
      log(`${what} confirmed`, {
        instances: up.map((sample) => sample.metric.instance).sort(),
        per_minute_queries: perMinute.length,
        clean_for_secs: ((queriedAt - cleanSince) / 1000).toFixed(1),
      });
      return queriedAt;
    }
    await sleep(1000);
  }
}

// Whether both gauge panels' queries have, for every node, healthy samples from `from` on and at
// least one of them.
async function gaugesHealthySince(from) {
  for (const [id, expected] of [
    [1, NODES],
    [2, 0],
  ]) {
    const expr = DASHBOARD.panels.find((panel) => panel.id === id).targets[0].expr;
    const range = `start=${from / 1000}&end=${Date.now() / 1000}&step=${REFRESH_SECS}`;
    const answer = await grafana(
      `/api/datasources/proxy/uid/prometheus/api/v1/query_range?query=${encodeURIComponent(expr)}&${range}`,
    );
    const series = answer.data.result.filter((sample) => id !== 1 || sample.metric.state === "up");
    const healthy = (values) => values.length > 0 && values.every(([, value]) => Number(value) === expected);
    if (series.length !== NODES || !series.every((sample) => healthy(sample.values))) {
      return false;
    }
  }
  return true;
}

// The per-minute panels' queries without their display filters, one series per instance and cause
// or reason.
function perMinuteQueries() {
  return DASHBOARD.panels
    .map((panel) => panel.targets[0].expr)
    .filter((expr) => expr.includes("increase("))
    .map((expr) => expr.match(/^\((round\(.*?\[1m\]\)\)\))/)[1]);
}

async function prometheus(query, time = null) {
  const at = time === null ? "" : `&time=${time / 1000}`;
  const answer = await grafana(
    `/api/datasources/proxy/uid/prometheus/api/v1/query?query=${encodeURIComponent(query)}${at}`,
  );
  if (answer.status !== "success") {
    throw new Error(`Prometheus refused the query ${query}`);
  }
  return answer.data.result;
}

async function grafana(pathAndQuery) {
  const response = await fetch(`${GRAFANA}${pathAndQuery}`);
  if (!response.ok) {
    throw new Error(`Grafana answered ${response.status} for ${pathAndQuery}`);
  }
  return response.json();
}

async function waitFor(what, until, condition) {
  while (!(await condition())) {
    if (Date.now() > until) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await sleep(250);
  }
}

// One browser context recording one clip. Offsets are seconds since the page was created, which
// is where its video starts.
class Segment {
  static async open(browser, name, { cursor = false } = {}) {
    const context = await browser.newContext({
      viewport: SIZE,
      recordVideo: { dir: OUT, size: SIZE },
    });
    if (cursor) {
      await context.addInitScript(drawCursor);
    }
    const page = await context.newPage();
    return new Segment(name, context, page, Date.now());
  }

  constructor(name, context, page, start) {
    this.name = name;
    this.context = context;
    this.page = page;
    this.start = start;
  }

  offsetOf(millis) {
    return (millis - this.start) / 1000;
  }

  mark(what, fields = {}) {
    const offset = this.offsetOf(Date.now());
    log(`${this.name}: ${what}`, { offset: offset.toFixed(2), ...fields });
    return offset;
  }

  async close() {
    const video = this.page.video();
    await this.context.close();
    return video.path();
  }
}

// The dashboard's refreshes, seen as its data queries: one has completed once a query started
// after the given time and no query has been in flight for a moment, plus a moment to render.
// Runs in the page: headless Chromium records no pointer, so this draws one.
function drawCursor() {
  window.addEventListener("DOMContentLoaded", () => {
    const cursor = document.createElement("div");
    cursor.style.cssText =
      "position:fixed;left:0;top:0;width:0;height:0;z-index:2147483647;pointer-events:none;" +
      "border-left:9px solid transparent;border-right:9px solid transparent;" +
      "border-bottom:22px solid white;transform-origin:0 0;filter:drop-shadow(0 0 2px black);";
    const ring = document.createElement("div");
    ring.style.cssText =
      "position:fixed;width:28px;height:28px;margin:-14px 0 0 -14px;border:3px solid #ff9830;" +
      "border-radius:50%;z-index:2147483646;pointer-events:none;opacity:0;transition:opacity 300ms;";
    document.body.append(ring, cursor);
    document.addEventListener(
      "mousemove",
      (event) => {
        cursor.style.transform = `translate(${event.clientX}px, ${event.clientY}px) rotate(-30deg) translate(-9px, 0)`;
        ring.style.left = `${event.clientX}px`;
        ring.style.top = `${event.clientY}px`;
      },
      true,
    );
    document.addEventListener(
      "mousedown",
      () => {
        ring.style.opacity = "1";
        setTimeout(() => (ring.style.opacity = "0"), 400);
      },
      true,
    );
  });
}

class Refreshes {
  constructor(page) {
    this.inFlight = 0;
    this.lastStart = 0;
    this.lastEnd = 0;
    this.answers = [];
    const startTimes = new WeakMap();
    const isQuery = (request) => request.url().includes("/api/ds/query");
    page.on("request", (request) => {
      if (isQuery(request)) {
        this.inFlight += 1;
        this.lastStart = Date.now();
        startTimes.set(request, this.lastStart);
      }
    });
    page.on("response", (response) => {
      if (isQuery(response.request())) {
        const startedAt = startTimes.get(response.request()) ?? 0;
        this.answers.push({ startedAt, answer: answerOf(response).catch(() => null) });
      }
    });
    const done = (request) => {
      if (isQuery(request)) {
        this.inFlight -= 1;
        this.lastEnd = Date.now();
      }
    };
    page.on("requestfinished", done);
    page.on("requestfailed", done);
  }

  // Answers the parsed query answers of the refresh, each a range and the frames per expression.
  async completedAfter(time, until) {
    await waitFor("a dashboard refresh", until, async () =>
      this.lastStart > time && this.inFlight === 0 && Date.now() - this.lastEnd > 300,
    );
    await sleep(500);
    const answers = this.answers.filter((entry) => entry.startedAt > time).map((entry) => entry.answer);
    return Promise.all(answers);
  }
}

async function answerOf(response) {
  const body = response.request().postDataJSON();
  const json = await response.json();
  return {
    from: Number(body.from),
    queries: body.queries.map((query) => ({ expr: query.expr, frames: json.results?.[query.refId]?.frames ?? null })),
  };
}

// Checks both gauge panels' range queries at their evaluation points, which Grafana aligns to the
// step, and whether every node has a sample inside the range. Answers null if an answer cannot be
// inspected.
function alignedBaseline(answers) {
  const found = (expr) =>
    answers.flatMap((answer) => (answer ? answer.queries.map((query) => ({ ...query, from: answer.from })) : []))
      .find((query) => query.expr === expr && query.frames !== null);
  const values = (frame) => (frame.data?.values?.[1] ?? []).filter((value) => value !== null);
  let start = null;
  let stepSecs = null;
  let clean = true;
  let visible = true;
  for (const panel of DASHBOARD.panels.filter((panel) => panel.id === 1 || panel.id === 2)) {
    const query = found(panel.targets[0].expr);
    const step = query?.frames[0]?.schema?.meta?.executedQueryString?.match(/Step: (\d+)s/);
    if (!step) {
      return null;
    }
    stepSecs = Number(step[1]);
    start = Math.floor(query.from / (1000 * stepSecs)) * 1000 * stepSecs;
    const expected = { 1: NODES, 2: 0 }[panel.id];
    clean &&=
      query.frames.length === NODES &&
      query.frames.every((frame) => values(frame).length > 0 && values(frame).every((value) => value === expected));
    visible &&= query.frames.every((frame) => (frame.data?.values?.[0] ?? []).some((time) => time >= query.from));
  }
  return { clean, visible, start, stepSecs };
}

function edit(trace, metrics) {
  const webm = path.join(OUT, "observability.webm");
  const mp4 = path.join(OUT, "observability.mp4");
  const poster = path.join(OUT, "observability.jpg");
  const filter = [
    `[0:v]trim=start=${trace.start}:end=${trace.end},setpts=PTS-STARTPTS,fps=25[trace]`,
    `[1:v]trim=start=${metrics.start}:end=${metrics.end},setpts=(PTS-STARTPTS)/${SPEEDUP},fps=25,` +
      `tpad=stop_mode=clone:stop_duration=${metrics.freeze}[metrics]`,
    "[trace][metrics]concat=n=2:v=1:a=0[out]",
  ].join(";");
  const input = ["-y", "-loglevel", "error", "-i", trace.file, "-i", metrics.file, "-filter_complex", filter, "-map", "[out]", "-an"];
  ffmpeg([...input, "-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "40", "-row-mt", "1", webm]);
  ffmpeg([...input, "-c:v", "libx264", "-crf", "28", "-preset", "slow", "-pix_fmt", "yuv420p", "-movflags", "+faststart", mp4]);
  ffmpeg(["-y", "-loglevel", "error", "-ss", trace.posterAt.toFixed(2), "-i", mp4, "-frames:v", "1", "-q:v", "3", poster]);
  for (const file of [webm, mp4]) {
    const bytes = statSync(file).size;
    log("wrote", { file: path.relative(HERE, file), bytes });
    if (bytes > MAX_BYTES) {
      log("larger than 3 MB, consider a higher crf", { file: path.relative(HERE, file) });
    }
  }
  log("wrote", { file: path.relative(HERE, poster) });
}

function ffmpeg(args) {
  execFileSync("ffmpeg", args, { stdio: "inherit" });
}

// Runs last, since the classes above are not initialized before their declarations are evaluated.
if (process.argv.includes("--smoke")) {
  await smoke();
} else {
  await record();
}
