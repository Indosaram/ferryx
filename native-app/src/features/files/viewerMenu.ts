import { strings } from "../../strings";
import type { MenuAction } from "../../ui";
import type { PageCommand, PageDocument } from "./protocol";
import { hasSource, SPEEDS, type ViewerAction, type ViewerState } from "./viewerState";

export type MenuPorts = Readonly<{
  /** The file as it was read; `shown` may be its source instead. */
  document: PageDocument;
  shown: PageDocument;
  state: ViewerState;
  act: (action: ViewerAction) => void;
  run: (command: PageCommand) => void;
  copyPath: () => void;
  copyText: (text: string) => void;
  openIn: () => void;
  reload: () => void;
  showOutline: () => void;
}>;

/** The rarely used half of what a viewer can do; the bar below it has the rest. */
export function viewerMenu({ document, shown, state, act, run, copyPath, copyText, openIn, reload, showOutline }: MenuPorts): MenuAction[] {
  const say = strings.files;
  const toggle = (label: string, name: "raw" | "wrapped" | "checkerboard" | "loop", command: (on: boolean) => PageCommand): MenuAction => ({
    label,
    selected: state[name],
    onSelect() {
      run(command(!state[name]));
      act({ type: "toggle", name });
    },
  });
  const own: MenuAction[] = [];
  if (hasSource(document)) own.push({ label: state.source ? say.viewRendered : say.viewSource, icon: "document", onSelect: () => act({ type: "source", on: !state.source }) });
  if (state.headings.length > 0) own.push({ label: say.contents, icon: "outline", onSelect: showOutline });
  switch (shown.kind) {
    case "text":
      own.push(toggle(say.wrap, "wrapped", (on) => ({ do: "wrap", on })));
      break;
    case "csv":
      own.push({
        label: state.raw ? say.showTable : say.showRaw,
        onSelect() {
          run({ do: "raw", on: !state.raw });
          act({ type: "toggle", name: "raw" });
        },
      });
      break;
    case "image":
      own.push(
        { label: say.actualSize, onSelect: () => run({ do: "zoom", to: "actual" }) },
        toggle(say.checkerboard, "checkerboard", (on) => ({ do: "checkerboard", on })),
        { label: say.copyImage, icon: "copy", onSelect: () => run({ do: "copyImage" }) },
      );
      break;
    case "video":
      own.push({ label: say.copyFrame, icon: "copy", onSelect: () => run({ do: "snapshot" }) });
      break;
    case "pdf":
      own.push({ label: say.actualSize, onSelect: () => run({ do: "zoom", to: "actual" }) });
      break;
    case "audio":
    case "markdown":
    case "html":
    case "notebook":
      break;
  }
  if ("text" in document) own.push({ label: say.copyContents, icon: "copy", onSelect: () => copyText(document.text) });
  return [
    ...own,
    { label: say.copyPath, icon: "link", onSelect: copyPath },
    { label: say.openIn, icon: "attach", onSelect: openIn },
    { label: say.reload, icon: "refresh", onSelect: reload },
  ];
}

export const speedMenu = (speed: number, choose: (rate: number) => void): MenuAction[] =>
  SPEEDS.map((rate) => ({ label: strings.files.speed(rate), selected: rate === speed, onSelect: () => choose(rate) }));
