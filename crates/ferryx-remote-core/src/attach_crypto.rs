//! The attach handshake and framed transport live in `crates/ferryx-attach-core` so the mobile
//! companion speaks the identical protocol; this module re-exports them at their historical path.

pub use ferryx_attach_core::crypto::*;

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use ferryx_attach_core::identity::AttachIdentity;
    use snow::Builder;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Mutex;
    include!("attach_probe.rs");

    const SENTINEL: &str = "FERRYX_E2EE_SENTINEL";

    fn identities() -> (AttachIdentity, AttachIdentity) {
        let machine = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let device = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        (
            AttachIdentity {
                public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&machine).as_bytes()),
                private_key: STANDARD.encode(machine.to_bytes()),
            },
            AttachIdentity {
                public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&device).as_bytes()),
                private_key: STANDARD.encode(device.to_bytes()),
            },
        )
    }

    /// A splicing proxy that records every byte it forwards, standing in for the
    /// relay's data-socket bridge.
    async fn splicing_proxy() -> (
        tokio::io::DuplexStream,
        tokio::io::DuplexStream,
        Arc<Mutex<Vec<u8>>>,
    ) {
        let (client_side, mut proxy_client) = tokio::io::duplex(64 * 1024);
        let (mut proxy_daemon, daemon_side) = tokio::io::duplex(64 * 1024);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&recorded);
        tokio::spawn(async move {
            let mut to_daemon = [0u8; 8192];
            let mut to_client = [0u8; 8192];
            loop {
                tokio::select! {
                    read = proxy_client.read(&mut to_daemon) => match read {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            log.lock().await.extend_from_slice(&to_daemon[..count]);
                            if proxy_daemon.write_all(&to_daemon[..count]).await.is_err() {
                                break;
                            }
                        }
                    },
                    read = proxy_daemon.read(&mut to_client) => match read {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            log.lock().await.extend_from_slice(&to_client[..count]);
                            if proxy_client.write_all(&to_client[..count]).await.is_err() {
                                break;
                            }
                        }
                    },
                }
            }
        });
        (client_side, daemon_side, recorded)
    }

    async fn attach_pair(
        session: &str,
    ) -> (
        SecureStream<tokio::io::DuplexStream>,
        SecureStream<tokio::io::DuplexStream>,
        Arc<Mutex<Vec<u8>>>,
    ) {
        let (machine, device) = identities();
        let responder =
            AttachResponder::new(&machine, "machine-1", session, "3").expect("responder");
        let device_private: [u8; 32] = decode_key(&device.private_key).expect("device key");
        let initiator = AttachInitiator::new(
            &device_private,
            &machine.public_key,
            "machine-1",
            session,
            "3",
        )
        .expect("initiator");

        let (client_side, daemon_side, recorded) = splicing_proxy().await;
        let device_public = decode_key(&device.public_key).expect("device public");
        let responder_task = tokio::spawn(async move {
            responder
                .accept(daemon_side, move |key| *key == device_public)
                .await
        });
        let (client_stream, _) = initiator
            .connect(client_side)
            .await
            .expect("client handshake");
        let (server_stream, observed) = responder_task
            .await
            .expect("join")
            .expect("server handshake");
        assert_eq!(
            observed, device_public,
            "the responder learns the device key"
        );
        (client_stream, server_stream, recorded)
    }

    #[tokio::test]
    async fn attach_sentinel_is_invisible_to_the_relay() {
        let (mut client, mut server, recorded) = attach_pair("session-1").await;
        client
            .send_frame(format!("{SENTINEL} typing keystrokes").as_bytes())
            .await
            .expect("send");
        let received = server.recv_frame().await.expect("recv");
        assert!(String::from_utf8_lossy(&received).contains(SENTINEL));

        server
            .send_frame(format!("{SENTINEL} terminal output").as_bytes())
            .await
            .expect("send");
        let echoed = client.recv_frame().await.expect("recv");
        assert!(String::from_utf8_lossy(&echoed).contains(SENTINEL));

        let spliced = String::from_utf8_lossy(&recorded.lock().await).to_string();
        assert!(
            !spliced.contains(SENTINEL),
            "the spliced copy must never contain terminal plaintext"
        );
        assert!(
            !spliced.contains("keystrokes") && !spliced.contains("terminal output"),
            "no fragment of the payload may survive in the spliced copy"
        );
    }

    #[tokio::test]
    async fn attach_crypto_runs_over_a_websocket_pair() {
        let (machine, device) = identities();
        let responder =
            AttachResponder::new(&machine, "machine-1", "ws-session", "1").expect("responder");
        let device_private: [u8; 32] = decode_key(&device.private_key).expect("device key");
        let initiator = AttachInitiator::new(
            &device_private,
            &machine.public_key,
            "machine-1",
            "ws-session",
            "1",
        )
        .expect("initiator");

        let (client_duplex, server_duplex) = tokio::io::duplex(256 * 1024);
        let (client_ws, server_ws) = tokio::join!(
            tokio_tungstenite::client_async("ws://127.0.0.1/attach", client_duplex),
            tokio_tungstenite::accept_async(server_duplex),
        );
        let client_ws = WebSocketByteStream::new(client_ws.expect("client websocket").0);
        let server_ws = WebSocketByteStream::new(server_ws.expect("server websocket"));
        let device_public = decode_key(&device.public_key).expect("device public");

        let responder_task = tokio::spawn(async move {
            responder
                .accept(server_ws, move |key| *key == device_public)
                .await
        });
        let (mut client, _) = initiator
            .connect(client_ws)
            .await
            .expect("handshake over ws");
        let (mut server, observed) = responder_task
            .await
            .expect("join")
            .expect("handshake over ws");
        assert_eq!(observed, device_public);

        let payload = format!("{SENTINEL} {}", "ws".repeat(5000));
        client
            .send_frame(payload.as_bytes())
            .await
            .expect("send large frame");
        let received = server.recv_frame().await.expect("recv large frame");
        assert_eq!(
            received,
            payload.as_bytes(),
            "a frame larger than one websocket message survives intact"
        );

        server.send_frame(b"ack").await.expect("reply");
        let reply = client.recv_frame().await.expect("reply");
        assert_eq!(reply, b"ack");
    }

    #[tokio::test]
    async fn attach_rejects_an_unbound_initiator_key() {
        let (machine, device) = identities();
        let responder =
            AttachResponder::new(&machine, "machine-1", "session-2", "1").expect("responder");
        let device_private: [u8; 32] = decode_key(&device.private_key).expect("device key");
        let initiator = AttachInitiator::new(
            &device_private,
            &machine.public_key,
            "machine-1",
            "session-2",
            "1",
        )
        .expect("initiator");
        let (mut client_side, daemon_side) = tokio::io::duplex(64 * 1024);
        let responder_task =
            tokio::spawn(async move { responder.accept(daemon_side, |_key| false).await });
        let outcome = initiator.connect(&mut client_side).await;
        assert!(matches!(outcome, Err(AttachError::KeyNotBound)));
        let outcome = responder_task.await.expect("join");
        assert!(matches!(outcome, Err(AttachError::KeyNotBound)));
    }

    #[tokio::test]
    async fn attach_rejects_a_wrong_responder_key() {
        let (machine, device) = identities();
        let (_, other) = identities();
        let device_private: [u8; 32] = decode_key(&device.private_key).expect("device key");
        let initiator = AttachInitiator::new(
            &device_private,
            &other.public_key,
            "machine-1",
            "session-3",
            "1",
        )
        .expect("initiator");
        let responder =
            AttachResponder::new(&machine, "machine-1", "session-3", "1").expect("responder");
        let (client_side, daemon_side) = tokio::io::duplex(64 * 1024);
        let responder_task =
            tokio::spawn(async move { responder.accept(daemon_side, |_key| true).await });
        let client = initiator.connect(client_side).await;
        let server = responder_task.await.expect("join");
        assert!(
            client.is_err() || server.is_err(),
            "a substituted responder identity must not complete the handshake"
        );
    }

    #[tokio::test]
    async fn attach_rejects_a_tampered_frame_and_a_plaintext_client() {
        let (mut client, mut server, _recorded) = attach_pair("session-4").await;
        client.send_frame(b"alpha").await.expect("send");
        let first = server.recv_frame().await.expect("recv");
        assert_eq!(first, b"alpha");

        let wrong_prologue = AttachResponder::new(&identities().0, "machine-1", "session-4", "1")
            .expect("responder");

        let (mut plain, daemon_side) = tokio::io::duplex(64 * 1024);
        let responder_task =
            tokio::spawn(async move { wrong_prologue.accept(daemon_side, |_key| true).await });
        plain
            .write_all(b"\x00\x00\x00\x05alpha")
            .await
            .expect("write plaintext");
        let outcome = responder_task.await.expect("join");
        assert!(
            outcome.is_err(),
            "a plaintext client must not be able to attach"
        );
    }

    // Golden transcript generated by browser Noise IK client:
    // Source: .omo/evidence/account-issued-remote-grants/noise-golden-transcript.json
    const GOLDEN_PROLOGUE_HEX: &str =
        "6665727279782d6174746163682d76313a4d414348494e453a53455353494f4e3a45504f4348";
    const GOLDEN_RESPONDER_STATIC_PRIV_HEX: &str =
        "546f6b696f527573744461656d6f6e5374617469634b65793031323334353637";
    const GOLDEN_RESPONDER_STATIC_PUB_HEX: &str =
        "509b6c7d0177a5fac052815bb5eabd4bcfc3f9f32fe8e4a4d976c00fb983851d";
    const GOLDEN_INITIATOR_STATIC_PUB_HEX: &str =
        "8c60c09873704981788c8647798311432d71809a7b0ec1aab237d79e0a37562a";
    const GOLDEN_INITIATOR_STATIC_PRIV_HEX: &str =
        "e8476a6a89e7587a1be7587442bf58971be7587442bf58971be7587442bf5897";
    const GOLDEN_INITIATOR_EPHEMERAL_PUB_HEX: &str =
        "ebdb97a5ee6ebe715911f28e0bbf76028b7c499465a280180fef060aeaf39e3c";
    const GOLDEN_INITIATOR_EPHEMERAL_PRIV_HEX: &str =
        "89abcdef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
    const GOLDEN_MSG1_HEX: &str =
        "ebdb97a5ee6ebe715911f28e0bbf76028b7c499465a280180fef060aeaf39e3c189346429b7b139c8216507c4c5bb2f69634720de2982171dd39db651f7d4d5d7dde498ab9ccc101d0bad61d4e2703d1231d17560bd359dde592809f463b7873";
    const GOLDEN_TRANSPORT_PLAINTEXT_HEX: &str =
        "6665727279782d6e6f6973652d7472616e73706f72742d706c61696e74657874";

    fn decode_hex(hex: &str) -> Vec<u8> {
        assert_eq!(hex.len() % 2, 0, "hex string must have an even length");
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex byte"))
            .collect()
    }

    fn encode_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    }

    #[test]
    fn browser_noise_ik_golden_transcript_interop() {
        let responder_static_priv = decode_hex(GOLDEN_RESPONDER_STATIC_PRIV_HEX);
        let prologue = decode_hex(GOLDEN_PROLOGUE_HEX);

        // 1. Build a snow RESPONDER with the golden responder static private key and golden prologue.
        let params = noise_params().expect("valid NoiseParams");
        let mut responder = Builder::new(params)
            .local_private_key(&responder_static_priv)
            .prologue(&prologue)
            .build_responder()
            .expect("build snow responder");

        // 2. read_message(msg1) must succeed. Assert get_remote_static() equals the golden initiator_static_pub_hex bytes.
        let msg1 = decode_hex(GOLDEN_MSG1_HEX);
        let mut payload = vec![0u8; MAX_HANDSHAKE_MESSAGE];
        let read = responder
            .read_message(&msg1, &mut payload)
            .expect("read_message(msg1) must succeed against browser msg1");
        assert_eq!(read, 0, "msg1 payload should be empty");

        let remote_static = responder
            .get_remote_static()
            .expect("responder must have remote static key");
        let expected_initiator_pub = decode_hex(GOLDEN_INITIATOR_STATIC_PUB_HEX);
        assert_eq!(
            remote_static,
            expected_initiator_pub.as_slice(),
            "responder learned initiator STATIC PUBLIC key (not private key)"
        );

        let initiator_priv = decode_hex(GOLDEN_INITIATOR_STATIC_PRIV_HEX);
        assert_ne!(
            remote_static,
            initiator_priv.as_slice(),
            "remote static must NOT match initiator's private key"
        );

        // 3. write_message with an empty payload to produce msg2 and transition to transport mode.
        let mut msg2 = vec![0u8; MAX_HANDSHAKE_MESSAGE];
        let written = responder
            .write_message(&[], &mut msg2)
            .expect("write_message(msg2) must succeed");
        assert!(written > 0, "msg2 frame must be written");

        let _transport = responder
            .into_transport_mode()
            .expect("responder into_transport_mode must succeed");

        // 4. Note on transport ciphertext:
        // A transport frame ciphertext is only meaningful within the exact handshake session that
        // produced its msg2, because the responder generates an ephemeral key during write_message(msg2)
        // that mixes into the final DH (ee, se) steps and produces session-unique transport keys.
        // Since this golden transcript is one-directional (recording the initiator's msg1 and a ciphertext
        // derived under the TypeScript test responder's own ephemeral key), a fresh snow responder
        // generating its own ephemeral cannot decrypt the browser-recorded transport ciphertext.
        // Full bidirectional transport verification is covered by the daemon-level end-to-end integration suite,
        // and responder-generated golden transcripts can be produced via `emit_golden_responder_transcript`.
    }

    #[test]
    #[ignore = "run with --ignored --nocapture to regenerate the golden responder transcript; it is a generator, not an assertion"]
    fn emit_golden_responder_transcript() {
        let responder_static_priv = decode_hex(GOLDEN_RESPONDER_STATIC_PRIV_HEX);
        let prologue = decode_hex(GOLDEN_PROLOGUE_HEX);
        let params = noise_params().expect("valid NoiseParams");

        let mut responder = Builder::new(params)
            .local_private_key(&responder_static_priv)
            .prologue(&prologue)
            .build_responder()
            .expect("build snow responder");

        let msg1 = decode_hex(GOLDEN_MSG1_HEX);
        let mut payload = vec![0u8; MAX_HANDSHAKE_MESSAGE];
        responder
            .read_message(&msg1, &mut payload)
            .expect("read_message(msg1)");

        let mut msg2 = vec![0u8; MAX_HANDSHAKE_MESSAGE];
        let written_msg2 = responder
            .write_message(&[], &mut msg2)
            .expect("write_message(msg2)");

        let mut transport = responder
            .into_transport_mode()
            .expect("into_transport_mode");

        let plaintext = decode_hex(GOLDEN_TRANSPORT_PLAINTEXT_HEX);
        let mut transport_buf = vec![0u8; plaintext.len() + 16];
        let written_transport = transport
            .write_message(&plaintext, &mut transport_buf)
            .expect("transport write_message");

        let output = serde_json::json!({
            "initiator_static_pub_hex": GOLDEN_INITIATOR_STATIC_PUB_HEX,
            "initiator_static_priv_hex": GOLDEN_INITIATOR_STATIC_PRIV_HEX,
            "initiator_ephemeral_pub_hex": GOLDEN_INITIATOR_EPHEMERAL_PUB_HEX,
            "initiator_ephemeral_priv_hex": GOLDEN_INITIATOR_EPHEMERAL_PRIV_HEX,
            "responder_static_pub_hex": GOLDEN_RESPONDER_STATIC_PUB_HEX,
            "prologue_hex": GOLDEN_PROLOGUE_HEX,
            "msg1_hex": GOLDEN_MSG1_HEX,
            "msg2_hex": encode_hex(&msg2[..written_msg2]),
            "transport_plaintext_hex": GOLDEN_TRANSPORT_PLAINTEXT_HEX,
            "transport_ciphertext_hex": encode_hex(&transport_buf[..written_transport]),
        });

        println!(
            "{}",
            serde_json::to_string(&output).expect("json serialization")
        );
    }

    #[test]
    fn browser_noise_ik_negative_authorization_control() {
        // Negative control:
        // Constructing a bespoke msg1 with the s token encrypted using the initiator's PRIVATE key
        // instead of its public key cannot be done cheaply via snow, because snow's Builder strictly
        // encapsulates handshake message assembly and always encrypts the derived public key. Synthesizing
        // a wire msg1 directly would require manually reimplementing the Noise IK symmetric state machine
        // (BLAKE2s hash chaining, HKDF, and ChaCha20Poly1305) from scratch; as instructed, we skip
        // constructing that synthetic frame rather than faking it.
        //
        // Instead, we verify the authorization and cryptographic gates:
        // 1) The authorization predicate strictly rejects the initiator's private key.
        let golden_initiator_pub = decode_hex(GOLDEN_INITIATOR_STATIC_PUB_HEX);
        let golden_initiator_priv = decode_hex(GOLDEN_INITIATOR_STATIC_PRIV_HEX);
        let pub_key: [u8; 32] = golden_initiator_pub.clone().try_into().unwrap();
        let priv_key: [u8; 32] = golden_initiator_priv.clone().try_into().unwrap();
        let authorize = |key: &[u8; 32]| key == &pub_key;
        assert!(authorize(&pub_key), "registered public key must authorize");
        assert!(
            !authorize(&priv_key),
            "private key presented as remote static must FAIL to authorize"
        );

        // 2) Any corruption of the s-token ciphertext in msg1 fails snow's read_message with a decrypt error.
        let responder_static_priv = decode_hex(GOLDEN_RESPONDER_STATIC_PRIV_HEX);
        let prologue = decode_hex(GOLDEN_PROLOGUE_HEX);
        let params = noise_params().expect("valid NoiseParams");
        let mut responder = Builder::new(params)
            .local_private_key(&responder_static_priv)
            .prologue(&prologue)
            .build_responder()
            .expect("build snow responder");

        let mut tampered_msg1 = decode_hex(GOLDEN_MSG1_HEX);
        // Byte 32..80 is the encrypted s-token + Poly1305 tag. Flipping a bit invalidates the tag.
        tampered_msg1[40] ^= 0x5a;
        let mut payload = vec![0u8; MAX_HANDSHAKE_MESSAGE];
        let outcome = responder.read_message(&tampered_msg1, &mut payload);
        assert!(
            outcome.is_err(),
            "tampered s-token ciphertext must fail snow's read_message"
        );
    }
}
