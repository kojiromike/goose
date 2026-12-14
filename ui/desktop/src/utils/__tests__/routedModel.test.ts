import { describe, expect, it } from 'vitest';
import type { Message } from '../../types/message';
import { latestRoutedModel } from '../routedModel';

function prompt(text: string): Message {
  return {
    role: 'user',
    created: 0,
    content: [{ type: 'text', text }],
    metadata: { userVisible: true, agentVisible: true },
  };
}

function reply(requestedModel: string, operationLogs?: string[]): Message {
  return {
    role: 'assistant',
    created: 0,
    content: [{ type: 'text', text: 'ok' }],
    metadata: {
      userVisible: true,
      agentVisible: true,
      inference: { provider: 'claude-acp', requestedModel },
      operationLogs,
    },
  };
}

describe('latestRoutedModel', () => {
  it('finds the routed model on an earlier reply of the latest turn', () => {
    const messages = [
      prompt('hi'),
      reply('claude-haiku-4-5', ['ops_model_routing: model claude-haiku-4-5']),
      reply('claude-haiku-4-5'),
    ];
    expect(latestRoutedModel(messages)).toBe('claude-haiku-4-5');
  });

  it('ignores routing from an earlier turn', () => {
    const messages = [
      prompt('hi'),
      reply('claude-haiku-4-5', ['ops_model_routing: model claude-haiku-4-5']),
      prompt('again'),
      reply('claude-opus-5-5[1m]'),
    ];
    expect(latestRoutedModel(messages)).toBeNull();
  });

  it('returns null when the latest reply was not routed', () => {
    const messages = [prompt('hi'), reply('claude-opus-5-5[1m]', ['ops_auto_effort: high'])];
    expect(latestRoutedModel(messages)).toBeNull();
  });

  it('returns null for an empty chat', () => {
    expect(latestRoutedModel([])).toBeNull();
  });
});
