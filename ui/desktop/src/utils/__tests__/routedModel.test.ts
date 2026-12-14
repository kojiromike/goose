import { describe, expect, it } from 'vitest';
import type { Message } from '../../types/message';
import { latestDecisions } from '../routedModel';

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

describe('latestDecisions', () => {
  it('finds the routed model on an earlier reply of the latest turn', () => {
    const messages = [
      prompt('hi'),
      reply('claude-haiku-4-5', ['ops_model_routing: model claude-haiku-4-5']),
      reply('claude-haiku-4-5'),
    ];
    expect(latestDecisions(messages)).toEqual({
      model: { name: 'claude-haiku-4-5', applied: true },
      suggestedEffort: null,
    });
  });

  it('ignores decisions from an earlier turn', () => {
    const messages = [
      prompt('hi'),
      reply('claude-haiku-4-5', [
        'ops_model_routing: model claude-haiku-4-5',
        'ops_auto_effort: suggests thinking low',
      ]),
      prompt('again'),
      reply('claude-opus-5-5[1m]'),
    ];
    expect(latestDecisions(messages)).toBeNull();
  });

  it('returns null when the latest reply was neither routed nor given a suggestion', () => {
    const messages = [
      prompt('hi'),
      reply('claude-opus-5-5[1m]', ['ops_auto_effort: thinking high']),
    ];
    expect(latestDecisions(messages)).toBeNull();
  });

  it('reports suggested model and effort even though the reply ran on others', () => {
    const messages = [
      prompt('hi'),
      reply('claude-opus-5-5[1m]', [
        'ops_model_routing: suggests model claude-haiku-4-5',
        'ops_auto_effort: suggests thinking low',
      ]),
    ];
    expect(latestDecisions(messages)).toEqual({
      model: { name: 'claude-haiku-4-5', applied: false },
      suggestedEffort: 'low',
    });
  });

  it('reports a suggested effort on its own', () => {
    const messages = [
      prompt('hi'),
      reply('claude-opus-5-5[1m]', ['ops_auto_effort: suggests thinking max']),
    ];
    expect(latestDecisions(messages)).toEqual({ model: null, suggestedEffort: 'max' });
  });

  it('drops an applied route once a later reply asked for another model', () => {
    const messages = [
      prompt('hi'),
      reply('claude-haiku-4-5', ['ops_model_routing: model claude-haiku-4-5']),
      reply('claude-opus-5-5[1m]'),
    ];
    expect(latestDecisions(messages)).toBeNull();
  });

  it('returns null for an empty chat', () => {
    expect(latestDecisions([])).toBeNull();
  });
});
