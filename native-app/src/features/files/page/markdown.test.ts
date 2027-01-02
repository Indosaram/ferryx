import { openMarkdown } from "./markdown";
import { emptyPage } from "./testing";

test("tapping a local image before it loads does not open an empty lightbox", () => {
  emptyPage(600);
  const root = document.getElementById("root")!;
  openMarkdown("[pic](https://www.google.com/search?q=local.png)", root);
  root.querySelector<HTMLButtonElement>("button.picture")!.click();
  expect(document.querySelector(".lightbox")).toBeNull();
});

test("jumping to a heading named Root scrolls the heading rather than #root", () => {
  emptyPage(600);
  const root = document.getElementById("root")!;
  const rootScroll = jest.fn();
  root.scrollIntoView = rootScroll;
  const view = openMarkdown("# Root", root);
  const heading = root.querySelector("h1")!;
  const headingScroll = jest.fn();
  heading.scrollIntoView = headingScroll;
  view.jump!({ id: "root" });
  expect(headingScroll).toHaveBeenCalledWith({ block: "start" });
  expect(rootScroll).not.toHaveBeenCalled();
});
