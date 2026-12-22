import type { SessionListItem } from '../acp/sessions';
import type { SessionActivity } from './sessionActivity';
import type { SessionSnooze } from './sessionSnooze';

export interface SwitcherEntry {
  session: SessionListItem;
  activity: SessionActivity;
  /** Present while the user's snooze holds: no new activity, not yet due. */
  snooze?: SessionSnooze;
}

const WORKING_TIER = 4;
const WATCHING_TIER = 5;
const SNOOZED_TIER = 6;
const ELSEWHERE_TIER = 7;
// Trial sessions rank below everything else, keeping their own order among
// themselves, so the switcher's first row lands on one only when nothing of the
// user's own work is left.
const TRIAL_TIER_OFFSET = ELSEWHERE_TIER + 1;

/**
 * How urgently a session wants the user, lowest first: one whose agent raised
 * its hand asked the user to look at that session in particular, and an
 * earlier snooze does not answer that; an open permission request blocks the
 * agent outright, a stuck session needs a decision, an
 * unread one has news, and an idle one is waiting on the user's next prompt.
 * A session that is still working needs nothing yet, however much unread
 * output it has. One whose only activity is a background wait needs nothing
 * until the wait ends and the agent speaks again, so it ranks after the
 * working ones. One the user snoozed is waiting on something else. One whose
 * agent runs in another goose instance cannot be opened here at all.
 */
function attentionTier(entry: SwitcherEntry): number {
  const tier = ownAttentionTier(entry);
  return entry.session.trial ? TRIAL_TIER_OFFSET + tier : tier;
}

function ownAttentionTier({ session, activity, snooze }: SwitcherEntry): number {
  if (session.agentElsewhere) return ELSEWHERE_TIER;
  if (activity.reason === 'handRaised') return 0;
  if (activity.reason === 'approval') return 0;
  if (snooze) return SNOOZED_TIER;
  if (activity.state === 'stuck') return 1;
  if (activity.state === 'working') return WORKING_TIER;
  if (activity.reason === 'watching') return WATCHING_TIER;
  if (activity.unread) return 2;
  return 3;
}

function activityAt(session: SessionListItem): number {
  const parsed = Date.parse(session.lastMessageAt ?? session.updatedAt);
  return Number.isNaN(parsed) ? 0 : parsed;
}

/**
 * Order sessions for the switcher so that its first row is the best place to
 * go next: the session that most needs the user. Working sessions come after
 * every session that needs the user, the ones the user was in most recently
 * first, then sessions waiting on a background task, then snoozed sessions,
 * then sessions live in another goose instance. Sessions that belong to a trial
 * come after all of those, ranked the same way among themselves. `recentlyOpened`
 * lists session ids most recent first.
 */
export function rankSwitcherEntries(
  entries: readonly SwitcherEntry[],
  activeSessionId: string | undefined,
  recentlyOpened: readonly string[]
): SwitcherEntry[] {
  const openedRank = new Map(recentlyOpened.map((id, index) => [id, index]));
  return entries
    .filter((entry) => entry.session.id !== activeSessionId)
    .map((entry) => ({ entry, tier: attentionTier(entry) }))
    .sort((a, b) => {
      if (a.tier !== b.tier) return a.tier - b.tier;
      if (a.tier === WORKING_TIER || a.tier === TRIAL_TIER_OFFSET + WORKING_TIER) {
        const aOpened = openedRank.get(a.entry.session.id) ?? Infinity;
        const bOpened = openedRank.get(b.entry.session.id) ?? Infinity;
        if (aOpened !== bOpened) return aOpened - bOpened;
      }
      return activityAt(b.entry.session) - activityAt(a.entry.session);
    })
    .map(({ entry }) => entry);
}

/** Keep entries whose name or directory contains every word of the query. */
export function filterSwitcherEntries(
  entries: readonly SwitcherEntry[],
  query: string
): SwitcherEntry[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return [...entries];
  return entries.filter(({ session }) => {
    const haystack = `${session.name} ${session.workingDir ?? ''}`.toLowerCase();
    return words.every((word) => haystack.includes(word));
  });
}

/**
 * The session `step` places away from the active one in sidebar order,
 * wrapping at either end. With no active session in the list, stepping forward
 * starts at the top and stepping back starts at the bottom.
 */
export function adjacentSessionId(
  orderedIds: readonly string[],
  activeSessionId: string | undefined,
  step: 1 | -1
): string | undefined {
  if (orderedIds.length === 0) return undefined;
  const index = activeSessionId === undefined ? -1 : orderedIds.indexOf(activeSessionId);
  if (index === -1) return step === 1 ? orderedIds[0] : orderedIds[orderedIds.length - 1];
  return orderedIds[(index + step + orderedIds.length) % orderedIds.length];
}

/** Move `sessionId` to the front of a most-recent-first list, bounded in size. */
export function noteSessionOpened(
  recentlyOpened: readonly string[],
  sessionId: string,
  limit = 50
): string[] {
  return [sessionId, ...recentlyOpened.filter((id) => id !== sessionId)].slice(0, limit);
}
