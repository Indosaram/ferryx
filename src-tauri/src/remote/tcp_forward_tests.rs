use crate::remote::auth::{DeviceAccessScope, DevicePermission};
use crate::remote::server::machine_input_fixture::{Fixture, DEADLINE};
use crate::remote::tcp_forward::*;
use axum::http::StatusCode;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error as WsError, Message};

    #[tokio::test]
    async fn preview_socket_tickets_are_isolated_from_generic_forwards() {
        let fixture = Fixture::new().await;
        for (issued_target, preview) in
            [(PREVIEW_FORWARD_TARGET, false), (TCP_FORWARD_TARGET, true)]
        {
            let ticket = uuid::Uuid::new_v4().to_string();
            fixture.state.socket_tickets.lock().insert(
                ticket.clone(),
                (fixture.token.clone(), issued_target.to_owned(), u64::MAX),
            );
            let request = format!(
                "{}{}?port=1&preview={preview}&ticket={ticket}",
                fixture.base.replace("http:", "ws:"),
                TCP_FORWARD_TARGET,
            )
            .into_client_request()
            .unwrap();
            let Err(WsError::Http(response)) =
                tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(request))
                    .await
                    .unwrap()
            else {
                panic!("ticket target mismatch must be refused");
            };
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(!fixture.state.socket_tickets.lock().contains_key(&ticket));
        }
        for target in [PREVIEW_FORWARD_TARGET, TCP_FORWARD_TARGET] {
            fixture.state.socket_tickets.lock().insert(
                "matching-target".into(),
                (fixture.token.clone(), target.into(), u64::MAX),
            );
            assert_eq!(
                crate::remote::server::consume_socket_ticket(
                    &fixture.state,
                    "matching-target",
                    target
                ),
                Some(fixture.token.clone()),
            );
        }
        fixture.cleanup().await;
    }

    #[tokio::test]
    async fn preview_forward_rejects_mirror_and_view_credentials() {
        let fixture = Fixture::new().await;
        for (permission, scope) in [
            (DevicePermission::Control, DeviceAccessScope::Mirror),
            (DevicePermission::View, DeviceAccessScope::Mirror),
        ] {
            let pin = fixture
                .state
                .auth_manager
                .issue_test_grant(permission, scope)
                .unwrap();
            let (token, _) = fixture
                .state
                .auth_manager
                .exchange_pairing_code(&pin, "preview-denied")
                .unwrap();
            let mut request = format!(
                "{}{}?port=1&preview=true",
                fixture.base.replace("http:", "ws:"),
                TCP_FORWARD_TARGET,
            )
            .into_client_request()
            .unwrap();
            request
                .headers_mut()
                .insert("authorization", format!("Bearer {token}").parse().unwrap());
            let Err(WsError::Http(response)) =
                tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(request))
                    .await
                    .unwrap()
            else {
                panic!("preview requires machine control credentials");
            };
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        fixture.cleanup().await;
    }

    #[tokio::test]
    async fn tcp_forward_validates_auth_and_bridges_bidirectional_bytes() {
        assert!(validate_forward_target(Some("127.0.0.1"), 0).is_err());
        assert!(validate_forward_target(Some("bad host"), 8080).is_err());
        assert_eq!(
            validate_forward_target(None, 5432).unwrap(),
            ("127.0.0.1".into(), 5432)
        );

        let fixture = Fixture::new().await;
        let view_pin = fixture
            .state
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::View);
        let (view_token, _) = fixture
            .state
            .auth_manager
            .exchange_pairing_code(&view_pin, "viewer")
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let echo_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 64];
                if let Ok(n) = stream.read(&mut buf).await {
                    let _ = stream.write_all(&buf[..n]).await;
                    let _ = stream.shutdown().await;
                }
            }
        });

        let mut bad_req = format!(
            "{}{}?host=127.0.0.1&port={port}",
            fixture.base.replace("http:", "ws:"),
            TCP_FORWARD_TARGET
        )
        .into_client_request()
        .unwrap();
        bad_req.headers_mut().insert(
            "authorization",
            format!("Bearer {view_token}").parse().unwrap(),
        );
        let Err(WsError::Http(resp)) =
            tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(bad_req))
                .await
                .unwrap()
        else {
            panic!("view permission must be refused");
        };
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let mut req = format!(
            "{}{}?host=127.0.0.1&port={port}",
            fixture.base.replace("http:", "ws:"),
            TCP_FORWARD_TARGET
        )
        .into_client_request()
        .unwrap();
        req.headers_mut().insert(
            "authorization",
            format!("Bearer {}", fixture.token).parse().unwrap(),
        );
        let (mut ws, _) = tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(req))
            .await
            .unwrap()
            .unwrap();
        ws.send(Message::Binary(b"ping-relay-tcp".to_vec().into()))
            .await
            .unwrap();
        let echoed = loop {
            match tokio::time::timeout(DEADLINE, ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            {
                Message::Binary(b) if !b.is_empty() => break b,
                Message::Close(_) => panic!("closed before echo"),
                _ => {}
            }
        };
        assert_eq!(echoed.as_ref(), b"ping-relay-tcp");
        let _ = ws.close(None).await;
        let _ = echo_task.await;
        fixture.cleanup().await;
    }
