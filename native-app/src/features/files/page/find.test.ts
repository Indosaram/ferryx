import { mark, rangesOf } from "./find";

test("clearing a search removes the fallback selection when CSS Highlights are unavailable", () => {
  document.body.innerHTML = "<p>hello world</p>";
  const { ranges } = rangesOf(document.body, "hello");
  expect(ranges).toHaveLength(1);
  mark(ranges, ranges[0]);
  expect(getSelection()?.rangeCount).toBe(1);
  mark([], undefined);
  expect(getSelection()?.rangeCount).toBe(0);
});
