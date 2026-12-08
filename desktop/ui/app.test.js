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
  return context;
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
