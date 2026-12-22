import { describe, expect, it } from 'vitest';
import {
  EMPTY_SELECTION,
  addToSelection,
  archiveEach,
  extendSelection,
  pruneSelection,
  toggleSelected,
} from './sessionSelection';

const order = ['a', 'b', 'c', 'd', 'e'];

describe('toggleSelected', () => {
  it('adds and removes a chat and moves the anchor to it', () => {
    const one = toggleSelected(EMPTY_SELECTION, 'b');
    expect([...one.ids]).toEqual(['b']);
    expect(one.anchor).toBe('b');
    const none = toggleSelected(one, 'b');
    expect(none.ids.size).toBe(0);
    expect(none.anchor).toBe('b');
  });
});

describe('extendSelection', () => {
  it('selects the range from the anchor in either direction', () => {
    const down = extendSelection(toggleSelected(EMPTY_SELECTION, 'b'), 'd', order);
    expect([...down.ids].sort()).toEqual(['b', 'c', 'd']);
    expect(down.anchor).toBe('b');
    const up = extendSelection(toggleSelected(EMPTY_SELECTION, 'd'), 'a', order);
    expect([...up.ids].sort()).toEqual(['a', 'b', 'c', 'd']);
  });

  it('keeps what was already selected', () => {
    const start = toggleSelected(toggleSelected(EMPTY_SELECTION, 'e'), 'a');
    expect([...extendSelection(start, 'b', order).ids].sort()).toEqual(['a', 'b', 'e']);
  });

  it('selects just the clicked chat when the anchor is not in view', () => {
    const gone = toggleSelected(EMPTY_SELECTION, 'zzz');
    const next = extendSelection(gone, 'c', order);
    expect([...next.ids].sort()).toEqual(['c', 'zzz']);
    expect(next.anchor).toBe('c');
    expect([...extendSelection(EMPTY_SELECTION, 'c', order).ids]).toEqual(['c']);
  });
});

describe('addToSelection and pruneSelection', () => {
  it('adds many and drops the ones that left', () => {
    const many = addToSelection(EMPTY_SELECTION, ['a', 'c', 'x']);
    expect(many.ids.size).toBe(3);
    const pruned = pruneSelection(many, new Set(order));
    expect([...pruned.ids].sort()).toEqual(['a', 'c']);
    expect(pruneSelection(pruned, new Set(order))).toBe(pruned);
  });
});

describe('archiveEach', () => {
  it('archives everything, reports failures, and caps concurrency', async () => {
    let running = 0;
    let peak = 0;
    const ids = Array.from({ length: 10 }, (_, i) => `s${i}`);
    const result = await archiveEach(
      ids,
      async (id) => {
        running++;
        peak = Math.max(peak, running);
        await new Promise((resolve) => setTimeout(resolve, 1));
        running--;
        if (id === 's3') throw new Error('nope');
      },
      3
    );
    expect(peak).toBe(3);
    expect(result.archived.sort()).toEqual(ids.filter((id) => id !== 's3').sort());
    expect(result.failed.map(({ sessionId }) => sessionId)).toEqual(['s3']);
  });

  it('does nothing for no chats', async () => {
    expect(await archiveEach([], async () => undefined)).toEqual({ archived: [], failed: [] });
  });
});
