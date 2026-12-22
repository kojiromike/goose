import { beforeEach, describe, expect, it } from 'vitest';
import {
  isSessionSnoozed,
  loadSnoozedMap,
  pruneSnoozedMap,
  snoozePresets,
  snoozeSession,
  statusAwaitsRelaunch,
  suggestedWakeTime,
  unsnoozeSession,
} from './sessionSnooze';
import { UNLISTED_ENTRY_TTL_MS } from './sessionUnread';

const at = (minute: number) => Date.UTC(2026, 10, 5, 12, minute);
const iso = (minute: number) => new Date(at(minute)).toISOString();

describe('isSessionSnoozed', () => {
  it('is false for a session that was never snoozed', () => {
    expect(isSessionSnoozed(iso(0), undefined, at(10))).toBe(false);
  });

  it('stays snoozed until a message arrives after the snooze', () => {
    expect(isSessionSnoozed(iso(0), { at: at(5) }, at(10))).toBe(true);
    expect(isSessionSnoozed(iso(5), { at: at(5) }, at(10))).toBe(true);
    expect(isSessionSnoozed(iso(6), { at: at(5) }, at(10))).toBe(false);
  });

  it('stays snoozed when the session has no messages yet', () => {
    expect(isSessionSnoozed(undefined, { at: at(5) }, at(10))).toBe(true);
  });

  it('wakes a timed snooze when its time comes, or earlier on new activity', () => {
    const snooze = { at: at(5), until: at(30) };
    expect(isSessionSnoozed(iso(0), snooze, at(29))).toBe(true);
    expect(isSessionSnoozed(iso(0), snooze, at(30))).toBe(false);
    expect(isSessionSnoozed(iso(6), snooze, at(10))).toBe(false);
  });

  it('wakes a restart snooze in a later launch, or earlier on new activity', () => {
    const snooze = { at: at(5), launch: at(0) };
    expect(isSessionSnoozed(iso(0), snooze, at(600), at(0))).toBe(true);
    expect(isSessionSnoozed(iso(0), snooze, at(10), at(8))).toBe(false);
    expect(isSessionSnoozed(iso(6), snooze, at(10), at(0))).toBe(false);
  });

  it('keeps a restart snooze asleep in an older instance or an unknown launch', () => {
    const snooze = { at: at(5), launch: at(3) };
    expect(isSessionSnoozed(iso(0), snooze, at(10), at(1))).toBe(true);
    expect(isSessionSnoozed(iso(0), snooze, at(10), null)).toBe(true);
  });
});

describe('snoozePresets', () => {
  const until = (now: Date) =>
    Object.fromEntries(
      snoozePresets(now.getTime()).map(({ key, until }) => [key, new Date(until)])
    );

  it('offers ten minutes, thirty minutes, an hour, three hours, tomorrow morning and Monday morning', () => {
    // Thursday afternoon, local time.
    const now = new Date(2026, 10, 5, 14, 6);
    const presets = until(now);
    expect(presets.tenMinutes).toEqual(new Date(2026, 10, 5, 14, 16));
    expect(presets.thirtyMinutes).toEqual(new Date(2026, 10, 5, 14, 36));
    expect(presets.oneHour).toEqual(new Date(2026, 10, 5, 15, 6));
    expect(presets.threeHours).toEqual(new Date(2026, 10, 5, 17, 6));
    expect(presets.tomorrow).toEqual(new Date(2026, 10, 6, 8, 0));
    expect(presets.monday).toEqual(new Date(2026, 10, 9, 8, 0));
  });

  it('means next Monday when it is already Monday', () => {
    expect(until(new Date(2026, 10, 9, 7, 0)).monday).toEqual(new Date(2026, 10, 16, 8, 0));
  });
});

describe('snooze storage', () => {
  beforeEach(() => window.localStorage.clear());

  it('snoozes and wakes sessions', () => {
    snoozeSession('a', undefined, at(1));
    snoozeSession('b', { until: at(60) }, at(2));
    expect(unsnoozeSession('a')).toEqual({ b: { at: at(2), until: at(60) } });
    expect(loadSnoozedMap()).toEqual({ b: { at: at(2), until: at(60) } });
  });

  it('reads snoozes stored as a bare timestamp', () => {
    window.localStorage.setItem('session_snoozed', JSON.stringify({ a: at(1) }));
    expect(loadSnoozedMap()).toEqual({ a: { at: at(1) } });
  });

  it('records the launch for a restart snooze', () => {
    expect(snoozeSession('a', { untilRestart: true }, at(5), at(0))).toEqual({
      a: { at: at(5), launch: at(0) },
    });
    expect(loadSnoozedMap()).toEqual({ a: { at: at(5), launch: at(0) } });
  });

  it('remembers that a session was stuck when it was snoozed', () => {
    snoozeSession('failed', { stuck: true }, at(1));
    snoozeSession('fine', { stuck: false }, at(1));
    expect(loadSnoozedMap()).toEqual({ failed: { at: at(1), stuck: true }, fine: { at: at(1) } });
  });

  it('falls back to waiting for activity when the launch time is unknown', () => {
    expect(snoozeSession('a', { untilRestart: true }, at(5), null)).toEqual({ a: { at: at(5) } });
  });

  it('ignores corrupt storage', () => {
    window.localStorage.setItem('session_snoozed', '[1, 2]');
    expect(loadSnoozedMap()).toEqual({});
    window.localStorage.setItem('session_snoozed', JSON.stringify({ a: 'soon', b: { until: 1 } }));
    expect(loadSnoozedMap()).toEqual({});
  });

  it('prunes listed sessions that woke up or ran out', () => {
    snoozeSession('asleep', undefined, at(5));
    snoozeSession('woke', undefined, at(5));
    snoozeSession('due', { until: at(8) }, at(5));
    const map = pruneSnoozedMap(
      [
        { id: 'asleep', lastMessageAt: iso(4) },
        { id: 'woke', lastMessageAt: iso(6) },
        { id: 'due', lastMessageAt: iso(4) },
        { id: 'never', lastMessageAt: iso(6) },
      ],
      at(10)
    );
    expect(map).toEqual({ asleep: { at: at(5) } });
    expect(loadSnoozedMap()).toEqual({ asleep: { at: at(5) } });
  });

  it('keeps a snooze while its quiet session is off the recent list', () => {
    snoozeSession('quiet', undefined, at(5));
    snoozeSession('timed', { until: at(50) }, at(5));
    snoozeSession('due', { until: at(8) }, at(5));
    expect(pruneSnoozedMap([{ id: 'busy', lastMessageAt: iso(9) }], at(10))).toEqual({
      quiet: { at: at(5) },
      timed: { at: at(5), until: at(50) },
    });

    // Back on the list with no new message, it is still snoozed.
    const back = pruneSnoozedMap([{ id: 'quiet', lastMessageAt: iso(4) }], at(20));
    expect(back.quiet).toEqual({ at: at(5) });
  });

  it('prunes restart snoozes once Goose has restarted, listed or not', () => {
    snoozeSession('listed', { untilRestart: true }, at(5), at(0));
    snoozeSession('unlisted', { untilRestart: true }, at(5), at(0));
    const sessions = [{ id: 'listed', lastMessageAt: iso(4) }];
    expect(pruneSnoozedMap(sessions, at(10), at(0))).toEqual({
      listed: { at: at(5), launch: at(0) },
      unlisted: { at: at(5), launch: at(0) },
    });
    expect(pruneSnoozedMap(sessions, at(10), at(9))).toEqual({});
  });

  it('forgets an untimed snooze on an unlisted session after the TTL', () => {
    snoozeSession('old', undefined, at(0));
    expect(pruneSnoozedMap([], at(0) + UNLISTED_ENTRY_TTL_MS)).toEqual({});
  });
});

describe('suggestedWakeTime', () => {
  const local = (day: number, hour: number, minute = 0) =>
    new Date(2026, 10, day, hour, minute).getTime();
  const written = local(19, 15, 42);
  const wake = (line: string, now = written) => suggestedWakeTime(line, written, now);

  it('reads the check-back time from a status line', () => {
    expect(wake('STATUS: waiting-external: CI is running; check back at 16:15')).toBe(
      local(19, 16, 15)
    );
    expect(wake('STATUS: waiting-external: check back at 4:15 pm; the run took 30 min')).toBe(
      local(19, 16, 15)
    );
    expect(wake('STATUS: needs-michael: review it; check back at 5pm for CodeRabbit')).toBe(
      local(19, 17)
    );
  });

  it('takes the first reading of a time without am or pm that is still ahead', () => {
    expect(wake('STATUS: waiting-external: check back at 4:15')).toBe(local(19, 16, 15));
    expect(wake('STATUS: waiting-external: check back at 3:30')).toBe(local(20, 3, 30));
  });

  it('rolls a time already past when written into the next day, and honors tomorrow', () => {
    expect(wake('STATUS: waiting-external: check back at 09:00')).toBe(local(20, 9));
    expect(wake('STATUS: waiting-external: check back tomorrow at 17:00')).toBe(local(20, 17));
    expect(
      suggestedWakeTime('STATUS: x: check back at 09:00 tomorrow', local(19, 1), local(19, 1))
    ).toBe(local(20, 9));
  });

  it('prefers the time after "check back" over earlier ones', () => {
    expect(
      wake('STATUS: waiting-external: the 15:00 export failed; check back at 18:30 after rerun')
    ).toBe(local(19, 18, 30));
  });

  it('ignores numbers that are not clock times', () => {
    expect(wake('STATUS: done: merged https://github.com/o/r/pull/854')).toBeUndefined();
    expect(wake('STATUS: blocked: 3 tests fail on 2026-11-19')).toBeUndefined();
    expect(wake('STATUS: waiting-external: CI, about 20 minutes')).toBeUndefined();
    expect(wake('STATUS: waiting-external: check back at 11:45 and retry')).toBe(local(19, 23, 45));
  });

  it('offers nothing once the time has passed or without a line', () => {
    expect(
      wake('STATUS: waiting-external: check back at 16:15', local(19, 16, 15))
    ).toBeUndefined();
    expect(suggestedWakeTime(undefined, written, written)).toBeUndefined();
  });
});

describe('statusAwaitsRelaunch', () => {
  it('spots a status line that waits on relaunching Goose', () => {
    expect(
      statusAwaitsRelaunch('STATUS: needs-michael: relaunch Goose to pick up the build.')
    ).toBe(true);
    expect(
      statusAwaitsRelaunch('STATUS: needs-michael: the fix is live after you restart Goose')
    ).toBe(true);
    expect(statusAwaitsRelaunch('STATUS: done: Goose needs a relaunch to load it')).toBe(true);
  });

  it('ignores lines that do not ask for one', () => {
    expect(statusAwaitsRelaunch(undefined)).toBe(false);
    expect(statusAwaitsRelaunch('STATUS: done: merged the goose fix. Restart CI later')).toBe(
      false
    );
    expect(
      statusAwaitsRelaunch('STATUS: waiting-external: CI restarted; check back at 11:45')
    ).toBe(false);
  });
});
