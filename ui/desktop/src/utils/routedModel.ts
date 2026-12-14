import type { Message } from '../types/message';

// The client logs goose's decision operations attach to a reply.
const ROUTED_PREFIX = 'ops_model_routing: model ';
const SUGGESTED_MODEL_PREFIX = 'ops_model_routing: suggests model ';
const SUGGESTED_EFFORT_PREFIX = 'ops_auto_effort: suggests thinking ';

export interface LatestDecisions {
  // The model routing picked, and whether the reply ran on it or it was only suggested.
  model: { name: string; applied: boolean } | null;
  // The thinking effort automatic effort only suggested; an applied one shows in the effort label.
  suggestedEffort: string | null;
}

function startsPrompt(message: Message): boolean {
  return (
    message.role === 'user' &&
    message.metadata.userVisible &&
    message.content.some((content) => content.type === 'text')
  );
}

function valueAfter(logs: string[] | undefined, prefix: string): string | undefined {
  return logs?.find((log) => log.startsWith(prefix))?.slice(prefix.length);
}

/**
 * What goose's decision model decided for the latest reply, or null when it decided
 * nothing. Decision logs ride only on the first reply of each inference, so look back
 * through the latest turn for them. An applied route counts only while the replies
 * after it asked for that same model.
 */
export function latestDecisions(messages: Message[]): LatestDecisions | null {
  let requested: string | null = null;
  let model: LatestDecisions['model'] | undefined;
  let suggestedEffort: string | undefined;
  for (let i = messages.length - 1; i >= 0; i--) {
    const message = messages[i];
    if (startsPrompt(message)) {
      break;
    }
    const inference = message.metadata.inference;
    if (message.role !== 'assistant' || !inference) {
      continue;
    }
    if (requested === null) {
      requested = inference.requestedModel;
    } else if (inference.requestedModel !== requested) {
      model ??= null;
    }
    const logs = message.metadata.operationLogs;
    suggestedEffort ??= valueAfter(logs, SUGGESTED_EFFORT_PREFIX);
    if (model === undefined) {
      const suggested = valueAfter(logs, SUGGESTED_MODEL_PREFIX);
      const routed = valueAfter(logs, ROUTED_PREFIX);
      if (suggested !== undefined) {
        model = { name: suggested, applied: false };
      } else if (routed !== undefined) {
        model = routed === requested ? { name: routed, applied: true } : null;
      }
    }
  }
  if (!model && !suggestedEffort) {
    return null;
  }
  return { model: model ?? null, suggestedEffort: suggestedEffort ?? null };
}
