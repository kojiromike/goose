import type { ScheduledJobDto } from '@aaif/goose-acp-client';
import cronstrue from 'cronstrue';
import { formatToLocalDateWithTimezone } from '../../utils/date';

export function isOneTimeSchedule(job: ScheduledJobDto): boolean {
  return Boolean(job.runAt);
}

export function describeScheduleTiming(
  job: ScheduledJobDto,
  formatOnce: (date: string) => string
): string {
  if (job.runAt) {
    return formatOnce(formatToLocalDateWithTimezone(job.runAt));
  }
  try {
    return cronstrue.toString(job.cron);
  } catch {
    return job.cron;
  }
}
