import {
  createInitialPaneActivityState,
  createPaneActivityRegistry,
  reducePaneActivity,
} from "./paneActivity";

describe("paneActivity LIFO stack", () => {
  test("re-claiming the active tail pane is a no-op", () => {
    const s0 = createInitialPaneActivityState();
    const s1 = reducePaneActivity(s0, { type: "CLAIM", claimId: "pane-claim-1" });
    const s2 = reducePaneActivity(s1, { type: "CLAIM", claimId: "pane-claim-1" });
    expect(s2).toBe(s1);
  });

  test("maintains LIFO order across visibility, focus, and unmount", () => {
    const registry = createPaneActivityRegistry();
    const paneA = registry.registerPane(true);
    const paneB = registry.registerPane(true);

    expect(paneA.isActive()).toBe(false);
    expect(paneB.isActive()).toBe(true);
    expect(registry.getActiveClaimId()).toBe(paneB.claimId);

    paneA.focus();
    expect(paneA.isActive()).toBe(true);
    expect(paneB.isActive()).toBe(false);

    paneA.setVisible(false);
    expect(paneA.isActive()).toBe(false);
    expect(paneB.isActive()).toBe(true);

    // Focusing an invisible pane does not steal activity.
    paneA.focus();
    expect(paneB.isActive()).toBe(true);

    paneB.dispose();
    expect(paneB.isActive()).toBe(false);
    expect(registry.getActiveClaimId()).toBeNull();
  });
});
