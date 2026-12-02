import { describe, expect, it } from 'vitest';
import { sessionStreamStateFor } from './sessionStatusBroadcast';

describe('sessionStreamStateFor', () => {
  it('reports a failed load as an error', () => {
    expect(sessionStreamStateFor(undefined, 'Session not found: abc')).toBe('error');
  });

  it('reports a load refused because another goose has the chat as idle', () => {
    expect(
      sessionStreamStateFor(
        undefined,
        'This chat has a turn running in another goose instance. Open it there, or wait for the turn to finish.'
      )
    ).toBe('idle');
    expect(
      sessionStreamStateFor(
        undefined,
        "This chat's agent is live in another goose instance. Open it there, or end it there first."
      )
    ).toBe('idle');
  });
});
