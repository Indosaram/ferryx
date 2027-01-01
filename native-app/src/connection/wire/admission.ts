// Whether a computer still takes this phone, asked at an endpoint that only paired phones may read.
// Its health check answers everyone, so it says nothing about a token.
import { ConnectionError } from "../faults";

/** The major version of the wire schema, as `SCHEMA_MAJOR` in crates/ferryx-remote-gateway has it. */
const SCHEMA_MAJOR = 1;

export function admits({ status, body }: { status: number; body: Uint8Array }): boolean {
  const answer = objectOf(body);
  if (status === 401 || status === 403 || answer.code === "UNAUTHORIZED") return false;
  // A computer that names no version is older, and never stopped for that.
  const { schemaMajor } = answer;
  if (Number.isInteger(schemaMajor) && schemaMajor !== SCHEMA_MAJOR) {
    throw new ConnectionError("SCHEMA_INCOMPATIBLE", "the computer speaks another schema version");
  }
  return true;
}

export function objectOf(body: Uint8Array): Record<string, unknown> {
  try {
    const value: unknown = JSON.parse(new TextDecoder().decode(body));
    return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : {};
  } catch {
    return {};
  }
}
