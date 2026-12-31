import * as core from "@ferryx/remote-core/webrtcCarrier";
import { webCrypto } from "./platformPorts";

export {
  DATA_CHANNEL_CHUNK_BYTES,
  DATA_CHANNEL_HIGH_WATER_BYTES,
  DATA_CHANNEL_LABEL,
  DATA_CHANNEL_LOW_WATER_BYTES,
  dataChannelCarrier,
  DirectPathError,
  ICE_GATHER_BUDGET_MS,
  tunnelOfferSignal,
  WEBRTC_OFFER_PATH,
  type DirectPathFailureReason,
  type WebRtcAnswer,
  type WebRtcCarrierSession,
  type WebRtcOffer,
} from "@ferryx/remote-core/webrtcCarrier";

export type CreatePeerConnection = (configuration: RTCConfiguration) => RTCPeerConnection;

/** True where the page can open a peer connection (every current browser and mobile webview). */
export function webRtcAvailable(): boolean {
  return typeof globalThis.RTCPeerConnection === "function";
}

export interface NegotiateWebRtcOptions extends Omit<core.NegotiateWebRtcOptions, "createPeerConnection" | "random"> {
  /** Defaults to the browser's RTCPeerConnection. */
  createPeerConnection?: CreatePeerConnection;
}

/** Creates the peer and its one ordered reliable channel, and exchanges descriptions. */
export function negotiateWebRtcCarrier(options: NegotiateWebRtcOptions): Promise<core.WebRtcCarrierSession> {
  return core.negotiateWebRtcCarrier({
    ...options,
    createPeerConnection: options.createPeerConnection ?? ((configuration) => new RTCPeerConnection(configuration)),
    random: webCrypto,
  });
}
