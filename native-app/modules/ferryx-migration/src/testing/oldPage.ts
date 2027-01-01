import { PAGE_SCRIPT, type OldOriginAnswer, type OldOriginRequest } from "../oldOrigin";

export type Databases = Record<string, Record<string, Record<string, unknown>> | "failing">;

/** The page's globals: its storage, and databases that fail when something tries to create one. */
export function runPage(request: OldOriginRequest, storage: Record<string, string>, databases: Databases): Promise<OldOriginAnswer> {
  const keys = Object.keys(storage);
  const localStorage = {
    length: keys.length,
    key: (index: number) => keys[index],
    getItem: (key: string) => storage[key] ?? null,
  };
  const later = (work: () => void) => queueMicrotask(work);
  const indexedDB = {
    open(name: string) {
      const opening: Record<string, any> = {};
      later(() => {
        const stores = databases[name];
        if (!stores) {
          let aborted = false;
          opening.transaction = { abort: () => (aborted = true) };
          opening.onupgradeneeded();
          expect(aborted).toBe(true);
          opening.error = { name: "AbortError" };
          return opening.onerror();
        }
        if (stores === "failing") {
          opening.error = { name: "UnknownError", message: "secret" };
          return opening.onerror();
        }
        opening.result = {
          close: () => undefined,
          objectStoreNames: { contains: (store: string) => store in stores },
          transaction: (store: string, mode: string) => {
            expect(mode).toBe("readonly");
            const reading = (result: unknown) => {
              const pending: Record<string, any> = { result };
              later(() => pending.onsuccess());
              return pending;
            };
            const records = stores[store]!;
            return { objectStore: () => ({
              get: (key: string) => reading(records[key]),
              getAll: () => reading(Object.values(records)),
            }) };
          },
        };
        opening.onsuccess();
      });
      return opening;
    },
  };
  class FileReader {
    result = "";
    onload = () => undefined;
    readAsDataURL(blob: string) {
      this.result = `data:image/png;base64,${blob}`;
      later(() => this.onload());
    }
  }
  const read = new Function("localStorage", "indexedDB", "FileReader", `${PAGE_SCRIPT}; return readOldStorage;`) as
    (...globals: unknown[]) => (request: OldOriginRequest) => Promise<OldOriginAnswer>;
  return read(localStorage, indexedDB, FileReader)(request);
}
