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

/**
 * Sessions whose turn was running at the last live-session poll and is not
 * now. The list's copy of each, such as its closing `STATUS:` line, predates
 * the reply that ended the turn. A window refreshes the whole list when a turn
 * it streams ends, but it streams only the chats it has opened, so this
 * catches the rest.
 */
export function sessionsWhoseTurnEnded(
  previous: ReadonlyMap<string, { runningTurn: boolean }>,
  current: ReadonlyMap<string, { runningTurn: boolean }>
): string[] {
  return [...previous]
    .filter(([id, live]) => live.runningTurn && !current.get(id)?.runningTurn)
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
