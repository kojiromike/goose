import type { LiveSessionDto, RaisedHandDto } from '@aaif/goose-acp-client';
import { getAcpClient } from './acpConnection';

export type LiveSession = LiveSessionDto;
export type RaisedHand = RaisedHandDto;

export interface LiveSessionsReport {
  /** Sessions the server is holding open, keyed by id. */
  sessions: Map<string, LiveSession>;
  /** Sessions an agent asked the user to look at, keyed by id. */
  raisedHands: Map<string, RaisedHand>;
}

export async function acpListLiveSessions(): Promise<LiveSessionsReport> {
  const client = await getAcpClient();
  const { sessions, raisedHands } = await client.goose.sessionsLive_unstable({});
  return {
    sessions: new Map(sessions.map((session) => [session.sessionId, session])),
    raisedHands: new Map((raisedHands ?? []).map((hand) => [hand.sessionId, hand])),
  };
}
