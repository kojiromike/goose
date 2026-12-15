/**
 * What a session in the sidebar is doing, from the user's point of view:
 *
 * - `working`: the agent is making progress and needs nothing from the user —
 *   answering a prompt, or running background work that will bring it back.
 * - `waiting`: the agent needs the user — it raised its hand to ask the user to
 *   look at this session in particular, a permission request is open, its
 *   turn ended and it is the user's move, or all it has running is a wait on
 *   something outside it (CI, a review, a timer), which the user may want to
 *   look in on.
 * - `stuck`: the session claims to be running but is not making progress, its
 *   agent process is gone, or its turns are failing.
 * - `idle`: nothing to report (a session with no agent loaded and nothing new).
 */
export type SessionActivityState = 'working' | 'waiting' | 'stuck' | 'idle';

export type SessionActivityReason =
  | 'handRaised'
  | 'turn'
  | 'background'
  | 'watching'
  | 'approval'
  | 'turnEnded'
  | 'stalled'
  | 'exited'
  | 'failed'
  | 'failing'
  | 'none';

export interface SessionActivity {
  state: SessionActivityState;
  reason: SessionActivityReason;
  /** When the condition began, in Unix ms, where that is known. */
  since?: number;
  /** The latest turn's error, for `failed` and `failing`. */
  error?: string;
  /** Turns failed in a row, for `failing`. */
  failedTurns?: number;
  /**
   * Background commands believed to be running: those doing work, for
   * `background`, and the waits, for `watching`.
   */
  backgroundTasks?: number;
  /** What the newest wait waits on, in the agent's words, for `watching`. */
  waitLabel?: string;
  /** Why the agent raised its hand, in its words, for `handRaised`. */
  handReason?: string;
  /** New activity the user has not looked at yet. */
  unread: boolean;
}

/**
 * The server's report for a session it is holding open. Every field past
 * `runningTurn` is optional so an older server still yields a sensible state.
 */
export interface LiveSessionSignals {
  runningTurn: boolean;
  awaitingInput?: boolean;
  lastActivityAt?: number | null;
  lastUnpromptedActivityAt?: number | null;
  agentExited?: boolean;
  backgroundTasksStartedAt?: number[];
  /** The background tasks above that only wait, with what they wait on. */
  backgroundWaits?: { startedAt: number; label?: string | null }[];
  lastTurnError?: string | null;
  consecutiveFailedTurns?: number;
}

/** An agent's request that the user look at this session. */
export interface RaisedHandSignal {
  /** Unix milliseconds. */
  raisedAt: number;
  reason?: string | null;
}

/**
 * A raised hand stays up until the user opens the session after it went up.
 * The server never hears that the user looked, so this is decided here, from
 * when the user last viewed the session; the open session counts as viewed.
 */
export function unseenRaisedHand(
  hand: RaisedHandSignal | undefined,
  lastViewedAt: number | undefined,
  isOpen: boolean
): RaisedHandSignal | undefined {
  if (!hand || isOpen) return undefined;
  return lastViewedAt !== undefined && lastViewedAt >= hand.raisedAt ? undefined : hand;
}

/** What the window showing the chat, if any, last reported for it. */
export type LocalStreamState = 'idle' | 'loading' | 'streaming' | 'waiting' | 'error';

export interface SessionActivityInput {
  live: LiveSessionSignals | undefined;
  localStreamState: LocalStreamState | undefined;
  hasUnread: boolean;
  now: number;
  /** A raised hand the user has not answered by opening the session. */
  raisedHand?: RaisedHandSignal;
  /** The `STATUS:` line the agent closed its newest message with, if any. */
  statusLine?: string;
}

// The closing STATUS line states that name the user's move: `needs-<person>`
// (an ask the user can act on now) and `blocked` (only the user can unstick it).
const STATUS_AWAITS_USER = /^STATUS:\s*(?:needs-[\w-]+|blocked)\s*:/i;

/** Whether an agent's closing `STATUS:` line says the next move is the user's. */
export function statusAwaitsUser(statusLine: string | undefined): boolean {
  return statusLine !== undefined && STATUS_AWAITS_USER.test(statusLine.trim());
}

/**
 * A running turn with no update from its agent for this long is treated as
 * stuck. claude-agent-acp reports streaming text and thinking, every tool call
 * a subagent makes, and periodic progress beats for running tools, so a
 * healthy turn is rarely silent for more than a minute or two; ten minutes
 * leaves room for a long silent think or API retry backoff.
 */
export const STALL_AFTER_MS = 10 * 60_000;

/**
 * How long background work is assumed to still be running. Nothing tells goose
 * when a Monitor ends except the agent resuming to report on it, so this bounds
 * a missed report instead of spinning forever.
 */
export const BACKGROUND_TASK_MAX_AGE_MS = 30 * 60_000;

/** An unprompted run with an update this recent is taken to be still going. */
export const UNPROMPTED_WORK_WINDOW_MS = 60_000;

export function deriveSessionActivity({
  live,
  localStreamState,
  hasUnread,
  now,
  raisedHand,
  statusLine,
}: SessionActivityInput): SessionActivity {
  const unread = hasUnread;

  // The agent asked the user to look at this session in particular, which outranks
  // whatever else the session is doing.
  if (raisedHand) {
    return {
      state: 'waiting',
      reason: 'handRaised',
      since: raisedHand.raisedAt,
      unread,
      ...(raisedHand.reason ? { handReason: raisedHand.reason } : {}),
    };
  }

  if (live?.awaitingInput || localStreamState === 'waiting') {
    return { state: 'waiting', reason: 'approval', unread };
  }

  if (live?.agentExited) {
    return {
      state: 'stuck',
      reason: 'exited',
      unread,
      ...(live.lastActivityAt ? { since: live.lastActivityAt } : {}),
    };
  }

  // The server knows whether a turn is running in a session it holds. What
  // this window last saw is only a stand-in until the server reports: nothing
  // clears it for a chat the window is not showing, so trusting it turned
  // sessions that had finished into "running, and silent for 10 minutes".
  const running = live ? live.runningTurn : localStreamState === 'streaming';
  if (running) {
    const lastActivityAt = live?.lastActivityAt;
    if (lastActivityAt && now - lastActivityAt >= STALL_AFTER_MS) {
      return { state: 'stuck', reason: 'stalled', since: lastActivityAt, unread };
    }
    return { state: 'working', reason: 'turn', unread };
  }

  const failedTurns = live?.consecutiveFailedTurns ?? 0;
  if (failedTurns > 0 || localStreamState === 'error') {
    const error = live?.lastTurnError ?? undefined;
    return {
      state: 'stuck',
      reason: failedTurns > 1 ? 'failing' : 'failed',
      unread,
      ...(error ? { error } : {}),
      ...(failedTurns > 1 ? { failedTurns } : {}),
    };
  }

  const isFresh = (startedAt: number) => now - startedAt < BACKGROUND_TASK_MAX_AGE_MS;
  const waits = (live?.backgroundWaits ?? []).filter((wait) => isFresh(wait.startedAt));
  // Every wait is also a background task; match them by start time so that
  // only the tasks doing work count as work.
  const workStarts = (live?.backgroundTasksStartedAt ?? []).filter(isFresh);
  for (const wait of waits) {
    const index = workStarts.indexOf(wait.startedAt);
    if (index !== -1) workStarts.splice(index, 1);
  }
  const unpromptedAt = live?.lastUnpromptedActivityAt;
  const workingUnprompted = !!unpromptedAt && now - unpromptedAt < UNPROMPTED_WORK_WINDOW_MS;
  // An agent that closed its turn by handing the user a move outranks the
  // background work and waits it left running: a spinner or hourglass there
  // reads as "busy, look later" and hides the ask. Work the agent is reporting
  // on right now still shows, since its newest words may replace the line.
  if (!workingUnprompted && statusAwaitsUser(statusLine)) {
    return { state: 'waiting', reason: 'turnEnded', unread };
  }
  if (workStarts.length > 0 || workingUnprompted) {
    return {
      state: 'working',
      reason: 'background',
      unread,
      ...(workStarts.length > 0
        ? { backgroundTasks: workStarts.length, since: Math.min(...workStarts) }
        : {}),
    };
  }

  if (waits.length > 0) {
    const newest = waits.reduce((a, b) => (b.startedAt >= a.startedAt ? b : a));
    return {
      state: 'waiting',
      reason: 'watching',
      unread,
      backgroundTasks: waits.length,
      since: Math.min(...waits.map((wait) => wait.startedAt)),
      ...(newest.label ? { waitLabel: newest.label } : {}),
    };
  }

  if (live || unread) {
    return { state: 'waiting', reason: 'turnEnded', unread };
  }

  return { state: 'idle', reason: 'none', unread };
}

const MAX_LOGGED_SIGNALS_LENGTH = 4000;

const loggedStuckReasons = new Map<string, SessionActivityReason>();

/**
 * Record in the app log each time a session becomes stuck, with the signals
 * that decided it, and when it recovers. A stuck marker says only that
 * something is wrong; its tooltip is gone once the pointer moves, and the
 * server reports a session's signals only to the connection holding it, so
 * without this a false alarm leaves nothing to examine afterwards.
 */
export function logStuckTransition(
  sessionId: string,
  activity: SessionActivity,
  signals: Record<string, unknown>
): void {
  const previous = loggedStuckReasons.get(sessionId);
  if (activity.state !== 'stuck') {
    if (previous === undefined) return;
    loggedStuckReasons.delete(sessionId);
    window.electron.logInfo(
      `Session ${sessionId} is no longer stuck (was ${previous}): now ${activity.state}/${activity.reason}`
    );
    return;
  }
  if (previous === activity.reason) return;
  loggedStuckReasons.set(sessionId, activity.reason);
  // The main process drops messages over 10 KB, and a turn error can be long.
  const detail = JSON.stringify(signals).slice(0, MAX_LOGGED_SIGNALS_LENGTH);
  window.electron.logInfo(`Session ${sessionId} is stuck (${activity.reason}): ${detail}`);
}
