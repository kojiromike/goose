import type { IntlShape } from 'react-intl';
import { defineMessages } from '../i18n';
import {
  snoozePresets,
  statusAwaitsRelaunch,
  suggestedWakeTime,
  type SnoozePresetKey,
  type SnoozeWake,
} from '../utils/sessionSnooze';
import { formatWakeTime } from './SessionIndicators';

const i18n = defineMessages({
  suggested: {
    id: 'snoozeChoices.suggested',
    defaultMessage: "Until {time} (session's check-back)",
  },
  suggestedRestart: {
    id: 'snoozeChoices.suggestedRestart',
    defaultMessage: "Until Goose restarts (session's check-back)",
  },
  untilActivity: {
    id: 'snoozeChoices.untilActivity',
    defaultMessage: 'Until new activity',
  },
  untilRestart: {
    id: 'snoozeChoices.untilRestart',
    defaultMessage: 'Until Goose restarts',
  },
  tenMinutes: {
    id: 'snoozeChoices.tenMinutes',
    defaultMessage: 'For 10 minutes ({time})',
  },
  thirtyMinutes: {
    id: 'snoozeChoices.thirtyMinutes',
    defaultMessage: 'For 30 minutes ({time})',
  },
  oneHour: {
    id: 'snoozeChoices.oneHour',
    defaultMessage: 'For 1 hour ({time})',
  },
  threeHours: {
    id: 'snoozeChoices.threeHours',
    defaultMessage: 'For 3 hours ({time})',
  },
  tomorrow: {
    id: 'snoozeChoices.tomorrow',
    defaultMessage: 'Until tomorrow ({time})',
  },
  monday: {
    id: 'snoozeChoices.monday',
    defaultMessage: 'Until Monday ({time})',
  },
});

const PRESET_MESSAGES: Record<SnoozePresetKey, (typeof i18n)[keyof typeof i18n]> = {
  tenMinutes: i18n.tenMinutes,
  thirtyMinutes: i18n.thirtyMinutes,
  oneHour: i18n.oneHour,
  threeHours: i18n.threeHours,
  tomorrow: i18n.tomorrow,
  monday: i18n.monday,
};

export interface SnoozeChoice extends SnoozeWake {
  key: SnoozePresetKey | 'untilActivity' | 'untilRestart' | 'suggested';
  label: string;
}

/** The parts of a session that carry the agent's own check-back time. */
export interface SnoozeSuggestionSource {
  lastStatusLine?: string;
  lastMessageAt?: string;
}

/**
 * The snooze the agent's closing status line asks for: its check-back time,
 * or else a Goose restart when it waits on the user relaunching the app.
 */
export function suggestedSnooze(
  intl: IntlShape,
  now = Date.now(),
  session?: SnoozeSuggestionSource
): SnoozeChoice | undefined {
  const until = suggestedWakeTime(session?.lastStatusLine, session?.lastMessageAt, now);
  if (until !== undefined) {
    return {
      key: 'suggested',
      until,
      label: intl.formatMessage(i18n.suggested, { time: formatWakeTime(intl, until, now) }),
    };
  }
  if (statusAwaitsRelaunch(session?.lastStatusLine)) {
    return {
      key: 'suggested',
      untilRestart: true,
      label: intl.formatMessage(i18n.suggestedRestart),
    };
  }
  return undefined;
}

/**
 * What a session can be snoozed until, as offered in menus. When the agent's
 * closing status line names a check-back time or asks for a relaunch, that
 * comes first, so the default choice is the one the agent asked for.
 */
export function snoozeChoices(
  intl: IntlShape,
  now = Date.now(),
  session?: SnoozeSuggestionSource
): SnoozeChoice[] {
  const suggested = suggestedSnooze(intl, now, session);
  return [
    ...(suggested === undefined ? [] : [suggested]),
    { key: 'untilActivity', label: intl.formatMessage(i18n.untilActivity) },
    ...(suggested?.untilRestart
      ? []
      : [
          {
            key: 'untilRestart' as const,
            untilRestart: true,
            label: intl.formatMessage(i18n.untilRestart),
          },
        ]),
    ...snoozePresets(now).map(({ key, until }) => ({
      key,
      until,
      label: intl.formatMessage(PRESET_MESSAGES[key], { time: formatWakeTime(intl, until, now) }),
    })),
  ];
}
