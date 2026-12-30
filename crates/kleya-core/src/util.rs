//! Small async utilities shared across the workspace.

#![allow(missing_docs)]

use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub async fn wait_or_cancel(interval: Duration, cancel: Option<&CancellationToken>) -> bool {
    assert!(interval > Duration::ZERO, "wait_or_cancel interval is zero");
    if let Some(c) = cancel {
        tokio::select! {
            () = c.cancelled() => true,
            () = tokio::time::sleep(interval) => false,
        }
    } else {
        tokio::time::sleep(interval).await;
        false
    }
}

/// `value` as one word of a POSIX shell, for a command that somebody is told to run.
#[must_use]
pub fn shell_word(value: &str) -> String {
    // Not `=`: zsh takes a word that begins with it for the path of a command.
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_./:@%+,".contains(&b);
    if !value.is_empty() && value.bytes().all(plain) {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// `text` in at most `chars_max` characters. What is left out is in the middle, at the end of
/// words where possible: an error begins with what failed and ends with the cause.
#[must_use]
pub fn abridged(text: &str, chars_max: usize) -> String {
    const GAP: &str = " \u{2026} ";
    let gap_chars = GAP.chars().count();
    assert!(chars_max > 2 * gap_chars, "no room for a text and a gap");
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= chars_max {
        return text.to_owned();
    }
    let room = chars_max - gap_chars;
    let head = &chars[..room / 3];
    let tail = &chars[chars.len() - (room - room / 3)..];
    // A single long word, such as a URL, is cut rather than left out.
    let head_end = head.iter().rposition(|c| c.is_whitespace());
    let head = &head[..head_end.unwrap_or(head.len())];
    let tail_start = tail.iter().position(|c| c.is_whitespace());
    let tail = &tail[tail_start.map_or(0, |at| at + 1)..];
    let text = |part: &[char]| part.iter().collect::<String>();
    let short = format!("{}{GAP}{}", text(head).trim_end(), text(tail).trim_start());
    assert!(short.chars().count() <= chars_max);
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_words_that_every_shell_leaves_alone_stay_unquoted() {
        for plain in ["eu-west-1", "a/b_c.d", "https://h:9000", "a@b.c"] {
            assert_eq!(shell_word(plain), plain);
        }
        for (value, word) in [
            ("~", "'~'"),
            ("=x", "'=x'"),
            ("\u{e9}", "'\u{e9}'"),
            ("", "''"),
            ("my lab", "'my lab'"),
            ("$(x)", "'$(x)'"),
            ("a'b", r"'a'\''b'"),
        ] {
            assert_eq!(shell_word(value), word);
        }
    }

    #[test]
    fn a_long_text_keeps_whole_words_from_both_ends() {
        let text = "aws failed: one two three four five six: no credentials";
        let chars = text.chars().count();
        for max in [chars, chars + 1] {
            assert_eq!(abridged(text, max), text);
        }
        assert_eq!(
            abridged(text, chars - 1),
            "aws failed: one … four five six: no credentials"
        );
        let word = "\u{e9}".repeat(50);
        assert_eq!(abridged(&word, 49).chars().count(), 49);
        for max in 7..chars {
            assert!(abridged(text, max).chars().count() <= max, "{max}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn elapsed_returns_false_when_no_cancel() {
        let res = wait_or_cancel(Duration::from_secs(5), None).await;
        assert!(!res);
    }

    #[tokio::test(start_paused = true)]
    async fn elapsed_returns_false_when_token_not_cancelled() {
        let tok = CancellationToken::new();
        let res = wait_or_cancel(Duration::from_secs(5), Some(&tok)).await;
        assert!(!res);
    }

    #[tokio::test(start_paused = true)]
    async fn returns_true_when_cancelled_before_sleep() {
        let tok = CancellationToken::new();
        tok.cancel();
        let res = wait_or_cancel(Duration::from_mins(1), Some(&tok)).await;
        assert!(res);
    }

    #[tokio::test(start_paused = true)]
    async fn returns_true_when_cancelled_during_sleep() {
        let tok = CancellationToken::new();
        let tok_for_task = tok.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tok_for_task.cancel();
        });
        let res = wait_or_cancel(Duration::from_mins(1), Some(&tok)).await;
        assert!(res);
    }
}
