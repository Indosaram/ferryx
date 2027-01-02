import { parseAddressList } from "../../../../../ui/src/mail/app/utils/addresses";
import { isValidEmail } from "../../../../../ui/src/mail/app/utils/email";

export { isValidEmail, parseAddressList };

/** Splits at commas, semicolons and line ends that are not part of a name in quotes. */
export function splitRecipients(text: string): string[] {
  const found: string[] = [];
  let word = "";
  let quoted = false;
  let angle = false;
  let escaped = false;
  const end = () => {
    if (word.trim()) found.push(word.trim());
    word = "";
  };
  for (const letter of text) {
    if (escaped) escaped = false;
    else if (quoted && letter === "\\") escaped = true;
    else if (letter === '"') quoted = !quoted;
    else if (!quoted && letter === "<") angle = true;
    else if (!quoted && letter === ">") angle = false;
    else if (!quoted && !angle && /[,;\n]/.test(letter)) {
      end();
      continue;
    }
    word += letter;
  }
  end();
  return found;
}

/** The bare address, in small letters, for comparing. */
export const addressOf = (recipient: string): string => (/<([^>]+)>\s*$/.exec(recipient)?.[1] ?? recipient).trim().toLowerCase();

/** Without what is there already. */
export function withRecipients(list: readonly string[], more: readonly string[]): string[] {
  const known = new Set(list.map(addressOf));
  return [...list, ...more.filter((recipient) => !known.has(addressOf(recipient)) && known.add(addressOf(recipient)))];
}

/** A contact as it is written into the message. */
export function contactRecipient({ name, email }: { name: string | null; email: string }): string {
  if (!name || name === email) return email;
  return /^[\p{L}\p{N} ]+$/u.test(name) ? `${name} <${email}>` : `"${name.replace(/["\\]/g, "\\$&")}" <${email}>`;
}

/** The short form of a chip. */
export const recipientLabel = (recipient: string): string => /^\s*"?(.*?)"?\s*<[^>]+>\s*$/.exec(recipient)?.[1]?.replace(/\\(.)/g, "$1") || recipient.replace(/^<|>$/g, "");
