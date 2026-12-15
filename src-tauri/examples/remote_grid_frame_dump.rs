//! Emits one JSON object per line to stdout: `{"case":"<name>","frame":<RemoteGridFrame>}`.
//! Consumed by ui/src/remote/gridFrameSeam.check.ts to parse real backend frames.

use ferryx_lib::remote::mirror::{GridSubscriber, RemoteTerminalMirror};
use ferryx_lib::remote::protocol::RemoteGridFrame;

fn emit(case: &str, frame: &RemoteGridFrame) {
    let frame_json = serde_json::to_string(frame).expect("frame serializes");
    println!("{{\"case\":\"{case}\",\"frame\":{frame_json}}}");
}

fn fed(cols: u16, rows: u16, bytes: &[u8]) -> RemoteGridFrame {
    let mut mirror = RemoteTerminalMirror::new(cols, rows).expect("mirror");
    mirror.feed(bytes).expect("feed")
}

fn main() {
    if std::env::args().any(|arg| arg == "--golden-old" || arg == "--golden-new") {
        golden(std::env::args().any(|arg| arg == "--golden-new"));
        return;
    }
    emit("ascii", &fed(20, 3, b"hello world"));
    emit("sgr_bold_red", &fed(20, 3, b"\x1b[1;31mRED\x1b[0m"));
    emit("cjk", &fed(20, 3, "한글 테스트".as_bytes()));
    emit("cursor_addressed", &fed(20, 3, b"\x1b[2J\x1b[H\x1b[2;5Hxy"));

    let mut mirror = RemoteTerminalMirror::new(20, 3).expect("mirror");
    mirror.feed(b"first").expect("feed first");
    emit("diff", &mirror.feed(b"\r\nsecond").expect("feed second"));

    let mut mirror = RemoteTerminalMirror::new(20, 3).expect("mirror");
    mirror.feed(b"before resize").expect("feed pre-resize");
    emit("resize_full", &mirror.resize(40, 6).expect("resize"));

    let mut mirror = RemoteTerminalMirror::new(20, 3).expect("mirror");
    mirror.feed(b"resync me").expect("feed resync");
    emit("full_resync", &mirror.full_frame().expect("full frame"));
}

fn golden(shared: bool) {
    let hub = ferryx_lib::terminal::output_hub::TerminalOutputHub::new(1024 * 1024);
    let _receiver = hub.register_session("golden");
    hub.record_initial_size("golden", 80, 24);
    let mut old = RemoteTerminalMirror::new(80, 24).expect("old mirror");
    let mut subscriber = GridSubscriber::new(80, 24);
    old.full_frame().expect("baseline");
    hub.grid_frame("golden", &mut subscriber).expect("baseline");
    for (name, bytes) in [
        ("shell", "$ echo hello\r\nhello\r\n$ "),
        ("vim", "\x1b[?1049h\x1b[2J\x1b[Hfile.rs\r\n~\r\n~\x1b[1;3H"),
        ("htop", "\x1b[H\x1b[32mCPU 15%\x1b[0m\r\nMEM 128M"),
        ("alt-exit", "\x1b[?1049l"),
        ("wide", "한국 東京 🦀 e\u{301}\r\n"),
        ("color", "\x1b[38;2;15;30;45mCOLOR\x1b[0m"),
    ] {
        hub.publish("golden", bytes.as_bytes().to_vec())
            .expect("publish");
        let old_frame = old.feed(bytes.as_bytes()).expect("old feed");
        let new_frame = hub
            .grid_frame("golden", &mut subscriber)
            .expect("shared frame");
        emit(name, if shared { &new_frame } else { &old_frame });
    }
    hub.record_resize("golden", 60, 12).expect("resize");
    subscriber.resize(60, 12);
    let old_frame = old.resize(60, 12).expect("old resize");
    let new_frame = hub
        .grid_frame("golden", &mut subscriber)
        .expect("new resize");
    emit("resize", if shared { &new_frame } else { &old_frame });
}
