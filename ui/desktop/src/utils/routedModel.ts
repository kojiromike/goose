import type { Message } from '../types/message';

// The client logs goose's model routing operation attaches to a reply: one for a
// model it switched to, one for a pick it only suggested.
const ROUTED_PREFIX = 'ops_model_routing: model ';
const SUGGESTED_PREFIX = 'ops_model_routing: suggests model ';

export interface LatestRouting {
  model: string;
  // False when routing only suggested the model and the reply ran on the chat's own.
  applied: boolean;
}

function startsPrompt(message: Message): boolean {
  return (
    message.role === 'user' &&
    message.metadata.userVisible &&
    message.content.some((content) => content.type === 'text')
  );
}

function routingOf(logs: string[] | undefined): LatestRouting | undefined {
  for (const log of logs ?? []) {
    if (log.startsWith(SUGGESTED_PREFIX)) {
      return { model: log.slice(SUGGESTED_PREFIX.length), applied: false };
    }
    if (log.startsWith(ROUTED_PREFIX)) {
      return { model: log.slice(ROUTED_PREFIX.length), applied: true };
    }
  }
  return undefined;
}

/**
 * What goose's model routing decided for the latest reply, or null when it decided
 * nothing. The routing log rides only on the first reply of each inference, so look
 * back through the latest turn for it. An applied route counts only while the replies
 * after it asked for that same model.
 */
export function latestRouting(messages: Message[]): LatestRouting | null {
  let requested: string | null = null;
  for (let i = messages.length - 1; i >= 0; i--) {
    const message = messages[i];
    if (startsPrompt(message)) {
      return null;
    }
    const inference = message.metadata.inference;
    if (message.role !== 'assistant' || !inference) {
      continue;
    }
    if (requested === null) {
      requested = inference.requestedModel;
    } else if (inference.requestedModel !== requested) {
      return null;
    }
    const routing = routingOf(message.metadata.operationLogs);
    if (routing) {
      return !routing.applied || routing.model === requested ? routing : null;
    }
  }
  return null;
}
