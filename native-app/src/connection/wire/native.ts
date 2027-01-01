// The native modules the engine uses. They are loaded by the first use: loading the core starts
// Rust, which needs a build that has it.
import type { CreatePeerConnection } from "../../../../packages/remote-core/src/webrtcCarrier";
import type { TunnelCryptoPort } from "../../../../packages/remote-core/src/ports";

import { tunnelCryptoPort } from "../../../modules/ferryx-core/src/remoteCore";
import type { TunnelCore } from "./tunnels";

export interface Native {
  core: TunnelCore;
  crypto: TunnelCryptoPort;
  createPeerConnection: CreatePeerConnection;
  randomUUID(): string;
  sha256Hex(text: string): Promise<string>;
}

let loaded: Native | null = null;

export function loadNative(): Native {
  if (loaded) return loaded;
  const { core } = require("../../../modules/ferryx-core/src") as typeof import("../../../modules/ferryx-core/src");
  const Crypto = require("expo-crypto") as typeof import("expo-crypto");
  const { RTCPeerConnection } = require("react-native-webrtc") as typeof import("react-native-webrtc");
  loaded = {
    core,
    crypto: tunnelCryptoPort({
      getRandomBytes: (length) => Crypto.getRandomBytes(length),
      sha1: (data) => Crypto.digest(Crypto.CryptoDigestAlgorithm.SHA1, data.slice()),
    }),
    // Its channel has the methods the package uses, under types of its own.
    createPeerConnection: ((configuration: ConstructorParameters<typeof RTCPeerConnection>[0]) => new RTCPeerConnection(configuration)) as unknown as CreatePeerConnection,
    randomUUID: () => Crypto.randomUUID(),
    sha256Hex: (text) => Crypto.digestStringAsync(Crypto.CryptoDigestAlgorithm.SHA256, text),
  };
  return loaded;
}
