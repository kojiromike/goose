import { useEffect, useState } from 'react';

/**
 * The current time, refreshed at the start of every minute.
 *
 * Each tick is scheduled for the next minute boundary rather than on a fixed
 * interval, so a clock built on it never lags the system clock by more than
 * a timer's jitter, and never drifts after the machine sleeps.
 */
export function useNow(): Date {
  const [now, setNow] = useState(() => new Date());

  useEffect(() => {
    const msToNextMinute = 60_000 - (now.getTime() % 60_000);
    const timeout = setTimeout(() => setNow(new Date()), msToNextMinute);
    return () => clearTimeout(timeout);
  }, [now]);

  return now;
}
