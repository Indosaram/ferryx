use super::*;

/// Text of the event's `rich_text_quote` blocks, one entry per non-empty line.
pub(super) fn quoted_lines(event: &Value) -> Vec<String> {
    fn collect(value: &Value, inside: bool, out: &mut String) {
        match value {
            Value::Object(map) => {
                let quote =
                    inside || map.get("type").and_then(Value::as_str) == Some("rich_text_quote");
                if quote {
                    if let Some(text) = map.get("text").and_then(Value::as_str) {
                        out.push_str(text);
                    }
                }
                for (key, child) in map {
                    if key != "text" {
                        collect(child, quote, out);
                    }
                }
                if map.get("type").and_then(Value::as_str) == Some("rich_text_quote") {
                    out.push('\n');
                }
            }
            Value::Array(items) => items.iter().for_each(|item| collect(item, inside, out)),
            _ => {}
        }
    }
    let mut quoted = String::new();
    if let Some(blocks) = event.get("blocks") {
        collect(blocks, false, &mut quoted);
    }
    quoted
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The text the owner wrote themself: the event's own `text` without the bot mention and
/// without quoted lines (`>` / `&gt;` prefixed outside a ``` code fence, or the text of a
/// `rich_text_quote` block). The forwarded block, the quoted thread root and attachment
/// contents are not owner-authored either; they never appear in `text`.
pub fn owner_authored_text(event: &Value, bot_user: &str) -> String {
    let text = event
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = if bot_user.is_empty() {
        text.to_owned()
    } else {
        text.replace(&format!("<@{bot_user}>"), "")
    };
    let quoted = quoted_lines(event);
    let mut fenced = false;
    text.lines()
        .filter(|line| {
            let line = line.trim();
            let in_code = fenced || line.starts_with("```");
            if line.matches("```").count() % 2 == 1 {
                fenced = !fenced;
            }
            let quote_prefix = line.starts_with('>') || line.starts_with("&gt;");
            (!quote_prefix || in_code)
                && !(!line.is_empty() && quoted.iter().any(|quote| quote == line))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}
