/**
 * The two places Ferryx's Markdown departs from CommonMark and remark-math. Both are micromark
 * tokenizers, so code spans, fences, link destinations and backslash escapes are already out of
 * reach: nothing here rewrites source text.
 */
import type { Code, Construct, Extension, State, Tokenizer } from "micromark-util-types";
import type { Processor } from "unified";

const ASTERISK = 42;
const BACKSLASH = 92;
const DOLLAR = 36;

const CJK = /[\p{Script=Hangul}\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}]/u;
const PUNCTUATION = /[\p{P}\p{S}]/u;
const WHITESPACE = /\s/u;

const isCjk = (code: Code) => code !== null && code > 0 && CJK.test(String.fromCharCode(code));
const isPunctuation = (code: Code) => code !== null && code > 0 && PUNCTUATION.test(String.fromCharCode(code));
/** Negative codes are micromark's line endings, tabs and virtual spaces. */
const isSpace = (code: Code) => code !== null && (code < 0 || WHITESPACE.test(String.fromCharCode(code)));

/**
 * `**text)**은`: CommonMark refuses to close strong between punctuation and a letter, but Korean,
 * Chinese and Japanese attach particles without a space. Only that exact shape (and its opening
 * mirror, `은**(text**`) is taken over; every other run is left to core attention.
 */
const tokenizeCjkStrong: Tokenizer = function (effects, ok, nok) {
  const previous = this.previous;
  let size = 0;
  const inside: State = (code) => {
    if (code === ASTERISK) {
      effects.consume(code);
      size += 1;
      return inside;
    }
    const relaxed = (isCjk(previous) && isPunctuation(code)) || (isPunctuation(previous) && isCjk(code));
    if (size !== 2 || !relaxed) return nok(code);
    const token = effects.exit("attentionSequence");
    token._open = true;
    token._close = true;
    return ok(code);
  };
  return (code) => {
    effects.enter("attentionSequence");
    return inside(code);
  };
};

const cjkStrong: Construct = {
  name: "cjkStrong",
  tokenize: tokenizeCjkStrong,
  // Pairing stays core's: its resolver matches these sequences like any other asterisk run.
  resolveAll(events, context) {
    const attention = context.parser.constructs.insideSpan.null!.find(
      (construct): construct is Construct => "name" in construct && construct.name === "attention",
    )!;
    return attention.resolveAll!(events, context);
  },
};

/** Succeeds when the `$` here has a later `$` that must not close it (`$5 and $10`). */
const tokenizeInvalidDollarPair: Tokenizer = function (effects, ok, nok) {
  let previous: Code = DOLLAR;
  const body: State = (code) => {
    if (code === null) return nok(code);
    if (code === DOLLAR) {
      if (isSpace(previous)) return ok(code);
      effects.consume(code);
      return afterCloser;
    }
    previous = code;
    // -5, -4 and -3 are line endings, which must be their own token.
    if (code < -2) {
      effects.exit("data");
      effects.enter("lineEnding");
      effects.consume(code);
      effects.exit("lineEnding");
      effects.enter("data");
      return body;
    }
    effects.consume(code);
    return code === BACKSLASH ? escaped : body;
  };
  const escaped: State = (code) => {
    if (code === null || code < -2) return body(code);
    effects.consume(code);
    return body;
  };
  const afterCloser: State = (code) => {
    effects.exit("data");
    return code !== null && code >= 48 && code <= 57 ? ok(code) : nok(code);
  };
  const first: State = (code) => {
    if (code === null || code === DOLLAR) return nok(code);
    if (isSpace(code)) return ok(code);
    return body(code);
  };
  return (code) => {
    effects.enter("data");
    effects.consume(code);
    return first;
  };
};

const invalidDollarPair: Construct = { tokenize: tokenizeInvalidDollarPair, partial: true };

/** Takes a `$` as plain text before remark-math can pair it, under Pandoc's delimiter rules. */
const literalDollar: Construct = {
  name: "literalDollar",
  previous: (code) => code !== DOLLAR,
  tokenize(effects, ok, nok) {
    const literal: State = (code) => {
      effects.enter("data");
      effects.consume(code);
      effects.exit("data");
      return ok;
    };
    return (code) => effects.check(invalidDollarPair, literal, nok)(code);
  },
};

function addSyntax(processor: Processor, extension: Extension): void {
  const data = processor.data() as { micromarkExtensions?: Extension[] };
  (data.micromarkExtensions ??= []).push(extension);
}

export function remarkCjkStrong(this: Processor): void {
  addSyntax(this, { text: { [ASTERISK]: cjkStrong } });
}

/** Must be registered after remark-math, so it is tried before the math tokenizer. */
export function remarkStrictDollars(this: Processor): void {
  addSyntax(this, { text: { [DOLLAR]: literalDollar } });
}

/**
 * Whether a body carries math worth loading the renderer for. A price range (`$5 and $10`) and a
 * shell variable pair (`$PATH and $HOME`) are prose.
 */
export function markdownTextHasMath(text: string): boolean {
  return /\$\$[\s\S]+?\$\$/.test(text) || /\$(?!\s)[^$\n]*[^$\s]\$(?!\d)/.test(text);
}
