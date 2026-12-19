// The supervisor's words, shared by the desktop workspace, the sidebar panel, the wide remote
// and the phone, so one thing has one name on every surface.

export const SUPERVISOR_COPY = {
  title: 'Supervisor',
  needsYou: 'Needs you',
  nothingNeedsYou: 'Nothing needs you',
  questionsShowHere: 'Questions will show up here.',
  inProgress: 'In progress',
  doneToday: 'Done automatically today',
  doneTodayEmpty: 'Nothing handled automatically today.',
  allSessions: 'All sessions',
  waitingForYou: 'Waiting for you',
  running: 'Running',
  runningNow: 'Running now',
  finished: 'Finished',
  work: 'Work',
  rules: 'Rules',
  conversation: 'Conversation',
  stuck: 'Silent sessions',
  stop: 'Stop',
  stopping: 'Stopping',
  cancel: 'Cancel',
  undo: 'Undo',
  pause: 'Pause supervisor',
  resume: 'Resume supervisor',
  paused: 'Supervisor is paused',
  pausedDetail: 'Nothing is answered or retried until you resume.',
  pausedNotice: 'Supervisor paused. Nothing is answered or retried.',
  resumedNotice: 'Supervisor resumed.',
  openTerminal: 'Open terminal',
  loading: 'Loading supervisor…',
  tryAgain: 'Try again',
  noSessions: 'No active sessions yet.',
} as const;

/** "Undone: <summary>" after an accepted undo. */
export function undoneNotice(summary: string): string {
  return `Undone: ${summary}`;
}

/** "Stopped <title>" after an accepted stop. */
export function stoppedNotice(title: string): string {
  return `Stopped ${title}`;
}

