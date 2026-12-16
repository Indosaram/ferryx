use super::*;
use crate::paired_host::direct::NatClass;
use ed25519_dalek::SigningKey;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

const CLIENT: &str = "client-machine";
const HOST: &str = "host-machine";
const NOW: u64 = 1_800_000_000_000;

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn endpoint() -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 40_000)
}

fn offer_envelope(signer: &SigningKey, target: &str) -> DirectOfferEnvelope {
    let offer = DirectConnectionOffer::new_at(
        offer_session_id(CLIENT, target),
        endpoint(),
        vec![7; 32],
        [1; 32],
        DirectRole::Initiator,
        NOW,
        signer,
    );
    DirectOfferEnvelope {
        version: 1,
        source_machine_id: CLIENT.into(),
        target_machine_id: target.into(),
        offer,
    }
}

fn answer_for(offer: &DirectConnectionOffer, signer: &SigningKey) -> DirectAnswerEnvelope {
    DirectAnswerEnvelope {
        version: 1,
        answer: DirectConnectionAnswer::new(
            answer_session_id(offer),
            endpoint(),
            vec![9; 32],
            [2; 32],
            signer,
        ),
    }
}

#[test]
fn valid_offer_names_its_source_for_trust_lookup() {
    let envelope = offer_envelope(&key(1), HOST);
    assert_eq!(check_offer_at(&envelope, HOST, NOW).unwrap(), CLIENT);
    assert!(envelope.offer.verify(&key(1).verifying_key()).is_ok());
}

#[test]
fn host_rejects_offer_signed_by_an_untrusted_client_key() {
    let envelope = offer_envelope(&key(66), HOST);
    check_offer_at(&envelope, HOST, NOW).unwrap();
    assert!(
        envelope.offer.verify(&key(1).verifying_key()).is_err(),
        "offer must verify only against the independently trusted client key"
    );
}

#[test]
fn offer_for_another_machine_is_rejected() {
    let envelope = offer_envelope(&key(1), "other-host");
    assert_eq!(
        check_offer_at(&envelope, HOST, NOW),
        Err(WireError::WrongTarget)
    );
}

#[test]
fn stale_or_future_offers_are_rejected() {
    let envelope = offer_envelope(&key(1), HOST);
    assert!(check_offer_at(&envelope, HOST, NOW + MAX_OFFER_SKEW_MS).is_ok());
    assert_eq!(
        check_offer_at(&envelope, HOST, NOW + MAX_OFFER_SKEW_MS + 1),
        Err(WireError::Expired)
    );
    assert_eq!(
        check_offer_at(&envelope, HOST, NOW - MAX_OFFER_SKEW_MS - 1),
        Err(WireError::Expired)
    );
    let mut tampered = envelope.clone();
    tampered.offer.issued_at_ms = NOW + 1;
    assert!(
        tampered.offer.verify(&key(1).verifying_key()).is_err(),
        "timestamp is signed"
    );
}

#[test]
fn envelope_source_must_match_the_signed_session() {
    let mut envelope = offer_envelope(&key(1), HOST);
    envelope.source_machine_id = "impostor".into();
    assert_eq!(
        check_offer_at(&envelope, HOST, NOW),
        Err(WireError::Malformed)
    );
}

#[test]
fn responder_role_and_unroutable_endpoints_are_malformed() {
    let mut envelope = offer_envelope(&key(1), HOST);
    envelope.offer.role = DirectRole::Responder;
    assert_eq!(
        check_offer_at(&envelope, HOST, NOW),
        Err(WireError::Malformed)
    );
    assert!(!endpoint_is_routable(SocketAddrV4::new(
        Ipv4Addr::new(1, 2, 3, 4),
        0
    )));
    assert!(!endpoint_is_routable(SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        5
    )));
    assert!(!endpoint_is_routable(SocketAddrV4::new(
        Ipv4Addr::BROADCAST,
        5
    )));
    assert!(!endpoint_is_routable(SocketAddrV4::new(
        Ipv4Addr::new(224, 0, 0, 1),
        5
    )));
}

#[test]
fn client_accepts_answer_only_from_trusted_host_for_its_pending_offer() {
    let pending = offer_envelope(&key(1), HOST).offer;
    let answer = answer_for(&pending, &key(2));
    assert_eq!(
        check_answer(&pending, &answer, &key(2).verifying_key()),
        Ok(())
    );
    assert_eq!(
        check_answer(&pending, &answer, &key(3).verifying_key()),
        Err(WireError::BadSignature),
        "wrong host identity"
    );
}

#[test]
fn answer_replayed_against_a_different_offer_is_rejected() {
    let first = offer_envelope(&key(1), HOST).offer;
    let second = offer_envelope(&key(1), HOST).offer;
    assert_ne!(first.session_id, second.session_id, "fresh uuid per offer");
    let answer = answer_for(&first, &key(2));
    assert_eq!(
        check_answer(&second, &answer, &key(2).verifying_key()),
        Err(WireError::Malformed)
    );
}

/// Golden bytes computed independently of this crate (Ed25519 is deterministic): the v1
/// transcript and the v1 wire JSON must never change, or every old peer breaks.
#[test]
fn v1_offer_bytes_unchanged() {
    const SESSION: &str = "fxd1|client-machine|host-machine|7c9e6679-7425-40de-944b-e07fc1f90ae7";
    const TRANSCRIPT_HEX: &str = "4645525259585f4449524543545f4f464645525f56310a667864317c636c69656e742d6d616368696e657c686f73742d6d616368696e657c37633965363637392d373432352d343064652d393434622d6530376663316639306165370a7f0000019c404bb06f8e4e3a7715d201d573d0aa423762e55dabd61a2c02278fa56cc6d294e0010101010101010101010101010101010101010101010101010101010101010101000001a3185c5000";
    const WIRE: &str = r#"{"version":1,"sourceMachineId":"client-machine","targetMachineId":"host-machine","offer":{"sessionId":"fxd1|client-machine|host-machine|7c9e6679-7425-40de-944b-e07fc1f90ae7","publicEndpoint":"127.0.0.1:40000","certDer":[7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7],"punchNonce":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=","role":"initiator","issuedAtMs":1800000000000,"signature":"tBRgM25+1KQdjFoBo9X5GrMI8S8vtKcztZNSQErGAOSdRZzGBWa9aFaYaq7GW7VY/RNFXjmA2lRz24hEgtiyDQ=="}}"#;
    let offer = DirectConnectionOffer::new_at(
        SESSION.into(),
        endpoint(),
        vec![7; 32],
        [1; 32],
        DirectRole::Initiator,
        NOW,
        &key(1),
    );
    let transcript = super::compute_offer_transcript(
        &offer.session_id,
        offer.public_endpoint,
        &offer.cert_der,
        &offer.punch_nonce,
        offer.role,
        offer.issued_at_ms,
    );
    let hex: String = transcript
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(hex, TRANSCRIPT_HEX);
    let envelope = DirectOfferEnvelope {
        version: 1,
        source_machine_id: CLIENT.into(),
        target_machine_id: HOST.into(),
        offer,
    };
    assert_eq!(serde_json::to_string(&envelope).unwrap(), WIRE);
    // The v1 envelope still refuses any v2 field, and a v2 envelope is not a v1 one.
    assert!(serde_json::from_str::<DirectOfferEnvelope>(
        &WIRE.replace(r#""version":1,"#, r#""version":1,"candidates":[],"#)
    )
    .is_err());
    assert!(serde_json::from_str::<DirectOfferEnvelopeV2>(WIRE).is_err());
}

fn v2_candidates() -> Vec<SocketAddr> {
    vec![
        "[2001:db8::5]:40002".parse().unwrap(),
        "203.0.113.7:40000".parse().unwrap(),
        "192.168.1.20:40001".parse().unwrap(),
    ]
}

fn v2_envelope(signer: &SigningKey, candidates: Vec<SocketAddr>) -> DirectOfferEnvelopeV2 {
    DirectOfferEnvelopeV2 {
        version: 2,
        source_machine_id: CLIENT.into(),
        target_machine_id: HOST.into(),
        offer: DirectOfferV2::new_at(
            offer_session_id(CLIENT, HOST),
            candidates,
            vec![7; 32],
            [1; 32],
            NOW,
            NatClass::EndpointIndependent,
            signer,
        ),
    }
}

#[test]
fn v2_transcript_binds_candidate_order_independent() {
    let envelope = v2_envelope(&key(1), v2_candidates());
    assert_eq!(check_offer_v2_at(&envelope, HOST, NOW).unwrap(), CLIENT);
    assert!(envelope.offer.verify(&key(1).verifying_key()).is_ok());

    // The wire order does not matter: the transcript covers the sorted list.
    let mut reordered = envelope.clone();
    reordered.offer.candidates.reverse();
    assert!(reordered.offer.verify(&key(1).verifying_key()).is_ok());
    assert_eq!(
        reordered.offer.answer_session_id(),
        envelope.offer.answer_session_id()
    );

    // Every candidate, the NAT class and the timestamp are signed.
    let mut swapped = envelope.clone();
    swapped.offer.candidates[1] = "203.0.113.8:40000".parse().unwrap();
    assert!(swapped.offer.verify(&key(1).verifying_key()).is_err());
    let mut added = envelope.clone();
    added
        .offer
        .candidates
        .push("198.51.100.1:9".parse().unwrap());
    assert!(added.offer.verify(&key(1).verifying_key()).is_err());
    let mut dropped = envelope.clone();
    dropped.offer.candidates.pop();
    assert!(dropped.offer.verify(&key(1).verifying_key()).is_err());
    let mut reclassed = envelope.clone();
    reclassed.offer.nat_class = NatClass::EndpointDependent;
    assert!(reclassed.offer.verify(&key(1).verifying_key()).is_err());
    let mut retimed = envelope.clone();
    retimed.offer.issued_at_ms += 1;
    assert!(retimed.offer.verify(&key(1).verifying_key()).is_err());
    assert!(envelope.offer.verify(&key(2).verifying_key()).is_err());

    // The answer binds the offer and is verified only against the trusted host key.
    let answer = DirectAnswerEnvelopeV2 {
        version: 2,
        answer: DirectAnswerV2::new_at(
            &envelope.offer,
            vec!["198.51.100.9:50000".parse().unwrap()],
            vec![9; 32],
            [2; 32],
            NOW,
            NatClass::Unknown,
            &key(2),
        ),
    };
    assert_eq!(
        check_answer_v2(&envelope.offer, &answer, &key(2).verifying_key()),
        Ok(())
    );
    assert_eq!(
        check_answer_v2(&envelope.offer, &answer, &key(3).verifying_key()),
        Err(WireError::BadSignature)
    );
    let other = v2_envelope(&key(1), v2_candidates());
    assert_eq!(
        check_answer_v2(&other.offer, &answer, &key(2).verifying_key()),
        Err(WireError::Malformed),
        "an answer replayed against another offer"
    );
    let mut forged = answer.clone();
    forged.answer.candidates[0] = "198.51.100.10:50000".parse().unwrap();
    assert_eq!(
        check_answer_v2(&envelope.offer, &forged, &key(2).verifying_key()),
        Err(WireError::BadSignature),
        "an unsigned candidate is never let in"
    );

    // Wire form: camelCase, candidates as "ip:port" strings, natClass snake_case.
    let json = serde_json::to_value(&envelope).unwrap();
    assert_eq!(json["offer"]["candidates"][0], "[2001:db8::5]:40002");
    assert_eq!(json["offer"]["natClass"], "endpoint_independent");
    let back: DirectOfferEnvelopeV2 = serde_json::from_value(json).unwrap();
    assert_eq!(back, envelope);
}

#[test]
fn v2_rejects_unroutable_or_too_many_candidates() {
    let check = |candidates: Vec<&str>| {
        let parsed = candidates.iter().map(|c| c.parse().unwrap()).collect();
        check_offer_v2_at(&v2_envelope(&key(1), parsed), HOST, NOW)
    };
    assert!(
        check(vec!["127.0.0.1:40000"]).is_ok(),
        "loopback stays dialable, as in v1"
    );
    assert!(check(vec!["[::1]:40000"]).is_ok());
    assert_eq!(check(vec![]), Err(WireError::Malformed), "no candidate");
    let nine: Vec<String> = (1..=9).map(|n| format!("10.0.0.{n}:4000")).collect();
    assert_eq!(
        check(nine.iter().map(String::as_str).collect()),
        Err(WireError::Malformed),
        "more than eight"
    );
    let eight: Vec<String> = (1..=8).map(|n| format!("10.0.0.{n}:4000")).collect();
    assert!(check(eight.iter().map(String::as_str).collect()).is_ok());
    for bad in [
        "10.0.0.1:0",
        "0.0.0.0:4000",
        "255.255.255.255:4000",
        "224.0.0.1:4000",
        "[::]:4000",
        "[ff02::1]:4000",
        "[::ffff:10.0.0.1]:4000",
    ] {
        assert_eq!(check(vec![bad]), Err(WireError::Malformed), "{bad}");
    }
    let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
        "fe80::1".parse().unwrap(),
        4000,
        0,
        2,
    ));
    assert_eq!(
        check_offer_v2_at(&v2_envelope(&key(1), vec![scoped]), HOST, NOW),
        Err(WireError::Malformed),
        "a scoped address only means something on the sender's machine"
    );
    assert_eq!(
        check(vec!["10.0.0.1:4000", "10.0.0.1:4000"]),
        Err(WireError::Malformed),
        "duplicate"
    );

    // The same window, role and binding rules as v1.
    let envelope = v2_envelope(&key(1), v2_candidates());
    assert_eq!(
        check_offer_v2_at(&envelope, HOST, NOW + MAX_OFFER_SKEW_MS + 1),
        Err(WireError::Expired)
    );
    assert_eq!(
        check_offer_v2_at(&envelope, "other-host", NOW),
        Err(WireError::WrongTarget)
    );
    let mut v1_version = envelope.clone();
    v1_version.version = 1;
    assert_eq!(
        check_offer_v2_at(&v1_version, HOST, NOW),
        Err(WireError::Malformed)
    );
    let mut responder = envelope;
    responder.offer.role = DirectRole::Responder;
    assert_eq!(
        check_offer_v2_at(&responder, HOST, NOW),
        Err(WireError::Malformed)
    );
}
