import { openNotebook } from "./notebook";
import { emptyPage } from "./testing";

test("jumping to a notebook heading named Root scrolls the heading rather than #root", () => {
  emptyPage(600);
  const root = document.getElementById("root")!;
  const rootScroll = jest.fn();
  root.scrollIntoView = rootScroll;
  const ipynb = JSON.stringify({
    nbformat: 4,
    nbformat_minor: 5,
    metadata: {},
    cells: [{ cell_type: "markdown", metadata: {}, source: ["# Root"] }],
  });
  const view = openNotebook(ipynb, root);
  const heading = root.querySelector("h1")!;
  const headingScroll = jest.fn();
  heading.scrollIntoView = headingScroll;
  view.jump!({ id: "root" });
  expect(headingScroll).toHaveBeenCalledWith({ block: "start" });
  expect(rootScroll).not.toHaveBeenCalled();
});
