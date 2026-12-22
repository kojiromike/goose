import type { SessionListItem } from '../acp/sessions';
import { compareNewestCreatedFirst } from './projectSessions';

export interface TrialGroup {
  name: string;
  sessions: SessionListItem[];
}

/** Split the user's own chats from the sessions that belong to a trial. */
export function partitionTrialSessions(sessions: readonly SessionListItem[]): {
  ownSessions: SessionListItem[];
  trialSessions: SessionListItem[];
} {
  const ownSessions: SessionListItem[] = [];
  const trialSessions: SessionListItem[] = [];
  for (const session of sessions) {
    (session.trial ? trialSessions : ownSessions).push(session);
  }
  return { ownSessions, trialSessions };
}

/**
 * One group per trial, newest trial first (by its newest session), each listing
 * its sessions newest created first, like the rest of the sidebar.
 */
export function groupSessionsByTrial(sessions: readonly SessionListItem[]): TrialGroup[] {
  const groups = new Map<string, SessionListItem[]>();
  for (const session of sessions) {
    if (!session.trial) continue;
    const existing = groups.get(session.trial);
    if (existing) {
      existing.push(session);
    } else {
      groups.set(session.trial, [session]);
    }
  }
  return Array.from(groups.entries())
    .map(([name, trialSessions]) => ({
      name,
      sessions: [...trialSessions].sort(compareNewestCreatedFirst),
    }))
    .sort(
      (a, b) =>
        compareNewestCreatedFirst(a.sessions[0], b.sessions[0]) || a.name.localeCompare(b.name)
    );
}

const TRIALS_EXPANDED_KEY = 'sidebar_trials_expanded';

/** The Trials heading starts collapsed and remembers when the user opens it. */
export function loadTrialsExpanded(): boolean {
  try {
    return window.localStorage.getItem(TRIALS_EXPANDED_KEY) === 'true';
  } catch {
    return false;
  }
}

export function saveTrialsExpanded(expanded: boolean): void {
  try {
    window.localStorage.setItem(TRIALS_EXPANDED_KEY, String(expanded));
  } catch {
    // A private or full storage only loses the remembered state.
  }
}
