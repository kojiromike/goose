import { describe, expect, it } from 'vitest';
import { createAcpSessionNotificationAdapter } from '../sessionNotificationAdapter';
import { extractThinkingEffort } from '../thinkingEffort';

const effortOption = (currentValue: string) => ({
  id: 'thinking_effort',
  name: 'Thinking effort',
  type: 'select',
  currentValue,
  options: [
    { value: 'low', name: 'Low' },
    { value: 'xhigh', name: 'Extra high' },
  ],
});

describe('extractThinkingEffort', () => {
  it('reads the current value with its display name', () => {
    expect(extractThinkingEffort([effortOption('xhigh')])).toEqual({
      value: 'xhigh',
      label: 'Extra high',
    });
  });

  it('finds the name in grouped options', () => {
    const grouped = {
      ...effortOption('low'),
      options: [{ group: 'g', options: [{ value: 'low', name: 'Low' }] }],
    };
    expect(extractThinkingEffort([grouped])).toEqual({ value: 'low', label: 'Low' });
  });

  it('falls back to the raw value when no option names it', () => {
    expect(extractThinkingEffort([effortOption('max')])).toEqual({ value: 'max', label: 'max' });
  });

  it('returns undefined when the payload has no effort option', () => {
    expect(extractThinkingEffort([{ id: 'model', currentValue: 'x' }])).toBeUndefined();
    expect(extractThinkingEffort(undefined)).toBeUndefined();
  });
});

describe('config_option_update', () => {
  it('turns an effort option into a thinkingEffort change', () => {
    const adapter = createAcpSessionNotificationAdapter();
    const changes = adapter.apply({
      sessionId: 's',
      update: { sessionUpdate: 'config_option_update', configOptions: [effortOption('low')] },
    } as never);
    expect(changes).toEqual([{ type: 'thinkingEffort', effort: { value: 'low', label: 'Low' } }]);
  });

  it('ignores updates that carry no effort option', () => {
    const adapter = createAcpSessionNotificationAdapter();
    const changes = adapter.apply({
      sessionId: 's',
      update: { sessionUpdate: 'config_option_update', configOptions: [] },
    } as never);
    expect(changes).toEqual([]);
  });
});
