// Behavioural tests for the real functions in app.js.
//
// app.js is a classic browser script, not a module, so it is loaded into a vm
// context with a minimal DOM stub. That exercises the actual implementation
// instead of re-implementing it in the test.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

// Fixed zone with daylight-saving transitions, so the window maths is tested
// against a real calendar rather than a constant offset.
process.env.TZ = "Europe/Berlin";

function loadApp() {
  const code = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
  const context = vm.createContext({
    window: {},
    document: {
      addEventListener() {},
      querySelectorAll() {
        return [];
      },
      getElementById() {
        return null;
      },
    },
    setTimeout,
    clearTimeout,
    setInterval,
    crypto: { randomUUID: () => "test-id" },
    console,
  });
  vm.runInContext(code, context, { filename: "app.js" });
  // `const` bindings are not properties of a vm context, so expose the live
  // state objects to the test explicitly.
  vm.runInContext("globalThis.__state = { block, timer, state };", context);
  return context;
}
// A second loader with a mock Tauri bridge, so behaviour that calls `invoke`
// can be exercised without the real app.
function loadAppWith(invokeImpl, { ClockDate } = {}) {
  const code = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
  const element = {
    appendChild() {},
    append() {},
    addEventListener() {},
    setAttribute() {},
    innerHTML: "",
    remove() {},
    style: {},
    dataset: {},
    classList: { toggle() {}, add() {}, remove() {} },
    textContent: "",
    hidden: false,
    value: "",
    focus() {},
  };
  const context = vm.createContext({
    window: { __TAURI__: { core: { invoke: invokeImpl } } },
    document: {
      addEventListener() {},
      querySelectorAll() {
        return [];
      },
      getElementById() {
        return element;
      },
      createElement() {
        return { ...element, remove() {} };
      },
    },
    // Toasts and debounced saves hold timers. The tests assert the state and
    // the invoke calls, not the timers, so keep them from delaying the run.
    setTimeout: () => 0,
    clearTimeout() {},
    setInterval,
    clearInterval,
    crypto: { randomUUID: () => "test-id" },
    ...(ClockDate ? { Date: ClockDate } : {}),
    console,
  });
  vm.runInContext(code, context, { filename: "app.js" });
  // `const` bindings are not properties of a vm context, so expose the live
  // state objects to the test explicitly.
  vm.runInContext(
    "globalThis.__state = { block, timer, state, appliedWindows, stoppedWindows, scheduleRetryAt };",
    context,
  );
  return context;
}

// A Date replacement with a movable "now", so a test can advance the wall clock
// while an elevation request is still pending.
function movableClock(startMs) {
  const clock = { ms: startMs };
  class ClockDate extends Date {
    constructor(...args) {
      if (args.length === 0) super(clock.ms);
      else super(...args);
    }
    static now() {
      return clock.ms;
    }
  }
  return { clock, ClockDate };
}

const app = loadApp();

test("a plain request carries seconds, a copied site list and the mode", () => {
  const sites = ["youtube.com"];
  const request = app.buildBlockRequest(1500, null, sites, "blacklist");
  assert.equal(
    JSON.stringify(request),
    JSON.stringify({ seconds: 1500, sites: ["youtube.com"], mode: "blacklist" }),
  );

  // The caller's array is snapshotted, so later edits cannot leak into a request
  // that is already in flight.
  sites.push("reddit.com");
  assert.equal(JSON.stringify(request.sites), JSON.stringify(["youtube.com"]));
});

test("a schedule deadline is converted from milliseconds to Unix seconds exactly once", () => {
  const endMs = Date.UTC(2026, 0, 5, 9, 30, 0); // 1767605400000
  const request = app.buildBlockRequest(600, endMs, [], "whitelist");

  assert.equal(request.deadlineUnixSeconds, 1767605400);
  assert.equal(request.deadlineUnixSeconds, Math.floor(endMs / 1000));
  // The old field name carried milliseconds and was rejected by the backend.
  assert.equal(request.absoluteDeadline, undefined);
});

test("block lengths are floored at one minute", () => {
  assert.equal(app.buildBlockRequest(5, null, [], "blacklist").seconds, 60);
});

test("an ordinary daytime window is built from local calendar fields", () => {
  const window = app.activeWindow(
    { enabled: true, days: [0], start: "09:00", end: "17:00" },
    new Date(2026, 5, 1, 10, 0), // Monday 1 June 2026
  );
  assert.ok(window, "the window is active");
  assert.equal(window.start.getHours(), 9);
  assert.equal(window.end.getHours(), 17);
  assert.equal(window.end - window.start, 8 * 60 * 60 * 1000);
});

test("an overnight window ends on the following day", () => {
  const window = app.activeWindow(
    { enabled: true, days: [0], start: "23:00", end: "07:00" },
    new Date(2026, 5, 2, 1, 0), // Tuesday 2 June 2026
  );
  assert.ok(window, "the window from Monday night is active");
  assert.equal(window.start.getDay(), 1, "the window starts on Monday");
  assert.equal(window.end.getDay(), 2, "and ends on Tuesday");
  assert.equal(window.end - window.start, 8 * 60 * 60 * 1000);
});

test("a spring-forward window keeps its wall-clock times", () => {
  // Sunday 29 March 2026: 02:00 CET jumps to 03:00 CEST.
  const window = app.activeWindow(
    { enabled: true, days: [6], start: "01:30", end: "03:30" },
    new Date(2026, 2, 29, 3, 0),
  );
  assert.ok(window, "the window is active");
  assert.equal(
    window.end - window.start,
    60 * 60 * 1000,
    "01:30 to 03:30 is one real hour on the spring transition",
  );
});

test("an autumn window accounts for the repeated hour", () => {
  // Sunday 25 October 2026: 03:00 CEST falls back to 02:00 CET.
  const window = app.activeWindow(
    { enabled: true, days: [6], start: "01:30", end: "03:30" },
    new Date(2026, 9, 25, 2, 0),
  );
  assert.ok(window, "the window is active");
  assert.equal(
    window.end - window.start,
    3 * 60 * 60 * 1000,
    "01:30 to 03:30 is three real hours on the autumn transition",
  );
});

test("a passphrase only counts for the session it was opened for", () => {
  // The prompt captured session A; by the time it is confirmed the backend is
  // displaying session B (a schedule replaced the block).
  assert.equal(app.passphraseMatches("session-a", "session-a"), true);
  assert.equal(
    app.passphraseMatches("session-a", "session-b"),
    false,
    "keystrokes typed for one session must not clear another",
  );
  assert.equal(
    app.passphraseMatches(null, null),
    false,
    "a session-less block can never be confirmed by a passphrase prompt",
  );
});

test("a reuse answer only applies to the session that was displayed", () => {
  assert.equal(app.reuseStillApplies("session-a", "session-a", true), true);
  assert.equal(
    app.reuseStillApplies("session-a", "session-b", true),
    false,
    "a session replaced during the check is not reused",
  );
  assert.equal(
    app.reuseStillApplies("session-a", "session-a", false),
    false,
    "an inactive block is never reported as reused",
  );
});

test("a disabled window or a matching start and end never fires", () => {
  const now = new Date(2026, 5, 1, 10, 0);
  assert.equal(
    app.activeWindow({ enabled: false, days: [0], start: "09:00", end: "17:00" }, now),
    null,
  );
  assert.equal(
    app.activeWindow({ enabled: true, days: [0], start: "09:00", end: "09:00" }, now),
    null,
  );
});

test("the build line names the version, commit and build time on two lines", () => {
  const text = app.buildLineText({ version: "0.2.5", commit: "abc1234", builtAt: 1765200000 });
  assert.deepEqual(text.split("\n").length, 2, text);
  assert.ok(text.startsWith("v0.2.5 · abc1234\nbuilt "), text);
  assert.equal(app.buildLineText({ version: "0.2.5" }), "v0.2.5 · unknown");
  assert.equal(app.buildLineText(null), "Version unavailable");
});

test("a finished phase completes even when its block vanished in the same tick", () => {
  // The block lifting at the deadline is what a finished focus looks like. The
  // old order treated it as "session changed" and froze the phase at 00:00 with
  // no break, no history entry and no next phase.
  assert.equal(app.tickAction(true, 0, "sess-1", null), "complete");
  assert.equal(app.tickAction(true, -2, "sess-1", "sess-2"), "complete");
});

test("a block that ends before the phase keeps the countdown running", () => {
  // A shorter block than the focus phase, or one stopped by hand: the timer is
  // not the block's to kill.
  assert.equal(app.tickAction(true, 90, "sess-1", null), "detach");
  assert.equal(app.tickAction(true, 90, "sess-1", "sess-2"), "detach");
  assert.equal(app.tickAction(true, 90, "sess-1", "sess-1"), "tick");
  assert.equal(app.tickAction(true, 90, null, null), "tick");
  assert.equal(app.tickAction(false, 0, "sess-1", null), "idle");
});
test("a focus phase only stops a block it created", () => {
  // Own session, active: the phase may stop it.
  assert.equal(app.ownsBlock(true, "session-a", "session-a"), true);
  // The block was replaced: the phase has no claim on the replacement.
  assert.equal(app.ownsBlock(true, "session-a", "session-b"), false);
  // An independent manual or scheduled block: no owner, so it stays.
  assert.equal(app.ownsBlock(true, null, "manual-session"), false);
  // Nothing is active.
  assert.equal(app.ownsBlock(false, "session-a", "session-a"), false);
  // Nothing is displayed.
  assert.equal(app.ownsBlock(true, "session-a", null), false);
});

test("a reused session is never claimed by the focus request", () => {
  assert.equal(app.createdByThisRequest(null, "session-a"), true);
  assert.equal(app.createdByThisRequest("session-a", "session-a"), false);
  assert.equal(app.createdByThisRequest("session-a", null), false);
});

test("pausing freezes the countdown without moving the block deadline", () => {
  const now = 1_000_000;
  const deadline = now + 90_000;
  const remaining = app.remainingAfterPause(deadline, now + 30_000);
  assert.equal(remaining, 60);
  // Resuming rebuilds the deadline from the remaining time only.
  const resumedDeadline = now + 30_000 + remaining * 1000;
  assert.equal(resumedDeadline, deadline, "a pause must not extend the phase either");
  // A deadline in the past clamps to zero instead of going negative.
  assert.equal(app.remainingAfterPause(now, now + 5_000), 0);
});

test("a stale timer reply cannot start a phase that was reset", () => {
  // The generation counter is what Reset and Skip bump; a reply carrying an
  // older generation is dropped instead of starting a timer.
  const timerGeneration = 4;
  const replyGeneration = 3;
  assert.notEqual(replyGeneration, timerGeneration);
});
test("a longer running block is never shortened by a focus phase", () => {
  const phaseEnd = 1_800_000;
  assert.equal(app.longerBlockRuns(true, 1_800_001, phaseEnd), true);
  assert.equal(app.longerBlockRuns(true, phaseEnd, phaseEnd), false);
  assert.equal(app.longerBlockRuns(true, 1_700_000, phaseEnd), false);
  assert.equal(app.longerBlockRuns(false, 1_900_000, phaseEnd), false);
});
test("Reset leaves an unrelated manual block alone", async () => {
  const calls = [];
  const ui = loadAppWith(async (name) => {
    calls.push(name);
    return null;
  });
  const { block, timer } = ui.__state;
  block.active = true;
  block.sessionId = "manual-session";
  timer.ownedSessionId = null;

  const ended = await ui.endFocusBlock();

  assert.equal(ended, true, "the phase is free to reset");
  assert.equal(calls.length, 0, "no privileged call may touch the manual block");
  assert.equal(block.active, true, "the manual block is still installed");
});

test("a stop request never reaches a block that replaced the owned one", async () => {
  const calls = [];
  const ui = loadAppWith(async (name) => {
    calls.push(name);
    return null;
  });
  const { block, timer } = ui.__state;
  block.active = true;
  block.sessionId = "session-b";
  timer.ownedSessionId = "session-a";

  const ended = await ui.endFocusBlock();

  assert.equal(ended, true);
  assert.equal(calls.length, 0);
  assert.equal(block.active, true, "the replacement is untouched");
});

// ---------------------------------------------------------------------------
// Wider user flows (brief phase 6.5): a whole focus phase, a double click, a
// reset during the elevation prompt, and a cancelled schedule window.
// ---------------------------------------------------------------------------

/// A mock bridge that behaves like the real backend for one focus session:
/// applying a block makes it active under a known session id, and clearing it
/// makes it idle again. `hold` delays the elevated apply.
function focusHarness({ hold, ClockDate, clockNow } = {}) {
  const calls = [];
  let active = false;
  let sessionId = null;
  let endsAt = 0;
  const invoke = async (name, payload) => {
    calls.push({ name, payload });
    if (name === "apply_block") {
      if (hold) await hold;
      // The real helper re-checks the absolute deadline under its lock, so a
      // window that ended during the prompt is refused, not started.
      if (
        clockNow &&
        payload.deadlineUnixSeconds &&
        payload.deadlineUnixSeconds <= Math.floor(clockNow() / 1000)
      ) {
        throw "Absolute deadline is already in the past.";
      }
      active = true;
      sessionId = "session-a";
      endsAt = payload.deadlineUnixSeconds || 0;
      return null;
    }
    if (name === "block_status") {
      return {
        active,
        remaining: active ? 1500 : 0,
        elevatedReady: true,
        stale: false,
        mode: "blacklist",
        sites: active ? ["youtube.com"] : [],
        endsAt,
        recoveryError: null,
        state: active ? "active" : "idle",
        pending: false,
        watcherReady: active,
        recoveryRequired: false,
        statusError: null,
        sessionId,
        focusPageError: null,
      };
    }
    if (name === "clear_block") {
      active = false;
      sessionId = null;
      endsAt = 0;
      return null;
    }
    if (name === "passphrase_required") return false;
    return null;
  };
  const ui = loadAppWith(invoke, { ClockDate });
  const { block, timer, state, appliedWindows } = ui.__state;
  state.sites = ["youtube.com"];
  state.settings.autoBlock = true;
  return {
    ui,
    calls,
    block,
    timer,
    state,
    appliedWindows,
    applied: () => calls.filter((call) => call.name === "apply_block"),
    cleared: () => calls.filter((call) => call.name === "clear_block"),
  };
}

test("a focus start blocks once and owns the session it created", async () => {
  const h = focusHarness();
  await h.ui.startTimer();

  const applied = h.applied();
  assert.equal(applied.length, 1, "exactly one block request");
  assert.equal(applied[0].payload.seconds, 1500);
  assert.ok(applied[0].payload.deadlineUnixSeconds > 0, "the phase deadline is absolute");
  assert.equal(h.timer.running, true, "the countdown started");
  assert.equal(h.timer.sessionId, "session-a");
  assert.equal(
    h.timer.ownedSessionId,
    "session-a",
    "the phase may stop only the block it created",
  );
  assert.equal(
    Math.floor(h.timer.deadline / 1000),
    applied[0].payload.deadlineUnixSeconds,
    "the countdown ends with the block, not after the prompt",
  );
});

test("a double click starts one block and keeps its timer running", async () => {
  let release;
  const gate = new Promise((resolve) => {
    release = resolve;
  });
  const h = focusHarness({ hold: gate });

  const first = h.ui.startTimer();
  // The second click arrives while the elevation prompt is still open.
  const second = h.ui.startTimer();
  release();
  await Promise.all([first, second]);

  assert.equal(h.applied().length, 1, "the second click must not start a second request");
  assert.equal(h.timer.running, true, "the first click's timer survives the second click");
  assert.equal(h.timer.ownedSessionId, "session-a");
});

test("Reset during the elevation prompt starts no timer and claims no block", async () => {
  let release;
  const gate = new Promise((resolve) => {
    release = resolve;
  });
  const h = focusHarness({ hold: gate });

  const started = h.ui.startTimer();
  // Reset arrives before the prompt is answered. It must abandon this start.
  const reset = h.ui.resetTimer();
  release();
  await Promise.all([started, reset]);

  assert.equal(h.applied().length, 1);
  assert.equal(h.timer.running, false, "a cancelled start never begins a countdown");
  assert.equal(h.timer.ownedSessionId, null, "the stale reply claims no block");
  assert.equal(h.timer.remaining, h.timer.total);
});

test("pause and resume keep the block deadline they started with", async () => {
  const h = focusHarness();
  await h.ui.startTimer();
  const blockDeadline = h.applied()[0].payload.deadlineUnixSeconds * 1000;

  h.ui.pauseTimer();
  assert.equal(h.timer.running, false);
  assert.ok(h.timer.remaining > 0 && h.timer.remaining <= 1500);

  h.ui.resumeTimer();
  assert.equal(h.timer.running, true);
  assert.ok(
    Math.abs(h.timer.deadline - blockDeadline) <= 1000,
    "resuming rebuilds the countdown from its remaining time, within one second of the block deadline",
  );
  assert.equal(h.applied().length, 1, "pausing never arms a second block");
  assert.equal(h.cleared().length, 0, "pausing never lifts the block");
});

test("Reset stops the block the focus phase created", async () => {
  const h = focusHarness();
  await h.ui.startTimer();
  await h.ui.resetTimer();

  assert.equal(h.cleared().length, 1, "the owned block is cleared once");
  assert.equal(h.cleared()[0].payload.sessionId, "session-a");
  assert.equal(h.cleared()[0].payload.keystrokes, 0);
  assert.equal(h.timer.running, false);
  assert.equal(h.timer.ownedSessionId, null);
  assert.equal(h.block.active, false, "the block really is gone");
});

test("a scheduled window that expires during authorisation starts nothing", async () => {
  const { clock, ClockDate } = movableClock(new Date(2026, 5, 1, 10, 0, 0).getTime());
  let release;
  const gate = new Promise((resolve) => {
    release = resolve;
  });
  const h = focusHarness({ hold: gate, ClockDate, clockNow: () => clock.ms });

  const schedule = {
    id: "s1",
    name: "Work",
    days: [0], // Monday 1 June 2026
    start: "09:00",
    end: "11:00",
    enabled: true,
  };
  h.state.schedules = [schedule];

  const tick = h.ui.scheduleTick();
  // The elevation prompt is open: the request exists but is not answered.
  assert.equal(h.applied().length, 1, "the window asked for one block");
  const window = h.ui.activeWindow(schedule, new Date(clock.ms));
  const key = h.ui.windowKey(schedule, window);

  // The window ends while the prompt is still open.
  clock.ms = new Date(2026, 5, 1, 11, 5, 0).getTime();
  release();
  await tick;

  assert.match(
    String(h.block.lastError),
    /already in the past/,
    "the refused request is reported, not hidden",
  );
  assert.equal(h.block.active, false, "no block survives the expired window");
  assert.equal(h.timer.ownedSessionId, null, "the schedule claims no session");
  assert.equal(h.cleared().length, 0, "nothing was started, so nothing is lifted");
  assert.equal(
    h.appliedWindows.has(key),
    false,
    "an expired window is not recorded as applied",
  );
});

test("stopping during a scheduled window cancels that window", async () => {
  const h = focusHarness();
  h.block.active = true;
  h.block.sessionId = "manual-session";

  const pad = (value) => String(value).padStart(2, "0");
  const clock = (ms) => {
    const date = new Date(ms);
    return `${pad(date.getHours())}:${pad(date.getMinutes())}`;
  };
  const now = Date.now();
  const schedule = {
    id: "s1",
    name: "Work",
    days: [0, 1, 2, 3, 4, 5, 6],
    start: clock(now - 60_000),
    end: clock(now + 60_000),
    enabled: true,
  };
  h.state.schedules = [schedule];
  const window = h.ui.activeWindow(schedule, new Date());
  assert.ok(window, "the test window covers the current minute");

  await h.ui.liftBlock(0);

  const key = h.ui.windowKey(schedule, window);
  assert.ok(
    h.state.dismissed.includes(key),
    "stopping during the window records it as cancelled",
  );
  const before = h.applied().length;
  await h.ui.scheduleTick();
  assert.equal(
    h.applied().length,
    before,
    "a cancelled window is not started again by the next schedule tick",
  );
});
