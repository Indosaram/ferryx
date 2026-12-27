//! Security unit tests covering URL allowlist, permissions, path redaction, eval truncation, and deduplication
//! Authoritative Spec: docs/plans/REMOTE_BROWSER_SCREENCAST_PLAN_2026-09-17.md (§6.1, §6.3, §6.4, §7.1, Phase 7A)

use ferryx_remote_core::auth::DevicePermission;
use ferryx_remote_core::browser_security::*;
use std::time::{Duration, Instant};

#[test]
fn test_driver_claim_requires_control_permission() {
    // 1. Control device can perform Control operations
    assert!(require_permission(DevicePermission::Control, DevicePermission::Control).is_ok());

    // 2. Control device can perform View operations
    assert!(require_permission(DevicePermission::Control, DevicePermission::View).is_ok());

    // 3. View-only device can perform View operations
    assert!(require_permission(DevicePermission::View, DevicePermission::View).is_ok());

    // 4. View-only device claiming Control must be rejected with PermissionDenied
    let err = require_permission(DevicePermission::View, DevicePermission::Control)
        .expect_err("View-only device must not acquire Control permission");
    assert_eq!(
        err,
        SecurityError::PermissionDenied("Control permission required")
    );
}

#[test]
fn test_url_allowlist_schemes_and_credentials() {
    // 1. Allowed schemes: http and https
    assert!(sanitize_url("http://localhost:3000/app").is_ok());
    assert!(sanitize_url("https://example.com/api/v1?test=1").is_ok());
    assert!(sanitize_url("https://127.0.0.1:8080").is_ok());

    // 2. Disallowed schemes: file, javascript, data, tauri, internal
    let disallowed = [
        "file:///etc/passwd",
        "file:///C:/Windows/System32/drivers/etc/hosts",
        "javascript:alert(document.cookie)",
        "data:text/html;base64,PHNjcmlwdD5hbGVydCgxKTwvc2NyaXB0Pg==",
        "tauri://localhost/index.html",
        "about:blank",
        "blob:https://example.com/uuid",
    ];
    for url in disallowed {
        let err = sanitize_url(url).expect_err(&format!("Scheme should be disallowed: {url}"));
        assert!(
            matches!(err, SecurityError::DisallowedScheme(_)),
            "Expected DisallowedScheme for {url}, got {err:?}"
        );
    }

    // 3. Embedded credentials must be rejected
    let with_credentials = [
        "http://admin:secret@example.com/dashboard",
        "https://user:password@localhost:8080",
        "http://token:@internal.service",
        "https://admin@example.com",
    ];
    for url in with_credentials {
        let err = sanitize_url(url)
            .expect_err(&format!("URL with credentials should be rejected: {url}"));
        assert_eq!(err, SecurityError::EmbeddedCredentials);
    }

    // 4. Malformed URLs rejected with InvalidUrl
    assert!(matches!(
        sanitize_url("not a valid url: //"),
        Err(SecurityError::InvalidUrl(_))
    ));
}

#[test]
fn test_local_filesystem_path_redaction() {
    // 1. Unix home and user paths
    let unix_user = "Failed to load /Users/alice/Library/Application Support/orca/settings.json";
    let redacted_user = sanitize_public_string(unix_user);
    assert!(!redacted_user.contains("/Users/"));
    // "Application Support" holds a space: the whole path is redacted, not just its head (S4).
    assert_eq!(redacted_user, "Failed to load [redacted-path]");

    let unix_home = "Exception in /home/developer/code/project/src/main.rs:42";
    let redacted_home = sanitize_public_string(unix_home);
    assert!(!redacted_home.contains("/home/"));
    assert_eq!(redacted_home, "Exception in [redacted-path]");

    let unix_private = "Socket located at /private/var/folders/xx/tmp.sock";
    let redacted_private = sanitize_public_string(unix_private);
    assert!(!redacted_private.contains("/private/"));
    assert_eq!(redacted_private, "Socket located at [redacted-path]");

    // 2. Windows drive paths
    let win_c = r"File missing: C:\Users\Runner\workspace\build.log";
    let redacted_win_c = sanitize_public_string(win_c);
    assert!(!redacted_win_c.contains(r"C:\"));
    assert_eq!(redacted_win_c, "File missing: [redacted-path]");

    let win_d_slash = "Output saved to D:/projects/secret/result.bin";
    let redacted_win_d = sanitize_public_string(win_d_slash);
    assert!(!redacted_win_d.contains("D:/"));
    assert_eq!(redacted_win_d, "Output saved to [redacted-path]");

    // 3. UNC network paths
    let unc_path = r"Network share \\storage\backups\private_key.pem unreachable";
    let redacted_unc = sanitize_public_string(unc_path);
    assert!(!redacted_unc.contains(r"\\storage"));
    assert_eq!(redacted_unc, "Network share [redacted-path] unreachable");

    // 4. Explicit verification of all required path patterns:
    // assert NO raw filesystem paths (/Users/, /home/, /private/, C:\, \\) leak
    let raw_paths = [
        "/Users/indo/orca/file.txt",
        "/home/ubuntu/app/config.toml",
        "/private/tmp/socket.sock",
        r"C:\Windows\System32\cmd.exe",
        r"\\nas\share\document.pdf",
    ];
    for raw in raw_paths {
        let redacted = sanitize_public_string(raw);
        assert!(
            !redacted.contains("/Users/"),
            "Must not leak /Users/: {redacted}"
        );
        assert!(
            !redacted.contains("/home/"),
            "Must not leak /home/: {redacted}"
        );
        assert!(
            !redacted.contains("/private/"),
            "Must not leak /private/: {redacted}"
        );
        assert!(!redacted.contains(r"C:\"), r"Must not leak C:\: {redacted}");
        assert!(!redacted.contains(r"\\"), r"Must not leak \\: {redacted}");
        assert!(redacted.contains("[redacted-path]"));
    }

    // 5. Safe strings without paths remain unchanged
    let safe_str = "Navigation completed successfully with status 200";
    assert_eq!(sanitize_public_string(safe_str), safe_str);

    // 6. URLs containing /Users/, /home/, /private/, or C:\ are NOT corrupted
    let https_users_url = "https://example.com/Users/test";
    assert_eq!(sanitize_public_string(https_users_url), https_users_url);

    let http_home_url = "http://localhost:3000/home/page";
    assert_eq!(sanitize_public_string(http_home_url), http_home_url);

    let github_users = "https://github.com/Users/octocat";
    assert_eq!(sanitize_public_string(github_users), github_users);

    // Raw paths are redacted
    assert_eq!(
        sanitize_public_string("/Users/indo/file.txt"),
        "[redacted-path]"
    );
    assert_eq!(sanitize_public_string(r"C:\Users\foo"), "[redacted-path]");

    // Mixed sentence: URL preserved, local path redacted
    let mixed = "Loaded https://example.com/Users/test from /Users/indo/file.txt";
    assert_eq!(
        sanitize_public_string(mixed),
        "Loaded https://example.com/Users/test from [redacted-path]"
    );
}

#[test]
fn test_r5_json_sanitization_preserves_urls_and_redacts_keys_and_paths() {
    use ferryx_browser_host::remote::browser_ws::sanitize_json_value;

    let input = serde_json::json!({
        "/Users/indo/config.json": "safe value",
        "https://example.com/Users/test": "url key preserved",
        "nested": {
            "webUrl": "http://localhost:3000/home/page",
            "winPath": r"C:\Users\foo",
            "list": [
                "https://example.com/Users/test",
                "/home/user/secrets.env"
            ]
        }
    });

    let sanitized = sanitize_json_value(input);

    assert_eq!(sanitized["[redacted-path]"], "safe value");
    assert_eq!(
        sanitized["https://example.com/Users/test"],
        "url key preserved"
    );
    assert_eq!(
        sanitized["nested"]["webUrl"],
        "http://localhost:3000/home/page"
    );
    assert_eq!(sanitized["nested"]["winPath"], "[redacted-path]");
    assert_eq!(
        sanitized["nested"]["list"][0],
        "https://example.com/Users/test"
    );
    assert_eq!(sanitized["nested"]["list"][1], "[redacted-path]");
}

#[test]
fn test_eval_result_truncation_exact_64k_boundary_and_utf8_char_boundaries() {
    // 1. Exactly 65,535 bytes -> not truncated
    let s_65535 = "A".repeat(MAX_EVAL_RESULT_BYTES - 1);
    let (res, trunc) = truncate_eval_result(&s_65535);
    assert_eq!(res.len(), 65_535);
    assert!(!trunc);

    // 2. Exactly 65,536 bytes -> not truncated
    let s_65536 = "B".repeat(MAX_EVAL_RESULT_BYTES);
    let (res, trunc) = truncate_eval_result(&s_65536);
    assert_eq!(res.len(), 65_536);
    assert!(!trunc);

    // 3. Exactly 65,537 bytes -> truncated to 65,536 bytes, truncated: true
    let s_65537 = "C".repeat(MAX_EVAL_RESULT_BYTES + 1);
    let (res, trunc) = truncate_eval_result(&s_65537);
    assert_eq!(res.len(), 65_536);
    assert!(trunc);

    // 4. Korean 3-byte character boundary safety: "한" is 3 bytes (0xED, 0x95, 0x9C)
    // 21,845 characters * 3 bytes = 65,535 bytes. Adding one more character brings it to 65,538 bytes.
    // Truncation at 65,536 must cleanly back up to byte 65,535 and NOT split the 3-byte character!
    let korean_text = "한".repeat(21_846); // 65,538 bytes
    let (res_kr, trunc_kr) = truncate_eval_result(&korean_text);
    assert!(trunc_kr);
    assert_eq!(res_kr.len(), 65_535); // Clean 3-byte character boundary
    assert!(std::str::from_utf8(res_kr.as_bytes()).is_ok());

    // 5. Emoji 4-byte character boundary safety: "🚀" is 4 bytes
    // 16,384 characters * 4 bytes = 65,536 bytes exactly.
    let emoji_exact = "🚀".repeat(16_384);
    let (res_em_exact, trunc_em_exact) = truncate_eval_result(&emoji_exact);
    assert_eq!(res_em_exact.len(), 65_536);
    assert!(!trunc_em_exact);

    // 16,385 characters * 4 bytes = 65,540 bytes. Truncates at 65,536.
    let emoji_overflow = "🚀".repeat(16_385);
    let (res_em_over, trunc_em_over) = truncate_eval_result(&emoji_overflow);
    assert!(trunc_em_over);
    assert_eq!(res_em_over.len(), 65_536);
    assert!(std::str::from_utf8(res_em_over.as_bytes()).is_ok());
}

#[test]
fn test_request_deduplication_and_30s_cache_retention() {
    let dedup = RequestDeduplicator::new();
    let t0 = Instant::now();

    // 1. Initial request with sequence 1: admitted (None)
    let check1 = dedup.check_or_record(1, t0).expect("Initial check ok");
    assert!(check1.is_none());

    // Record result for request 1
    let result1 = serde_json::json!({ "success": true, "result": "click_ok" })
        .to_string()
        .into_bytes();
    dedup.record_result(1, result1.clone(), t0);

    // 2. Immediate duplicate of sequence 1 at t0 + 10s: returns cached result
    let t1 = t0 + Duration::from_secs(10);
    let dup1 = dedup.check_or_record(1, t1).expect("Duplicate check ok");
    assert_eq!(dup1, Some(result1.clone()));

    // 3. New request with sequence 2 at t0 + 20s: admitted (None)
    let t2 = t0 + Duration::from_secs(20);
    let check2 = dedup.check_or_record(2, t2).expect("Seq 2 check ok");
    assert!(check2.is_none());
    let result2 = b"nav_ok".to_vec();
    dedup.record_result(2, result2.clone(), t2);

    // 4. Duplicate of sequence 1 at t0 + 29s: still within 30s TTL, returns cached result
    let t3 = t0 + Duration::from_secs(29);
    let dup1_still_valid = dedup.check_or_record(1, t3).expect("Within 30s ok");
    assert_eq!(dup1_still_valid, Some(result1));

    // 5. At t0 + 31s: request 1 has exceeded 30s cache retention TTL and is pruned.
    // Because highest_seen_seq is 2, sequence 1 has expired from cache -> returns OutcomeUnknown
    let t4 = t0 + Duration::from_secs(31);
    let expired_seq1 = dedup.check_or_record(1, t4);
    assert_eq!(expired_seq1, Err(SecurityError::OutcomeUnknown));

    // However, request 2 was recorded at t0 + 20s. At t4 (t0 + 31s), elapsed is 11s <= 30s TTL,
    // so request 2 remains in cache!
    let dup2_valid = dedup.check_or_record(2, t4).expect("Seq 2 still valid");
    assert_eq!(dup2_valid, Some(result2));

    // 6. Ancient sequence 0 (never seen or long evicted): returns OutcomeUnknown
    let ancient = dedup.check_or_record(0, t4);
    assert_eq!(ancient, Err(SecurityError::OutcomeUnknown));
}

#[test]
fn test_boundary_payload_limits_constants() {
    // Spec §6.3: Command name <= 64 KiB, script <= 32 KiB, fill <= 16 KiB
    assert_eq!(MAX_REQUEST_WIRE_BYTES, 64 * 1024);
    assert_eq!(MAX_SCRIPT_BYTES, 32 * 1024);
    assert_eq!(MAX_FILL_BYTES, 16 * 1024);
    assert_eq!(MAX_EVAL_RESULT_BYTES, 64 * 1024);
}

/// S1: the dedup cache keeps the newest results. Past the entry cap the oldest entry is
/// evicted, so a retry of a recent sequence still gets its cached result.
#[test]
fn test_s1_dedup_cache_evicts_oldest_and_keeps_newest() {
    let dedup = RequestDeduplicator::new();
    let t0 = Instant::now();
    let total = (DEDUP_CACHE_MAX_ENTRIES as u64) + 4;
    for seq in 1..=total {
        let now = t0 + Duration::from_millis(seq);
        assert_eq!(dedup.check_or_record(seq, now).unwrap(), None);
        dedup.record_result(seq, format!("res{seq}").into_bytes(), now);
    }
    let now = t0 + Duration::from_millis(total + 1);
    assert_eq!(
        dedup.check_or_record(total, now).unwrap(),
        Some(format!("res{total}").into_bytes()),
        "the newest result must be cached"
    );
    assert!(
        matches!(
            dedup.check_or_record(1, now),
            Err(SecurityError::OutcomeUnknown)
        ),
        "the oldest entry is the one evicted"
    );
}

/// S1: a retry of a sequence that is still running is reported as in flight, not as an
/// expired outcome; once it finishes without a result it becomes an unknown outcome.
#[test]
fn test_s1_dedup_tracks_in_flight_sequences() {
    let dedup = RequestDeduplicator::new();
    let now = Instant::now();
    assert_eq!(dedup.check_or_record(1, now).unwrap(), None);
    assert!(matches!(
        dedup.check_or_record(1, now),
        Err(SecurityError::RequestInFlight)
    ));
    dedup.record_result(1, b"done".to_vec(), now);
    assert_eq!(
        dedup.check_or_record(1, now).unwrap(),
        Some(b"done".to_vec())
    );

    assert_eq!(dedup.check_or_record(2, now).unwrap(), None);
    dedup.finish(2);
    assert!(matches!(
        dedup.check_or_record(2, now),
        Err(SecurityError::OutcomeUnknown)
    ));
}

/// S4: a path with spaces is redacted whole, and a URL token ends at `,` / `;` so a path
/// that follows it is still redacted.
#[test]
fn test_s4_spaced_paths_and_url_terminators() {
    assert_eq!(
        sanitize_public_string("Saved /Users/a/My Project/k.pem done"),
        "Saved [redacted-path] done"
    );
    assert_eq!(
        sanitize_public_string("see http://x/a,/Users/a/k"),
        "see http://x/a,[redacted-path]"
    );
    assert_eq!(
        sanitize_public_string("see http://x/a;/etc/passwd"),
        "see http://x/a;[redacted-path]"
    );
}
