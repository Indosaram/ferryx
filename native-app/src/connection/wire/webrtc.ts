import type { RelayE2EConnection } from "../../../../packages/remote-core/src/relayE2E";
import { openTunnelMux, type TunnelMux } from "../../../../packages/remote-core/src/tunnelMux";
import { createTunnelTransport } from "../../../../packages/remote-core/src/tunnelTransport";
import { DirectPathError, negotiateWebRtcCarrier, tunnelOfferSignal } from "../../../../packages/remote-core/src/webrtcCarrier";

import { byteCarrier, tunnelByteStream } from "../../../modules/ferryx-core/src/remoteCore";
import { ConnectionError } from "../faults";
import type { WirePorts } from "./ports";
import type { DirectRoute } from "./routed";
import { directRouteOver } from "./streams";
import { HANDSHAKE_TIMEOUT_MS, type OpenedTransport } from "./tunnels";

export interface WebRtcParams {
  machineId: string;
  enrollmentEpoch: string;
  attachPublicKey: string;
  deviceToken: string;
  stunServers: readonly string[];
  /** Carries the offer, so only the paired phone can make one. */
  relay: RelayE2EConnection;
}

/** A data channel to the computer with the same pinned handshake inside as every other path. */
export async function openWebRtc(ports: WirePorts, params: WebRtcParams): Promise<DirectRoute> {
  if (!ports.createPeerConnection) throw new DirectPathError("ice_failed", "this phone has no WebRTC");
  const session = await negotiateWebRtcCarrier({
    iceServers: params.stunServers,
    signal: tunnelOfferSignal(params.relay, params.deviceToken),
    createPeerConnection: ports.createPeerConnection,
    random: ports.crypto,
    clock: ports.clock,
  });
  let mux: TunnelMux;
  try {
    const tunnel = await ports.core.openTunnelOver(
      {
        machineId: params.machineId,
        sessionId: session.sessionId,
        enrollmentEpoch: params.enrollmentEpoch,
        pinnedMachineAttachPublicKey: params.attachPublicKey,
      },
      byteCarrier(session.carrier),
      { timeoutMs: HANDSHAKE_TIMEOUT_MS },
    );
    mux = await openTunnelMux(tunnelByteStream(tunnel), { clock: ports.clock }).catch(async (error: unknown) => {
      await tunnel.close();
      throw error;
    });
  } catch (error) {
    session.close();
    const code = (error as { code?: unknown }).code;
    throw new DirectPathError("attach_failed", "the direct attach failed", typeof code === "string" ? code : undefined);
  }
  const openChannel = (): OpenedTransport => {
    const transport = createTunnelTransport(mux.openChannel(), { crypto: ports.crypto, clock: ports.clock });
    return { transport, close: () => transport.close() };
  };
  const route = directRouteOver("webrtc", openChannel(), async () => {
    if (mux.isClosed) throw new ConnectionError("CONNECTION_CLOSED", "the data channel is closed");
    return openChannel();
  });
  void Promise.race([session.closed, mux.closed]).then(() => route.close());
  void route.closed.then(() => {
    mux.close();
    session.close();
  });
  // Why the channel went away is what the retry log shows.
  const closed = Promise.race([session.closed, mux.closed.then(() => "channel_closed" as const), route.closed]);
  return { ...route, closed };
}
