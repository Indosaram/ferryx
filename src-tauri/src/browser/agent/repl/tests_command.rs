//! Parses representative REPL input lines and checks the typed command or the usage refusal.

use super::command::{parse, Command, ObserveMode, WaitKind};

#[test]
fn commands_parse_into_typed_values_and_malformed_ones_are_refused() {
    let parsed = |line: &str| parse(line).expect(line).expect(line);
    assert_eq!(parsed("tabs"), Command::Tabs);
    assert_eq!(parsed("release"), Command::Release);
    assert_eq!(
        parsed("  lease   b1  "),
        Command::Lease {
            tab_id: "b1".into()
        }
    );
    assert_eq!(
        parsed("observe compact"),
        Command::Observe {
            mode: ObserveMode::Compact
        }
    );
    assert_eq!(
        parsed("type d1.2   hello  world"),
        Command::Type {
            reference: "d1.2".into(),
            text: "hello  world".into()
        }
    );
    assert_eq!(
        parsed("eval document.title + ' x'"),
        Command::Eval {
            script: "document.title + ' x'".into()
        }
    );
    assert_eq!(
        parsed("wait selector #main .ready"),
        Command::Wait {
            kind: WaitKind::Selector,
            pattern: "#main .ready".into()
        }
    );
    assert_eq!(
        parsed("refs save"),
        Command::Refs {
            filter: Some("save".into())
        }
    );
    assert_eq!(parse("   ").expect("blank"), None);
    assert_eq!(parse("# note").expect("comment"), None);
    for bad in [
        "lease",
        "lease a b",
        "release b1",
        "navigate",
        "observe everything",
        "click",
        "type d1.2",
        "eval",
        "read --format pdf",
        "read markdown",
        "screenshot out.png",
        "wait",
        "wait title x",
        "tabs now",
        "teleport b1",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}
