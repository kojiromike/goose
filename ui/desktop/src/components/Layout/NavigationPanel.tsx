import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useLocation } from 'react-router';
import {
  AppWindow,
  Archive,
  ArchiveRestore,
  AudioLines,
  ChevronDown,
  ChevronRight,
  MessageSquarePlus,
  Bell,
  BellOff,
  Copy,
  Hand,
  MoreHorizontal,
  Pencil,
  Power,
  Sparkles,
  X,
  Trash2,
} from 'lucide-react';
import { motion } from 'framer-motion';
import { toast } from 'react-toastify';
import type { IntlShape } from 'react-intl';
import { useNavigationContext } from './NavigationContext';
import { useConfig } from '../ConfigContext';
import { useNavigationSessions } from '../../hooks/useNavigationSessions';
import {
  isSessionBusy,
  useSessionBusy,
  useSessionBusyElsewhere,
} from '../../hooks/useSessionBusyElsewhere';
import { dispatchSessionLifecycleEvent } from '../../sessionLifecycleBridge';
import {
  NAV_ITEMS,
  SETTINGS_NAV_ITEM,
  getNavItemLabel,
  type NavItem,
} from '../../hooks/useNavigationItems';
import { AppEvents } from '../../constants/events';
import { InlineEditText } from '../common/InlineEditText';
import { describeSessionActivity, formatWakeTime, SessionIndicators } from '../SessionIndicators';
import { AgentElsewhereMarker, describeAgentElsewhere } from '../AgentElsewhereMarker';
import { SessionSwitcher } from '../SessionSwitcher';
import { useKeyboardShortcuts } from '../../hooks/useKeyboardShortcuts';
import { formatShortcutCompact } from '../settings/keyboard/KeyboardShortcutsSection';
import type { KeyboardShortcuts } from '../../utils/settings';
import { useFrozenWhile } from '../../hooks/useFrozenWhile';
import {
  EMPTY_SELECTION,
  addToSelection,
  archiveEach,
  extendSelection,
  pruneSelection,
  toggleSelected,
  type SessionSelection,
} from '../../utils/sessionSelection';
import { matchesAccelerator } from '../../utils/acceleratorMatch';
import {
  adjacentSessionId,
  noteSessionOpened,
  rankSwitcherEntries,
} from '../../utils/sessionSwitcher';
import {
  acpArchiveSession,
  acpGetSessionListItem,
  acpUnarchiveSession,
  acpCloseSession,
  acpDeleteSession,
  acpRenameSession,
  acpRetitleSession,
  type SessionListItem,
} from '../../acp/sessions';
import type { LiveSession } from '../../acp/liveSessions';
import { Tooltip, TooltipContent, TooltipTrigger } from '../ui/Tooltip';
import { formatMessageTimestamp } from '../../utils/timeUtils';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
  DropdownMenuTrigger,
} from '../ui/dropdown-menu';
import { snoozeChoices, suggestedSnooze } from '../snoozeChoices';
import { ConfirmationModal } from '../ui/ConfirmationModal';
import { errorMessage } from '../../utils/conversionUtils';
import {
  isSessionUnread,
  loadLastViewedMap,
  markSessionViewed,
  syncLastViewedMap,
  type LastViewedMap,
} from '../../utils/sessionUnread';
import {
  isSessionSnoozed,
  loadSnoozedMap,
  pruneSnoozedMap,
  snoozeSession,
  unsnoozeSession,
  type SessionSnooze,
  type SnoozeWake,
  type SnoozedMap,
} from '../../utils/sessionSnooze';
import { cn } from '../../utils';
import type { ProjectGroup } from '../../utils/projectSessions';
import { loadTrialsExpanded, saveTrialsExpanded, type TrialGroup } from '../../utils/trialSessions';
import { defineMessages, useIntl } from '../../i18n';
import {
  deriveSessionActivity,
  logStuckTransition,
  unseenRaisedHand,
  type LocalStreamState,
  type RaisedHandSignal,
} from '../../utils/sessionActivity';

type StreamState = LocalStreamState;

const LIVE_REFRESH_INTERVAL_MS = 5000;

/** Freezes the chat list's order until the returned release is called. */
type HoldLayout = () => () => void;

interface SessionStatus {
  streamState: StreamState;
  hasUnreadActivity: boolean;
}

const i18n = defineMessages({
  chats: {
    id: 'navigationPanel.chats',
    defaultMessage: 'Chats',
  },
  trials: {
    id: 'navigationPanel.trials',
    defaultMessage: 'Trials ({count})',
  },
  trialsHint: {
    id: 'navigationPanel.trialsHint',
    defaultMessage: 'Sessions that belong to an experiment, such as a model comparison',
  },
  noChats: {
    id: 'navigationPanel.noChats',
    defaultMessage: 'No recent chats',
  },
  loadingChats: {
    id: 'navigationPanel.loadingChats',
    defaultMessage: 'Loading chats…',
  },
  untitledSession: {
    id: 'navigationPanel.untitledSession',
    defaultMessage: 'Untitled session',
  },
  metaModel: {
    id: 'navigationPanel.metaModel',
    defaultMessage: 'Model',
  },
  metaDirectory: {
    id: 'navigationPanel.metaDirectory',
    defaultMessage: 'Directory',
  },
  metaStatus: {
    id: 'navigationPanel.metaStatus',
    defaultMessage: 'Status',
  },
  metaCreated: {
    id: 'navigationPanel.metaCreated',
    defaultMessage: 'Created',
  },
  metaUpdated: {
    id: 'navigationPanel.metaUpdated',
    defaultMessage: 'Updated',
  },
  metaSessionId: {
    id: 'navigationPanel.metaSessionId',
    defaultMessage: 'Session',
  },
  copySessionId: {
    id: 'navigationPanel.copySessionId',
    defaultMessage: 'Copy session ID',
  },
  copySessionIdSuccess: {
    id: 'navigationPanel.copySessionIdSuccess',
    defaultMessage: 'Copied session ID {id}',
  },
  copySessionIdFailed: {
    id: 'navigationPanel.copySessionIdFailed',
    defaultMessage: 'Failed to copy session ID: {error}',
  },
  sessionActions: {
    id: 'navigationPanel.sessionActions',
    defaultMessage: 'Session actions',
  },
  rename: {
    id: 'navigationPanel.rename',
    defaultMessage: 'Rename',
  },
  retitle: {
    id: 'navigationPanel.retitle',
    defaultMessage: 'Retitle',
  },
  retitleFailed: {
    id: 'navigationPanel.retitleFailed',
    defaultMessage: 'Failed to retitle session: {error}',
  },
  archive: {
    id: 'navigationPanel.archive',
    defaultMessage: 'Archive',
  },
  snooze: {
    id: 'navigationPanel.snooze',
    defaultMessage: 'Snooze',
  },
  unsnooze: {
    id: 'navigationPanel.unsnooze',
    defaultMessage: 'Unsnooze',
  },
  delete: {
    id: 'navigationPanel.delete',
    defaultMessage: 'Delete',
  },
  archiveSuccess: {
    id: 'navigationPanel.archiveSuccess',
    defaultMessage: 'Archived “{name}”',
  },
  archiveFailed: {
    id: 'navigationPanel.archiveFailed',
    defaultMessage: 'Failed to archive session: {error}',
  },
  archivedMarker: {
    id: 'navigationPanel.archivedMarker',
    defaultMessage: 'Archived, but its agent is still running',
  },
  unarchive: {
    id: 'navigationPanel.unarchive',
    defaultMessage: 'Unarchive',
  },
  unarchiveSuccess: {
    id: 'navigationPanel.unarchiveSuccess',
    defaultMessage: 'Unarchived “{name}”',
  },
  unarchiveFailed: {
    id: 'navigationPanel.unarchiveFailed',
    defaultMessage: 'Failed to unarchive session: {error}',
  },
  deleteTitle: {
    id: 'navigationPanel.deleteTitle',
    defaultMessage: 'Delete chat',
  },
  deleteMessage: {
    id: 'navigationPanel.deleteMessage',
    defaultMessage: 'Are you sure you want to delete “{name}”? This cannot be undone.',
  },
  deleteConfirm: {
    id: 'navigationPanel.deleteConfirm',
    defaultMessage: 'Delete',
  },
  deleteCancel: {
    id: 'navigationPanel.deleteCancel',
    defaultMessage: 'Cancel',
  },
  deleteSuccess: {
    id: 'navigationPanel.deleteSuccess',
    defaultMessage: 'Chat deleted',
  },
  deleteFailed: {
    id: 'navigationPanel.deleteFailed',
    defaultMessage: 'Failed to delete session: {error}',
  },
  endSession: {
    id: 'navigationPanel.endSession',
    defaultMessage: 'End session',
  },
  endSuccess: {
    id: 'navigationPanel.endSuccess',
    defaultMessage: 'Ended “{name}”',
  },
  endFailed: {
    id: 'navigationPanel.endFailed',
    defaultMessage: 'Failed to end session: {error}',
  },
  notLive: {
    id: 'navigationPanel.notLive',
    defaultMessage: '“{name}” has no running agent to end',
  },
  agentElsewhere: {
    id: 'navigationPanel.agentElsewhere',
    defaultMessage:
      '“{name}”: {where}. Opening it here would start a second agent, so switch to that window, or end the chat there first.',
  },
  snoozedUntilCheckBack: {
    id: 'navigationPanel.snoozedUntilCheckBack',
    defaultMessage: 'Snoozed “{name}” until {time}',
  },
  snoozedUntilRestart: {
    id: 'navigationPanel.snoozedUntilRestart',
    defaultMessage: 'Snoozed “{name}” until Goose restarts',
  },
  snoozedUntilActivity: {
    id: 'navigationPanel.snoozedUntilActivity',
    defaultMessage: 'Snoozed “{name}” until new activity',
  },
  snoozedUntilWaitEnds: {
    id: 'navigationPanel.snoozedUntilWaitEnds',
    defaultMessage: 'Snoozed “{name}” until its wait ends',
  },
  noCheckBack: {
    id: 'navigationPanel.noCheckBack',
    defaultMessage: '“{name}” gave no check-back time to snooze to',
  },
  stillBusy: {
    id: 'navigationPanel.stillBusy',
    defaultMessage: '“{name}” is still working; stop it first',
  },
  projectActions: {
    id: 'navigationPanel.projectActions',
    defaultMessage: 'Actions for {project}',
  },
  projectNewChat: {
    id: 'navigationPanel.projectNewChat',
    defaultMessage: 'New chat in this project',
  },
  projectNewChatWindow: {
    id: 'navigationPanel.projectNewChatWindow',
    defaultMessage: 'New chat in this project (new window)',
  },
  selectedCount: {
    id: 'navigationPanel.selectedCount',
    defaultMessage: '{count, plural, one {# chat selected} other {# chats selected}}',
  },
  archiveSelected: {
    id: 'navigationPanel.archiveSelected',
    defaultMessage: 'Archive',
  },
  clearSelection: {
    id: 'navigationPanel.clearSelection',
    defaultMessage: 'Clear selection',
  },
  selectRaisedHands: {
    id: 'navigationPanel.selectRaisedHands',
    defaultMessage:
      '{count, plural, one {Select the chat with a raised hand} other {Select the # chats with raised hands}}',
  },
  selectHint: {
    id: 'navigationPanel.selectHint',
    defaultMessage: '⌘-click to select more, Shift-click for a range, Esc to clear',
  },
  bulkArchived: {
    id: 'navigationPanel.bulkArchived',
    defaultMessage: '{count, plural, one {Archived # chat} other {Archived # chats}}',
  },
  bulkArchiveSkipped: {
    id: 'navigationPanel.bulkArchiveSkipped',
    defaultMessage:
      '{count, plural, one {# chat is still working and stays selected} other {# chats are still working and stay selected}}',
  },
  bulkArchiveFailed: {
    id: 'navigationPanel.bulkArchiveFailed',
    defaultMessage:
      '{count, plural, one {# chat failed to archive and stays selected: {error}} other {# chats failed to archive and stay selected: {error}}}',
  },
  returnToActiveLiveVoice: {
    id: 'liveVoice.returnToActive',
    defaultMessage: 'Return to active Live voice',
  },
});

async function archiveSession(intl: IntlShape, session: SessionListItem): Promise<boolean> {
  try {
    await acpArchiveSession(session.id);
  } catch (error) {
    toast.error(
      intl.formatMessage(i18n.archiveFailed, { error: errorMessage(error, 'Unknown error') })
    );
    return false;
  }
  dispatchSessionLifecycleEvent(AppEvents.SESSION_ARCHIVED, {
    sessionId: session.id,
    archived: true,
  });
  toast.success(intl.formatMessage(i18n.archiveSuccess, { name: session.name }));
  return true;
}

// An archived chat reaches the sidebar only while its agent is still running,
// so this restores it without a trip through Session History.
async function unarchiveSession(intl: IntlShape, session: SessionListItem): Promise<void> {
  try {
    await acpUnarchiveSession(session.id);
  } catch (error) {
    toast.error(
      intl.formatMessage(i18n.unarchiveFailed, { error: errorMessage(error, 'Unknown error') })
    );
    return;
  }
  dispatchSessionLifecycleEvent(AppEvents.SESSION_ARCHIVED, {
    sessionId: session.id,
    archived: false,
  });
  toast.success(intl.formatMessage(i18n.unarchiveSuccess, { name: session.name }));
}

const navItemClass = (active: boolean) =>
  cn(
    'flex flex-row items-center gap-3 outline-none no-drag w-full',
    'rounded-full px-3 py-2 text-sm font-medium transition-colors',
    active
      ? 'bg-background-tertiary text-text-primary'
      : 'text-text-primary hover:bg-background-tertiary/60'
  );

interface NavRowProps {
  item: NavItem;
  active: boolean;
  onClick: () => void;
}

const NavRow: React.FC<NavRowProps> = ({ item, active, onClick }) => {
  const intl = useIntl();
  const Icon = item.icon;
  return (
    <button onClick={onClick} className={navItemClass(active)}>
      <Icon className="w-5 h-5 flex-shrink-0 text-text-secondary" />
      <span className="text-left flex-1 truncate">{getNavItemLabel(item, intl)}</span>
    </button>
  );
};

interface SessionRowProps {
  session: SessionListItem;
  active: boolean;
  isLiveVoiceActive: boolean;
  status: SessionStatus | undefined;
  /** Present when the server is holding an agent open for this session. */
  live: LiveSession | undefined;
  /** Present while the user's snooze holds. */
  snooze: SessionSnooze | undefined;
  /** Present while an agent's request that the user look here is unanswered. */
  raisedHand: RaisedHandSignal | undefined;
  /** In the sidebar's multi-selection, for bulk archive. */
  selected: boolean;
  onSnooze: (wake?: SnoozeWake) => void;
  onUnsnooze: () => void;
  onClick: (event: React.MouseEvent) => void;
  onRenamed: () => void;
  onRequestDelete: (session: SessionListItem) => void;
  onEnded: () => void;
  holdLayout: HoldLayout;
  /** Present on the open chat's row, which the end and archive shortcuts act on. */
  shortcuts?: Pick<KeyboardShortcuts, 'endSession' | 'archiveSession' | 'snoozeSuggested'>;
}

const ShortcutHint: React.FC<{ accelerator: string | null | undefined }> = ({ accelerator }) =>
  accelerator ? (
    <span className="ml-auto pl-4 text-xs text-text-secondary">
      {formatShortcutCompact(accelerator)}
    </span>
  ) : null;

const formatTimestamp = (value?: string): string | null => {
  if (!value) return null;
  const parsed = Date.parse(value);
  if (Number.isNaN(parsed)) return null;
  return formatMessageTimestamp(parsed / 1000);
};

const MetaRow: React.FC<{ label: string; value: string }> = ({ label, value }) => (
  <div className="flex gap-2">
    <span className="text-text-inverse/60 flex-shrink-0">{label}</span>
    <span className="text-right ml-auto break-all">{value}</span>
  </div>
);

interface SessionTooltipContentProps {
  session: SessionListItem;
  statusLabel: string;
}

const SessionTooltipContent: React.FC<SessionTooltipContentProps> = ({ session, statusLabel }) => {
  const intl = useIntl();
  const model = session.modelId
    ? session.providerId
      ? `${session.modelId} (${session.providerId})`
      : session.modelId
    : session.providerId;
  const created = formatTimestamp(session.createdAt);
  const updated = formatTimestamp(session.lastMessageAt ?? session.updatedAt);

  return (
    <div className="flex flex-col gap-1 text-xs">
      <div className="font-medium break-words">
        {session.name || intl.formatMessage(i18n.untitledSession)}
      </div>
      <div className="flex flex-col gap-0.5">
        {model && <MetaRow label={intl.formatMessage(i18n.metaModel)} value={model} />}
        {session.workingDir && (
          <MetaRow label={intl.formatMessage(i18n.metaDirectory)} value={session.workingDir} />
        )}
        <MetaRow label={intl.formatMessage(i18n.metaStatus)} value={statusLabel} />
        {created && <MetaRow label={intl.formatMessage(i18n.metaCreated)} value={created} />}
        {updated && <MetaRow label={intl.formatMessage(i18n.metaUpdated)} value={updated} />}
        <MetaRow label={intl.formatMessage(i18n.metaSessionId)} value={session.id} />
      </div>
    </div>
  );
};

const SessionRow: React.FC<SessionRowProps> = ({
  session,
  active,
  isLiveVoiceActive,
  status,
  live,
  snooze,
  raisedHand,
  selected,
  onSnooze,
  onUnsnooze,
  onClick,
  onRenamed,
  onRequestDelete,
  onEnded,
  holdLayout,
  shortcuts,
}) => {
  const intl = useIntl();
  const [isEditing, setIsEditing] = useState(false);
  const [tooltipOpen, setTooltipOpen] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const holdingLayout = menuOpen || isEditing;
  useEffect(() => (holdingLayout ? holdLayout() : undefined), [holdingLayout, holdLayout]);
  const [editSignal, setEditSignal] = useState(0);
  const [isEnding, setIsEnding] = useState(false);
  const [isRetitling, setIsRetitling] = useState(false);
  const renameRequested = useRef(false);
  const isStreaming = live?.runningTurn ?? false;
  // Archive and delete both drop the loaded agent without cancelling an active
  // run: mid-load the server can re-register the agent afterwards, and
  // streaming or waiting-on-user-input prompts would resume into a session that
  // is gone. Gate all three states — including runs owned by other windows.
  const busyElsewhere = useSessionBusyElsewhere(session.id);
  const isBusy =
    isStreaming ||
    status?.streamState === 'loading' ||
    status?.streamState === 'waiting' ||
    busyElsewhere;
  const isLive = live !== undefined;
  // The panel re-renders on every live-session poll, which keeps `now` fresh
  // enough for the stall and background-age thresholds.
  const now = Date.now();
  const activity = deriveSessionActivity({
    live,
    localStreamState: status?.streamState,
    hasUnread: status?.hasUnreadActivity ?? false,
    now,
    raisedHand,
    statusLine: session.lastStatusLine,
  });
  const statusLabel = describeSessionActivity(intl, activity, now, snooze);
  const localStreamState = status?.streamState;
  const listedActiveRun = session.activeRun;
  useEffect(() => {
    logStuckTransition(session.id, activity, { live, localStreamState, listedActiveRun });
  });

  const handleEnd = async () => {
    setIsEnding(true);
    try {
      await acpCloseSession(session.id);
      onEnded();
    } finally {
      setIsEnding(false);
    }
  };

  const handleArchive = useCallback(() => archiveSession(intl, session), [intl, session]);
  const handleUnarchive = useCallback(() => unarchiveSession(intl, session), [intl, session]);

  const handleRetitle = async () => {
    setIsRetitling(true);
    try {
      const newName = await acpRetitleSession(session.id);
      window.dispatchEvent(
        new CustomEvent(AppEvents.SESSION_RENAMED, {
          detail: { sessionId: session.id, newName },
        })
      );
      onRenamed();
    } catch (error) {
      toast.error(
        intl.formatMessage(i18n.retitleFailed, { error: errorMessage(error, 'Unknown error') })
      );
    } finally {
      setIsRetitling(false);
    }
  };

  const handleCopySessionId = async () => {
    try {
      await navigator.clipboard.writeText(session.id);
    } catch (error) {
      toast.error(
        intl.formatMessage(i18n.copySessionIdFailed, {
          error: errorMessage(error, 'Unknown error'),
        })
      );
      return;
    }
    toast.success(intl.formatMessage(i18n.copySessionIdSuccess, { id: session.id }));
  };

  return (
    <Tooltip
      open={tooltipOpen && !isEditing && !menuOpen}
      onOpenChange={setTooltipOpen}
      delayDuration={400}
    >
      <TooltipTrigger asChild>
        <div
          onClick={(event) => !isEditing && onClick(event)}
          data-selected={selected || undefined}
          onContextMenu={(e) => {
            e.preventDefault();
            setMenuOpen(true);
          }}
          className={cn(
            'group flex items-center gap-2 px-3 py-1.5 rounded-full cursor-pointer text-sm',
            'hover:bg-background-tertiary/60 transition-colors',
            active && 'bg-background-tertiary',
            selected && 'bg-blue-500/15 ring-1 ring-inset ring-blue-500/50 hover:bg-blue-500/20'
          )}
        >
          <InlineEditText
            value={session.name}
            onSave={async (newName) => {
              await acpRenameSession(session.id, newName);
              window.dispatchEvent(
                new CustomEvent(AppEvents.SESSION_RENAMED, {
                  detail: { sessionId: session.id, newName, userInitiated: true },
                })
              );
              onRenamed();
            }}
            placeholder={intl.formatMessage(i18n.untitledSession)}
            singleClickEdit={false}
            editRequestSignal={editSignal}
            className={cn(
              'truncate flex-1 !px-0 !py-0 hover:bg-transparent',
              session.archivedAt ? 'text-text-tertiary italic' : 'text-text-primary'
            )}
            editClassName="!text-sm"
            onEditStart={() => setIsEditing(true)}
            onEditEnd={() => setIsEditing(false)}
          />
          {isLiveVoiceActive && (
            <AudioLines
              className="w-3.5 h-3.5 flex-shrink-0 text-blue-500"
              aria-label={intl.formatMessage(i18n.returnToActiveLiveVoice)}
            />
          )}
          {session.archivedAt && (
            // Only a chat whose agent outlived the archive reaches the sidebar,
            // so say so; otherwise it reads as an ordinary chat to pick back up.
            <Archive
              className="w-3 h-3 flex-shrink-0 text-text-tertiary"
              aria-label={intl.formatMessage(i18n.archivedMarker)}
            >
              <title>{intl.formatMessage(i18n.archivedMarker)}</title>
            </Archive>
          )}
          {session.agentElsewhere && <AgentElsewhereMarker owner={session.agentElsewhere} />}
          <SessionIndicators activity={activity} now={now} snooze={snooze} />
          <DropdownMenu open={menuOpen} onOpenChange={setMenuOpen}>
            <DropdownMenuTrigger asChild>
              <button
                type="button"
                aria-label={intl.formatMessage(i18n.sessionActions)}
                onClick={(e) => e.stopPropagation()}
                className={cn(
                  'flex-shrink-0 rounded p-0.5 text-text-secondary hover:text-text-primary hover:bg-background-tertiary transition-opacity',
                  'opacity-0 group-hover:opacity-100 focus:opacity-100 data-[state=open]:opacity-100'
                )}
              >
                <MoreHorizontal className="w-4 h-4" />
              </button>
            </DropdownMenuTrigger>
            <DropdownMenuContent
              align="end"
              onClick={(e) => e.stopPropagation()}
              onCloseAutoFocus={(e) => {
                // Keep focus on the rename input we are about to reveal instead of
                // letting Radix return focus to the trigger.
                if (renameRequested.current) {
                  e.preventDefault();
                  renameRequested.current = false;
                }
              }}
            >
              <DropdownMenuItem
                onSelect={() => {
                  renameRequested.current = true;
                  setEditSignal((v) => v + 1);
                }}
              >
                <Pencil className="w-4 h-4" />
                {intl.formatMessage(i18n.rename)}
              </DropdownMenuItem>
              <DropdownMenuItem disabled={isRetitling} onSelect={() => void handleRetitle()}>
                <Sparkles className="w-4 h-4" />
                {intl.formatMessage(i18n.retitle)}
              </DropdownMenuItem>
              <DropdownMenuItem onSelect={() => void handleCopySessionId()}>
                <Copy className="w-4 h-4" />
                {intl.formatMessage(i18n.copySessionId)}
              </DropdownMenuItem>
              <DropdownMenuSub>
                <DropdownMenuSubTrigger>
                  <BellOff className="w-4 h-4" />
                  {intl.formatMessage(i18n.snooze)}
                </DropdownMenuSubTrigger>
                <DropdownMenuSubContent onClick={(e) => e.stopPropagation()}>
                  {menuOpen &&
                    snoozeChoices(intl, now, session).map((choice) => (
                      <DropdownMenuItem key={choice.key} onSelect={() => onSnooze(choice)}>
                        {choice.label}
                        {choice.key === 'suggested' && (
                          <ShortcutHint accelerator={shortcuts?.snoozeSuggested} />
                        )}
                      </DropdownMenuItem>
                    ))}
                </DropdownMenuSubContent>
              </DropdownMenuSub>
              {snooze && (
                <DropdownMenuItem onSelect={onUnsnooze}>
                  <Bell className="w-4 h-4" />
                  {intl.formatMessage(i18n.unsnooze)}
                </DropdownMenuItem>
              )}
              {isLive && (
                <DropdownMenuItem disabled={isBusy || isEnding} onSelect={() => void handleEnd()}>
                  <Power className="w-4 h-4" />
                  {intl.formatMessage(i18n.endSession)}
                  <ShortcutHint accelerator={shortcuts?.endSession} />
                </DropdownMenuItem>
              )}
              {session.archivedAt ? (
                <DropdownMenuItem onSelect={() => void handleUnarchive()}>
                  <ArchiveRestore className="w-4 h-4" />
                  {intl.formatMessage(i18n.unarchive)}
                </DropdownMenuItem>
              ) : (
                <DropdownMenuItem disabled={isBusy} onSelect={() => void handleArchive()}>
                  <Archive className="w-4 h-4" />
                  {intl.formatMessage(i18n.archive)}
                  <ShortcutHint accelerator={shortcuts?.archiveSession} />
                </DropdownMenuItem>
              )}
              <DropdownMenuSeparator />
              <DropdownMenuItem
                variant="destructive"
                disabled={isBusy}
                onSelect={() => onRequestDelete(session)}
              >
                <Trash2 className="w-4 h-4" />
                {intl.formatMessage(i18n.delete)}
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      </TooltipTrigger>
      <TooltipContent side="right" align="start" className="max-w-xs text-left">
        <SessionTooltipContent session={session} statusLabel={statusLabel} />
      </TooltipContent>
    </Tooltip>
  );
};

interface ProjectHeaderProps {
  group: ProjectGroup;
  collapsed: boolean;
  onToggleCollapsed: () => void;
  onNewChat: () => void;
  onNewChatWindow: () => void;
  holdLayout: HoldLayout;
}

const ProjectHeader: React.FC<ProjectHeaderProps> = ({
  group,
  collapsed,
  onToggleCollapsed,
  onNewChat,
  onNewChatWindow,
  holdLayout,
}) => {
  const intl = useIntl();
  const [menuOpen, setMenuOpen] = useState(false);
  useEffect(() => (menuOpen ? holdLayout() : undefined), [menuOpen, holdLayout]);

  return (
    <div
      className="group flex items-center gap-1 px-3 pt-2 pb-0.5"
      onContextMenu={(event) => {
        event.preventDefault();
        setMenuOpen(true);
      }}
    >
      <button
        onClick={onToggleCollapsed}
        aria-expanded={!collapsed}
        className="flex items-center gap-1 min-w-0 flex-1 text-[10px] uppercase tracking-wider text-text-tertiary hover:text-text-secondary transition-colors"
        title={group.path}
      >
        {collapsed ? (
          <ChevronRight className="w-3 h-3 flex-shrink-0" />
        ) : (
          <ChevronDown className="w-3 h-3 flex-shrink-0" />
        )}
        <span className="truncate">{group.label}</span>
      </button>
      <DropdownMenu open={menuOpen} onOpenChange={setMenuOpen}>
        <DropdownMenuTrigger asChild>
          <button
            type="button"
            aria-label={intl.formatMessage(i18n.projectActions, { project: group.label })}
            className={cn(
              'flex-shrink-0 rounded p-0.5 text-text-tertiary hover:text-text-primary hover:bg-background-tertiary transition-opacity',
              'opacity-0 group-hover:opacity-100 focus:opacity-100 data-[state=open]:opacity-100'
            )}
          >
            <MoreHorizontal className="w-3.5 h-3.5" />
          </button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuItem onSelect={onNewChat}>
            <MessageSquarePlus className="mr-2 h-4 w-4" />
            {intl.formatMessage(i18n.projectNewChat)}
          </DropdownMenuItem>
          <DropdownMenuItem onSelect={onNewChatWindow}>
            <AppWindow className="mr-2 h-4 w-4" />
            {intl.formatMessage(i18n.projectNewChatWindow)}
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
    </div>
  );
};

interface TrialHeaderProps {
  group: TrialGroup;
  collapsed: boolean;
  onToggleCollapsed: () => void;
}

const TrialHeader: React.FC<TrialHeaderProps> = ({ group, collapsed, onToggleCollapsed }) => (
  <button
    onClick={onToggleCollapsed}
    aria-expanded={!collapsed}
    className="flex items-center gap-1 w-full min-w-0 px-3 pt-2 pb-0.5 text-[10px] uppercase tracking-wider text-text-tertiary hover:text-text-secondary transition-colors"
    title={group.name}
  >
    {collapsed ? (
      <ChevronRight className="w-3 h-3 flex-shrink-0" />
    ) : (
      <ChevronDown className="w-3 h-3 flex-shrink-0" />
    )}
    <span className="truncate">{group.name}</span>
    <span className="flex-shrink-0">({group.sessions.length})</span>
  </button>
);

export const Navigation: React.FC<{
  activeLiveVoiceSessionId: string | null;
}> = ({ activeLiveVoiceSessionId }) => {
  const intl = useIntl();
  const { isNavExpanded } = useNavigationContext();
  const location = useLocation();
  const { extensionsList } = useConfig();

  const appsExtensionEnabled = !!extensionsList.find((ext) => ext.name === 'apps')?.enabled;

  const visibleItems = useMemo<NavItem[]>(() => {
    return NAV_ITEMS.filter((item) => {
      if (item.path === '/apps') return appsExtensionEnabled;
      return true;
    });
  }, [appsExtensionEnabled]);

  const isActive = useCallback((path: string) => location.pathname === path, [location.pathname]);

  const {
    recentSessions,
    visibleSessions: liveVisibleSessions,
    visibleOwnSessions: liveVisibleOwnSessions,
    visibleSessionsByProject: liveVisibleSessionsByProject,
    visibleTrialGroups: liveVisibleTrialGroups,
    liveSessions,
    raisedHands,
    isLoadingSessions,
    activeSessionId,
    fetchSessions,
    refreshLiveSessions,
    handleNavClick,
    handleSessionClick,
    handleProjectNewChat,
  } = useNavigationSessions();

  // Polls and status events add or drop rows (new chats, the recent window),
  // which slides an open menu's row, and the menu with it, out from under the
  // pointer. Hold the order while a menu or rename is open
  // and catch up when it closes; activity indicators keep updating in place.
  const [layoutHolds, setLayoutHolds] = useState(0);
  const holdLayout = useCallback<HoldLayout>(() => {
    setLayoutHolds((n) => n + 1);
    // Release a frame late so handoffs (menu → rename, one row's menu to
    // another's) do not let the list jump in between.
    return () => requestAnimationFrame(() => setLayoutHolds((n) => n - 1));
  }, []);
  const liveLayout = useMemo(
    () => ({
      visibleSessions: liveVisibleSessions,
      visibleOwnSessions: liveVisibleOwnSessions,
      visibleSessionsByProject: liveVisibleSessionsByProject,
      visibleTrialGroups: liveVisibleTrialGroups,
    }),
    [
      liveVisibleSessions,
      liveVisibleOwnSessions,
      liveVisibleSessionsByProject,
      liveVisibleTrialGroups,
    ]
  );
  const { visibleSessions, visibleOwnSessions, visibleSessionsByProject, visibleTrialGroups } =
    useFrozenWhile(liveLayout, layoutHolds > 0);

  const [sessionStatuses, setSessionStatuses] = useState<Map<string, SessionStatus>>(new Map());
  const [lastViewed, setLastViewed] = useState<LastViewedMap>(loadLastViewedMap);
  const [snoozes, setSnoozes] = useState<SnoozedMap>(loadSnoozedMap);

  const activeSessionIdRef = useRef<string | undefined>(activeSessionId);
  activeSessionIdRef.current = activeSessionId;

  useEffect(() => {
    const handleStatusUpdate = (event: Event) => {
      const { sessionId, streamState } = (event as CustomEvent).detail;
      // The active session's chat is mounted and visible, so its activity
      // counts as read continuously.
      if (sessionId === activeSessionIdRef.current) {
        setLastViewed(markSessionViewed(sessionId));
      }
      setSessionStatuses((prev) => {
        const existing = prev.get(sessionId);
        const shouldMarkUnread =
          (existing?.streamState === 'streaming' || existing?.streamState === 'waiting') &&
          streamState === 'idle' &&
          sessionId !== activeSessionIdRef.current;
        const next = new Map(prev);
        next.set(sessionId, {
          streamState,
          hasUnreadActivity: existing?.hasUnreadActivity || shouldMarkUnread,
        });
        return next;
      });
    };

    window.addEventListener(AppEvents.SESSION_STATUS_UPDATE, handleStatusUpdate);
    return () => window.removeEventListener(AppEvents.SESSION_STATUS_UPDATE, handleStatusUpdate);
  }, []);

  // A chat view only reports the sessions this window has open, so poll the
  // server for the rest. Turn boundaries are re-read immediately so the
  // spinner does not wait out the interval.
  useEffect(() => {
    if (!isNavExpanded) return undefined;

    void refreshLiveSessions();
    const onStatusUpdate = () => void refreshLiveSessions();
    window.addEventListener(AppEvents.SESSION_STATUS_UPDATE, onStatusUpdate);
    const interval = window.setInterval(() => void refreshLiveSessions(), LIVE_REFRESH_INTERVAL_MS);

    return () => {
      window.removeEventListener(AppEvents.SESSION_STATUS_UPDATE, onStatusUpdate);
      window.clearInterval(interval);
    };
  }, [isNavExpanded, refreshLiveSessions]);

  // Seed first-seen sessions as read and prune entries for sessions that
  // left the list, so the stored map stays bounded.
  useEffect(() => {
    if (recentSessions.length === 0) return;
    setLastViewed(syncLastViewedMap(recentSessions.map((s) => s.id)));
  }, [recentSessions]);

  // Forget sessions that left the list or woke up, and pick up snoozes made
  // in other windows.
  useEffect(() => {
    if (recentSessions.length === 0) return;
    setSnoozes(pruneSnoozedMap(recentSessions));
  }, [recentSessions]);

  useEffect(() => {
    const onStorage = () => setSnoozes(loadSnoozedMap());
    window.addEventListener('storage', onStorage);
    return () => window.removeEventListener('storage', onStorage);
  }, []);

  // A timed snooze runs out between polls; the panel re-renders on every
  // live-session poll, so reading the clock here keeps the expiry current.
  const activeSnooze = useCallback(
    (session: SessionListItem): SessionSnooze | undefined => {
      const snooze = snoozes[session.id];
      return isSessionSnoozed(session.lastMessageAt, snooze) ? snooze : undefined;
    },
    [snoozes]
  );

  /** What the session is doing now, for deciding how to snooze it. */
  const currentActivity = useCallback(
    (sessionId: string) =>
      deriveSessionActivity({
        live: liveSessions.get(sessionId),
        localStreamState: sessionStatuses.get(sessionId)?.streamState,
        hasUnread: false,
        now: Date.now(),
      }),
    [liveSessions, sessionStatuses]
  );

  const snooze = useCallback(
    (sessionId: string, wake?: SnoozeWake) => {
      const stuck = currentActivity(sessionId).state === 'stuck';
      setSnoozes(snoozeSession(sessionId, { ...wake, stuck }));
    },
    [currentActivity]
  );

  const unsnooze = useCallback((sessionId: string) => {
    setSnoozes(unsnoozeSession(sessionId));
  }, []);

  // Snooze to the time the agent's closing STATUS line asked to be checked on.
  // The sidebar row already offers it as the first snooze choice; this is the
  // one-key version, so it reads the same list the row menu does. A session
  // parked on a background wait rarely names a time, because the agent speaks
  // again when the wait ends; that new message is what wakes a plain snooze. A
  // stuck session cannot name one at all, since a failed turn has no closing
  // line, so it gets a plain snooze too.
  const snoozeToCheckBack = useCallback(
    (sessionId: string | undefined): boolean => {
      const session = recentSessions.find(({ id }) => id === sessionId);
      if (!session) return false;
      const name = session.name || intl.formatMessage(i18n.untitledSession);
      const now = Date.now();
      const suggested = suggestedSnooze(intl, now, session);
      if (suggested === undefined) {
        const activity = currentActivity(session.id);
        if (activity.reason === 'watching') {
          snooze(session.id);
          toast.success(intl.formatMessage(i18n.snoozedUntilWaitEnds, { name }));
          return true;
        }
        if (activity.state === 'stuck') {
          snooze(session.id);
          toast.success(intl.formatMessage(i18n.snoozedUntilActivity, { name }));
          return true;
        }
        toast.info(intl.formatMessage(i18n.noCheckBack, { name }));
        return false;
      }
      snooze(session.id, suggested);
      toast.success(
        suggested.until === undefined
          ? intl.formatMessage(i18n.snoozedUntilRestart, { name })
          : intl.formatMessage(i18n.snoozedUntilCheckBack, {
              name,
              time: formatWakeTime(intl, suggested.until, now),
            })
      );
      return true;
    },
    [recentSessions, intl, snooze, currentActivity]
  );

  const toggleSnooze = useCallback(
    (sessionId: string) => {
      const session = recentSessions.find(({ id }) => id === sessionId);
      if (session && activeSnooze(session)) {
        unsnooze(sessionId);
      } else {
        snooze(sessionId);
      }
    },
    [recentSessions, activeSnooze, snooze, unsnooze]
  );

  // Opening a session marks it viewed, however the user navigated to it.
  useEffect(() => {
    if (!activeSessionId) return;
    setLastViewed(markSessionViewed(activeSessionId));
  }, [activeSessionId]);

  const clearUnread = useCallback((sessionId: string) => {
    setLastViewed(markSessionViewed(sessionId));
    setSessionStatuses((prev) => {
      const status = prev.get(sessionId);
      if (status?.hasUnreadActivity) {
        const next = new Map(prev);
        next.set(sessionId, { ...status, hasUnreadActivity: false });
        return next;
      }
      return prev;
    });
  }, []);

  const pendingRaisedHand = useCallback(
    (sessionId: string): RaisedHandSignal | undefined =>
      unseenRaisedHand(
        raisedHands.get(sessionId),
        lastViewed[sessionId],
        sessionId === activeSessionId
      ),
    [raisedHands, lastViewed, activeSessionId]
  );

  // A hand raised in the chat the user has open is answered already; record
  // that, or it would go up the moment the user switched away.
  useEffect(() => {
    if (!activeSessionId) return;
    const hand = raisedHands.get(activeSessionId);
    if (hand && hand.raisedAt > (lastViewed[activeSessionId] ?? 0)) {
      setLastViewed(markSessionViewed(activeSessionId));
    }
  }, [raisedHands, activeSessionId, lastViewed]);

  const getSessionStatus = useCallback(
    (session: SessionListItem): SessionStatus | undefined => {
      // Live in-window status events win; until one arrives for a session
      // (e.g. right after a renderer reload), fall back to the backend's
      // activeRun flag from the fetched session list. That flag is as old as
      // the last fetch, and a session this window never opens gets no event to
      // replace it, so deriveSessionActivity believes it only for sessions the
      // server does not report.
      const live =
        sessionStatuses.get(session.id) ??
        (session.activeRun
          ? { streamState: 'streaming' as StreamState, hasUnreadActivity: false }
          : undefined);
      if (session.id === activeSessionId) {
        if (!live?.hasUnreadActivity) return live;
        return { ...live, hasUnreadActivity: false };
      }
      const persistedUnread = isSessionUnread(session.lastMessageAt, lastViewed[session.id]);
      if (!persistedUnread) return live;
      return {
        streamState: live?.streamState ?? 'idle',
        hasUnreadActivity: true,
      };
    },
    [sessionStatuses, lastViewed, activeSessionId]
  );

  const navFocusRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (isNavExpanded) {
      fetchSessions();
      requestAnimationFrame(() => navFocusRef.current?.focus());
    }
  }, [isNavExpanded, fetchSessions]);

  // The switcher and next/previous chat work with the sidebar hidden, so load
  // the list once even when the sidebar starts out closed.
  const startedCollapsed = useRef(!isNavExpanded);
  useEffect(() => {
    if (startedCollapsed.current) fetchSessions();
  }, [fetchSessions]);

  const [isChatsExpanded, setIsChatsExpanded] = useState(true);
  const [collapsedProjects, setCollapsedProjects] = useState<Set<string>>(new Set());
  const [isTrialsExpanded, setIsTrialsExpanded] = useState(loadTrialsExpanded);
  const [collapsedTrials, setCollapsedTrials] = useState<Set<string>>(new Set());

  const open = useCallback(
    (sessionId: string) => {
      clearUnread(sessionId);
      handleSessionClick(sessionId);
    },
    [clearUnread, handleSessionClick]
  );

  // The list's marker may be stale (the other instance may have ended the chat
  // since), so a marked chat is checked again before it is refused.
  const openSession = useCallback(
    (sessionId: string) => {
      const listed = recentSessions.find(({ id }) => id === sessionId);
      if (!listed?.agentElsewhere) {
        open(sessionId);
        return;
      }
      void acpGetSessionListItem(sessionId)
        .catch(() => listed)
        .then((current) => {
          if (!current.agentElsewhere) {
            open(sessionId);
            return;
          }
          toast.info(
            intl.formatMessage(i18n.agentElsewhere, {
              name: current.name || intl.formatMessage(i18n.untitledSession),
              where: describeAgentElsewhere(intl, current.agentElsewhere),
            })
          );
        });
    },
    [recentSessions, open, intl]
  );

  const [recentlyOpened, setRecentlyOpened] = useState<string[]>([]);
  useEffect(() => {
    if (activeSessionId) setRecentlyOpened((prev) => noteSessionOpened(prev, activeSessionId));
  }, [activeSessionId]);

  const [switcherOpen, setSwitcherOpen] = useState(false);

  const switcherEntries = useMemo(() => {
    if (!switcherOpen) return [];
    const now = Date.now();
    const entries = visibleSessions.map((session) => {
      const status = getSessionStatus(session);
      return {
        session,
        snooze: activeSnooze(session),
        activity: deriveSessionActivity({
          live: liveSessions.get(session.id),
          localStreamState: status?.streamState,
          hasUnread: status?.hasUnreadActivity ?? false,
          now,
          raisedHand: pendingRaisedHand(session.id),
          statusLine: session.lastStatusLine,
        }),
      };
    });
    return rankSwitcherEntries(entries, activeSessionId, recentlyOpened);
  }, [
    switcherOpen,
    visibleSessions,
    getSessionStatus,
    activeSnooze,
    liveSessions,
    pendingRaisedHand,
    activeSessionId,
    recentlyOpened,
  ]);

  // Next and previous chat follow the sidebar as drawn, skipping collapsed
  // projects and trials, so the keys move through what the user can see.
  const sidebarOrder = useMemo(() => {
    const own =
      visibleSessionsByProject.length > 1
        ? visibleSessionsByProject
            .filter((group) => !collapsedProjects.has(group.path))
            .flatMap((group) => group.sessions)
        : visibleOwnSessions;
    const trials = isTrialsExpanded
      ? visibleTrialGroups
          .filter((group) => !collapsedTrials.has(group.name))
          .flatMap((group) => group.sessions)
      : [];
    return [...own, ...trials]
      .filter((session) => !session.agentElsewhere)
      .map((session) => session.id);
  }, [
    visibleOwnSessions,
    visibleSessionsByProject,
    collapsedProjects,
    visibleTrialGroups,
    isTrialsExpanded,
    collapsedTrials,
  ]);

  // Act on a chat from the keyboard. Archiving tears down the loaded agent the
  // same way ending does, so it needs no separate end first.
  const endOrArchive = useCallback(
    async (action: 'end' | 'archive', sessionId: string | undefined) => {
      const session = recentSessions.find(({ id }) => id === sessionId);
      if (!session) return;
      const name = session.name || intl.formatMessage(i18n.untitledSession);
      const live = liveSessions.get(session.id);
      if (isSessionBusy(session.id) || live?.runningTurn) {
        toast.info(intl.formatMessage(i18n.stillBusy, { name }));
        return;
      }
      if (action === 'archive') {
        // Archiving the open chat leaves its route; land on the next one instead.
        const next =
          session.id === activeSessionId
            ? adjacentSessionId(sidebarOrder, session.id, 1)
            : undefined;
        if ((await archiveSession(intl, session)) && next && next !== session.id) {
          openSession(next);
        }
        return;
      }
      if (!live) {
        toast.info(intl.formatMessage(i18n.notLive, { name }));
        return;
      }
      try {
        await acpCloseSession(session.id);
      } catch (error) {
        toast.error(
          intl.formatMessage(i18n.endFailed, { error: errorMessage(error, 'Unknown error') })
        );
        return;
      }
      toast.success(intl.formatMessage(i18n.endSuccess, { name }));
      void refreshLiveSessions();
    },
    [
      recentSessions,
      activeSessionId,
      liveSessions,
      sidebarOrder,
      intl,
      openSession,
      refreshLiveSessions,
    ]
  );

  const [selection, setSelection] = useState<SessionSelection>(EMPTY_SELECTION);
  const [isBulkArchiving, setIsBulkArchiving] = useState(false);

  // Unseen hands, on chats not already archived. A hand can sit on a chat
  // outside the sidebar's recent window, so this reads the server's list, not
  // the rows.
  const raisedHandIds = useMemo(() => {
    const archived = new Set(
      recentSessions.filter((session) => session.archivedAt).map((session) => session.id)
    );
    return [...raisedHands.keys()].filter(
      (sessionId) => !archived.has(sessionId) && pendingRaisedHand(sessionId) !== undefined
    );
  }, [raisedHands, recentSessions, pendingRaisedHand]);

  useEffect(() => {
    setSelection((prev) =>
      prev.ids.size === 0
        ? prev
        : pruneSelection(
            prev,
            new Set([...recentSessions.map(({ id }) => id), ...raisedHands.keys()])
          )
    );
  }, [recentSessions, raisedHands]);

  const handleRowClick = useCallback(
    (sessionId: string, event: React.MouseEvent) => {
      const isMac = window.electron.platform === 'darwin';
      if (isMac ? event.metaKey : event.ctrlKey) {
        setSelection((prev) => toggleSelected(prev, sessionId));
        return;
      }
      if (event.shiftKey) {
        setSelection((prev) => extendSelection(prev, sessionId, sidebarOrder));
        return;
      }
      setSelection(EMPTY_SELECTION);
      openSession(sessionId);
    },
    [sidebarOrder, openSession]
  );

  // Chats still mid-turn are left alone (the server would refuse them anyway),
  // and they and any failures stay selected so the user can see which ones.
  const archiveSelected = useCallback(async () => {
    const ids = [...selection.ids];
    const busy = ids.filter((id) => isSessionBusy(id) || liveSessions.get(id)?.runningTurn);
    const idle = ids.filter((id) => !busy.includes(id));
    setIsBulkArchiving(true);
    const { archived, failed } = await archiveEach(idle, async (sessionId) => {
      await acpArchiveSession(sessionId);
      dispatchSessionLifecycleEvent(AppEvents.SESSION_ARCHIVED, { sessionId, archived: true });
    });
    setIsBulkArchiving(false);
    setSelection({
      ids: new Set([...busy, ...failed.map(({ sessionId }) => sessionId)]),
      anchor: undefined,
    });
    if (archived.length > 0) {
      toast.success(intl.formatMessage(i18n.bulkArchived, { count: archived.length }));
    }
    if (busy.length > 0) {
      toast.info(intl.formatMessage(i18n.bulkArchiveSkipped, { count: busy.length }));
    }
    if (failed.length > 0) {
      toast.error(
        intl.formatMessage(i18n.bulkArchiveFailed, {
          count: failed.length,
          error: errorMessage(failed[0].error, 'Unknown error'),
        })
      );
    }
    void refreshLiveSessions();
  }, [selection, liveSessions, intl, refreshLiveSessions]);

  const shortcuts = useKeyboardShortcuts();
  useEffect(() => {
    const isMac = window.electron.platform === 'darwin';
    const handleKeyDown = (event: KeyboardEvent) => {
      // A shortcut being recorded in settings must reach the recorder instead.
      if (event.target instanceof Element && event.target.closest('[data-recording-shortcut]')) {
        return;
      }
      if (matchesAccelerator(event, shortcuts.sessionSwitcher, isMac)) {
        event.preventDefault();
        if (!switcherOpen) {
          void refreshLiveSessions();
          void fetchSessions();
        }
        setSwitcherOpen(!switcherOpen);
        return;
      }
      if (switcherOpen) return;
      const action = matchesAccelerator(event, shortcuts.endSession, isMac)
        ? 'end'
        : matchesAccelerator(event, shortcuts.archiveSession, isMac)
          ? 'archive'
          : undefined;
      if (action) {
        event.preventDefault();
        void endOrArchive(action, activeSessionId);
        return;
      }
      if (matchesAccelerator(event, shortcuts.snoozeSuggested, isMac)) {
        event.preventDefault();
        snoozeToCheckBack(activeSessionId);
        return;
      }
      const step = matchesAccelerator(event, shortcuts.nextSession, isMac)
        ? 1
        : matchesAccelerator(event, shortcuts.previousSession, isMac)
          ? -1
          : 0;
      if (step === 0) return;
      event.preventDefault();
      const target = adjacentSessionId(sidebarOrder, activeSessionId, step);
      if (target && target !== activeSessionId) openSession(target);
    };
    window.addEventListener('keydown', handleKeyDown, true);
    return () => window.removeEventListener('keydown', handleKeyDown, true);
  }, [
    shortcuts,
    switcherOpen,
    sidebarOrder,
    activeSessionId,
    openSession,
    refreshLiveSessions,
    fetchSessions,
    endOrArchive,
    snoozeToCheckBack,
  ]);

  const toggleProjectCollapsed = useCallback((path: string) => {
    setCollapsedProjects((prev) => {
      const next = new Set(prev);
      if (next.has(path)) {
        next.delete(path);
      } else {
        next.add(path);
      }
      return next;
    });
  }, []);

  const toggleTrialCollapsed = useCallback((name: string) => {
    setCollapsedTrials((prev) => {
      const next = new Set(prev);
      if (next.has(name)) {
        next.delete(name);
      } else {
        next.add(name);
      }
      return next;
    });
  }, []);

  const toggleTrialsExpanded = useCallback(() => {
    setIsTrialsExpanded((expanded) => {
      saveTrialsExpanded(!expanded);
      return !expanded;
    });
  }, []);

  const [sessionPendingDelete, setSessionPendingDelete] = useState<SessionListItem | null>(null);

  const handleRequestDelete = useCallback((session: SessionListItem) => {
    setSessionPendingDelete(session);
  }, []);

  // The dialog can sit open while the session starts a run elsewhere, so
  // re-check instead of trusting the state the menu item was disabled on.
  const pendingDeleteBusy = useSessionBusy(sessionPendingDelete?.id ?? '');

  const handleConfirmDelete = useCallback(async () => {
    if (!sessionPendingDelete) return;
    const { id, name } = sessionPendingDelete;
    if (isSessionBusy(id)) return;
    setSessionPendingDelete(null);
    try {
      await acpDeleteSession(id);
      // App's SESSION_DELETED handler runs the ACP cleanup for every window.
      dispatchSessionLifecycleEvent(AppEvents.SESSION_DELETED, { sessionId: id });
      toast.success(intl.formatMessage(i18n.deleteSuccess));
    } catch (error) {
      toast.error(
        intl.formatMessage(i18n.deleteFailed, {
          name,
          error: errorMessage(error, 'Unknown error'),
        })
      );
    }
  }, [sessionPendingDelete, intl]);

  const switcher = (
    <SessionSwitcher
      open={switcherOpen}
      onOpenChange={setSwitcherOpen}
      entries={switcherEntries}
      onSelect={openSession}
      onToggleSnooze={toggleSnooze}
      onSnooze={snooze}
      onSnoozeSuggested={snoozeToCheckBack}
      shortcuts={shortcuts}
      onEnd={(sessionId) => void endOrArchive('end', sessionId)}
      onArchive={(sessionId) => void endOrArchive('archive', sessionId)}
    />
  );

  if (!isNavExpanded) return switcher;

  const renderSessionRow = (session: SessionListItem) => (
    <SessionRow
      key={session.id}
      session={session}
      active={session.id === activeSessionId}
      isLiveVoiceActive={session.id === activeLiveVoiceSessionId}
      status={getSessionStatus(session)}
      live={liveSessions.get(session.id)}
      snooze={activeSnooze(session)}
      raisedHand={pendingRaisedHand(session.id)}
      selected={selection.ids.has(session.id)}
      onSnooze={(wake) => snooze(session.id, wake)}
      onUnsnooze={() => unsnooze(session.id)}
      onClick={(event) => handleRowClick(session.id, event)}
      onRenamed={fetchSessions}
      onRequestDelete={handleRequestDelete}
      onEnded={refreshLiveSessions}
      holdLayout={holdLayout}
      shortcuts={session.id === activeSessionId ? shortcuts : undefined}
    />
  );

  return (
    <motion.div
      ref={navFocusRef}
      tabIndex={-1}
      initial={{ opacity: 0 }}
      animate={{ opacity: 1 }}
      exit={{ opacity: 0 }}
      transition={{ duration: 0.15 }}
      className="bg-background-primary outline-none flex flex-col h-full"
      onKeyDown={(event) => {
        if (event.key === 'Escape' && selection.ids.size > 0) {
          event.stopPropagation();
          setSelection(EMPTY_SELECTION);
        }
      }}
    >
      <div className="h-[48px] no-drag" />

      <div className="px-2 flex flex-col gap-0.5">
        {visibleItems.map((item) => (
          <NavRow
            key={item.id}
            item={item}
            active={isActive(item.path)}
            onClick={() => handleNavClick(item.path)}
          />
        ))}
      </div>

      <div className="flex-1 min-h-0 flex flex-col mt-3">
        <div className="flex items-center pr-3">
          <button
            onClick={() => setIsChatsExpanded((v) => !v)}
            className="flex items-center gap-1 px-4 py-1 text-xs font-semibold uppercase tracking-wider text-text-secondary hover:text-text-primary transition-colors"
          >
            {isChatsExpanded ? (
              <ChevronDown className="w-3 h-3" />
            ) : (
              <ChevronRight className="w-3 h-3" />
            )}
            <span>{intl.formatMessage(i18n.chats)}</span>
          </button>
          {raisedHandIds.length > 0 && (
            <button
              type="button"
              onClick={() => setSelection((prev) => addToSelection(prev, raisedHandIds))}
              title={intl.formatMessage(i18n.selectRaisedHands, { count: raisedHandIds.length })}
              aria-label={intl.formatMessage(i18n.selectRaisedHands, {
                count: raisedHandIds.length,
              })}
              className="ml-auto flex items-center gap-1 rounded px-1.5 py-0.5 text-xs text-amber-500 hover:bg-background-tertiary transition-colors"
            >
              <Hand className="w-3.5 h-3.5" />
              <span>{raisedHandIds.length}</span>
            </button>
          )}
        </div>
        {selection.ids.size > 0 && (
          <div
            className="mx-2 mt-1 flex items-center gap-2 rounded-lg bg-background-tertiary px-3 py-1.5 text-xs"
            title={intl.formatMessage(i18n.selectHint)}
          >
            <span className="flex-1 truncate text-text-secondary">
              {intl.formatMessage(i18n.selectedCount, { count: selection.ids.size })}
            </span>
            <button
              type="button"
              disabled={isBulkArchiving}
              onClick={() => void archiveSelected()}
              className="flex items-center gap-1 rounded px-1.5 py-0.5 text-text-primary hover:bg-background-secondary disabled:opacity-50 transition-colors"
            >
              <Archive className="w-3.5 h-3.5" />
              {intl.formatMessage(i18n.archiveSelected)}
            </button>
            <button
              type="button"
              onClick={() => setSelection(EMPTY_SELECTION)}
              aria-label={intl.formatMessage(i18n.clearSelection)}
              title={intl.formatMessage(i18n.clearSelection)}
              className="rounded p-0.5 text-text-secondary hover:text-text-primary hover:bg-background-secondary transition-colors"
            >
              <X className="w-3.5 h-3.5" />
            </button>
          </div>
        )}
        {isChatsExpanded && (
          <div className="flex-1 min-h-0 overflow-y-auto px-2 pb-2 mt-1">
            {visibleSessions.length === 0 ? (
              <div className="px-3 py-2 text-xs text-text-secondary">
                {intl.formatMessage(isLoadingSessions ? i18n.loadingChats : i18n.noChats)}
              </div>
            ) : visibleSessionsByProject.length > 1 ? (
              visibleSessionsByProject.map((group: ProjectGroup) => {
                const isCollapsed = collapsedProjects.has(group.path);
                return (
                  <React.Fragment key={group.path}>
                    <ProjectHeader
                      group={group}
                      collapsed={isCollapsed}
                      onToggleCollapsed={() => toggleProjectCollapsed(group.path)}
                      onNewChat={() => handleProjectNewChat(group.path)}
                      onNewChatWindow={() => window.electron.createChatWindow({ dir: group.path })}
                      holdLayout={holdLayout}
                    />
                    {!isCollapsed && group.sessions.map(renderSessionRow)}
                  </React.Fragment>
                );
              })
            ) : (
              visibleOwnSessions.map(renderSessionRow)
            )}
            {visibleTrialGroups.length > 0 && (
              <div className="mt-3 border-t border-border-secondary pt-1">
                <button
                  onClick={toggleTrialsExpanded}
                  aria-expanded={isTrialsExpanded}
                  title={intl.formatMessage(i18n.trialsHint)}
                  className="flex items-center gap-1 px-2 py-1 text-xs font-semibold uppercase tracking-wider text-text-tertiary hover:text-text-secondary transition-colors"
                >
                  {isTrialsExpanded ? (
                    <ChevronDown className="w-3 h-3" />
                  ) : (
                    <ChevronRight className="w-3 h-3" />
                  )}
                  <span>
                    {intl.formatMessage(i18n.trials, {
                      count: visibleTrialGroups.reduce(
                        (total, group) => total + group.sessions.length,
                        0
                      ),
                    })}
                  </span>
                </button>
                {/* The chat the user has open stays in view, even with trials collapsed. */}
                {!isTrialsExpanded &&
                  visibleTrialGroups
                    .flatMap((group) => group.sessions)
                    .filter((session) => session.id === activeSessionId)
                    .map(renderSessionRow)}
                {isTrialsExpanded &&
                  visibleTrialGroups.map((group) => {
                    const isCollapsed = collapsedTrials.has(group.name);
                    return (
                      <React.Fragment key={group.name}>
                        <TrialHeader
                          group={group}
                          collapsed={isCollapsed}
                          onToggleCollapsed={() => toggleTrialCollapsed(group.name)}
                        />
                        {!isCollapsed && group.sessions.map(renderSessionRow)}
                      </React.Fragment>
                    );
                  })}
              </div>
            )}
          </div>
        )}
      </div>

      <div className="px-2 pt-2 pb-2 border-t border-border-secondary">
        <NavRow
          item={SETTINGS_NAV_ITEM}
          active={isActive(SETTINGS_NAV_ITEM.path)}
          onClick={() => handleNavClick(SETTINGS_NAV_ITEM.path)}
        />
      </div>

      <ConfirmationModal
        isOpen={sessionPendingDelete !== null}
        title={intl.formatMessage(i18n.deleteTitle)}
        message={intl.formatMessage(i18n.deleteMessage, { name: sessionPendingDelete?.name ?? '' })}
        confirmLabel={intl.formatMessage(i18n.deleteConfirm)}
        cancelLabel={intl.formatMessage(i18n.deleteCancel)}
        confirmVariant="destructive"
        confirmDisabled={pendingDeleteBusy}
        onConfirm={handleConfirmDelete}
        onCancel={() => setSessionPendingDelete(null)}
      />
      {switcher}
    </motion.div>
  );
};
