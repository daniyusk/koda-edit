//! Questions and results in plain words, plus the small parsing they need.
use super::*;

pub(super) const RUN_TESTS: &str = "Run the project's tests and tell me the result.";
/// Rows of a command shown in the conversation.
const TAIL: usize = 14;

/// Past tense of a finished tool call.
pub(super) fn verb(tool: &str) -> &'static str {
    match tool {
        "read_file" => "Read",
        "edit_file" => "Preparing a change to",
        "search" => "Searched for",
        _ => "MCP",
    }
}

pub(super) fn tool_gate(ask: &Ask) -> Gate {
    let (title, detail) = match ask.tool.as_str() {
        "read_file" => ("Read {}?", "The agent wants to open a file in the project."),
        "edit_file" => (
            "Change {}?",
            "The agent wants to prepare a change. You review it before anything is written.",
        ),
        "search" => (
            "Search for {}?",
            "The agent wants to search the project files.",
        ),
        "run_command" => ("Run {}?", "The command runs in your project."),
        _ => (
            "Use the MCP server with {}?",
            "It is another program on this computer, chosen by you.",
        ),
    };
    let mut detail = tr(detail).to_owned();
    if ask.cloud {
        detail.push(' ');
        detail.push_str(tr("The result is sent to the cloud model."));
    }
    Gate {
        title: tr_fill(title, &[&ask.target]),
        detail,
        yes: "Allow",
        no: "Deny",
    }
}

pub(super) fn write_gate(path: &str, diff: &str) -> Gate {
    let count = |sign| {
        diff_body(diff)
            .lines()
            .filter(|l| l.starts_with(sign))
            .count()
    };
    let (add, del) = (count('+'), count('-'));
    Gate {
        title: tr_fill("Write to {}?", &[path]),
        detail: if (add, del) == (1, 1) {
            tr("1 line in, 1 line out.").into()
        } else {
            tr_fill(
                "Lines in: {}. Lines out: {}.",
                &[&add.to_string(), &del.to_string()],
            )
        },
        yes: "Apply",
        no: "Discard",
    }
}

pub(super) fn send_gate(model: &Model, files: &[String]) -> Gate {
    let list = files.join(", ");
    let (title, detail) = match (model.local, files.is_empty()) {
        (true, _) => (
            tr("Use these attachments?").to_owned(),
            tr_fill("{}. The model runs on this computer.", &[&list]),
        ),
        (false, empty) => (
            tr_fill(
                "Send to {} ({})?",
                &[provider(&model.base_url), &model.model],
            ),
            if empty {
                tr("Only your message goes. The text leaves your computer.").to_owned()
            } else {
                tr_fill("Goes along: {}. The text leaves your computer.", &[&list])
            },
        ),
    };
    Gate {
        title,
        detail,
        yes: "Send",
        no: "Cancel",
    }
}

/// Known services by address. Anything else is shown by its own address.
fn provider(url: &str) -> &str {
    let host = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest)
        .split('/')
        .next()
        .unwrap_or(url);
    match host {
        "openrouter.ai" => "OpenRouter",
        "integrate.api.nvidia.com" => "NVIDIA",
        "api.groq.com" => "Groq",
        "api.together.ai" | "api.together.xyz" => "Together AI",
        "api.fireworks.ai" => "Fireworks AI",
        "router.huggingface.co" => "Hugging Face",
        "127.0.0.1:11434" | "localhost:11434" => "Ollama",
        "127.0.0.1:8080" | "localhost:8080" => "llama-server",
        other => other,
    }
}

pub(super) fn runs_on(url: &str, local: bool) -> String {
    let text = if local {
        "{}, on your computer"
    } else {
        "{}, with your key"
    };
    tr_fill(text, &[provider(url)])
}

/// Translate one sentence of the worker, including the two that carry a value.
fn sentence(line: &str) -> String {
    for (head, tail, text) in [
        (
            "Set ",
            " before starting Koda.",
            "Set {} before starting Koda.",
        ),
        (
            "Model request failed (HTTP ",
            ").",
            "Model request failed (HTTP {}).",
        ),
    ] {
        if let Some(value) = line
            .strip_prefix(head)
            .and_then(|rest| rest.strip_suffix(tail))
        {
            return tr_fill(text, &[value]);
        }
    }
    tr(line).into()
}

pub(super) fn problem(error: &str, model: Option<&Model>, cloud: bool) -> String {
    if error.starts_with("File changed") {
        return tr("The file changed. Ask for a new review.").into();
    }
    if !error.starts_with("Cannot reach the local model.") {
        return error.lines().map(sentence).collect::<Vec<_>>().join("\n");
    }
    let name = model.map_or_else(String::new, |m| {
        format!("{} ({})", m.model, provider(&m.base_url))
    });
    let mut text = tr_fill("Cannot reach {} on this computer.", &[&name]);
    text.push('\n');
    text.push_str(tr(if cloud {
        "Start it and try again, or choose a cloud model."
    } else {
        "Start it and try again."
    }));
    text
}

/// Hunks without the two file name lines, which the card already shows.
pub(super) fn diff_body(diff: &str) -> &str {
    diff.find("@@").map_or(diff, |i| &diff[i..])
}

/// Same, without the numbers of the first hunk: the editor already shows the place.
pub(super) fn diff_card(diff: &str) -> &str {
    let body = diff_body(diff);
    match body.split_once('\n') {
        Some((head, rest)) if head.starts_with("@@") => rest,
        _ => body,
    }
}

/// 0-based rows touched by the first hunk, before and after it.
pub(super) fn changed_rows(diff: &str) -> (Range<u32>, Range<u32>) {
    let body = diff_body(diff);
    let mut lines = body.lines();
    let start = |mark: char| {
        body.lines()
            .next()
            .and_then(|h| h.split(' ').find(|p| p.starts_with(mark)))
            .and_then(|p| p[1..].split(',').next()?.parse::<u32>().ok())
            .map_or(0, |n| n.saturating_sub(1))
    };
    let (mut old, mut new) = (start('-'), start('+'));
    lines.next();
    let mut rows: Option<(Range<u32>, Range<u32>)> = None;
    for line in lines.take_while(|l| !l.starts_with("@@")) {
        let sign = line.as_bytes().first();
        let changed = matches!(sign, Some(b'+' | b'-'));
        if changed && rows.is_none() {
            rows = Some((old..old, new..new));
        }
        old += u32::from(sign != Some(&b'+'));
        new += u32::from(sign != Some(&b'-'));
        if changed && let Some((a, b)) = &mut rows {
            a.end = old;
            b.end = new;
        }
    }
    let (a, b) = rows.unwrap_or((old..old, new..new));
    // Something is always marked, even when lines were only added or only removed.
    (
        a.start..a.end.max(a.start + 1),
        b.start..b.end.max(b.start + 1),
    )
}

/// Last meaningful lines of a command, and whether it failed.
pub(super) fn output_tail(text: &str) -> (String, bool) {
    let (status, body) = text.split_once('\n').unwrap_or((text, ""));
    let failed = !status.trim_end().ends_with(": 0");
    let all = body.lines().map(str::trim_end).filter(|l| {
        !l.is_empty() && *l != "running 0 tests" && !l.starts_with("test result: ok. 0 passed")
    });
    let all = all.collect::<Vec<_>>();
    let telling = |l: &&&str| {
        l.starts_with("test ")
            || l.starts_with("error")
            || l.starts_with("warning")
            || l.contains("FAILED")
            || l.contains("panicked at")
    };
    let mut rows = if all.len() > TAIL {
        all.iter().filter(telling).copied().collect::<Vec<_>>()
    } else {
        all.clone()
    };
    if rows.is_empty() {
        rows = all;
    }
    let mut rows = rows.split_off(rows.len().saturating_sub(TAIL));
    if failed || rows.is_empty() {
        rows.push(status);
    }
    (rows.join("\n"), failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_follow_the_hunk_header() {
        let diff = "--- a/x\n+++ b/x\n@@ -7,4 +7,5 @@\n a\n-b\n+c\n+d\n e\n";
        assert_eq!(changed_rows(diff), (7..8, 7..9));
        let added = "@@ -1,2 +1,3 @@\n a\n+b\n c\n";
        assert_eq!(changed_rows(added), (1..2, 1..2));
        assert_eq!(changed_rows("garbage"), (0..1, 0..1));
        assert_eq!(write_gate("x", diff).yes, "Apply");
    }

    #[test]
    fn output_keeps_results_and_reports_failure() {
        let noise = "Compiling a\n".repeat(30);
        let ok = format!("exit code: 0\n{noise}test a ... ok\ntest result: ok. 1 passed\n");
        let (tail, failed) = output_tail(&ok);
        assert!(!failed);
        assert_eq!(tail, "test a ... ok\ntest result: ok. 1 passed");
        let (tail, failed) = output_tail("exit code: 101\nerror: broken\n");
        assert!(failed);
        assert_eq!(tail, "error: broken\nexit code: 101");
        assert!(output_tail("").1);
    }

    #[test]
    fn services_are_named_and_unknown_ones_keep_their_address() {
        assert_eq!(provider("https://openrouter.ai/api/v1"), "OpenRouter");
        assert_eq!(provider("https://example.test/v1"), "example.test");
    }
}
