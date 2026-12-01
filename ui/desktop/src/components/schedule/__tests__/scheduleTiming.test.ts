import { describe, expect, it } from 'vitest';
import type { ScheduledJobDto } from '@aaif/goose-acp-client';
import { describeScheduleTiming, isOneTimeSchedule } from '../scheduleTiming';

const job = (fields: Partial<ScheduledJobDto>): ScheduledJobDto => ({
  id: 'job',
  source: 'job.yaml',
  cron: '',
  currentlyRunning: false,
  paused: false,
  ...fields,
});

describe('scheduleTiming', () => {
  it('describes a one-time job by its run time', () => {
    const once = job({ runAt: '2026-12-07T14:00:00+00:00' });
    expect(isOneTimeSchedule(once)).toBe(true);
    expect(describeScheduleTiming(once, (date) => `Once at ${date}`)).toMatch(/^Once at .*2026/);
  });

  it('describes a recurring job by its cron', () => {
    const recurring = job({ cron: '0 0 9 * * *' });
    expect(isOneTimeSchedule(recurring)).toBe(false);
    expect(describeScheduleTiming(recurring, () => 'unused')).toBe('At 09:00 AM');
  });
});
