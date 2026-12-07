import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, renderHook } from '@testing-library/react';
import { useNow } from './useNow';

describe('useNow', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date(2026, 11, 7, 13, 11, 45));
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('updates exactly at the next minute boundary, then every minute', () => {
    const { result } = renderHook(() => useNow());
    expect(result.current.getMinutes()).toBe(11);

    act(() => vi.advanceTimersByTime(14_999));
    expect(result.current.getMinutes()).toBe(11);

    act(() => vi.advanceTimersByTime(1));
    expect(result.current.getMinutes()).toBe(12);

    act(() => vi.advanceTimersByTime(60_000));
    expect(result.current.getMinutes()).toBe(13);
  });
});
