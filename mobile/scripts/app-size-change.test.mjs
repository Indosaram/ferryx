import { describe, expect, test } from "bun:test";
import { sizeChange } from "./app-size-change.mjs";

describe("app size change", () => {
  test("reports the difference per app and keeps one-sided apps", () => {
    const table = sizeChange("bytes", "### size\n100 ./a.apk\n5 ./old.apk\n", "### size\n90 ./a.apk\n7 ./new.apk\n");
    expect(table.split("\n").slice(2)).toEqual([
      "| ./a.apk | 100 | 90 | -10 |",
      "| ./new.apk | - | 7 | - |",
      "| ./old.apk | 5 | - | - |",
    ]);
  });

  test("refuses a size file without an app", () => {
    expect(() => sizeChange("bytes", "### size\n", "1 ./a.apk\n")).toThrow();
  });
});
