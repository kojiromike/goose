import type { SessionListItem } from '../acp/sessions';

/**
 * Listed chats this window's server does not hold but another goose instance
 * does, by its agent lock or (for an instance without agent locks) a running turn.
 */
export function sessionsHeldElsewhere(
  sessions: readonly SessionListItem[],
  live: ReadonlyMap<string, unknown>
): string[] {
  return sessions
    .filter(
      (session) =>
        !live.has(session.id) && (session.agentElsewhere !== undefined || session.activeRun)
    )
    .map((session) => session.id);
}

interface LiveTurnSignals {
  runningTurn: boolean;
  lastActivityAt?: number | null;
}

/**
 * Sessions whose closing reply may have changed since the last live-session
 * poll: a turn that was running and is not now, or output with no turn
 * running, such as the reply an agent writes when a background task it
 * started finishes after its turn ended. The list's copy of each, such as its
 * closing `STATUS:` line, predates that reply. A window refreshes the whole
 * list when a turn it streams ends, but it streams only the chats it has
 * opened, and unprompted output ends no turn, so this catches the rest.
 */
export function sessionsWithNewReply(
  previous: ReadonlyMap<string, LiveTurnSignals>,
  current: ReadonlyMap<string, LiveTurnSignals>
): string[] {
  return [...previous]
    .filter(([id, before]) => {
      const now = current.get(id);
      if (before.runningTurn) return !now?.runningTurn;
      if (!now || now.runningTurn) return false;
      return (now.lastActivityAt ?? 0) > (before.lastActivityAt ?? 0);
    })
    .map(([id]) => id);
}

/** Swap in fresh copies of the given sessions, leaving the rest and the order alone. */
export function replaceSessions(
  sessions: readonly SessionListItem[],
  fresh: readonly SessionListItem[]
): SessionListItem[] {
  const byId = new Map(fresh.map((session) => [session.id, session]));
  return sessions.map((session) => byId.get(session.id) ?? session);
}
