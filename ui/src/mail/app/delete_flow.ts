// Deleting mail when the account has no Trash folder (B10). `DeleteEmail` / `BatchDelete` then
// refuse with `MAIL_NO_TRASH` instead of expunging silently; the user must confirm a permanent
// delete, which goes through `PermanentDeleteEmail` / `BatchPermanentDelete`.

import { isMailNoTrash } from "./mail_errors";

export interface DeleteFlowApi {
  deleteEmail(emailId: string): Promise<void>;
  batchDelete(request: { email_ids: string[] }): Promise<void>;
  permanentDeleteEmail(emailId: string): Promise<void>;
  batchPermanentDelete(emailIds: string[]): Promise<void>;
}

export type DeleteOutcome = "trashed" | "deletedPermanently";

/**
 * Moves `ids` to Trash; when the account has none, asks `confirmPermanent` and deletes for good
 * only on a yes. A no rethrows the `MAIL_NO_TRASH` refusal so the caller restores the rows.
 */
export async function deleteOrConfirmPermanent(
  api: DeleteFlowApi,
  ids: readonly string[],
  confirmPermanent: (count: number) => Promise<boolean>,
): Promise<DeleteOutcome> {
  const list = [...ids];
  try {
    if (list.length === 1) await api.deleteEmail(list[0]);
    else await api.batchDelete({ email_ids: list });
    return "trashed";
  } catch (error) {
    if (!isMailNoTrash(error)) throw error;
    if (!(await confirmPermanent(list.length))) throw error;
    if (list.length === 1) await api.permanentDeleteEmail(list[0]);
    else await api.batchPermanentDelete(list);
    return "deletedPermanently";
  }
}

/**
 * Removes a draft the user sent, scheduled or discarded. Ferryx wrote it, so on an account
 * without Trash it is expunged without asking; leaving it would let it be sent again from Drafts.
 */
export async function discardDraft(
  api: Pick<DeleteFlowApi, "deleteEmail" | "permanentDeleteEmail">,
  draftId: string,
): Promise<void> {
  try {
    await api.deleteEmail(draftId);
  } catch (error) {
    if (!isMailNoTrash(error)) throw error;
    await api.permanentDeleteEmail(draftId);
  }
}
