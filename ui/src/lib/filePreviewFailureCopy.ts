import { tr } from "../mail/app/i18n/language";
import type { FilePreviewErrorReason } from "./filePreviewTypes";

/**
 * User copy for a preview refusal that is not a file-level reason (those are the frozen
 * `FilePreviewErrorReason`s): the preview service itself is missing. Reads the raw
 * `details.reason` of the rejected IPC call; returns null for anything else.
 */
export function previewServiceFailureHeadline(error: unknown): string | null {
  const details = (error as { details?: { reason?: unknown } | null } | null)?.details;
  switch (details?.reason) {
    case "previewServiceUnavailable":
      return tr(
        "File previews are unavailable because the preview service could not start. Restart Ferryx to try again.",
        "미리 보기 서비스를 시작하지 못해 파일을 미리 볼 수 없습니다. Ferryx를 다시 시작한 뒤 시도하세요.",
      );
    default:
      return null;
  }
}

/** Machine reason to user copy. Branching is on the reason, never on backend prose. */
export function failureHeadline(reason: FilePreviewErrorReason | null): string {
  switch (reason) {
    case "MissingFile":
      return tr("This file no longer exists.", "이 파일은 더 이상 존재하지 않습니다.");
    case "PermissionDenied":
      return tr("This file cannot be read with the current permissions.", "현재 권한으로는 이 파일을 읽을 수 없습니다.");
    case "NotRegularFile":
      return tr("Only regular files can be previewed.", "일반 파일만 미리 볼 수 있습니다.");
    case "RemoteUnsupported":
      return tr("Files on remote sessions cannot be previewed on this machine.", "원격 세션의 파일은 이 컴퓨터에서 미리 볼 수 없습니다.");
    case "TooLarge":
      return tr("This file is too large to preview.", "파일이 너무 커서 미리 볼 수 없습니다.");
    case "UnsupportedEncoding":
      return tr("This file is not valid UTF-8 or BOM UTF-16 text.", "올바른 UTF-8 또는 BOM UTF-16 텍스트 파일이 아닙니다.");
    case "UnsupportedFormat":
      return tr("This format cannot be previewed.", "이 형식은 미리 볼 수 없습니다.");
    case "FileChanged":
      return tr("This file changed on disk. Reload to preview the current contents.", "디스크에서 이 파일이 변경되었습니다. 현재 내용을 미리 보려면 새로 고치세요.");
    case "ExpiredHandle":
      return tr("This preview expired. Reload to request it again.", "이 미리 보기가 만료되었습니다. 다시 요청하려면 새로 고치세요.");
    case null:
      return tr("This file could not be previewed.", "이 파일을 미리 보지 못했습니다.");
    default: {
      const unreachable: never = reason;
      return unreachable;
    }
  }
}
