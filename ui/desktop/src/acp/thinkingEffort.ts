/** The thinking effort a session is currently running at, as the server reports it. */
export interface SessionThinkingEffort {
  value: string;
  label: string;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

/**
 * Read the `thinking_effort` select from an ACP config-options payload. The server
 * sends it on session setup and on every config update, for goose-managed and
 * harness-managed (claude-acp) providers alike. Returns `undefined` when the payload
 * carries no such option, so callers can tell "unchanged" from "none".
 */
export function extractThinkingEffort(configOptions: unknown): SessionThinkingEffort | undefined {
  if (!Array.isArray(configOptions)) {
    return undefined;
  }

  for (const option of configOptions) {
    if (!isRecord(option) || option.id !== 'thinking_effort') {
      continue;
    }
    const current = option.currentValue;
    if (typeof current !== 'string' || current === '') {
      return undefined;
    }

    // Options are either flat or grouped; look in both for the display name.
    const choices = Array.isArray(option.options) ? option.options : [];
    const flat = choices.flatMap((choice) =>
      isRecord(choice) && Array.isArray(choice.options) ? choice.options : [choice]
    );
    const match = flat.find((choice) => isRecord(choice) && choice.value === current);
    const label = isRecord(match) && typeof match.name === 'string' ? match.name : current;
    return { value: current, label };
  }

  return undefined;
}
