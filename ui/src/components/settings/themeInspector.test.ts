import { afterEach, describe, expect, it } from "vitest";
import { inspectThemeRoleAtElement } from "./themeInspector";

afterEach(() => {
  document.body.innerHTML = "";
});

describe("inspectThemeRoleAtElement for Maho Browser surfaces", () => {
  it("maps contents header toolbar to toolbar", () => {
    document.body.innerHTML = `
      <section class="maho-canvas">
        <div class="maho-contents-header" data-maho-toolbar="">
          <button type="button" id="target">Reload</button>
        </div>
      </section>
    `;
    const inspection = inspectThemeRoleAtElement(document.getElementById("target")!);
    expect(inspection?.primaryRole).toBe("toolbar");
    expect(inspection?.roles).toContain("canvas");
  });

  it("maps selected sidebar rows and favorite tiles to sidebarRowSelected before sidebar", () => {
    document.body.innerHTML = `
      <aside class="maho-drawer bg-worktree-sidebar" data-slot="sidebar">
        <div class="maho-sidebar" data-slot="sidebar-inner">
          <div class="maho-row" data-selected="true"><span id="selected-row">GitHub</span></div>
          <div class="maho-row"><span id="idle-row">Docs</span></div>
          <div class="maho-favorite-tile" data-selected="true"><span id="selected-fav">Linear</span></div>
        </div>
      </aside>
    `;
    expect(inspectThemeRoleAtElement(document.getElementById("selected-row")!)?.primaryRole).toBe("sidebarRowSelected");
    expect(inspectThemeRoleAtElement(document.getElementById("selected-fav")!)?.primaryRole).toBe("sidebarRowSelected");
    expect(inspectThemeRoleAtElement(document.getElementById("idle-row")!)?.primaryRole).toBe("sidebar");
  });

  it("maps empty canvas to canvas and empty search pill to surfaceRaised", () => {
    document.body.innerHTML = `
      <section class="maho-canvas">
        <div class="maho-canvas__empty" id="empty-bg">
          <button type="button" class="maho-search-pill maho-canvas__empty-pill" id="empty-pill">Search</button>
        </div>
      </section>
    `;
    expect(inspectThemeRoleAtElement(document.getElementById("empty-bg")!)?.primaryRole).toBe("canvas");
    expect(inspectThemeRoleAtElement(document.getElementById("empty-pill")!)?.primaryRole).toBe("surfaceRaised");
  });

  it("maps floating overlays and popovers to surfaceOverlay", () => {
    document.body.innerHTML = `
      <div class="maho-command-panel"><span id="cmd">Command</span></div>
      <div class="maho-switcher-panel"><span id="switcher">Switch</span></div>
      <section class="maho-mini-card"><span id="mini">Mini</span></section>
      <div class="maho-space-popover"><span id="popover">Icon</span></div>
    `;
    expect(inspectThemeRoleAtElement(document.getElementById("cmd")!)?.primaryRole).toBe("surfaceOverlay");
    expect(inspectThemeRoleAtElement(document.getElementById("switcher")!)?.primaryRole).toBe("surfaceOverlay");
    expect(inspectThemeRoleAtElement(document.getElementById("mini")!)?.primaryRole).toBe("surfaceOverlay");
    expect(inspectThemeRoleAtElement(document.getElementById("popover")!)?.primaryRole).toBe("surfaceOverlay");
  });

  it("maps sidebar cards (Now Playing and Agent Tasks) to surfaceRaised", () => {
    document.body.innerHTML = `
      <aside class="maho-sidebar">
        <div class="maho-now-playing"><span id="np">Track</span></div>
        <div class="maho-agent-tasks"><span id="agent">Task</span></div>
      </aside>
    `;
    expect(inspectThemeRoleAtElement(document.getElementById("np")!)?.primaryRole).toBe("surfaceRaised");
    expect(inspectThemeRoleAtElement(document.getElementById("agent")!)?.primaryRole).toBe("surfaceRaised");
  });

  it("maps docked Library to sidebar, overlay Library to surfaceOverlay, and selected rail item to sidebarRowSelected", () => {
    document.body.innerHTML = `
      <div data-maho-library="true">
        <button type="button" class="maho-library-rail__item" aria-selected="true"><span id="docked-selected">Archive</span></button>
        <div id="docked-body">Docked</div>
      </div>
      <div data-maho-library="true" data-maho-library-overlay="true">
        <button type="button" class="maho-library-rail__item" aria-selected="true"><span id="overlay-selected">Spaces</span></button>
        <div id="overlay-body">Overlay</div>
      </div>
    `;
    expect(inspectThemeRoleAtElement(document.getElementById("docked-body")!)?.primaryRole).toBe("sidebar");
    expect(inspectThemeRoleAtElement(document.getElementById("docked-selected")!)?.primaryRole).toBe("sidebarRowSelected");
    expect(inspectThemeRoleAtElement(document.getElementById("docked-selected")!)?.roles).toContain("sidebar");

    const overlayBody = inspectThemeRoleAtElement(document.getElementById("overlay-body")!);
    expect(overlayBody?.primaryRole).toBe("surfaceOverlay");
    expect(overlayBody?.roles).not.toContain("sidebar");

    const overlaySelected = inspectThemeRoleAtElement(document.getElementById("overlay-selected")!);
    expect(overlaySelected?.primaryRole).toBe("sidebarRowSelected");
    expect(overlaySelected?.roles).toContain("surfaceOverlay");
  });
});
