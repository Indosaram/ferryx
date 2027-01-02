// Cuts a markdown text into pieces that can be drawn on their own. Text that is still being written only
// changes its last piece, so the pieces before it are neither read nor drawn again.

/** Pieces are joined up to this size: one short paragraph is too little for a row of the list. */
const PIECE = 1_200;

const FENCE = /^ {0,3}(`{3,}|~{3,})(.*)$/;
const MATH = /^ {0,3}\$\$/;
const DEFINITION = /^ {0,3}\[[^\]]+\]:/m;
/** A line that belongs to what stands above the blank line before it: a list goes on, or an indented part of it. */
const CONTINUES = /^(?:\s|[-*+]\s|\d{1,9}[.)]\s)/;

/** Where the blocks of the text start that no block before them can reach into. */
function blocksOf(text: string): string[] {
  const blocks: string[] = [];
  let block: string[] = [];
  let fence: string | null = null;
  let math = false;
  let blank = false;
  for (const line of text.split("\n")) {
    const open = fence !== null || math;
    if (!open && blank && line.trim() && !CONTINUES.test(line)) {
      blocks.push(block.join("\n"));
      block = [];
    }
    block.push(line);
    const mark = math ? null : FENCE.exec(line);
    if (mark) {
      if (fence === null) fence = mark[1]!;
      else if (mark[1]![0] === fence[0] && mark[1]!.length >= fence.length && !mark[2]!.trim()) fence = null;
    } else if (fence === null && MATH.test(line) && (math || !line.trim().slice(2).includes("$$"))) math = !math;
    blank = fence === null && !math && !line.trim();
  }
  blocks.push(block.join("\n"));
  return blocks;
}

export function splitMarkdown(text: string): readonly string[] {
  // A link can name its address at the end of the text, which only the whole of it knows.
  if (text.length <= PIECE || DEFINITION.test(text)) return [text];
  const pieces: string[] = [];
  let piece = "";
  for (const block of blocksOf(text)) {
    if (piece && piece.length + block.length > PIECE) {
      pieces.push(piece);
      piece = block;
    } else piece = piece ? `${piece}\n${block}` : block;
  }
  return piece.trim() ? [...pieces, piece] : pieces;
}
