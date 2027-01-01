import { strings } from "../../strings";
import { AgentLogo, Row, RowGroup, Screen } from "../../ui";
import { statusOfSession } from "./sessionStatus";
import { agentDisplayNameForType, type SessionEntry } from "./shared";
import type { Place } from "./target";

/** What is known about a session without its terminal or chat: where it runs and what it does. */
export function SessionOverview({ place: { section, node, project }, session, title }: { place: Place; session: SessionEntry; title: string }) {
  const say = strings.sessions;
  const agent = agentDisplayNameForType(session.agentType ?? undefined) ?? say.terminal;
  return (
    <Screen testID="session">
      <RowGroup>
        <Row testID="session-state" leading={<AgentLogo agent={session.agentType} />} title={title} detail={agent} status={statusOfSession(session) ?? undefined} />
      </RowGroup>
      <RowGroup>
        <Row icon="computer" title={section.name} detail={project.label} />
        {node.branch ? <Row icon="branch" title={node.branch.replace(/^refs\/heads\//, "")} /> : null}
        <Row icon="folder" title={session.cwd ?? node.path} />
      </RowGroup>
    </Screen>
  );
}
