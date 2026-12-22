/**
 * Sessions the user has snoozed: ones that look like they are waiting for the
 * user but are really waiting on something the user cannot hurry, such as a
 * reviewer or CI. A snoozed session sinks to the bottom of the switcher and
 * shows a muted marker in the sidebar until it has new activity or its wake
 * time passes, so the agent coming back with news wakes it early without the
 * user having to remember.
 *
 * Persists each snooze in a single localStorage JSON map, like the last-viewed
 * map in sessionUnread.
 */

import { launchedAt } from './instanceTint';
import { parseTimestamp, UNLISTED_ENTRY_TTL_MS } from './sessionUnread';

const STORAGE_KEY = 'session_snoozed';

const MINUTE_MS = 60_000;
const HOUR_MS = 60 * MINUTE_MS;
const WAKE_HOUR = 8;
const MONDAY = 1;

export interface SessionSnooze {
  /** When the user snoozed the session, in Unix ms. */
  at: number;
  /** When it wakes by itself, in Unix ms; absent to wait for new activity. */
  until?: number;
  /**
   * The launch time of the app that snoozed it, set only for a snooze that
   * waits for Goose to restart: it wakes in any later launch.
   */
  launch?: number;
  /**
   * Set when the session was already stuck at the time, so the user has seen
   * the trouble and set it aside. A session that gets stuck after it was
   * snoozed is news to them.
   */
  stuck?: true;
}

/** What wakes a snooze besides new activity. */
export interface SnoozeWake {
  until?: number;
  untilRestart?: boolean;
}

export interface SnoozeOptions extends SnoozeWake {
  /** Whether the session is stuck as the user snoozes it. */
  stuck?: boolean;
}

export type SnoozedMap = Record<string, SessionSnooze>;

export type SnoozePresetKey =
  'tenMinutes' | 'thirtyMinutes' | 'oneHour' | 'threeHours' | 'tomorrow' | 'monday';

export interface SnoozePreset {
  key: SnoozePresetKey;
  until: number;
}

function atWakeHour(date: Date, daysAhead: number): number {
  const wake = new Date(date);
  wake.setDate(wake.getDate() + daysAhead);
  wake.setHours(WAKE_HOUR, 0, 0, 0);
  return wake.getTime();
}

/** The wake times offered for a timed snooze, in local time. */
export function snoozePresets(now = Date.now()): SnoozePreset[] {
  const today = new Date(now);
  const daysToMonday = (MONDAY - today.getDay() + 7) % 7 || 7;
  return [
    { key: 'tenMinutes', until: now + 10 * MINUTE_MS },
    { key: 'thirtyMinutes', until: now + 30 * MINUTE_MS },
    { key: 'oneHour', until: now + HOUR_MS },
    { key: 'threeHours', until: now + 3 * HOUR_MS },
    { key: 'tomorrow', until: atWakeHour(today, 1) },
    { key: 'monday', until: atWakeHour(today, daysToMonday) },
  ];
}

const CHECK_BACK = /check(?:ing)? back/i;
// A clock time needs minutes or a meridiem, so "PR 42" or "3 tests" never
// reads as one.
const CLOCK_TIME =
  /\b(tomorrow\s+(?:at\s+|by\s+)?)?(\d{1,2})(?::(\d{2}))?(?:\s*([ap])\.?m\b\.?)?(?![\d:])(\s+tomorrow\b)?/gi;

// A leading zero ("09:00") marks a 24-hour time; otherwise 1 to 12 without am
// or pm could be either half of the day.
function clockCandidates(hourText: string, meridiem: string | undefined): number[] {
  const hour = Number(hourText);
  if (meridiem) return [(hour % 12) + (meridiem.toLowerCase() === 'p' ? 12 : 0)];
  if (hour >= 1 && hour <= 12 && !hourText.startsWith('0')) return [hour, (hour + 12) % 24];
  return [hour];
}

/**
 * The wake time an agent's closing `STATUS:` line asks for, such as "check
 * back at 11:45", resolved to the next time the clock reads that after the
 * line was written. A time without am or pm takes whichever reading comes
 * first. Returns undefined when the line names no clock time or the time has
 * already passed.
 */
export function suggestedWakeTime(
  statusLine: string | undefined,
  writtenAt: string | number | null | undefined,
  now = Date.now()
): number | undefined {
  if (!statusLine) return undefined;
  const written = parseTimestamp(writtenAt) ?? now;
  const checkBack = statusLine.search(CHECK_BACK);
  const text = checkBack === -1 ? statusLine : statusLine.slice(checkBack);

  for (const match of text.matchAll(CLOCK_TIME)) {
    const [, tomorrowBefore, hourText, minuteText, meridiem, tomorrowAfter] = match;
    const tomorrow = tomorrowBefore ?? tomorrowAfter;
    if (minuteText === undefined && meridiem === undefined) continue;
    const hour = Number(hourText);
    const minute = minuteText === undefined ? 0 : Number(minuteText);
    if (minute > 59 || hour > 23 || (meridiem && (hour < 1 || hour > 12))) continue;

    const wakes = clockCandidates(hourText, meridiem).map((candidate) => {
      const wake = new Date(written);
      wake.setHours(candidate, minute, 0, 0);
      if (tomorrow) wake.setDate(wake.getDate() + 1);
      else if (wake.getTime() <= written) wake.setDate(wake.getDate() + 1);
      return wake.getTime();
    });
    const wake = Math.min(...wakes);
    return wake > now ? wake : undefined;
  }
  return undefined;
}

// Agents ask for a relaunch in their STATUS line when a build waits on it:
// "relaunch Goose to pick up the fix", "after you restart Goose".
const RELAUNCH =
  /\b(?:re-?launch|restart)(?:s|ed|ing)?\b[^.;]*\bgoose\b|\bgoose\b[^.;]*\b(?:re-?launch|restart)/i;

/** Whether an agent's closing `STATUS:` line waits on the user relaunching Goose. */
export function statusAwaitsRelaunch(statusLine: string | undefined): boolean {
  return statusLine !== undefined && RELAUNCH.test(statusLine);
}

/**
 * Whether a snooze has run its course regardless of activity: its wake time
 * passed, or Goose restarted since a snooze that waits for that. A launch
 * that started before the snooze's (another instance still running) does not
 * count, and neither does an unknown launch time.
 */
function snoozeExpired(snooze: SessionSnooze, now: number, launch: number | null): boolean {
  if (snooze.until !== undefined && now >= snooze.until) return true;
  return snooze.launch !== undefined && launch !== null && launch > snooze.launch;
}

/** Whether a session with this snooze is still snoozed. */
export function isSessionSnoozed(
  lastMessageAt: string | number | null | undefined,
  snooze: SessionSnooze | undefined,
  now = Date.now(),
  launch = launchedAt()
): boolean {
  if (snooze === undefined) return false;
  if (snoozeExpired(snooze, now, launch)) return false;
  const lastMessage = parseTimestamp(lastMessageAt);
  return lastMessage === null || lastMessage <= snooze.at;
}

function parseSnooze(value: unknown): SessionSnooze | undefined {
  // The first version stored only the snooze time.
  if (typeof value === 'number') return Number.isFinite(value) ? { at: value } : undefined;
  if (typeof value !== 'object' || value === null) return undefined;
  const { at, until, launch, stuck } = value as Record<string, unknown>;
  if (typeof at !== 'number' || !Number.isFinite(at)) return undefined;
  const snooze: SessionSnooze = { at };
  if (typeof until === 'number' && Number.isFinite(until)) snooze.until = until;
  if (typeof launch === 'number' && Number.isFinite(launch)) snooze.launch = launch;
  if (stuck === true) snooze.stuck = true;
  return snooze;
}

export function loadSnoozedMap(): SnoozedMap {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) return {};
    const map: SnoozedMap = {};
    for (const [id, value] of Object.entries(parsed)) {
      const snooze = parseSnooze(value);
      if (snooze) map[id] = snooze;
    }
    return map;
  } catch (error) {
    console.error('Failed to load snoozed sessions:', error);
    return {};
  }
}

function saveSnoozedMap(map: SnoozedMap): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(map));
  } catch (error) {
    console.error('Failed to save snoozed sessions:', error);
  }
}

/**
 * Snooze a session until it has new activity or, given a wake, its time
 * passes or Goose restarts; returns the updated map. A restart snooze needs
 * this launch's time, so without one it waits only for activity.
 */
export function snoozeSession(
  sessionId: string,
  { until, untilRestart, stuck }: SnoozeOptions = {},
  at = Date.now(),
  launch = launchedAt()
): SnoozedMap {
  const map = loadSnoozedMap();
  const snooze: SessionSnooze = { at };
  if (until !== undefined) snooze.until = until;
  if (untilRestart && launch !== null) snooze.launch = launch;
  if (stuck) snooze.stuck = true;
  map[sessionId] = snooze;
  saveSnoozedMap(map);
  return map;
}

/** Wake a snoozed session; returns the updated map. */
export function unsnoozeSession(sessionId: string): SnoozedMap {
  const map = loadSnoozedMap();
  delete map[sessionId];
  saveSnoozedMap(map);
  return map;
}

/**
 * Drop entries for listed sessions that have woken, so a woken session does
 * not fall back asleep. Keep entries for sessions missing from the list: the
 * list holds only the most recent sessions, and a snoozed session is quiet by
 * design, so it drops off the list while still snoozed (and stays in the
 * sidebar if its agent is live). An unlisted entry goes once its wake time
 * passes or Goose restarts since a restart snooze, or after
 * UNLISTED_ENTRY_TTL_MS when it has no wake time. Returns the updated map.
 */
export function pruneSnoozedMap(
  sessions: readonly { id: string; lastMessageAt?: string | number | null }[],
  now = Date.now(),
  launch = launchedAt()
): SnoozedMap {
  const stored = loadSnoozedMap();
  const listed = new Map(sessions.map(({ id, lastMessageAt }) => [id, lastMessageAt]));
  const map: SnoozedMap = {};
  for (const [id, snooze] of Object.entries(stored)) {
    const keep = listed.has(id)
      ? isSessionSnoozed(listed.get(id), snooze, now, launch)
      : !snoozeExpired(snooze, now, launch) &&
        now < (snooze.until ?? snooze.at + UNLISTED_ENTRY_TTL_MS);
    if (keep) map[id] = snooze;
  }
  saveSnoozedMap(map);
  return map;
}
