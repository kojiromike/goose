import { AppWindow } from 'lucide-react';
import React from 'react';
import type { IntlShape } from 'react-intl';
import { defineMessages, useIntl } from '../i18n';
import type { AgentOwner } from '../acp/sessions';
import { launchHue } from '../utils/instanceTint';

const i18n = defineMessages({
  inInstance: {
    id: 'agentElsewhere.inInstance',
    defaultMessage: 'Live in the goose launched {time}',
  },
  inOtherInstance: {
    id: 'agentElsewhere.inOtherInstance',
    defaultMessage: 'Live in another goose',
  },
});

/** Names the instance the way its own window does: by its launch time. */
export function describeAgentElsewhere(intl: IntlShape, owner: AgentOwner): string {
  if (owner.launchedAt === undefined) return intl.formatMessage(i18n.inOtherInstance);
  const sameDay = new Date(owner.launchedAt).toDateString() === new Date().toDateString();
  const time = intl.formatDate(owner.launchedAt, {
    ...(sameDay ? {} : { weekday: 'short' }),
    hour: 'numeric',
    minute: '2-digit',
  });
  return intl.formatMessage(i18n.inInstance, { time });
}

/**
 * A window icon in the other instance's tint hue, so it matches that window's
 * color. Its shape keeps it apart from the status dots, whose colors a hue can match.
 */
export const AgentElsewhereMarker: React.FC<{ owner: AgentOwner }> = ({ owner }) => {
  const intl = useIntl();
  const label = describeAgentElsewhere(intl, owner);
  const color =
    owner.launchedAt === undefined
      ? 'var(--color-text-tertiary)'
      : `hsl(${launchHue(owner.launchedAt)} 70% 45%)`;
  return (
    <AppWindow
      role="img"
      aria-label={label}
      className="h-3.5 w-3.5 flex-shrink-0"
      style={{ color }}
    >
      <title>{label}</title>
    </AppWindow>
  );
};
