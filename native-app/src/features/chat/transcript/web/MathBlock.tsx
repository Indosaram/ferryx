import { memo } from "react";

import { packed } from "../../../files/generated/documentPage";
import { style } from "../../../files/generated/style";
import { useActions } from "../context";
import { WebBlock } from "./WebBlock";

/** Paragraphs with formulas in them, drawn by the page that also shows markdown files. */
export const MathBlock = memo(function MathBlock({ text }: { text: string }) {
  const { openLink } = useActions();
  const lines = text.split("\n").length + text.length / 45;
  return <WebBlock testID="math-block" content={{ kind: "markdown", text }} page={packed} style={style} guess={Math.round(lines * 26)} onLink={openLink} />;
});
