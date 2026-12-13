/* Blocker desktop — UI logic.
   All privileged work happens in Rust; this file only renders and decides. */

const invoke = window.__TAURI__ ? window.__TAURI__.core.invoke : async () => { throw new Error("Tauri bridge unavailable"); };

const DEFAULT_SETTINGS = {
  focus: 25,
  shortBreak: 5,
  longBreak: 15,
  sessionsUntilLong: 4,
  autoBlock: true,
  autoStart: false,
  notifications: true,
  autostart: false,
  requirePassphrase: false,
};

const PACKS = {
  social: ["instagram.com", "facebook.com", "x.com", "twitter.com", "snapchat.com", "threads.net", "pinterest.com"],
  video: ["youtube.com", "netflix.com", "twitch.tv", "primevideo.com", "disneyplus.com", "hotstar.com"],
  chat: ["discord.com", "reddit.com", "t.me", "whatsapp.com", "messenger.com"],
  shopping: ["amazon.com", "flipkart.com", "ebay.com", "aliexpress.com", "myntra.com"],
  news: ["news.google.com", "cnn.com", "bbc.com", "ndtv.com"],
};

const DAY_NAMES = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

const state = {
  sites: [],
  mode: "blacklist",
  settings: { ...DEFAULT_SETTINGS },
  schedules: [],
  history: [],
  cycle: 0,
  /* schedule windows the user cancelled; keys are `${scheduleId}:${endMs}` */
  dismissed: [],
  /* the "administrator access needed" notice was acknowledged */
  elevationNoticeDismissed: false,
};

const timer = {
  phase: "focus",
  running: false,
  remaining: 25 * 60,
  total: 25 * 60,
  deadline: 0,
  sessionId: null,
  /* The session this focus phase is entitled to stop. Null means the phase did
     not create a block, so Reset and Skip must leave any block alone. */
  ownedSessionId: null,
  /* Operation identity: a reset or skip bumps it, so a reply that arrives after
     the user cancelled can never start a stale timer. */
  generation: 0,
};

const block = {
  active: false,
  remaining: 0,
  ready: true,
  stale: false,
  mode: "blacklist",
  sites: [],
  endsAt: 0,
  error: null,
  /* authoritative phase reported by the backend */
  state: "idle",
  pending: false,
  watcherReady: false,
  recoveryRequired: false,
  statusError: null,
  sessionId: null,
  lastError: null,
};

/* Early exit: the keystroke count comes from Rust so the CLI and the GUI always
   agree. Typing is counted, never stored or verified. */
const PASSPHRASE_FALLBACK = 10000;
let PASSPHRASE_LEN = PASSPHRASE_FALLBACK;
const passphrase = { typed: 0, sessionId: null };

const appliedWindows = new Set();
const stoppedWindows = new Set();
/* schedule window key -> earliest retry time after a failed block */
const scheduleRetryAt = new Map();
/* schedule window key -> failed attempts, for bounded exponential backoff */
const scheduleFailures = new Map();

function isCancellation(message) {
  return typeof message === "string" && /cancel(l)?ed|cancel(l)?ation|approval is required/i.test(message);
}
/* true while an elevation request is outstanding */
let blockPending = false;

let saveHandle = null;
let editingSchedule = null;
let dialogDays = new Set([0, 1, 2, 3, 4]);

const $ = (id) => document.getElementById(id);

/* ------------------------------------------------------------------ helpers */

function normalizeDomain(raw) {
  let value = String(raw || "").trim().toLowerCase();
  if (!value) return null;
  value = value.replace(/^https?:\/\//, "");
  value = value.split("/")[0].split(":")[0];
  value = value.replace(/^www\./, "");
  if (value.length < 4 || !value.includes(".") || value.startsWith(".") || value.endsWith(".")) return null;
  if (value.includes("..") || !/^[a-z0-9.-]+$/.test(value)) return null;
  return value;
}

function formatClock(totalSeconds) {
  const seconds = Math.max(0, Math.round(totalSeconds));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  const rest = seconds % 60;
  const pad = (n) => String(n).padStart(2, "0");
  return hours > 0 ? `${hours}:${pad(minutes)}:${pad(rest)}` : `${pad(minutes)}:${pad(rest)}`;
}

function formatMinutes(minutes) {
  const value = Math.round(minutes);
  if (value < 60) return `${value}m`;
  const hours = Math.floor(value / 60);
  const rest = value % 60;
  return rest ? `${hours}h ${rest}m` : `${hours}h`;
}

function startOfToday() {
  const now = new Date();
  return new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
}

function toast(message, isError = false) {
  const node = document.createElement("div");
  node.className = "toast" + (isError ? " is-error" : "");
  node.textContent = message;
  $("toasts").appendChild(node);
  setTimeout(() => node.remove(), 4200);
}

function save() {
  clearTimeout(saveHandle);
  saveHandle = setTimeout(() => {
    invoke("save_state", { state }).catch(() => {});
  }, 250);
}

function phaseDuration(phase) {
  const s = state.settings;
  if (phase === "focus") return Math.max(1, s.focus) * 60;
  if (phase === "longBreak") return Math.max(1, s.longBreak) * 60;
  return Math.max(1, s.shortBreak) * 60;
}

function phaseLabel(phase) {
  if (phase === "focus") return "Focus";
  if (phase === "longBreak") return "Long break";
  return "Break";
}

/* ------------------------------------------------------------------- views */

function setView(name) {
  document.querySelectorAll(".nav-item").forEach((item) => {
    item.classList.toggle("is-active", item.dataset.view === name);
  });
  document.querySelectorAll(".view").forEach((view) => {
    view.classList.toggle("is-active", view.id === `view-${name}`);
  });
}

/* ------------------------------------------------------------------- timer */

const RING_CIRCUMFERENCE = 2 * Math.PI * 124;

/* The arc is drawn from the deadline in milliseconds and repainted on every
   animation frame, so it sweeps continuously like the second hand of a
   mechanical watch. Driving it from the whole-second label made it jump once a
   second, which is what looked blocky. */
function ringOffsetFor(fraction) {
  const clamped = Math.min(1, Math.max(0, fraction));
  return String(RING_CIRCUMFERENCE * (1 - clamped));
}

function paintRing() {
  const ring = $("ringProgress");
  if (!ring) return;
  const progress =
    timer.running && timer.total > 0
      ? 1 - Math.max(0, timer.deadline - Date.now()) / (timer.total * 1000)
      : timer.total > 0
        ? 1 - timer.remaining / timer.total
        : 0;
  ring.style.strokeDashoffset = ringOffsetFor(progress);
  ring.classList.toggle("is-break", timer.phase !== "focus");
}

let ringFrame = 0;

function ringFrameStep() {
  ringFrame = 0;
  paintRing();
  if (timer.running) ringFrame = requestAnimationFrame(ringFrameStep);
}

/* One loop at a time, and only while the clock is actually moving. */
function animateRing() {
  if (ringFrame || !timer.running) return;
  if (typeof requestAnimationFrame !== "function") return;
  ringFrame = requestAnimationFrame(ringFrameStep);
}

function renderTimer() {
  const label = phaseLabel(timer.phase);
  $("phasePill").textContent = label;
  $("phasePill").classList.toggle("is-break", timer.phase !== "focus");
  $("timerText").textContent = formatClock(timer.remaining);
  $("timerSub").textContent = timer.running ? (timer.phase === "focus" ? "focusing" : "resting") : "ready";

  paintRing();
  animateRing();

  $("startBtn").textContent = timer.running
    ? "Pause"
    : timer.phase === "focus"
      ? (timer.remaining < timer.total ? "Resume focus" : "Start focus")
      : "Start break";

  renderDots();
}

function renderDots() {
  const needed = Math.max(1, state.settings.sessionsUntilLong);
  const done = state.cycle % needed;
  const container = $("dots");
  const signature = `${needed}:${done}`;
  if (container.dataset.signature === signature) return;
  container.dataset.signature = signature;
  container.innerHTML = "";
  for (let i = 0; i < needed; i += 1) {
    const dot = document.createElement("span");
    dot.className = "dot" + (i < done ? " is-done" : "");
    container.appendChild(dot);
  }
}

async function startTimer() {
  // A block request is already in flight. Returning here (before the
  // generation counter moves) keeps the first click's reply usable, and stops
  // a double click from cancelling the timer it just asked for.
  if (blockPending) return;

  if (timer.running) {
    pauseTimer();
    return;
  }

  // A paused countdown continues where it stopped. It never blocks again, and
  // it never moves the block: the block keeps its own absolute deadline.
  if (timer.remaining > 0 && timer.remaining < timer.total) {
    resumeTimer();
    return;
  }

  if (timer.remaining <= 0) timer.remaining = phaseDuration(timer.phase);
  const generation = ++timer.generation;

  // When auto-blocking, confirm the block before starting the countdown so a
  // cancelled or failed elevation never leaves a running timer with no block.
  // blockFor reports success explicitly; it never throws.
  if (timer.phase === "focus" && state.settings.autoBlock) {
    // One window for both: the phase end is fixed before the elevation prompt
    // and reused as the countdown's deadline, so however long the password
    // prompt takes the block and the timer still finish at the same instant.
    // Setting the deadline after the prompt would hand the phase extra time
    // with no block behind it.
    const endsAt = Date.now() + timer.remaining * 1000;
    // A longer unrelated block owns its own deadline: starting a shorter focus
    // block would cut it short. Keep the timer, leave the block alone, and say so.
    if (longerBlockRuns(block.active, block.endsAt, Math.floor(endsAt / 1000))) {
      toast("A longer block is already running — the focus timer will not shorten it.");
      timer.ownedSessionId = null;
      timer.sessionId = block.sessionId || null;
      timer.deadline = endsAt;
      timer.running = true;
      renderTimer();
      return;
    }
    const before = block.sessionId;
    const blocked = await blockFor(timer.remaining, endsAt, "focus");
    // Reset or Skip may have run while the approval prompt was open: a reply
    // that is no longer the current request must not start a timer.
    if (generation !== timer.generation) return;
    if (!blocked) return;
    // Only a session this request actually created may be stopped by this
    // phase. A reused or independent block stays with its own owner.
    timer.ownedSessionId = createdByThisRequest(before, block.sessionId)
      ? block.sessionId
      : timer.ownedSessionId;
    timer.deadline = endsAt;
  } else {
    timer.deadline = Date.now() + timer.remaining * 1000;
  }
  timer.running = true;
  timer.sessionId = block.sessionId;
  renderTimer();
}

/* Abandoning a focus phase abandons its block too. The block is what keeps the
   sites offline, so leaving it armed would carry the block into the break that
   follows. This goes through the normal stop path, which honours the passphrase
   and asks for approval; cancelling keeps the phase running as it was. */
function ownsBlock(active, ownedSessionId, currentSessionId) {
  return Boolean(active && ownedSessionId && currentSessionId && ownedSessionId === currentSessionId);
}

/* Overlap policy: a running block that ends later than this phase keeps its
   deadline, and the phase runs its countdown without a block of its own. */
function longerBlockRuns(active, blockEndsAtSeconds, phaseEndsAtSeconds) {
  return Boolean(active) && Number(blockEndsAtSeconds) > Number(phaseEndsAtSeconds);
}

function createdByThisRequest(previousSessionId, currentSessionId) {
  return Boolean(currentSessionId) && currentSessionId !== previousSessionId;
}

/* Abandoning a focus phase abandons the block only when this phase created it.
   An independent manual or scheduled block stays: the timer has no claim on it.
   The stop goes through the normal path, so passphrase and approval still
   apply, and a cancelled stop leaves the phase as it was. */
async function endFocusBlock() {
  if (!ownsBlock(block.active, timer.ownedSessionId, block.sessionId)) return true;
  await stopBlock();
  return !ownsBlock(block.active, timer.ownedSessionId, block.sessionId);
}

async function resetTimer() {
  // Cancel any focus start still waiting for approval before anything else.
  timer.generation += 1;
  if (timer.phase === "focus" && !(await endFocusBlock())) return;
  timer.running = false;
  timer.ownedSessionId = null;
  timer.total = phaseDuration(timer.phase);
  timer.remaining = timer.total;
  renderTimer();
}

async function skipPhase() {
  timer.generation += 1;
  if (timer.phase === "focus" && !(await endFocusBlock())) return;
  timer.running = false;
  timer.ownedSessionId = null;
  advance(false);
  renderTimer();
}

/* What one timer tick should do. A finished phase always completes, even when
   the block it was linked to disappeared in the same tick: the block ending is
   what a finished focus looks like, so treating it as "session changed" used to
   freeze the phase at 00:00 with no break and no history entry. */
function tickAction(running, remaining, linkedSessionId, currentSessionId) {
  if (!running) return "idle";
  if (remaining <= 0) return "complete";
  if (linkedSessionId && linkedSessionId !== currentSessionId) return "detach";
  return "tick";
}

function tick() {
  if (!timer.running) return;
  const remaining = Math.round((timer.deadline - Date.now()) / 1000);
  switch (tickAction(timer.running, remaining, timer.sessionId, block.sessionId)) {
    case "idle":
      return;
    case "complete":
      timer.remaining = 0;
      timer.sessionId = null;
      completePhase();
      return;
    case "detach":
      // The block can end before the phase does (a shorter block was running
      // when the focus started, or it was stopped by hand). The phase owns its
      // own countdown: keep timing and say so once.
      timer.sessionId = null;
      toast(
        timer.phase === "focus"
          ? "The focus block ended early — the timer keeps running."
          : "The block changed — the timer keeps running.",
      );
      break;
    default:
      break;
  }
  if (remaining !== timer.remaining) {
    timer.remaining = remaining;
    renderTimer();
  }
}

function completePhase() {
  timer.running = false;
  const finished = timer.phase;

  if (finished === "focus") {
    const minutes = Math.round(timer.total / 60);
    state.history.push({ ts: Date.now(), minutes, phase: "focus" });
    state.cycle += 1;
    save();
    renderStats();
  }

  if (state.settings.notifications) {
    invoke("notify", {
      title: finished === "focus" ? "Focus session complete" : "Break over",
      body: finished === "focus" ? "Time for a break." : "Back to focus when you're ready.",
    }).catch(() => {});
  }

  advance(true);
  renderTimer();
}

/* Pausing stops only the countdown. Policy: the countdown freezes at its
   remaining time, and the block keeps its own absolute deadline, so resuming
   can never silently extend a block; the phase can end after the block does,
   and the tick loop reports that. */
function remainingAfterPause(deadline, now) {
  return Math.max(0, Math.ceil((deadline - now) / 1000));
}

function pauseTimer() {
  if (!timer.running) return;
  timer.remaining = remainingAfterPause(timer.deadline, Date.now());
  timer.running = false;
  renderTimer();
}

function resumeTimer() {
  if (timer.running) return;
  timer.deadline = Date.now() + timer.remaining * 1000;
  timer.running = true;
  renderTimer();
}

function advance(autoStartNext) {
  if (timer.phase === "focus") {
    const needed = Math.max(1, state.settings.sessionsUntilLong);
    timer.phase = state.cycle > 0 && state.cycle % needed === 0 ? "longBreak" : "shortBreak";
  } else {
    timer.phase = "focus";
  }

  timer.total = phaseDuration(timer.phase);
  timer.remaining = timer.total;

  if (autoStartNext && state.settings.autoStart) {
    startTimer();
  }
}

/* ------------------------------------------------------------- block state */

let statusRequest = 0;

async function refreshStatus() {
  const request = ++statusRequest;
  try {
    const status = await invoke("block_status");
    // A slower, older response must never overwrite a newer one.
    if (request !== statusRequest) return;
    block.active = status.active;
    block.remaining = status.remaining;
    block.ready = status.elevatedReady !== false;
    block.stale = status.stale === true;
    block.mode = status.mode === "whitelist" ? "whitelist" : "blacklist";
    block.sites = Array.isArray(status.sites) ? status.sites : [];
    block.endsAt = Number(status.endsAt) || 0;
    block.error = typeof status.recoveryError === "string" ? status.recoveryError : null;
    block.state = typeof status.state === "string" ? status.state : status.active ? "active" : "idle";
    block.pending = status.pending === true;
    block.watcherReady = status.watcherReady === true;
    block.recoveryRequired = status.recoveryRequired === true;
    block.statusError = typeof status.statusError === "string" ? status.statusError : null;
    block.sessionId = typeof status.sessionId === "string" ? status.sessionId : null;
    block.focusPageError = typeof status.focusPageError === "string" ? status.focusPageError : null;
    renderStatus();
  } catch (error) {
    /* keep the previous state when the bridge hiccups */
  }
}

/* Session ownership. The GUI may only act on the session it is actually
   displaying: the backend binds every privileged operation to a session id, so
   a prompt or an answer that outlived its session must never be applied to the
   one that replaced it. */
function passphraseMatches(openSessionId, currentSessionId) {
  return (
    typeof openSessionId === "string" &&
    openSessionId.length > 0 &&
    openSessionId === currentSessionId
  );
}

/* An advisory reuse answer describes the session that was displayed when the
   check started. If a different session appeared meanwhile, the answer is stale
   and the caller must ask for a fresh block instead of reporting success. */
function reuseStillApplies(observedSessionId, currentSessionId, active) {
  return (
    active === true &&
    typeof observedSessionId === "string" &&
    observedSessionId.length > 0 &&
    observedSessionId === currentSessionId
  );
}

function activeSiteCount() {
  return block.active ? block.sites.length : state.sites.length;
}

function activeMode() {
  return block.active ? block.mode : state.mode;
}

function savedListDiffers() {
  if (!block.active) return false;
  const armed = [...block.sites].sort().join("\n");
  const saved = [...state.sites].sort().join("\n");
  return armed !== saved;
}

function renderStatus() {
  const sites = activeSiteCount();
  const allow = activeMode() === "whitelist";
  const words = allow
    ? `${sites} allowed`
    : `${sites} site${sites === 1 ? "" : "s"}`;

  $("statusDot").classList.toggle("is-blocking", block.active);
  $("statusTitle").textContent = block.active
    ? (allow ? "Allowing only your list" : "Blocking")
    : "Not blocking";
  $("statusSub").textContent = block.active
    ? `${formatClock(block.remaining)} · ${words}`
    : `${words} ready`;

  let summary;
  if (block.state === "pending") {
    summary = "The block is committed; waiting for its watcher to confirm before it counts as active";
  } else if (block.recoveryRequired || block.state === "recovery_required") {
    // Route through privileged reconciliation flow instead of treating as hard failure.
    // The reconcile_block command will attempt to restore the session via the elevated helper.
    summary = "Attempting recovery for previous block...";
  } else if (block.state === "unreadable" || block.state === "corrupted") {
    summary = `Blocker cannot read its session status (${block.statusError || "unknown error"}). Blocking may still be active — do not assume it is off`;
  } else if (block.active) {
    summary = allow
      ? `Allow-only · ${words} · ${formatClock(block.remaining)} left`
      : `Blocking ${words} · ${formatClock(block.remaining)} left`;
    if (savedListDiffers()) summary += " · your saved list changed; start a new block to apply it";
  } else if (block.stale) {
    summary = "Blocked sites are still in the hosts file from an earlier session — press Stop to clean them up";
  } else {
    summary = "Not blocking";
  }
  // The watcher's recovery failures are the backend's, not the UI's: surface them.
  if (block.error) summary = `Recovery problem: ${block.error} · ${summary}`;
  // A focus-page warning is not a recovery failure; keep it distinct and last.
  if (block.focusPageError) summary = `${summary} · focus page unavailable: ${block.focusPageError}`;
  $("blockSummary").textContent = summary;
  $("stopBlockBtn").disabled = !block.active && !block.stale;

  // Stay dismissed once acknowledged: the status refresh must not resurrect a
  // notice the user already read.
  $("setupBanner").hidden = block.ready || state.elevationNoticeDismissed;
}

function paintMode() {
  const allow = state.mode === "whitelist";
  document.querySelectorAll(".mode-btn").forEach((button) => {
    button.classList.toggle("is-active", button.dataset.mode === state.mode);
  });
  $("sitesHint").textContent = allow
    ? "Only these sites stay reachable while a block is active; the rest of the popular web is blocked."
    : "Everything on this list is redirected to a local focus page while a block is active.";
  $("packsRow").hidden = allow;
  $("modeNote").hidden = !allow;
  $("siteInput").placeholder = allow
    ? "khanacademy.org"
    : "instagram.com or https://youtube.com/feed";
  renderSites();
  renderStatus();
}

/* Resolves to true only when the block is actually in the hosts file. Callers
   must check it: a rejected password prompt or an empty site list is failure. */
async function blockFor(seconds, absoluteDeadline = null, origin = "manual") {
  if (!state.sites.length) {
    toast("Add a site before blocking.", true);
    return false;
  }
  if (blockPending) {
    toast("A block request is already running.");
    return false;
  }

  // Take the guard before the first await. The reuse check below is
  // asynchronous, so setting this afterwards let two rapid clicks (or a click
  // and a schedule tick) both enter the request path.
  blockPending = true;
  setStartBusy(true);
  block.lastError = null;

  try {
    const wanted = Math.max(60, Math.round(seconds));
    // One immutable configuration for the whole request: later edits to the
    // site list or mode must not leak into a request already in flight.
    const sites = state.sites.slice();
    const mode = state.mode;
    const request = buildBlockRequest(wanted, absoluteDeadline, sites, mode);

    // Advisory only: the privileged backend repeats this decision under its
    // lock and reuses or replaces the session atomically. A request that names
    // an absolute deadline (a pomodoro phase or a schedule window) must never
    // reuse a shorter-lived or longer-lived session: the block has to end with
    // the window it belongs to, otherwise it keeps blocking into a break.
    if (block.active && absoluteDeadline === null) {
      const observed = block.sessionId;
      try {
        const remaining = await invoke("block_satisfies", { seconds: wanted, sites, mode });
        if (typeof remaining === "number" && remaining > 0) {
          await refreshStatus();
          // Only the session this check started on can be reported as reused.
          if (reuseStillApplies(observed, block.sessionId, block.active)) return true;
        }
      } catch (error) {
        /* fall through and request a fresh block */
      }
    }

    await invoke("apply_block", request);
    toast(origin === "schedule" ? "Scheduled block started." : `Blocked for ${formatMinutes(wanted / 60)}`);
    await refreshStatus();
    if (!block.active && block.state === "pending") {
      toast("The block was written but its watcher has not confirmed yet.", true);
    }
    return block.active;
  } catch (error) {
    block.lastError = typeof error === "string" ? error : "Could not start the block.";
    toast(block.lastError, true);
    return false;
  } finally {
    blockPending = false;
    setStartBusy(false);
  }
}

/* Build the exact payload sent to Tauri. Kept as a pure function so the unit
   tests can exercise the real request construction, including the one and only
   millisecond → Unix-second conversion. */
function buildBlockRequest(seconds, absoluteDeadlineMs, sites, mode) {
  const request = {
    seconds: Math.max(60, Math.round(seconds)),
    sites: sites.slice(),
    mode,
  };
  if (absoluteDeadlineMs !== null && absoluteDeadlineMs !== undefined) {
    // The scheduler works in milliseconds since the epoch; the Rust core and the
    // elevated helper take Unix seconds.
    request.deadlineUnixSeconds = Math.floor(absoluteDeadlineMs / 1000);
  }
  return request;
}

function setStartBusy(busy) {
  const button = $("startBtn");
  if (!button) return;
  button.disabled = busy;
  button.classList.toggle("is-busy", busy);
}

async function stopBlock() {
  if (!block.active && !block.stale) return;
  // A stop request must not race a block request that is still in flight: the
  // session it would name could be the one being replaced right now.
  if (blockPending) {
    toast("A block request is still running — wait for it to finish.");
    return;
  }
  // Re-read the privileged flag so a stale in-memory value can never bypass
  // the gate: the hosts-file state is the source of truth.
  let required = state.settings.requirePassphrase;
  try {
    required = (await invoke("passphrase_required")) === true;
    state.settings.requirePassphrase = required;
  } catch (error) {
    /* keep the cached value if the bridge hiccups */
  }
  // A block whose deadline already passed is not being cut short, so the
  // passphrase only guards a block that is still counting down.
  if (block.active && required) {
    openPassphrase();
    return;
  }
  await liftBlock(0);
}

/* ------------------------------------------------------- startup reconcile */

async function reconcileBlock() {
  try {
    // One startup recovery only: the backend answers "busy" while its own
    // launch recovery runs, and "done" once recovery has finished, so this call
    // never causes a second elevation prompt.
    const outcome = await invoke("reconcile_block");
    if (outcome === "resumed" || outcome === "recovered") {
      toast("Restored the running block's timer and focus page.");
    } else if (outcome === "cleaned") {
      toast("Cleaned up a block left over from before the restart.");
    }
  } catch (error) {
    toast(typeof error === "string" ? error : "Could not reconcile the previous block.", true);
  }
}

async function liftBlock(keystrokes) {
  if (blockPending) {
    toast("A block request is still running — wait for it to finish.", true);
    return;
  }
  try {
    // The session id confines a stale elevation request to the block the user
    // was actually looking at; a newer session can never be cleared by it.
    await invoke("clear_block", { keystrokes, sessionId: block.sessionId || null });
    const now = new Date();
    for (const schedule of state.schedules) {
      const window = activeWindow(schedule, now);
      // Stopping by hand during a scheduled window also dismisses it, so the
      // scheduler does not immediately start it again.
      if (window) dismissWindow(windowKey(schedule, window));
    }
    toast("Block stopped.");
    await refreshStatus();
  } catch (error) {
    toast(typeof error === "string" ? error : "Could not stop the block.", true);
  }
}

/* ------------------------------------------------------- passphrase dialog */

function openPassphrase() {
  passphrase.typed = 0;
  // Bind the count to the session it was opened for. The backend re-checks the
  // same id, so a block replaced while the dialog was open is never cleared by
  // keystrokes intended for the old one.
  passphrase.sessionId = block.sessionId;
  $("passInput").value = "";
  $("passTarget").textContent = PASSPHRASE_LEN.toLocaleString();
  $("passphraseDialog").hidden = false;
  paintPassphrase();
  $("passInput").focus();
}

function closePassphrase() {
  $("passphraseDialog").hidden = true;
}

function paintPassphrase() {
  const left = Math.max(0, PASSPHRASE_LEN - passphrase.typed);
  $("passCount").textContent = `${passphrase.typed.toLocaleString()} / ${PASSPHRASE_LEN.toLocaleString()} keystrokes`;
  $("passHint").textContent = left
    ? `${left.toLocaleString()} to go. The text is not saved or checked — only counted.`
    : "Passphrase complete. Press Stop block to lift it now.";
  $("passBar").style.width = `${Math.min(100, (passphrase.typed / PASSPHRASE_LEN) * 100)}%`;
  $("passConfirm").disabled = passphrase.typed < PASSPHRASE_LEN;
}

async function confirmPassphrase() {
  if (passphrase.typed < PASSPHRASE_LEN) return;
  const target = passphrase.sessionId;
  closePassphrase();
  if (!passphraseMatches(target, block.sessionId)) {
    toast("The block changed while the passphrase was open — nothing was stopped.", true);
    await refreshStatus();
    return;
  }
  await liftBlock(PASSPHRASE_LEN);
}

/* ------------------------------------------------------------ plain block */

function startManualBlock() {
  const raw = Number($("manualLength").value);
  const unit = $("manualUnit").value;
  if (!Number.isFinite(raw) || raw < 1) {
    toast("Pick a block length of at least 1.", true);
    return;
  }
  const seconds = Math.round(raw * (unit === "hours" ? 3600 : 60));
  if (seconds < 60) {
    toast("The shortest block is one minute.", true);
    return;
  }
  blockFor(seconds);
}

/* -------------------------------------------------------------- help bubbles */

function openHelp(title, body) {
  $("helpTitle").textContent = title;
  $("helpBody").textContent = body;
  $("helpDialog").hidden = false;
  $("helpClose").focus();
}

function closeHelp() {
  $("helpDialog").hidden = true;
}

function wireHelp() {
  document.querySelectorAll("[data-help]").forEach((button) => {
    if (button.dataset.helpWired) return;
    button.dataset.helpWired = "1";
    button.title = "What does this mean?";
    button.setAttribute("aria-label", `${button.dataset.helpTitle || "Explanation"} — what does this mean?`);
    button.addEventListener("click", (event) => {
      event.preventDefault();
      event.stopPropagation();
      openHelp(button.dataset.helpTitle || "What is this?", button.dataset.help || "");
    });
  });
}

/* --------------------------------------------------------------- schedules */

function minutesOf(value) {
  const [hours, minutes] = String(value || "0:0").split(":").map(Number);
  return (hours || 0) * 60 + (minutes || 0);
}

function activeWindow(schedule, now) {
  if (!schedule.enabled || !schedule.days.length) return null;
  const start = minutesOf(schedule.start);
  const end = minutesOf(schedule.end);
  if (start === end) return null;

  const day = (now.getDay() + 6) % 7; // Monday = 0
  const nowMinutes = now.getHours() * 60 + now.getMinutes();
  const overnight = end < start;

  // Calendar-aware boundaries. Adding a fixed number of milliseconds to local
  // midnight is wrong on DST transition days (the day is 23 or 25 hours long).
  // Building each boundary from local date fields lets Date apply the correct
  // offset for that date; a nonexistent local time (spring forward) is
  // normalised forward, and an ambiguous one (autumn) uses the earlier offset.
  const at = (offsetDays, minutes) => {
    const date = new Date(now.getFullYear(), now.getMonth(), now.getDate() + offsetDays);
    date.setMinutes(minutes);
    return date;
  };

  if (!overnight) {
    if (schedule.days.includes(day) && nowMinutes >= start && nowMinutes < end) {
      return { start: at(0, start), end: at(0, end) };
    }
    return null;
  }

  if (schedule.days.includes(day) && nowMinutes >= start) {
    return { start: at(0, start), end: at(1, end) };
  }
  const previous = (day + 6) % 7;
  if (schedule.days.includes(previous) && nowMinutes < end) {
    return { start: at(-1, start), end: at(0, end) };
  }
  return null;
}

function windowKey(schedule, window) {
  return `${schedule.id}:${window.end.getTime()}`;
}

function dismissWindow(key) {
  stoppedWindows.add(key);
  if (state.dismissed.includes(key)) return;
  state.dismissed.push(key);
  const cutoff = Date.now() - 24 * 3600 * 1000;
  state.dismissed = state.dismissed.filter((entry) => {
    const end = Number(String(entry).split(":")[1]);
    return Number.isFinite(end) && end >= cutoff;
  });
  save();
}

function scheduleBadge(schedule, window) {
  const badge = document.createElement("span");
  if (!schedule.enabled) {
    badge.className = "badge is-muted";
    badge.textContent = "Off";
    return badge;
  }
  if (!window) {
    badge.className = "badge is-muted";
    badge.textContent = "Scheduled";
    return badge;
  }
  const key = windowKey(schedule, window);
  if (state.dismissed.includes(key) || stoppedWindows.has(key)) {
    badge.className = "badge is-muted";
    badge.textContent = "Cancelled";
    return badge;
  }
  // "Blocking" comes from the backend deadline, never from the wall clock
  // merely falling inside the window: the elevation may still be pending or may
  // have been refused.
  const endsInMs = block.endsAt > 0 ? block.endsAt * 1000 : 0;
  const matchesThisWindow = block.active && Math.abs(endsInMs - window.end.getTime()) <= 120000;
  if (matchesThisWindow) {
    badge.className = "badge";
    badge.textContent = "Blocking";
  } else if (block.state === "pending" || blockPending) {
    badge.className = "badge is-muted";
    badge.textContent = "Awaiting authorisation";
  } else {
    badge.className = "badge is-muted";
    badge.textContent = "Scheduled";
  }
  return badge;
}

function scheduleDaysText(days) {
  const sorted = [...days].sort((a, b) => a - b);
  if (sorted.length === 7) return "Every day";
  if (sorted.join(",") === "0,1,2,3,4") return "Weekdays";
  if (sorted.join(",") === "5,6") return "Weekends";
  return sorted.map((day) => DAY_NAMES[day]).join(", ");
}

function renderSchedules() {
  const list = $("scheduleList");
  list.innerHTML = "";
  if (!state.schedules.length) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "No schedules yet — add a window like Mon–Fri 09:00–17:00.";
    list.appendChild(empty);
    return;
  }

  const now = new Date();
  for (const schedule of state.schedules) {
    const window = activeWindow(schedule, now);
    const row = document.createElement("div");
    row.className = "row-item";

    const main = document.createElement("div");
    main.className = "main";
    const title = document.createElement("strong");
    title.textContent = schedule.name || "Focus window";
    const detail = document.createElement("small");
    detail.textContent = `${scheduleDaysText(schedule.days)} · ${schedule.start} – ${schedule.end}`;
    main.append(title, detail);

    const remove = document.createElement("button");
    remove.className = "icon-btn";
    remove.title = "Delete schedule";
    remove.textContent = "✕";
    remove.addEventListener("click", () => deleteSchedule(schedule.id));

    row.append(main);
    row.appendChild(scheduleBadge(schedule, window));
    row.append(remove);
    row.addEventListener("click", (event) => {
      if (event.target.closest("button")) return;
      openScheduleDialog(schedule);
    });
    list.appendChild(row);
  }
}

async function scheduleTick() {
  // Never stack a second elevation on top of one that is still waiting.
  if (blockPending) return;
  const now = new Date();
  const pending = [];
  for (const schedule of state.schedules) {
    const window = activeWindow(schedule, now);
    if (!window) continue;
    const key = windowKey(schedule, window);
    if (appliedWindows.has(key) || stoppedWindows.has(key) || state.dismissed.includes(key)) continue;
    // A schedule only counts as applied once the block really took effect.
    if ((scheduleRetryAt.get(key) || 0) > Date.now()) continue;
    const seconds = Math.round((window.end.getTime() - now.getTime()) / 1000);
    if (seconds > 30) pending.push({ key, seconds, endsAt: window.end.getTime() });
  }
  renderSchedules();

  for (const { key, seconds, endsAt } of pending) {
    const blocked = await blockFor(seconds, endsAt, "schedule");
    if (blocked) {
      appliedWindows.add(key);
      scheduleRetryAt.delete(key);
      scheduleFailures.delete(key);
      continue;
    }
    if (isCancellation(block.lastError)) {
      // A refused password/UAC prompt is a decision, not a transient failure.
      // Retrying would re-prompt every minute for the rest of the window.
      dismissWindow(key);
      toast("Scheduled block cancelled — this window will not ask again.", true);
      continue;
    }
    // Bounded exponential backoff for genuinely transient failures.
    const failures = (scheduleFailures.get(key) || 0) + 1;
    scheduleFailures.set(key, failures);
    const backoff = Math.min(5 * 60 * 1000, 60 * 1000 * 2 ** (failures - 1));
    scheduleRetryAt.set(key, Date.now() + backoff);
  }
}

/* ------------------------------------------------------------ schedule UI */

function openScheduleDialog(schedule) {
  editingSchedule = schedule || null;
  $("dialogTitle").textContent = schedule ? "Edit schedule" : "New schedule";
  $("schedName").value = schedule ? schedule.name : "";
  $("schedStart").value = schedule ? schedule.start : "09:00";
  $("schedEnd").value = schedule ? schedule.end : "17:00";
  dialogDays = new Set(schedule ? schedule.days : [0, 1, 2, 3, 4]);
  $("schedDelete").hidden = !schedule;
  paintDays();
  $("scheduleDialog").hidden = false;
  $("schedName").focus();
}

function paintDays() {
  document.querySelectorAll(".day").forEach((button) => {
    button.classList.toggle("is-on", dialogDays.has(Number(button.dataset.day)));
  });
}

function closeScheduleDialog() {
  $("scheduleDialog").hidden = true;
  editingSchedule = null;
}

function saveSchedule() {
  if (!dialogDays.size) {
    toast("Pick at least one day.", true);
    return;
  }
  const start = $("schedStart").value || "09:00";
  const end = $("schedEnd").value || "17:00";
  if (start === end) {
    toast("Start and end can't match.", true);
    return;
  }

  const payload = {
    name: $("schedName").value.trim() || "Focus window",
    days: [...dialogDays].sort((a, b) => a - b),
    start,
    end,
    enabled: true,
  };

  if (editingSchedule) {
    Object.assign(editingSchedule, payload);
  } else {
    state.schedules.push({ id: crypto.randomUUID(), ...payload });
  }

  save();
  renderSchedules();
  closeScheduleDialog();
  toast("Schedule saved.");
}

function deleteSchedule(id) {
  const index = state.schedules.findIndex((schedule) => schedule.id === id);
  if (index === -1) return;
  state.schedules.splice(index, 1);
  save();
  renderSchedules();
  toast("Schedule removed.");
}

/* ------------------------------------------------------------------- sites */

function renderSites() {
  const filter = $("siteFilter").value.trim().toLowerCase();
  const list = $("siteList");
  list.innerHTML = "";

  const visible = state.sites.filter((site) => site.includes(filter));

  if (!state.sites.length) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "No sites yet. Add one above, or start with a pack.";
    list.appendChild(empty);
  } else if (!visible.length) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "No site matches that filter.";
    list.appendChild(empty);
  } else {
    for (const site of visible) {
      const row = document.createElement("div");
      row.className = "row-item";
      const main = document.createElement("div");
      main.className = "main";
      const title = document.createElement("strong");
      title.textContent = site;
      main.appendChild(title);

      const remove = document.createElement("button");
      remove.className = "icon-btn";
      remove.title = `Remove ${site}`;
      remove.textContent = "✕";
      remove.addEventListener("click", () => {
        state.sites = state.sites.filter((value) => value !== site);
        save();
        renderSites();
        renderStatus();
      });

      row.append(main, remove);
      list.appendChild(row);
    }
  }

  const count = state.sites.length;
  $("siteCount").textContent = state.mode === "whitelist"
    ? `${count} allowed`
    : `${count} site${count === 1 ? "" : "s"}`;
}

function addSite(raw) {
  const domain = normalizeDomain(raw);
  if (!domain) {
    toast("That doesn't look like a domain.", true);
    return false;
  }
  if (state.sites.includes(domain)) {
    toast(`${domain} is already listed.`);
    return false;
  }
  state.sites.push(domain);
  state.sites.sort();
  save();
  renderSites();
  renderStatus();
  return true;
}

function addPack(name) {
  const pack = PACKS[name] || [];
  let added = 0;
  for (const domain of pack) {
    if (!state.sites.includes(domain)) {
      state.sites.push(domain);
      added += 1;
    }
  }
  state.sites.sort();
  save();
  renderSites();
  renderStatus();
  toast(added ? `Added ${added} site${added === 1 ? "" : "s"}.` : "Those sites are already listed.");
}

/* --------------------------------------------------------------- progress */

function renderStats() {
  const today = startOfToday();
  const weekAgo = today - 6 * 86400000;
  let todayMinutes = 0;
  let weekMinutes = 0;

  for (const entry of state.history) {
    if (entry.ts >= today) todayMinutes += entry.minutes;
    if (entry.ts >= weekAgo) weekMinutes += entry.minutes;
  }

  $("todayTotal").textContent = formatMinutes(todayMinutes);
  $("weekTotal").textContent = formatMinutes(weekMinutes);
  $("sessionCount").textContent = String(state.history.length);
  $("streakValue").textContent = String(streak());

  const chart = $("chart");
  chart.innerHTML = "";
  const days = [];
  for (let offset = 6; offset >= 0; offset -= 1) {
    const date = new Date(today - offset * 86400000);
    const minutes = state.history
      .filter((entry) => new Date(entry.ts).toDateString() === date.toDateString())
      .reduce((sum, entry) => sum + entry.minutes, 0);
    days.push({ date, minutes });
  }
  const peak = Math.max(60, ...days.map((day) => day.minutes));

  for (const day of days) {
    const column = document.createElement("div");
    column.className = "chart-col";
    const value = document.createElement("span");
    value.className = "chart-value";
    value.textContent = day.minutes ? formatMinutes(day.minutes) : "";
    const bar = document.createElement("div");
    bar.className = "chart-bar" + (day.minutes ? "" : " is-empty");
    bar.style.height = `${Math.max(4, (day.minutes / peak) * 128)}px`;
    const label = document.createElement("span");
    label.className = "chart-day";
    label.textContent = DAY_NAMES[(day.date.getDay() + 6) % 7];
    column.append(value, bar, label);
    chart.appendChild(column);
  }

  const recent = $("recentList");
  recent.innerHTML = "";
  const entries = [...state.history].sort((a, b) => b.ts - a.ts).slice(0, 8);
  if (!entries.length) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "No sessions yet — start a focus timer.";
    recent.appendChild(empty);
  } else {
    for (const entry of entries) {
      const row = document.createElement("div");
      row.className = "row-item";
      const main = document.createElement("div");
      main.className = "main";
      const title = document.createElement("strong");
      title.textContent = formatMinutes(entry.minutes) + " focus";
      const detail = document.createElement("small");
      const date = new Date(entry.ts);
      detail.textContent = `${date.toLocaleDateString()} · ${date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}`;
      main.append(title, detail);
      row.append(main);
      recent.appendChild(row);
    }
  }

  $("dataSummary").textContent = state.history.length
    ? `${state.history.length} sessions · ${formatMinutes(state.history.reduce((sum, entry) => sum + entry.minutes, 0))} focused`
    : "No sessions recorded yet.";
}

function streak() {
  if (!state.history.length) return 0;
  const daysWithSessions = new Set(state.history.map((entry) => new Date(entry.ts).toDateString()));
  let count = 0;
  const cursor = new Date();
  if (!daysWithSessions.has(cursor.toDateString())) {
    cursor.setDate(cursor.getDate() - 1);
  }
  while (daysWithSessions.has(cursor.toDateString())) {
    count += 1;
    cursor.setDate(cursor.getDate() - 1);
  }
  return count;
}

/* --------------------------------------------------------------- settings */

function loadSettingsIntoForm() {
  const s = state.settings;
  $("cfgFocus").value = s.focus;
  $("cfgBreak").value = s.shortBreak;
  $("cfgLong").value = s.longBreak;
  $("cfgSessions").value = s.sessionsUntilLong;
  $("autoBlock").checked = s.autoBlock;
  $("autoStart").checked = s.autoStart;
  $("notifications").checked = s.notifications;
  $("cfgAutostart").checked = s.autostart;
  paintPassphraseSetting();
  $("helperText").textContent = block.ready
    ? "Blocker asks for administrator approval once per block, then edits the hosts file for you."
    : "No elevation tool found (pkexec or sudo). Install polkit to allow blocking.";
}

function paintPassphraseSetting() {
  const required = !!state.settings.requirePassphrase;
  const words = PASSPHRASE_LEN.toLocaleString();
  $("requirePassphrase").checked = required;
  $("passphraseNote").textContent = required
    ? `On — Stop asks for ${words} keystrokes. Every block still ends on its own when its countdown runs out.`
    : "Off — the Stop button only needs your administrator password. Changing this asks for it once.";
  const input = $("passLength");
  if (document.activeElement !== input) input.value = String(PASSPHRASE_LEN);
  $("passLenNote").textContent = `Currently ${words} keystrokes. Anything from 1 to 50,000 works — 100 is a short nudge, 10,000 is a real obstacle.`;
  $("stopBlockBtn").title = required ? "Stopping early needs the passphrase" : "Lift the block";
}

async function savePassLength(useDefault) {
  const raw = useDefault ? PASSPHRASE_FALLBACK : Number($("passLength").value);
  if (!Number.isFinite(raw) || raw < 1) {
    toast("Use at least 1 keystroke.", true);
    return;
  }
  const len = Math.min(50000, Math.round(raw));
  try {
    await invoke("set_passphrase_len", { len });
    PASSPHRASE_LEN = len;
    paintPassphraseSetting();
    toast(`Passphrase is now ${len.toLocaleString()} keystrokes.`);
  } catch (error) {
    paintPassphraseSetting();
    toast(typeof error === "string" ? error : "Could not save the passphrase length.", true);
  }
}

function applyDurationInput(id, key) {
  const raw = Number($(id).value);
  if (!Number.isFinite(raw) || raw < 1) return;
  state.settings[key] = Math.round(raw);
  if (!timer.running && timer.phase === "focus" && key === "focus") {
    timer.total = phaseDuration("focus");
    timer.remaining = timer.total;
  }
  if (!timer.running && timer.phase !== "focus") {
    timer.total = phaseDuration(timer.phase);
    timer.remaining = timer.total;
  }
  save();
  renderTimer();
  renderSettingsExtras();
}

function renderSettingsExtras() {
  const preset = document.querySelector(".preset.is-active");
  document.querySelectorAll(".preset").forEach((button) => {
    const matches =
      Number(button.dataset.focus) === state.settings.focus &&
      Number(button.dataset.break) === state.settings.shortBreak;
    button.classList.toggle("is-active", matches);
  });
  void preset;
}

/* ------------------------------------------------------------------- boot */

function wire() {
  document.querySelectorAll(".nav-item").forEach((item) => {
    item.addEventListener("click", () => setView(item.dataset.view));
  });

  $("startBtn").addEventListener("click", startTimer);
  $("resetBtn").addEventListener("click", resetTimer);
  $("skipBtn").addEventListener("click", skipPhase);

  document.querySelectorAll(".preset").forEach((button) => {
    button.addEventListener("click", () => {
      state.settings.focus = Number(button.dataset.focus);
      state.settings.shortBreak = Number(button.dataset.break);
      if (!timer.running) resetTimer();
      loadSettingsIntoForm();
      renderSettingsExtras();
      save();
    });
  });

  document.querySelectorAll("#chips .chip").forEach((chip) => {
    chip.addEventListener("click", () => blockFor(Number(chip.dataset.min) * 60));
  });
  $("stopBlockBtn").addEventListener("click", stopBlock);
  $("manualStart").addEventListener("click", startManualBlock);
  $("manualLength").addEventListener("keydown", (event) => {
    if (event.key === "Enter") startManualBlock();
  });

  $("requirePassphrase").addEventListener("change", async (event) => {
    const enabled = event.target.checked;
    event.target.disabled = true;
    try {
      await invoke("set_require_passphrase", { required: enabled });
      state.settings.requirePassphrase = enabled;
      save();
      paintPassphraseSetting();
      toast(enabled
        ? "Stopping a block early now needs the passphrase."
        : "Stopping a block early no longer needs the passphrase.");
    } catch (error) {
      event.target.checked = !enabled;
      toast(typeof error === "string" ? error : "Could not change the passphrase setting.", true);
    } finally {
      event.target.disabled = false;
    }
  });

  $("passLengthSave").addEventListener("click", () => savePassLength(false));
  $("passLengthDefault").addEventListener("click", () => savePassLength(true));
  $("passLength").addEventListener("keydown", (event) => {
    if (event.key === "Enter") savePassLength(false);
  });

  $("passCancel").addEventListener("click", closePassphrase);
  $("passConfirm").addEventListener("click", confirmPassphrase);
  $("passphraseDialog").addEventListener("click", (event) => {
    if (event.target.id === "passphraseDialog") closePassphrase();
  });
  $("passInput").addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      event.preventDefault();
      closePassphrase();
      return;
    }
    // Only count a genuine, individual key press — never a key held down,
    // which the browser reports as repeated keydown events.
    if (event.key.length === 1 && !event.ctrlKey && !event.metaKey && !event.altKey && !event.repeat) {
      passphrase.typed += 1;
      paintPassphrase();
      // Keep the field empty so it can't accumulate a huge string or be
      // submitted; the count is what matters, not the text.
      $("passInput").value = "";
    }
  });
  $("passInput").addEventListener("paste", (event) => {
    event.preventDefault();
    toast("Typing only — paste is disabled for the passphrase.", true);
  });
  $("passInput").addEventListener("drop", (event) => event.preventDefault());

  wireHelp();
  $("helpClose").addEventListener("click", closeHelp);
  $("helpDialog").addEventListener("click", (event) => {
    if (event.target.id === "helpDialog") closeHelp();
  });

  $("autoBlock").addEventListener("change", (event) => {
    state.settings.autoBlock = event.target.checked;
    save();
  });
  $("autoStart").addEventListener("change", (event) => {
    state.settings.autoStart = event.target.checked;
    save();
  });
  $("notifications").addEventListener("change", (event) => {
    state.settings.notifications = event.target.checked;
    save();
  });

  $("addSiteForm").addEventListener("submit", (event) => {
    event.preventDefault();
    if (addSite($("siteInput").value)) $("siteInput").value = "";
  });

  document.querySelectorAll(".mode-btn").forEach((button) => {
    button.addEventListener("click", () => {
      if (state.mode === button.dataset.mode) return;
      state.mode = button.dataset.mode;
      save();
      paintMode();
      toast(state.mode === "whitelist"
        ? "Allow-only mode: only your list stays reachable."
        : "Block mode: your list is blocked.");
    });
  });
  document.querySelectorAll("[data-pack]").forEach((button) => {
    button.addEventListener("click", () => addPack(button.dataset.pack));
  });
  $("siteFilter").addEventListener("input", renderSites);

  $("addScheduleBtn").addEventListener("click", () => openScheduleDialog(null));
  $("schedCancel").addEventListener("click", closeScheduleDialog);
  $("schedSave").addEventListener("click", saveSchedule);
  $("schedDelete").addEventListener("click", () => {
    if (editingSchedule) deleteSchedule(editingSchedule.id);
    closeScheduleDialog();
  });
  document.querySelectorAll(".day").forEach((button) => {
    button.addEventListener("click", () => {
      const day = Number(button.dataset.day);
      if (dialogDays.has(day)) dialogDays.delete(day);
      else dialogDays.add(day);
      paintDays();
    });
  });
  $("scheduleDialog").addEventListener("click", (event) => {
    if (event.target.id === "scheduleDialog") closeScheduleDialog();
  });

  $("cfgFocus").addEventListener("change", () => applyDurationInput("cfgFocus", "focus"));
  $("cfgBreak").addEventListener("change", () => applyDurationInput("cfgBreak", "shortBreak"));
  $("cfgLong").addEventListener("change", () => applyDurationInput("cfgLong", "longBreak"));
  $("cfgSessions").addEventListener("change", () => {
    const value = Number($("cfgSessions").value);
    if (value >= 2) {
      state.settings.sessionsUntilLong = Math.round(value);
      save();
      renderTimer();
    }
  });

  $("cfgAutostart").addEventListener("change", async (event) => {
    const enabled = event.target.checked;
    try {
      await invoke("set_autostart", { enabled });
      state.settings.autostart = enabled;
      save();
      toast(enabled ? "Blocker will start with your session." : "Autostart disabled.");
    } catch (error) {
      event.target.checked = !enabled;
      toast("Could not change the autostart setting.", true);
    }
  });

  $("testElevation").addEventListener("click", async () => {
    try {
      // Probes access only: never starts, replaces or shortens a block.
      await invoke("test_elevation");
      toast("Permissions look good.");
      await refreshStatus();
    } catch (error) {
      toast(typeof error === "string" ? error : "Permission test failed.", true);
    }
  });

  $("clearHistory").addEventListener("click", () => {
    state.history = [];
    state.cycle = 0;
    save();
    renderStats();
    renderTimer();
    toast("History cleared.");
  });

  $("openDataFolder").addEventListener("click", async () => {
    try {
      await invoke("open_data_folder");
    } catch (error) {
      toast(typeof error === "string" ? error : "Could not open the data folder.", true);
    }
  });

  $("setupDismiss").addEventListener("click", () => {
    state.elevationNoticeDismissed = true;
    $("setupBanner").hidden = true;
    save();
  });

  document.addEventListener("keydown", (event) => {
    const tag = document.activeElement ? document.activeElement.tagName : "";
    if (tag === "INPUT" || tag === "TEXTAREA") return;
    if (event.code === "Space") {
      event.preventDefault();
      startTimer();
    }
    if (event.key === "Escape") {
      closeScheduleDialog();
      closeHelp();
    }
    const views = ["focus", "schedules", "sites", "progress", "settings"];
    if (event.key >= "1" && event.key <= "5") setView(views[Number(event.key) - 1]);
  });
}

// Names the binary that is running: version and commit, then the build time on
// its own line so the narrow sidebar never breaks the date in half.
function buildLineText(info) {
  if (!info || !info.version) return "Version unavailable";
  const head = `v${info.version} · ${info.commit || "unknown"}`;
  if (!info.builtAt) return head;
  const built = new Date(Number(info.builtAt) * 1000);
  const when = built.toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
  return `${head}\nbuilt ${when}`;
}

async function showBuildLine() {
  const line = document.getElementById("buildLine");
  try {
    const info = await invoke("build_info");
    if (!line) return;
    line.textContent = buildLineText(info);
    if (info && info.builtAt) {
      line.title = `Blocker v${info.version} · ${info.commit} · built ${new Date(Number(info.builtAt) * 1000).toLocaleString()}`;
    }
  } catch (error) {
    /* older core without build_info */
  }
}

async function boot() {
  try {
    const loaded = await invoke("load_state");
    if (loaded) {
      state.sites = Array.isArray(loaded.sites) ? loaded.sites.filter(Boolean) : [];
      state.mode = loaded.mode === "whitelist" ? "whitelist" : "blacklist";
      state.settings = { ...DEFAULT_SETTINGS, ...(loaded.settings || {}) };
      state.schedules = Array.isArray(loaded.schedules) ? loaded.schedules : [];
      state.history = Array.isArray(loaded.history) ? loaded.history : [];
      state.cycle = Number(loaded.cycle) || 0;
      state.dismissed = Array.isArray(loaded.dismissed) ? loaded.dismissed.filter((value) => typeof value === "string") : [];
      state.elevationNoticeDismissed = loaded.elevationNoticeDismissed === true;
    }
  } catch (error) {
    toast("Could not read saved settings.", true);
  }

  try {
    const length = Number(await invoke("passphrase_len"));
    if (length >= 1) PASSPHRASE_LEN = length;
    // The lock lives in the privileged state dir, so trust it over state.json.
    const required = await invoke("passphrase_required");
    state.settings.requirePassphrase = required === true;
  } catch (error) {
    /* older core without the passphrase setting */
  }

  await showBuildLine();
  wire();
  await reconcileBlock();
  timer.total = phaseDuration("focus");
  timer.remaining = timer.total;

  loadSettingsIntoForm();
  renderTimer();
  paintMode();
  renderSchedules();
  renderStats();
  renderSettingsExtras();
  await refreshStatus();

  setInterval(tick, 250);
  setInterval(refreshStatus, 5000);
  setInterval(scheduleTick, 15000);
  scheduleTick();
}

document.addEventListener("DOMContentLoaded", boot);
