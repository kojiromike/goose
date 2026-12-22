import { AlertCircle, AlertTriangle, BellOff, Hand, Hourglass, Loader2 } from 'lucide-react';
import React from 'react';
import type { IntlShape } from 'react-intl';
import { defineMessages, useIntl } from '../i18n';
import type { SessionActivity } from '../utils/sessionActivity';
import type { SessionSnooze } from '../utils/sessionSnooze';

const i18n = defineMessages({
  handRaised: {
    id: 'sessionIndicators.handRaised',
    defaultMessage: 'Wants you to look here',
  },
  handRaisedWithReason: {
    id: 'sessionIndicators.handRaisedWithReason',
    defaultMessage: 'Wants you to look here: {reason}',
  },
  working: {
    id: 'sessionIndicators.working',
    defaultMessage: 'Working',
  },
  workingInBackground: {
    id: 'sessionIndicators.workingInBackground',
    defaultMessage:
      '{count, plural, =0 {Working in the background} one {Working in the background (# background command)} other {Working in the background (# background commands)}}',
  },
  watching: {
    id: 'sessionIndicators.watching',
    defaultMessage: '{more, plural, =0 {Waiting: {what}} other {Waiting: {what} (+# more)}}',
  },
  watchingUnlabeled: {
    id: 'sessionIndicators.watchingUnlabeled',
    defaultMessage:
      '{count, plural, one {Waiting on a background check} other {Waiting on # background checks}}',
  },
  needsApproval: {
    id: 'sessionIndicators.needsApproval',
    defaultMessage: 'Needs your approval',
  },
  waitingForYou: {
    id: 'sessionIndicators.waitingForYou',
    defaultMessage: 'Waiting for you',
  },
  waitingForYouUnread: {
    id: 'sessionIndicators.waitingForYouUnread',
    defaultMessage: 'Waiting for you (new reply)',
  },
  stalled: {
    id: 'sessionIndicators.stalled',
    defaultMessage: 'Stuck: no progress for {minutes, plural, one {# minute} other {# minutes}}',
  },
  exited: {
    id: 'sessionIndicators.exited',
    defaultMessage: 'Stuck: the agent process exited',
  },
  failed: {
    id: 'sessionIndicators.failed',
    defaultMessage: 'Last turn failed',
  },
  failing: {
    id: 'sessionIndicators.failing',
    defaultMessage: 'Stuck: {count} turns failed in a row',
  },
  withError: {
    id: 'sessionIndicators.withError',
    defaultMessage: '{label}: {error}',
  },
  idle: {
    id: 'sessionIndicators.idle',
    defaultMessage: 'Idle',
  },
  snoozed: {
    id: 'sessionIndicators.snoozed',
    defaultMessage: 'Snoozed until there is new activity',
  },
  snoozedUntil: {
    id: 'sessionIndicators.snoozedUntil',
    defaultMessage: 'Snoozed until {time} or new activity',
  },
  snoozedUntilRestart: {
    id: 'sessionIndicators.snoozedUntilRestart',
    defaultMessage: 'Snoozed until Goose restarts or there is new activity',
  },
});

/**
 * Snoozing quiets a session that is only waiting for the user, or that was
 * already stuck when the user snoozed it. One that needs approval, or got stuck
 * while snoozed, keeps its marker so the user still sees what is wrong.
 */
function showsSnoozed(
  activity: SessionActivity,
  snooze: SessionSnooze | undefined
): snooze is SessionSnooze {
  if (snooze === undefined) return false;
  if (activity.state === 'stuck') return snooze.stuck === true;
  return (
    activity.reason === 'turnEnded' || activity.reason === 'watching' || activity.reason === 'none'
  );
}

/** "Wait in the background for PR 665 to merge" says it waits; keep what on. */
const LEADING_WAIT =
  /^(?:wait(?:ing)?|watch(?:ing)?|poll(?:ing)?)(?:\s+in\s+(?:the\s+)?background)?(?:\s+(?:for|until|on))?\s+/i;

export function describeWaitTarget(label: string): string {
  const target = label.replace(LEADING_WAIT, '');
  return target === '' ? label : target;
}

/** A wake time: the time alone when it is today, with the weekday otherwise. */
export function formatWakeTime(intl: IntlShape, until: number, now: number): string {
  const sameDay = new Date(until).toDateString() === new Date(now).toDateString();
  return intl.formatDate(until, {
    ...(sameDay ? {} : { weekday: 'short' }),
    hour: 'numeric',
    minute: '2-digit',
  });
}

function describeSnooze(intl: IntlShape, snooze: SessionSnooze, now: number): string {
  if (snooze.launch !== undefined) return intl.formatMessage(i18n.snoozedUntilRestart);
  if (snooze.until === undefined) return intl.formatMessage(i18n.snoozed);
  return intl.formatMessage(i18n.snoozedUntil, { time: formatWakeTime(intl, snooze.until, now) });
}

const MAX_ERROR_LENGTH = 160;

function truncate(text: string): string {
  return text.length > MAX_ERROR_LENGTH ? `${text.slice(0, MAX_ERROR_LENGTH - 1)}…` : text;
}

/** A one-line description of what the session is doing, for labels and tooltips. */
export function describeSessionActivity(
  intl: IntlShape,
  activity: SessionActivity,
  now: number,
  snooze?: SessionSnooze
): string {
  if (showsSnoozed(activity, snooze)) return describeSnooze(intl, snooze, now);
  switch (activity.reason) {
    case 'handRaised':
      return activity.handReason
        ? intl.formatMessage(i18n.handRaisedWithReason, { reason: truncate(activity.handReason) })
        : intl.formatMessage(i18n.handRaised);
    case 'turn':
      return intl.formatMessage(i18n.working);
    case 'background':
      return intl.formatMessage(i18n.workingInBackground, {
        count: activity.backgroundTasks ?? 0,
      });
    case 'watching': {
      const count = activity.backgroundTasks ?? 1;
      return activity.waitLabel
        ? intl.formatMessage(i18n.watching, {
            what: describeWaitTarget(activity.waitLabel),
            more: Math.max(0, count - 1),
          })
        : intl.formatMessage(i18n.watchingUnlabeled, { count });
    }
    case 'approval':
      return intl.formatMessage(i18n.needsApproval);
    case 'turnEnded':
      return intl.formatMessage(activity.unread ? i18n.waitingForYouUnread : i18n.waitingForYou);
    case 'stalled':
      return intl.formatMessage(i18n.stalled, {
        minutes: Math.max(1, Math.floor((now - (activity.since ?? now)) / 60_000)),
      });
    case 'exited':
      return intl.formatMessage(i18n.exited);
    case 'failed':
    case 'failing': {
      const label =
        activity.reason === 'failing'
          ? intl.formatMessage(i18n.failing, { count: activity.failedTurns ?? 2 })
          : intl.formatMessage(i18n.failed);
      return activity.error
        ? intl.formatMessage(i18n.withError, { label, error: truncate(activity.error) })
        : label;
    }
    case 'none':
      return intl.formatMessage(i18n.idle);
  }
}

interface SessionIndicatorsProps {
  activity: SessionActivity;
  now: number;
  snooze?: SessionSnooze;
}

/**
 * One marker per session state: a blinking hand when its agent asked the user
 * to look at it in particular, a blue spinner while it works, a slower amber
 * one while the work is in the background, an hourglass when all it has
 * running is a wait, amber when it needs the user, red when it is stuck,
 * nothing when idle, and a muted bell when the user snoozed it.
 */
export const SessionIndicators = React.memo<SessionIndicatorsProps>(({ activity, now, snooze }) => {
  const intl = useIntl();
  const label = describeSessionActivity(intl, activity, now, snooze);

  const marker = (() => {
    if (showsSnoozed(activity, snooze)) {
      return <BellOff className="w-3 h-3 text-text-tertiary" aria-label={label} />;
    }
    switch (activity.reason) {
      case 'handRaised':
        return (
          <Hand
            className="w-4 h-4 text-amber-500 fill-amber-500/30 raised-hand-blink"
            aria-label={label}
          />
        );
      case 'turn':
        return <Loader2 className="w-3 h-3 text-blue-500 animate-spin" aria-label={label} />;
      case 'background':
        return (
          <Loader2
            className="w-3 h-3 text-amber-500 animate-spin [animation-duration:2.5s]"
            aria-label={label}
          />
        );
      case 'watching':
        return (
          <Hourglass
            className={`w-3 h-3 ${activity.unread ? 'text-amber-500' : 'text-amber-500/60'}`}
            aria-label={label}
          />
        );
      case 'approval':
        return <Hand className="w-3.5 h-3.5 text-amber-500" aria-label={label} />;
      case 'turnEnded':
        return activity.unread ? (
          <div className="w-2 h-2 bg-amber-500 rounded-full" aria-label={label} />
        ) : (
          <div className="w-2 h-2 rounded-full border border-amber-500/70" aria-label={label} />
        );
      case 'stalled':
      case 'exited':
        return <AlertTriangle className="w-3.5 h-3.5 text-red-500" aria-label={label} />;
      case 'failed':
      case 'failing':
        return <AlertCircle className="w-3.5 h-3.5 text-red-500" aria-label={label} />;
      case 'none':
        return null;
    }
  })();

  if (!marker) return null;
  return (
    <div className="flex items-center gap-1" data-session-state={activity.state}>
      {marker}
    </div>
  );
});

SessionIndicators.displayName = 'SessionIndicators';
