import { isTauriRuntime, saveSupervisorTranscriptFile } from "./tauri";

/** Saves `text` to the Downloads folder: the desktop app writes the file, a browser downloads it. */
export async function downloadText(fileName: string, text: string, type: string) {
  if (isTauriRuntime()) return saveSupervisorTranscriptFile(fileName, text);
  const url = URL.createObjectURL(new Blob([text], { type }));
  const link = document.createElement("a");
  link.href = url;
  link.download = fileName;
  document.body.appendChild(link);
  try {
    link.click();
  } finally {
    link.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 0);
  }
}
