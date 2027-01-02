import type { Link } from "../../../connection/link";
import { ChatRefused, createChatRequests } from "./requests";

const linkOf = (text: string, status = 200): Pick<Link, "connection"> => ({
  connection: () =>
    ({
      fetch: async () => ({ status, body: new TextEncoder().encode(text) }),
    }) as unknown as ReturnType<Link["connection"]>,
});

describe("createChatRequests.providerSession", () => {
  it("throws MALFORMED_RESPONSE on invalid JSON or unexpected 200 payload", async () => {
    await expect(createChatRequests(linkOf("<html>error</html>"), "s1", "codex").providerSession()).rejects.toMatchObject({
      name: "ChatRefused",
      code: "MALFORMED_RESPONSE",
    });
    await expect(createChatRequests(linkOf('{"ok":true}'), "s1", "codex").providerSession()).rejects.toBeInstanceOf(ChatRefused);
  });

  it("returns null for a valid empty sessions response", async () => {
    await expect(createChatRequests(linkOf('{"sessions":[]}'), "s1", "codex").providerSession()).resolves.toBeNull();
  });
});
