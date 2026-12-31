import { useState } from 'react';

import { cn } from '../../lib/cn';
import { plainError, type PlainError } from '../../lib/userFacingError';
import {
  isReportMessage,
  reportExcerpt,
  type ExportResult,
  type TranscriptMessage,
} from '../../lib/supervisorPanel/transcript';
import { ErrorNote } from '../ui/ErrorNote';
import { ReportViewer } from './ReportViewer';
import type { TouchProps } from './types';

import { tr } from "../../mail/app/i18n/language";
/** Rows the panel shows; the export file holds every stored row. */
export const TRANSCRIPT_ROWS_SHOWN = 6;

const LINK =
  'rounded-sm text-muted-foreground underline underline-offset-2 transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring';

export interface TranscriptSectionProps extends TouchProps {
  messages: readonly TranscriptMessage[];
  onExport: () => Promise<ExportResult>;
  /** The screen already names the conversation (the phone's own Conversation screen). */
  hideHeading?: boolean;
  /** Rows shown; a whole screen shows more than the panel's few. */
  limit?: number;
}

function Row({ message, touch, onOpenReport }: { message: TranscriptMessage; touch?: boolean; onOpenReport: () => void }) {
  const owner = message.role === 'owner';
  const report = isReportMessage(message);
  const excerpt = report ? reportExcerpt(message.text) : null;
  return (
    <li
      data-testid="transcript-row"
      data-role={owner ? 'owner' : report ? 'report' : 'supervisor'}
      className={cn('flex flex-col gap-1 rounded-md px-2 py-1.5', owner && 'bg-muted/60')}
    >
      <span className="text-xs font-medium text-muted-foreground">
        {owner ? tr('You', '나') : report ? tr('Supervisor report', '수퍼바이저 보고서') : tr('Supervisor', '수퍼바이저')}
      </span>
      {excerpt ? (
        <>
          <span className="whitespace-pre-wrap break-words text-foreground">{excerpt.head}</span>
          {excerpt.tail !== null ? (
            <span className="whitespace-pre-wrap break-words text-muted-foreground">{`… ${excerpt.tail}`}</span>
          ) : null}
          <button type="button" onClick={onOpenReport} className={cn(LINK, 'self-start', touch ? 'min-h-11 px-2' : 'min-h-8')}>
            {tr("Open in Viewer", "뷰어에서 열기")}
          </button>
        </>
      ) : (
        <span className="whitespace-pre-wrap break-words text-foreground">{message.text}</span>
      )}
    </li>
  );
}

/**
 * The stored owner/supervisor conversation, newest rows last: your prompts, the supervisor's
 * Reply rows and its long reports (opened in the Viewer). "Export transcript" saves every stored row.
 */
export function TranscriptSection({ messages, touch, onExport, hideHeading, limit = TRANSCRIPT_ROWS_SHOWN }: TranscriptSectionProps) {
  const [viewing, setViewing] = useState<TranscriptMessage | null>(null);
  const [exporting, setExporting] = useState(false);
  const [status, setStatus] = useState<{ ok: true; text: string } | { ok: false; error: PlainError } | null>(null);
  const shown = messages.slice(-limit);

  const exportNow = async () => {
    if (exporting) return;
    setExporting(true);
    setStatus(null);
    const result = await onExport();
    setExporting(false);
    setStatus(
      result.ok
        ? { ok: true, text: result.summary }
        : { ok: false, error: plainError(result.message, tr("Couldn't export the transcript.", '대화 기록을 내보내지 못했습니다.')) },
    );
  };
  return (
    <section aria-label={tr("Conversation", "대화")} data-testid="supervisor-transcript" className={cn('flex flex-col gap-2', touch ? 'text-sm' : 'text-xs')}>
      <div className="flex items-center gap-1.5">
        <h2 className={cn('flex-1 font-medium text-muted-foreground', hideHeading && 'sr-only')}>{tr("Conversation", "대화")}</h2>
        {hideHeading ? <span className="flex-1" /> : null}
        <button
          type="button"
          disabled={exporting}
          onClick={() => void exportNow()}
          className={cn(LINK, touch ? 'min-h-11' : 'min-h-8', 'disabled:opacity-50')}
        >
          {tr("Export transcript", "대화 기록 내보내기")}
        </button>
      </div>
      {messages.length > shown.length ? (
        <p className="text-muted-foreground">
          {tr(
            `Latest ${shown.length} of ${messages.length}. The export has all of them.`,
            `전체 ${messages.length}개 중 최근 ${shown.length}개입니다. 내보내기에는 전체가 포함됩니다.`,
          )}
        </p>
      ) : null}
      <ol className={cn('flex flex-col gap-1.5', hideHeading && '-mx-2')}>
        {shown.map((message) => (
          <Row key={message.id} message={message} touch={touch} onOpenReport={() => setViewing(message)} />
        ))}
      </ol>
      {status ? (
        status.ok ? (
          <p role="status" data-testid="transcript-export-status" className="text-muted-foreground">
            {status.text}
          </p>
        ) : (
          <ErrorNote error={status.error} data-testid="transcript-export-status" className="text-status-warning" />
        )
      ) : null}
      {viewing ? <ReportViewer message={viewing} onClose={() => setViewing(null)} /> : null}
    </section>
  );
}
