// The supervisor's words, shared by the desktop workspace, the sidebar panel, the wide remote
// and the phone, so one thing has one name on every surface.

import { localized, resolveMailLanguage } from '../../mail/app/i18n/language';

const SUPERVISOR_EN = {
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
};

export const SUPERVISOR_COPY = localized<typeof SUPERVISOR_EN>({
  en: SUPERVISOR_EN,
  ko: {
    title: '수퍼바이저',
    needsYou: '확인 필요',
    nothingNeedsYou: '확인할 항목이 없습니다',
    questionsShowHere: '질문이 오면 여기에 표시됩니다.',
    inProgress: '진행 중',
    doneToday: '오늘 자동으로 처리함',
    doneTodayEmpty: '오늘 자동으로 처리한 것이 없습니다.',
    allSessions: '모든 세션',
    waitingForYou: '내 답변 대기 중',
    running: '실행 중',
    runningNow: '지금 실행 중',
    finished: '완료',
    work: '작업',
    rules: '규칙',
    conversation: '대화',
    stuck: '응답 없는 세션',
    stop: '중지',
    stopping: '중지 중',
    cancel: '취소',
    undo: '되돌리기',
    pause: '수퍼바이저 일시 중지',
    resume: '수퍼바이저 재개',
    paused: '수퍼바이저 일시 중지됨',
    pausedDetail: '재개할 때까지 답변이나 재시도를 하지 않습니다.',
    pausedNotice: '수퍼바이저를 일시 중지했습니다. 답변이나 재시도를 하지 않습니다.',
    resumedNotice: '수퍼바이저를 재개했습니다.',
    openTerminal: '터미널 열기',
    loading: '수퍼바이저 불러오는 중…',
    tryAgain: '다시 시도',
    noSessions: '아직 실행 중인 세션이 없습니다.',
  },
});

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
  return resolveMailLanguage() === 'ko' ? `되돌렸습니다: ${summary}` : `Undone: ${summary}`;
}

/** "Stopped <title>" after an accepted stop. */
export function stoppedNotice(title: string): string {
  return resolveMailLanguage() === 'ko' ? `중지했습니다: ${title}` : `Stopped ${title}`;
}

