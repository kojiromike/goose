import type { Message } from '../types/message';

// The client log goose's model routing operation attaches to a routed reply.
const ROUTING_LOG_PREFIX = 'ops_model_routing: model ';

function startsPrompt(message: Message): boolean {
  return (
    message.role === 'user' &&
    message.metadata.userVisible &&
    message.content.some((content) => content.type === 'text')
  );
}

/**
 * The model goose's router picked for the latest reply, or null when that reply was
 * not routed. The routing log rides only on the first reply of each inference, so look
 * back through the latest turn for it, and trust it only while the replies after it
 * asked for the same model.
 */
export function latestRoutedModel(messages: Message[]): string | null {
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
    const routed = message.metadata.operationLogs
      ?.find((log) => log.startsWith(ROUTING_LOG_PREFIX))
      ?.slice(ROUTING_LOG_PREFIX.length);
    if (routed !== undefined) {
      return routed === requested ? routed : null;
    }
  }
  return null;
}
