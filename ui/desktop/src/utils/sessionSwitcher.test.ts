import { describe, expect, it } from 'vitest';
import type { SessionListItem } from '../acp/sessions';
import type { SessionActivity } from './sessionActivity';
import {
  adjacentSessionId,
  filterSwitcherEntries,
  noteSessionOpened,
  rankSwitcherEntries,
  type SwitcherEntry,
} from './sessionSwitcher';

function entry(
  id: string,
  minutesAgo: number,
  activity: Partial<SessionActivity> = {},
  session: Partial<SessionListItem> = {}
): SwitcherEntry {
  const at = new Date(Date.UTC(2026, 9, 20, 12) - minutesAgo * 60_000).toISOString();
  return {
    session: {
      id,
      name: `chat ${id}`,
      workingDir: '/work',
      updatedAt: at,
      lastMessageAt: at,
      messageCount: 1,
      ...session,
    } as SessionListItem,
    activity: { state: 'idle', reason: 'none', unread: false, ...activity },
  };
}

const ids = (entries: SwitcherEntry[]) => entries.map(({ session }) => session.id);

describe('rankSwitcherEntries', () => {
  it('lists approvals, then stuck, then unread, then idle, then working', () => {
    const entries = [
      entry('working', 0, { state: 'working', reason: 'turn' }),
      entry('idle', 1),
      entry('unread', 5, { state: 'waiting', reason: 'turnEnded', unread: true }),
      entry('read', 3, { state: 'waiting', reason: 'turnEnded' }),
      entry('stuck', 10, { state: 'stuck', reason: 'failed' }),
      entry('approval', 20, { state: 'waiting', reason: 'approval' }),
    ];
    expect(ids(rankSwitcherEntries(entries, undefined, ['working']))).toEqual([
      'approval',
      'stuck',
      'unread',
      'idle',
      'read',
      'working',
    ]);
  });

  it('orders sessions within an attention tier by latest activity', () => {
    const entries = [entry('older', 30, { unread: true }), entry('newer', 3, { unread: true })];
    expect(ids(rankSwitcherEntries(entries, undefined, []))).toEqual(['newer', 'older']);
  });

  it('orders idle sessions by latest activity, not by when they were opened', () => {
    const entries = [entry('a', 0), entry('b', 10), entry('c', 20)];
    expect(ids(rankSwitcherEntries(entries, 'a', ['a', 'c', 'b']))).toEqual(['b', 'c']);
  });

  it('puts the working session opened most recently first', () => {
    const working = { state: 'working', reason: 'turn' } as const;
    const entries = [entry('a', 0, working), entry('b', 10, working), entry('c', 20, working)];
    expect(ids(rankSwitcherEntries(entries, 'a', ['a', 'c', 'b']))).toEqual(['c', 'b']);
  });

  it('ranks a working session with unread output below every session waiting for the user', () => {
    const entries = [
      entry('busy', 0, { state: 'working', reason: 'turn', unread: true }),
      entry('background', 1, { state: 'working', reason: 'background', unread: true }),
      entry('read', 30, { state: 'waiting', reason: 'turnEnded' }),
    ];
    expect(ids(rankSwitcherEntries(entries, undefined, []))).toEqual([
      'read',
      'busy',
      'background',
    ]);
  });

  it('ranks sessions live in another instance last, even ones needing approval', () => {
    const elsewhere = { agentElsewhere: { pid: 42, launchedAt: 1 } };
    const entries = [
      entry('elsewhereApproval', 0, { state: 'waiting', reason: 'approval' }, elsewhere),
      { ...entry('snoozed', 5), snooze: { at: 0 } },
      entry('idle', 10),
    ];
    expect(ids(rankSwitcherEntries(entries, undefined, []))).toEqual([
      'idle',
      'snoozed',
      'elsewhereApproval',
    ]);
  });

  it('ranks trial sessions below every other session, ordered among themselves', () => {
    const elsewhere = { agentElsewhere: { pid: 42, launchedAt: 1 } };
    const trial = { trial: 'savant-vs-opus' };
    const entries = [
      entry('trialIdle', 0, {}, trial),
      entry('trialHand', 1, { state: 'waiting', reason: 'handRaised' }, trial),
      entry('trialWorking', 2, { state: 'working', reason: 'turn' }, trial),
      entry('elsewhere', 30, {}, elsewhere),
      entry('working', 20, { state: 'working', reason: 'turn' }),
      entry('idle', 10),
    ];
    expect(ids(rankSwitcherEntries(entries, undefined, []))).toEqual([
      'idle',
      'working',
      'elsewhere',
      'trialHand',
      'trialIdle',
      'trialWorking',
    ]);
  });

  it('ranks snoozed sessions below working ones, unless they need approval', () => {
    const entries = [
      {
        ...entry('snoozed', 0, { state: 'waiting', reason: 'turnEnded', unread: true }),
        snooze: { at: 0 },
      },
      { ...entry('snoozedStuck', 0, { state: 'stuck', reason: 'failed' }), snooze: { at: 0 } },
      {
        ...entry('snoozedApproval', 40, { state: 'waiting', reason: 'approval' }),
        snooze: { at: 0 },
      },
      entry('working', 10, { state: 'working', reason: 'turn' }),
      entry('read', 30, { state: 'waiting', reason: 'turnEnded' }),
    ];
    expect(ids(rankSwitcherEntries(entries, undefined, []))).toEqual([
      'snoozedApproval',
      'read',
      'working',
      'snoozed',
      'snoozedStuck',
    ]);
  });

  it('ranks a raised hand first, even when the session is working or snoozed', () => {
    const entries = [
      entry('approval', 0, { state: 'waiting', reason: 'approval' }),
      entry('unread', 0, { state: 'waiting', reason: 'turnEnded', unread: true }),
      {
        ...entry('snoozedHand', 30, { state: 'waiting', reason: 'handRaised' }),
        snooze: { at: 0 },
      },
    ];
    expect(ids(rankSwitcherEntries(entries, undefined, []))).toEqual([
      'approval',
      'snoozedHand',
      'unread',
    ]);
  });

  it('ranks a session waiting on a background task below working ones, read or not', () => {
    const entries = [
      entry('watching', 0, { state: 'waiting', reason: 'watching', unread: true }),
      entry('working', 10, { state: 'working', reason: 'turn' }),
      entry('read', 30, { state: 'waiting', reason: 'turnEnded' }),
      {
        ...entry('snoozed', 0, { state: 'waiting', reason: 'turnEnded', unread: true }),
        snooze: { at: 0 },
      },
    ];
    expect(ids(rankSwitcherEntries(entries, undefined, []))).toEqual([
      'read',
      'working',
      'watching',
      'snoozed',
    ]);
  });

  it('leaves out the active session', () => {
    const entries = [entry('a', 0, { unread: true }), entry('b', 10)];
    expect(ids(rankSwitcherEntries(entries, 'a', []))).toEqual(['b']);
  });
});

describe('filterSwitcherEntries', () => {
  const entries = [
    entry('a', 0, {}, { name: 'Fix login bug', workingDir: '/dev/oce/portal' }),
    entry('b', 0, {}, { name: 'Release notes', workingDir: '/dev/goose' }),
  ];

  it('keeps every entry for an empty query', () => {
    expect(ids(filterSwitcherEntries(entries, '  '))).toEqual(['a', 'b']);
  });

  it('requires every word, matching name or directory case-insensitively', () => {
    expect(ids(filterSwitcherEntries(entries, 'LOGIN portal'))).toEqual(['a']);
    expect(ids(filterSwitcherEntries(entries, 'goose'))).toEqual(['b']);
    expect(ids(filterSwitcherEntries(entries, 'login goose'))).toEqual([]);
  });
});

describe('adjacentSessionId', () => {
  const order = ['a', 'b', 'c'];

  it('steps forward and back, wrapping at the ends', () => {
    expect(adjacentSessionId(order, 'a', 1)).toBe('b');
    expect(adjacentSessionId(order, 'c', 1)).toBe('a');
    expect(adjacentSessionId(order, 'a', -1)).toBe('c');
  });

  it('starts from the matching end when no listed session is active', () => {
    expect(adjacentSessionId(order, undefined, 1)).toBe('a');
    expect(adjacentSessionId(order, 'gone', -1)).toBe('c');
  });

  it('returns nothing for an empty sidebar', () => {
    expect(adjacentSessionId([], 'a', 1)).toBeUndefined();
  });
});

describe('noteSessionOpened', () => {
  it('moves the session to the front without duplicating it', () => {
    expect(noteSessionOpened(['a', 'b', 'c'], 'b')).toEqual(['b', 'a', 'c']);
  });

  it('bounds the list', () => {
    expect(noteSessionOpened(['a', 'b'], 'c', 2)).toEqual(['c', 'a']);
  });
});
