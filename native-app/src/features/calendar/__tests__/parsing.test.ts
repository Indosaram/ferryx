import { buildGoogleCalendarUrl, encodeUtf8Base64 } from "../parsing";

describe("buildGoogleCalendarUrl", () => {
  it("percent-encodes base64 + and / characters in the eid query parameter", () => {
    const uid = ">>>???";
    const calendarId = "cal";
    const rawBase64 = encodeUtf8Base64(`${uid} ${calendarId}`).replace(/=/g, "");
    expect(rawBase64).toContain("+");
    expect(rawBase64).toContain("/");

    const url = buildGoogleCalendarUrl(uid, calendarId);
    expect(url).not.toContain("+");
    expect(new URL(url).searchParams.get("eid")).toBe(rawBase64);
  });
});
