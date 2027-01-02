import type { SmartInboxEmail } from "../ports";
import {
  buildSmartSections,
  collectUniqueSenders,
  createSmartInboxController,
  DEFAULT_COLLAPSED_SECTIONS,
  estimateSmartInboxRowHeight,
  resolveFocusHandoff,
} from "../smartInbox";

function makeEmail(overrides: Partial<SmartInboxEmail> & { id: string }): SmartInboxEmail {
  return {
    is_pinned: false,
    smart_category: "personal",
    is_read: true,
    sender_email: `${overrides.id}@example.com`,
    ...overrides,
  };
}

describe("smartInbox", () => {
  test("orders sections fixed, hides empty sections, and defaults unknown categories to personal", () => {
    const emails: SmartInboxEmail[] = [
      makeEmail({ id: "promo-1", smart_category: "promotion", is_read: false }),
      makeEmail({ id: "pin-1", smart_category: "promotion", is_pinned: true }),
      makeEmail({ id: "unk-1", smart_category: "something_else" }),
      makeEmail({ id: "pin-2", smart_category: "newsletter" }),
      makeEmail({ id: "pers-1", smart_category: null, is_read: false }),
    ];

    const sections = buildSmartSections({
      emails,
      pinnedIds: new Set(["pin-2"]),
      collapsed: DEFAULT_COLLAPSED_SECTIONS,
      hasArchiveHandler: true,
    });

    expect(sections.map((s) => s.key)).toEqual(["pinned", "personal", "promotion"]);
    expect(sections[0]?.emails.map((e) => e.id)).toEqual(["pin-1", "pin-2"]);
    expect(sections[0]?.canArchive).toBe(false);
    expect(sections[1]?.emails.map((e) => e.id)).toEqual(["unk-1", "pers-1"]);
    expect(sections[1]?.unreadCount).toBe(1);
    expect(sections[1]?.isOpen).toBe(true);
    expect(sections[1]?.uniqueSenders).toEqual([]);
    expect(sections[2]?.isOpen).toBe(false);
    expect(sections[2]?.canArchive).toBe(true);
    expect(sections[2]?.uniqueSenders).toHaveLength(1);
  });

  test("caps unique senders at 3 and deduplicates case-insensitively", () => {
    const emails: SmartInboxEmail[] = [
      makeEmail({ id: "1", sender_email: "Alice@Example.com" }),
      makeEmail({ id: "2", sender_email: "alice@example.com" }),
      makeEmail({ id: "3", sender_email: "bob@example.com" }),
      makeEmail({ id: "4", sender_email: "carol@example.com" }),
      makeEmail({ id: "5", sender_email: "dave@example.com" }),
    ];
    const senders = collectUniqueSenders(emails, 3);
    expect(senders.map((s) => s.key)).toEqual([
      "alice@example.com",
      "bob@example.com",
      "carol@example.com",
    ]);
  });

  test("focus handoff targets moved row if open, or section header if collapsed", () => {
    const emails: SmartInboxEmail[] = [
      makeEmail({ id: "a", smart_category: "newsletter" }),
      makeEmail({ id: "b", is_pinned: true }),
    ];
    const sections = buildSmartSections({
      emails,
      collapsed: DEFAULT_COLLAPSED_SECTIONS,
      hasArchiveHandler: true,
    });

    expect(resolveFocusHandoff({ emailId: "b", sections, usedPointer: true })).toEqual({
      kind: "row",
      emailId: "b",
      sectionKey: "pinned",
      preventScroll: true,
    });
    expect(resolveFocusHandoff({ emailId: "a", sections, usedPointer: false })).toEqual({
      kind: "sectionHeader",
      sectionKey: "newsletter",
      preventScroll: false,
    });
  });

  test("guards against double-tap on archiveSection and persists collapsed toggles", async () => {
    let resolveArchive!: () => void;
    const archiveCalls: Array<{ key: string; ids: readonly string[] }> = [];
    const persisted: Array<Readonly<Record<string, boolean>>> = [];

    const controller = createSmartInboxController({
      persistedCollapsed: { newsletter: false },
      onPersistCollapsed: (c) => persisted.push(c),
      onArchiveSection: (key, ids) =>
        new Promise<void>((resolve) => {
          archiveCalls.push({ key, ids });
          resolveArchive = resolve;
        }),
    });

    expect(controller.getState().collapsed.newsletter).toBe(false);
    controller.toggleSection("newsletter");
    expect(controller.getState().collapsed.newsletter).toBe(true);
    expect(persisted).toHaveLength(1);

    // Pinned section cannot be archived.
    expect(await controller.archiveSection("pinned", ["1"])).toBe(false);

    const first = controller.archiveSection("promotion", ["p1", "p2"]);
    const second = controller.archiveSection("promotion", ["p1", "p2"]);
    expect(await second).toBe(false);
    expect(archiveCalls).toHaveLength(1);

    resolveArchive();
    expect(await first).toBe(true);
    expect(controller.getState().archivingSections.has("promotion")).toBe(false);
  });

  test("estimates row height per mobile and density rules", () => {
    expect(estimateSmartInboxRowHeight({ isMobile: true })).toBe(116);
    expect(estimateSmartInboxRowHeight({ isMobile: false, density: "compact" })).toBe(62);
    expect(estimateSmartInboxRowHeight({ isMobile: false, density: "default" })).toBe(82);
    expect(estimateSmartInboxRowHeight({ isMobile: true, estimateRowHeight: 90 })).toBe(90);
  });
});
