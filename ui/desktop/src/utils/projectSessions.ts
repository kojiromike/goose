import type { SessionListItem } from '../acp/sessions';

export interface ProjectGroup {
  path: string;
  label: string;
  sessions: SessionListItem[];
}

function createdAtMs(session: SessionListItem): number {
  const parsed = Date.parse(session.createdAt);
  return Number.isNaN(parsed) ? 0 : parsed;
}

/**
 * Sidebar order: newest chat first, by when it was created. Activity never
 * moves a row, so a chat stays where the user last saw it; ranking by what
 * needs attention is the switcher's job. Ties fall back to the id so equal
 * timestamps cannot swap places between refreshes.
 */
export function compareNewestCreatedFirst(a: SessionListItem, b: SessionListItem): number {
  return createdAtMs(b) - createdAtMs(a) || b.id.localeCompare(a.id);
}

const UNKNOWN_PROJECT_LABEL = 'Unknown';

export function normalizeProjectPath(workingDir: string): string {
  const normalized = workingDir.trim();
  if (!normalized) {
    return '';
  }

  const withoutTrailingSeparators = normalized.replace(/[\\/]+$/, '');
  return withoutTrailingSeparators || normalized;
}

export function getProjectLabel(workingDir: string): string {
  const normalized = workingDir.trim();
  if (!normalized) {
    return UNKNOWN_PROJECT_LABEL;
  }

  const withoutTrailingSeparators = normalizeProjectPath(workingDir);
  if (!withoutTrailingSeparators) {
    return normalized;
  }

  const parts = withoutTrailingSeparators.split(/[\\/]+/);
  return parts[parts.length - 1] || normalized;
}

export function groupSessionsByProject(sessions: SessionListItem[]): ProjectGroup[] {
  const groups = new Map<string, SessionListItem[]>();

  for (const session of sessions) {
    const path = normalizeProjectPath(session.workingDir);
    const existing = groups.get(path);
    if (existing) {
      existing.push(session);
    } else {
      groups.set(path, [session]);
    }
  }

  const baseGroups = Array.from(groups.entries()).map(([path, projectSessions]) => {
    return {
      path,
      label: getProjectLabel(path),
      sessions: [...projectSessions].sort(compareNewestCreatedFirst),
    };
  });

  const labelCounts = baseGroups.reduce((counts, group) => {
    counts.set(group.label, (counts.get(group.label) ?? 0) + 1);
    return counts;
  }, new Map<string, number>());

  return (
    baseGroups
      .map((group) => ({
        ...group,
        label:
          (labelCounts.get(group.label) ?? 0) > 1
            ? getDisambiguatedProjectLabel(group.path)
            : group.label,
      }))
      // A project sits where its newest chat puts it, so it moves only when a
      // chat is started in it, never because one of its chats is busy.
      .sort((a, b) => compareNewestCreatedFirst(a.sessions[0], b.sessions[0]))
  );
}

function getDisambiguatedProjectLabel(workingDir: string): string {
  const withoutTrailingSeparators = normalizeProjectPath(workingDir);
  if (!withoutTrailingSeparators) {
    return UNKNOWN_PROJECT_LABEL;
  }
  const parts = withoutTrailingSeparators.split(/[\\/]+/).filter(Boolean);
  if (parts.length >= 2) {
    return `${parts[parts.length - 2]}/${parts[parts.length - 1]}`;
  }

  return getProjectLabel(workingDir);
}
