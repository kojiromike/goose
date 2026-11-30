import { act, renderHook } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  submitMessage: vi.fn(),
  loadSession: vi.fn(),
  restoreSession: vi.fn(),
}));

vi.mock('../acp/chatSessionController', () => ({
  acpChatSessionController: {
    submitMessage: mocks.submitMessage,
    loadSession: mocks.loadSession,
    restoreSession: mocks.restoreSession,
  },
}));

vi.mock('../acp/acpConnection', () => ({
  isAcpRecovering: () => false,
}));

import { useChatSession } from './useChatSession';
import { acpChatSessionActions } from '../acp/chatSessionStore';
import { IntlTestWrapper } from '../i18n/test-utils';
import type { Session } from '../types/session';

const SESSION_ID = 'lost-session-1';

describe('useChatSession after its cached session is dropped', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    acpChatSessionActions.deleteSnapshot(SESSION_ID);
    mocks.restoreSession.mockImplementation(async (sessionId: string) => {
      acpChatSessionActions.finishSessionLoad(sessionId, { id: sessionId } as Session);
    });
  });

  it('keeps sending after the store entry is deleted under a mounted chat', async () => {
    acpChatSessionActions.finishSessionLoad(SESSION_ID, { id: SESSION_ID } as Session);
    const { result } = renderHook(
      () => useChatSession({ sessionId: SESSION_ID, onStreamFinish: vi.fn() }),
      { wrapper: IntlTestWrapper }
    );
    expect(result.current.session).toBeDefined();

    act(() => acpChatSessionActions.deleteSnapshot(SESSION_ID));

    await act(() => result.current.handleSubmit({ msg: 'first', images: [] }));
    await act(() => result.current.handleSubmit({ msg: 'second', images: [] }));

    expect(mocks.restoreSession).toHaveBeenCalledTimes(1);
    expect(mocks.submitMessage).toHaveBeenCalledTimes(2);
    expect(result.current.session).toBeDefined();
  });

  it('does not reload a chat that never had a session', () => {
    renderHook(() => useChatSession({ sessionId: SESSION_ID, onStreamFinish: vi.fn() }), {
      wrapper: IntlTestWrapper,
    });

    expect(mocks.restoreSession).not.toHaveBeenCalled();
  });
});
