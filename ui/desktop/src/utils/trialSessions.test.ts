import { describe, expect, it } from 'vitest';
import type { SessionListItem } from '../acp/sessions';
import { groupSessionsByTrial, partitionTrialSessions } from './trialSessions';

function session(id: string, createdMinute: number, trial?: string): SessionListItem {
  const at = new Date(Date.UTC(2026, 11, 22, 12, createdMinute)).toISOString();
  return {
    id,
    name: `chat ${id}`,
    workingDir: '/work',
    updatedAt: at,
    createdAt: at,
    messageCount: 1,
    trial,
  };
}

const ids = (sessions: SessionListItem[]) => sessions.map(({ id }) => id);

describe('partitionTrialSessions', () => {
  it('keeps the order of each side', () => {
    const { ownSessions, trialSessions } = partitionTrialSessions([
      session('a', 4),
      session('t1', 3, 'savant'),
      session('b', 2),
      session('t2', 1, 'savant'),
    ]);
    expect(ids(ownSessions)).toEqual(['a', 'b']);
    expect(ids(trialSessions)).toEqual(['t1', 't2']);
  });
});

describe('groupSessionsByTrial', () => {
  it('groups by trial, newest trial and newest session first', () => {
    const groups = groupSessionsByTrial([
      session('old1', 1, 'old'),
      session('new1', 2, 'new'),
      session('old2', 5, 'old'),
      session('new2', 6, 'new'),
      session('own', 9),
    ]);
    expect(groups.map(({ name, sessions }) => [name, ids(sessions)])).toEqual([
      ['new', ['new2', 'new1']],
      ['old', ['old2', 'old1']],
    ]);
  });
});
