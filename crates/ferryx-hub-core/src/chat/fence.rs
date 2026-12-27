/// Wraps inbound chat as fenced untrusted text, with the origin on the first line.
/// A fence inside the body is broken so it cannot close the wrapper early.
pub fn fence_untrusted(origin: &str, text: &str) -> String {
    let body = text.replace("```", "`\u{200b}``");
    format!("```untrusted\norigin: {origin}\n{body}\n```")
}
