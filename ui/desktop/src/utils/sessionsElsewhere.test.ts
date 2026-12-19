import { describe, expect, it } from 'vitest';
import type { SessionListItem } from '../acp/sessions';
import { replaceSessions, sessionsHeldElsewhere, sessionsWithNewReply } from './sessionsElsewhere';

function session(id: string, extra: Partial<SessionListItem> = {}): SessionListItem {
  return {
    id,
    name: id,
    workingDir: '/work',
    updatedAt: '2026-12-04T17:00:00Z',
    createdAt: '2026-12-04T17:00:00Z',
    messageCount: 1,
    ...extra,
  };
}

describe('sessionsHeldElsewhere', () => {
  it('picks chats another instance holds, by agent lock or running turn', () => {
    const sessions = [
      session('idle'),
      session('locked', { agentElsewhere: { pid: 1 } }),
      session('running', { activeRun: true }),
      session('runningHere', { activeRun: true }),
    ];
    const live = new Map([['runningHere', {}]]);
    expect(sessionsHeldElsewhere(sessions, live)).toEqual(['locked', 'running']);
  });
});

describe('replaceSessions', () => {
  it('replaces matching sessions in place and keeps the rest', () => {
    const stale = [session('a', { activeRun: true }), session('b')];
    const fresh = [session('a', { agentElsewhere: { pid: 1 } }), session('gone')];
    const result = replaceSessions(stale, fresh);
    expect(result.map(({ id }) => id)).toEqual(['a', 'b']);
    expect(result[0].activeRun).toBeUndefined();
    expect(result[0].agentElsewhere).toEqual({ pid: 1 });
    expect(result[1]).toBe(stale[1]);
  });
});

describe('sessionsWithNewReply', () => {
  it('picks sessions that were running and now are not, or are gone', () => {
    const previous = new Map([
      ['ended', { runningTurn: true }],
      ['gone', { runningTurn: true }],
      ['still', { runningTurn: true }],
      ['idle', { runningTurn: false }],
    ]);
    const current = new Map([
      ['ended', { runningTurn: false }],
      ['still', { runningTurn: true }],
      ['idle', { runningTurn: false }],
      ['started', { runningTurn: true }],
    ]);
    expect(sessionsWithNewReply(previous, current)).toEqual(['ended', 'gone']);
  });

  it('picks idle sessions with output since the last poll', () => {
    const previous = new Map([
      ['answered', { runningTurn: false, lastActivityAt: 100 }],
      ['quiet', { runningTurn: false, lastActivityAt: 100 }],
      ['firstOutput', { runningTurn: false, lastActivityAt: null }],
      ['nowRunning', { runningTurn: false, lastActivityAt: 100 }],
    ]);
    const current = new Map([
      ['answered', { runningTurn: false, lastActivityAt: 200 }],
      ['quiet', { runningTurn: false, lastActivityAt: 100 }],
      ['firstOutput', { runningTurn: false, lastActivityAt: 50 }],
      ['nowRunning', { runningTurn: true, lastActivityAt: 200 }],
    ]);
    expect(sessionsWithNewReply(previous, current)).toEqual(['answered', 'firstOutput']);
  });
});
