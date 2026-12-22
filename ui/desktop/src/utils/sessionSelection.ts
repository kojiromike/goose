/** Sidebar multi-select: ⌘/Ctrl-click toggles a chat, Shift-click extends from the anchor. */
export interface SessionSelection {
  ids: ReadonlySet<string>;
  /** The last chat clicked without Shift, which a Shift-click extends from. */
  anchor: string | undefined;
}

export const EMPTY_SELECTION: SessionSelection = { ids: new Set(), anchor: undefined };

export function toggleSelected(selection: SessionSelection, sessionId: string): SessionSelection {
  const ids = new Set(selection.ids);
  if (ids.has(sessionId)) {
    ids.delete(sessionId);
  } else {
    ids.add(sessionId);
  }
  return { ids, anchor: sessionId };
}

/**
 * Add every chat between the anchor and `sessionId`, in sidebar order. With no
 * anchor in view (none yet, or its row has since gone), select just this one.
 */
export function extendSelection(
  selection: SessionSelection,
  sessionId: string,
  orderedIds: readonly string[]
): SessionSelection {
  const from = selection.anchor === undefined ? -1 : orderedIds.indexOf(selection.anchor);
  const to = orderedIds.indexOf(sessionId);
  const ids = new Set(selection.ids);
  if (from === -1 || to === -1) {
    ids.add(sessionId);
    return { ids, anchor: sessionId };
  }
  const [start, end] = from <= to ? [from, to] : [to, from];
  for (const id of orderedIds.slice(start, end + 1)) ids.add(id);
  return { ids, anchor: selection.anchor };
}

export function addToSelection(
  selection: SessionSelection,
  sessionIds: Iterable<string>
): SessionSelection {
  const ids = new Set(selection.ids);
  for (const id of sessionIds) ids.add(id);
  return { ids, anchor: selection.anchor };
}

/** Drop chats that left the sidebar, so the count matches what can be archived. */
export function pruneSelection(
  selection: SessionSelection,
  knownIds: ReadonlySet<string>
): SessionSelection {
  const ids = [...selection.ids].filter((id) => knownIds.has(id));
  if (ids.length === selection.ids.size) return selection;
  return { ids: new Set(ids), anchor: selection.anchor };
}

export interface BulkArchiveResult {
  archived: string[];
  failed: { sessionId: string; error: unknown }[];
}

/**
 * Archive each chat, a few at a time: every archive also tears down that chat's
 * agent, and sixty at once would spawn sixty teardowns against one server.
 */
export async function archiveEach(
  sessionIds: readonly string[],
  archive: (sessionId: string) => Promise<void>,
  concurrency = 4
): Promise<BulkArchiveResult> {
  const result: BulkArchiveResult = { archived: [], failed: [] };
  let next = 0;
  const worker = async () => {
    while (next < sessionIds.length) {
      const sessionId = sessionIds[next++];
      try {
        await archive(sessionId);
      } catch (error) {
        result.failed.push({ sessionId, error });
        continue;
      }
      result.archived.push(sessionId);
    }
  };
  await Promise.all(Array.from({ length: Math.min(concurrency, sessionIds.length) }, worker));
  return result;
}
