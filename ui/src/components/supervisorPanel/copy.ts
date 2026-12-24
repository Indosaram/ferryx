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

/** Memory sync in the synced memory drawer. */
export const MEMORY_SYNC_COPY = {
  title: 'Agent memory sync',
  holderOffline: "Waiting: the supervisor's computer is offline.",
  holderOutdated: "Update Ferryx on the supervisor's computer to sync memory.",
  storeError: 'Memory could not be opened on this computer, so it does not sync.',
  synced: 'Synced',
  notSynced: 'Not synced',
  checking: 'Checking…',
  unreadable: 'Could not be synced',
  unknownFolder: 'Not synced: its memory folder on this computer is not known',
  indexOverCap: 'MEMORY.md is too long: a session reads only its first 200 lines or 25 KB',
  otherCheckout: 'Another checkout of this project keeps its own memory, which does not sync',
  checkoutAway: 'Waiting: the checkout of this project cannot be reached. Its disk is not connected, or it was moved or deleted',
  deletionsStay: 'Memories deleted on this computer come back, and removing a conflict copy does not settle it: its disk does not tell a deletion from a cleared folder',
  harnessTooOld: (harness: string) => `Update ${harness} to sync its memory.`,
  harnessMissing: (harness: string) => `${harness} is not installed on this computer.`,
  harnessWithoutMemory: (harness: string) => `${harness} keeps no memory on this computer.`,
  harnessElsewhere: (harness: string) => `${harness} keeps its memory in a folder that does not sync.`,
  harnessesUnsupported: (harnesses: string) => `Memory of ${harnesses} is not synced.`,
  harnessNoIdentities: (harness: string) => `${harness} has memory here but lists none to sync.`,
  harnessFailed: (harness: string) => `${harness} memory is not syncing.`,
  harnessUnsupported: (harness: string) => `This computer does not sync ${harness} memory.`,
  holderUnsupported: (harness: string) => `The supervisor's computer does not sync ${harness} memory yet.`,
  conflicts: (count: number) => `${count} ${count === 1 ? 'conflict' : 'conflicts'} to resolve`,
  pending: (count: number) => `${count} arriving`,
  waiting: (count: number) => `${count} waiting: this computer has no memory of this project yet`,
  waitingForCheckout: (count: number) => `${count} waiting`,
  refused: (count: number) => `${count} refused`,
  withheld: (count: number) => `${count} not shared here: memory stays with the supervisor it first synced with`,
  leftOut: (count: number) => `${count} not shared: secret, too large or unreadable`,
} as const;

/** "Undone: <summary>" after an accepted undo. */
export function undoneNotice(summary: string): string {
  return `Undone: ${summary}`;
}

/** "Stopped <title>" after an accepted stop. */
export function stoppedNotice(title: string): string {
  return `Stopped ${title}`;
}

