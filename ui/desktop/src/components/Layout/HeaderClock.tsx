import { useIntl } from '../../i18n';
import { useNow } from '../../hooks/useNow';
import { formatClockDisplay } from '../../utils/timeUtils';
import { cn } from '../../utils';

/** A small clock for the window header, so the time is visible on every screen. */
export function HeaderClock({ className }: { className?: string }) {
  const intl = useIntl();
  const now = useNow();
  const { time, meridiem } = formatClockDisplay(now);

  return (
    <time
      dateTime={now.toISOString()}
      title={intl.formatDate(now, { dateStyle: 'full' })}
      className={cn(
        'select-none whitespace-nowrap text-xs tabular-nums text-text-secondary',
        className
      )}
    >
      {meridiem ? `${time} ${meridiem}` : time}
    </time>
  );
}
