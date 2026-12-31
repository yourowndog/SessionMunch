//! Google Takeout "My Activity" export for Gemini Apps (`MyActivity.json`).
//!
//! Unlike the ChatGPT and Claude exports this is a flat activity log: one
//! entry per prompt, holding the prompt, the reply as HTML, an exact time and
//! a link to the chat. The chat ID in that link is Gemini's own and is the
//! same one the web address uses. There is no message ID, so a message is
//! identified by (chat ID, activity time, role), all provider-supplied.
//! Entries without exactly one chat ID are counted, never assigned by guess.
use crate::hosted_chat_history::{
    canonical_visible_text, hosted_session_id, set_cursor, visible_event,
};
use crate::{ExportedTranscript, HostedChat, HostedChatExport, HostedChatProvider};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use sessionmunch_core::Sanitizer;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Google localizes activity titles; only the English form is recognized.
const PROMPT_PREFIX: &str = "Prompted ";

struct Prompt<'a> {
    at: jiff::Timestamp,
    text: &'a str,
    reply: String,
}

pub(crate) fn parse(
    entries: &[Value],
    account: &str,
    sanitizer: &Sanitizer,
) -> Result<HostedChatExport> {
    let agent = HostedChatProvider::Gemini.agent();
    let mut out = HostedChatExport::default();
    let mut chats: BTreeMap<String, Vec<Prompt<'_>>> = BTreeMap::new();
    let (mut other, mut no_chat, mut ambiguous, mut no_time, mut no_reply, mut blank, mut files) =
        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    for entry in entries {
        let Some(text) = entry
            .get("title")
            .and_then(Value::as_str)
            .and_then(|t| t.strip_prefix(PROMPT_PREFIX))
        else {
            other += 1;
            continue;
        };
        let ids = chat_ids(entry);
        let id = match ids.len() {
            0 => {
                no_chat += 1;
                continue;
            }
            1 => ids.into_iter().next().unwrap_or_default(),
            _ => {
                ambiguous += 1;
                continue;
            }
        };
        let Some(at) = entry
            .get("time")
            .and_then(Value::as_str)
            .and_then(|t| t.parse::<jiff::Timestamp>().ok())
        else {
            no_time += 1;
            continue;
        };
        files += entry
            .get("attachedFiles")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let reply = entry
            .get("safeHtmlItem")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("html").and_then(Value::as_str))
            .map(html_to_text)
            // A lone rule or empty code block is not a reply.
            .filter(|t| !t.trim_matches(['-', '`', '\n', ' ']).is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.trim().is_empty() {
            blank += 1;
        }
        if reply.is_empty() {
            no_reply += 1;
        }
        chats
            .entry(id)
            .or_default()
            .push(Prompt { at, text, reply });
    }
    if chats.is_empty() && !entries.is_empty() {
        bail!(
            "no Gemini prompts recognized in {} entries; expected the JSON (not HTML) \
             \"My Activity > Gemini Apps\" Takeout export with the Google account language set to English",
            entries.len()
        );
    }
    for (native_id, mut prompts) in chats {
        // Takeout lists newest first.
        prompts.sort_by_key(|p| p.at);
        let mut transcript = ExportedTranscript {
            native_session_id: native_id.clone(),
            ..Default::default()
        };
        let mut seen = HashSet::new();
        for prompt in prompts {
            for (role, raw) in [("user", prompt.text), ("assistant", prompt.reply.as_str())] {
                let content = canonical_visible_text(sanitizer, raw);
                if content.trim().is_empty() {
                    continue;
                }
                let event = visible_event(
                    agent,
                    &native_id,
                    format!("gemini-activity:{native_id}:{}:{role}", prompt.at),
                    role,
                    content,
                    Some(prompt.at.to_string()),
                    json!({"provider":agent.as_str(),"source_account":account,"capture":"export"}),
                )?;
                if seen.insert(event.event_id.clone()) {
                    transcript.events.push(event);
                }
            }
        }
        if transcript.events.is_empty() {
            continue;
        }
        set_cursor(&mut transcript)?;
        out.chats.push(HostedChat {
            session_id: hosted_session_id(HostedChatProvider::Gemini, account, &native_id)?,
            transcript,
        });
    }
    for (count, what) in [
        (
            other,
            "activity entries other than prompts (feedback, Live, generated media) not imported",
        ),
        (no_chat, "prompts without a chat ID not imported"),
        (
            ambiguous,
            "prompts linked to more than one chat not imported",
        ),
        (no_time, "prompts without a usable time not imported"),
        (
            no_reply,
            "prompts exported without reply text (prompt imported)",
        ),
        (
            blank,
            "prompts with no text, such as an attachment alone (reply imported)",
        ),
        (files, "attached files not imported"),
    ] {
        if count > 0 {
            out.notes.push(format!("{count} {what}"));
        }
    }
    Ok(out)
}

/// Longest a reply may take, and the clock skew allowed, when pairing a live
/// exchange (stamped when its reply finished) with an activity entry (stamped
/// by Google around the prompt).
const REPLY_WINDOW: jiff::SignedDuration = jiff::SignedDuration::from_hours(2);
const CLOCK_SKEW: jiff::SignedDuration = jiff::SignedDuration::from_mins(5);

/// Remove messages from a Takeout `export` that `live` already holds, so a chat
/// captured in the browser and later exported is stored once. The two sources
/// share no message ID: an exchange matches on chat, exact prompt text (ignoring
/// whitespace) and time, and only when the match is one-to-one. Anything less
/// certain is kept and counted.
///
/// # Errors
/// Fails only if a transcript cursor cannot be recomputed.
pub fn drop_live_captured(export: &mut HostedChatExport, live: &HostedChatExport) -> Result<()> {
    let (mut dropped, mut unclear) = (0usize, 0usize);
    for chat in &mut export.chats {
        // Live exchanges: turn ID -> (prompt key, observed at, has reply).
        let mut turns: BTreeMap<&str, (Option<String>, Option<jiff::Timestamp>, bool)> =
            BTreeMap::new();
        for event in live
            .chats
            .iter()
            .filter(|l| l.session_id == chat.session_id)
            .flat_map(|l| &l.transcript.events)
        {
            let Some((turn, role)) = event
                .source_record_id
                .as_deref()
                .and_then(|id| id.rsplit_once(':'))
            else {
                continue;
            };
            let entry = turns.entry(turn).or_default();
            if role == "user" {
                entry.0 = Some(prompt_key(&event.content));
                entry.1 = event.metadata["observed_at"]
                    .as_str()
                    .and_then(|t| t.parse().ok());
            } else {
                entry.2 = true;
            }
        }
        let prompts: Vec<(String, jiff::Timestamp)> = chat
            .transcript
            .events
            .iter()
            .filter(|e| e.role.as_deref() == Some("user"))
            .filter_map(|e| {
                let at = e.occurred_at.as_deref()?.parse().ok()?;
                Some((prompt_key(&e.content), at))
            })
            .collect();
        // Which activity entries could be each live exchange, and how often
        // each entry is claimed.
        let mut claims: BTreeMap<jiff::Timestamp, Vec<bool>> = BTreeMap::new();
        let mut single: Vec<(jiff::Timestamp, bool)> = Vec::new();
        for (key, seen, has_reply) in turns.values() {
            let (Some(key), Some(seen)) = (key, seen) else {
                continue;
            };
            let near: Vec<_> = prompts
                .iter()
                .filter(|(k, at)| {
                    let age = seen.duration_since(*at);
                    k == key && age <= REPLY_WINDOW && age >= -CLOCK_SKEW
                })
                .map(|(_, at)| *at)
                .collect();
            for at in &near {
                claims.entry(*at).or_default().push(*has_reply);
            }
            match near.as_slice() {
                [] => {}
                [at] => single.push((*at, *has_reply)),
                _ => unclear += 1,
            }
        }
        let mut matched: BTreeMap<String, bool> = BTreeMap::new();
        for (at, has_reply) in single {
            if claims.get(&at).is_some_and(|c| c.len() == 1) {
                matched.insert(at.to_string(), has_reply);
            } else {
                unclear += 1;
            }
        }
        if matched.is_empty() {
            continue;
        }
        let before = chat.transcript.events.len();
        chat.transcript.events.retain(|e| {
            match e.occurred_at.as_ref().and_then(|t| matched.get(t)) {
                Some(has_reply) => e.role.as_deref() != Some("user") && !has_reply,
                None => true,
            }
        });
        dropped += before - chat.transcript.events.len();
        set_cursor(&mut chat.transcript)?;
    }
    export.chats.retain(|c| !c.transcript.events.is_empty());
    for (count, what) in [
        (
            dropped,
            "messages already captured live, not imported again",
        ),
        (
            unclear,
            "live exchanges could match several exported ones; both copies kept",
        ),
    ] {
        if count > 0 {
            export.notes.push(format!("{count} {what}"));
        }
    }
    Ok(())
}

fn prompt_key(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Distinct chat IDs linked from one entry. IDs are case-sensitive.
fn chat_ids(entry: &Value) -> BTreeSet<String> {
    entry
        .get("details")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| chat_id(d.get("url")?.as_str()?))
        .collect()
}

/// `https://gemini.google.com[/u/N]/app/<id>` or `.../gem/<gem>/<id>`.
fn chat_id(url: &str) -> Option<String> {
    let path = url.strip_prefix("https://gemini.google.com/")?;
    let path = path.split(['?', '#']).next()?.trim_end_matches('/');
    let mut parts: Vec<&str> = path.split('/').collect();
    if parts.len() > 2 && parts[0] == "u" && parts[1].bytes().all(|b| b.is_ascii_digit()) {
        parts.drain(..2);
    }
    let id = match parts.as_slice() {
        ["app", id] | ["gem", _, id] => *id,
        _ => return None,
    };
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then(|| id.to_owned())
}

/// Readable text for the small, server-sanitized HTML subset Takeout emits.
/// Code, lists, headings, links and table cells keep a plain Markdown shape;
/// unknown tags are dropped and their text kept.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    // Open lists: `None` for bullets, the next number for ordered lists.
    let mut lists: Vec<Option<u32>> = Vec::new();
    let mut links: Vec<(String, usize)> = Vec::new();
    let mut in_pre = false;
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        push_text(&mut out, &rest[..open], in_pre);
        let tail = &rest[open + 1..];
        let is_tag = tail.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!');
        let Some(end) = tail.find('>').filter(|_| is_tag) else {
            out.push('<');
            rest = tail;
            continue;
        };
        let tag = &tail[..end];
        rest = &tail[end + 1..];
        let closing = tag.starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        match (name.as_str(), closing) {
            ("script" | "style", false) => {
                let close = format!("</{name}");
                rest = rest.find(&close).map_or("", |i| &rest[i..]);
            }
            ("pre", false) => {
                block(&mut out);
                out.push_str("```\n");
                in_pre = true;
            }
            ("pre", true) => {
                in_pre = false;
                line(&mut out);
                out.push_str("```\n\n");
            }
            ("code", _) if !in_pre => out.push('`'),
            ("br", _) => out.push('\n'),
            ("hr", _) => {
                block(&mut out);
                out.push_str("---\n\n");
            }
            ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", false) => {
                block(&mut out);
                let level = usize::from(name.as_bytes()[1] - b'0');
                out.push_str(&"#".repeat(level));
                out.push(' ');
            }
            ("ul", false) => lists.push(None),
            ("ol", false) => lists.push(Some(1)),
            ("ul" | "ol", true) => {
                lists.pop();
                if lists.is_empty() {
                    block(&mut out);
                }
            }
            ("li", false) => {
                line(&mut out);
                out.push_str(&"  ".repeat(lists.len().saturating_sub(1)));
                match lists.last_mut() {
                    Some(Some(n)) => {
                        out.push_str(&format!("{n}. "));
                        *n = n.saturating_add(1);
                    }
                    _ => out.push_str("- "),
                }
            }
            ("p", false) if ends_with_list_marker(&out) => {}
            ("p" | "div", _) if !lists.is_empty() => line(&mut out),
            ("p" | "div" | "blockquote" | "table", _)
            | ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => block(&mut out),
            ("tr", false) => line(&mut out),
            ("tr", true) => out.push_str("|\n"),
            ("td" | "th", false) => out.push_str("| "),
            ("td" | "th", true) => out.push(' '),
            ("a", false) => links.push((href(tag), out.len())),
            ("a", true) => {
                if let Some((url, start)) = links.pop()
                    && !url.is_empty()
                    && out.get(start..) != Some(url.as_str())
                {
                    out.push_str(&format!(" ({url})"));
                }
            }
            _ => {}
        }
    }
    push_text(&mut out, rest, in_pre);
    out.trim().to_owned()
}

fn push_text(out: &mut String, raw: &str, in_pre: bool) {
    // Newlines between block tags are layout, not content.
    if !in_pre && raw.trim().is_empty() && (raw.contains('\n') || out.ends_with('\n')) {
        return;
    }
    out.push_str(&decode_entities(raw));
}

/// Start a new line unless already at one.
fn line(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Start a new paragraph unless already at one.
fn block(out: &mut String) {
    line(out);
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
}

fn ends_with_list_marker(out: &str) -> bool {
    let last = out.rsplit('\n').next().unwrap_or_default().trim_start();
    last == "- "
        || last
            .strip_suffix(". ")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn href(tag: &str) -> String {
    let Some((_, value)) = tag.split_once("href=") else {
        return String::new();
    };
    let value = match value.chars().next() {
        Some(quote @ ('"' | '\'')) => value[1..].split(quote).next(),
        _ => value.split_whitespace().next(),
    };
    decode_entities(value.unwrap_or_default())
}

/// Decode each entity once, so `&amp;lt;` stays the literal text `&lt;`.
fn decode_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest.find(';').filter(|&end| end <= 10).and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                name => {
                    let digits = name.strip_prefix('#')?;
                    let code = match digits.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => digits.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sessionmunch_core::SanitizeConfig;
    use std::io::Write as _;

    const CHAT: &str = "https://gemini.google.com/app/0123456789abcdef";

    fn prompt(text: &str, time: &str, urls: &[&str], reply: Option<&str>) -> Value {
        let mut v = json!({"header":"Gemini Apps","title":format!("Prompted {text}"),"time":time,
            "products":["Gemini Apps"],"activityControls":["Gemini Apps Activity"],
            "details":urls.iter().map(|u| json!({"name":u,"url":u})).collect::<Vec<_>>()});
        if let Some(html) = reply {
            v["safeHtmlItem"] = json!([{"html":html}]);
        }
        v
    }

    fn run(entries: &[Value]) -> HostedChatExport {
        let sanitizer = Sanitizer::new(&SanitizeConfig::default()).unwrap();
        parse(entries, "acct", &sanitizer).unwrap()
    }

    #[test]
    fn groups_by_chat_in_time_order_with_stable_ids() {
        let entries = [
            prompt(
                "second",
                "2026-12-02T10:00:00.5Z",
                &[&format!("{CHAT}?target=agent&dm=1")],
                Some("<p>two</p>"),
            ),
            prompt("first", "2026-12-01T10:00:00Z", &[CHAT], Some("<p>one</p>")),
            prompt(
                "else",
                "2026-12-01T11:00:00Z",
                &["https://gemini.google.com/u/1/gem/g1/fedcba9876543210"],
                None,
            ),
        ];
        let out = run(&entries);
        assert_eq!(out.chats.len(), 2);
        let chat = &out.chats[0].transcript;
        assert_eq!(chat.native_session_id, "0123456789abcdef");
        let got: Vec<_> = chat
            .events
            .iter()
            .map(|e| (e.role.as_deref().unwrap(), e.content.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("user", "first"),
                ("assistant", "one"),
                ("user", "second"),
                ("assistant", "two")
            ]
        );
        assert_eq!(
            chat.events[0].occurred_at.as_deref(),
            Some("2026-12-01T10:00:00Z")
        );
        assert_eq!(
            out.notes,
            ["1 prompts exported without reply text (prompt imported)"]
        );

        // A later, larger export repeats every earlier identity.
        let mut later = vec![prompt("third", "2026-12-03T10:00:00Z", &[CHAT], None)];
        later.extend(entries);
        let again = run(&later);
        assert_eq!(again.chats[0].session_id, out.chats[0].session_id);
        let ids = |t: &ExportedTranscript| {
            t.events
                .iter()
                .map(|e| e.event_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&again.chats[0].transcript)[..4], ids(chat)[..]);
        assert_ne!(again.chats[0].transcript.source_cursor, chat.source_cursor);
    }

    #[test]
    fn repeated_prompt_text_stays_distinct_and_exact_duplicates_collapse() {
        let a = prompt("again", "2026-12-01T10:00:00Z", &[CHAT], Some("<p>x</p>"));
        let b = prompt("again", "2026-12-01T10:01:00Z", &[CHAT], Some("<p>x</p>"));
        let out = run(&[a.clone(), b, a]);
        assert_eq!(out.chats[0].transcript.events.len(), 4);
    }

    #[test]
    fn entries_without_one_certain_chat_are_counted_not_guessed() {
        let other = "https://gemini.google.com/app/1111111111111111";
        let out = run(&[
            prompt("ok", "2026-12-01T10:00:00Z", &[CHAT, CHAT], None),
            prompt("two chats", "2026-12-01T10:00:00Z", &[CHAT, other], None),
            prompt("no link", "2026-12-01T10:00:00Z", &[], None),
            prompt(
                "lookalike",
                "2026-12-01T10:00:00Z",
                &["https://gemini.google.com.evil.test/app/2222222222222222"],
                None,
            ),
            prompt("bad time", "yesterday", &[CHAT], None),
            json!({"title":"Cleared previous feedback","time":"2026-12-01T10:00:00Z"}),
        ]);
        assert_eq!(out.chats.len(), 1);
        assert_eq!(out.chats[0].transcript.events.len(), 1);
        assert!(out.losses.is_empty());
        let notes = out.notes.join("\n");
        for want in [
            "1 activity entries",
            "2 prompts without a chat ID",
            "1 prompts linked to more",
            "1 prompts without a usable time",
        ] {
            assert!(notes.contains(want), "{want}: {notes}");
        }
    }

    #[test]
    fn unrecognized_export_fails_loudly_without_echoing_content() {
        let sanitizer = Sanitizer::new(&SanitizeConfig::default()).unwrap();
        let localized =
            json!({"title":"Eingegebener Prompt: geheim","time":"2026-12-01T10:00:00Z"});
        let error = parse(&[localized], "acct", &sanitizer)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("English") && !error.contains("geheim"),
            "{error}"
        );
    }

    #[test]
    fn blank_prompts_and_replies_are_reported_not_stored() {
        let mut entry = prompt("", "2026-12-01T10:00:00Z", &[CHAT], Some("<p>a cat</p>"));
        entry["attachedFiles"] = json!(["cat.png"]);
        let out = run(&[
            entry,
            prompt(
                "q",
                "2026-12-01T10:01:00Z",
                &[CHAT],
                Some("<pre><code></code></pre>\n<hr>\n"),
            ),
        ]);
        let events = &out.chats[0].transcript.events;
        let got: Vec<_> = events.iter().map(|e| e.content.as_str()).collect();
        assert_eq!(got, ["a cat", "q"]);
        assert_eq!(out.notes.len(), 3, "{:?}", out.notes);
    }

    fn live(turns: &[(&str, &str, &str, bool)]) -> HostedChatExport {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        for (id, prompt, seen, reply) in turns {
            for (role, text) in [("user", *prompt), ("assistant", "live reply")] {
                if role == "assistant" && !reply {
                    continue;
                }
                let line = json!({"schema":crate::OBSERVED_TURN_SCHEMA,"provider":"gemini","surface":"web",
                    "conversation_id":"0123456789abcdef","message_id":format!("r_{id:0>16}"),
                    "role":role,"final":true,"text":text,"observed_at":seen});
                writeln!(file, "{line}").unwrap();
            }
        }
        let sanitizer = Sanitizer::new(&SanitizeConfig::default()).unwrap();
        let out = crate::read_observed_visible_turns(
            file.path(),
            HostedChatProvider::Gemini,
            "acct",
            &sanitizer,
        )
        .unwrap();
        assert!(out.losses.is_empty(), "{:?}", out.losses);
        out
    }

    #[test]
    fn an_exchange_captured_live_is_not_imported_twice() {
        let mut out = run(&[
            prompt("old", "2026-12-01T09:00:00Z", &[CHAT], Some("<p>o</p>")),
            prompt(
                "two\nlines",
                "2026-12-01T10:00:00Z",
                &[CHAT],
                Some("<p>x</p>"),
            ),
            // Same words much later: a different exchange.
            prompt(
                "two lines",
                "2026-12-05T10:00:00Z",
                &[CHAT],
                Some("<p>y</p>"),
            ),
        ]);
        let seen = live(&[("a", "two lines ", "2026-12-01T10:00:40Z", true)]);
        assert_eq!(
            seen.chats[0].session_id, out.chats[0].session_id,
            "one chat, one session"
        );
        drop_live_captured(&mut out, &seen).unwrap();
        let got: Vec<_> = out.chats[0]
            .transcript
            .events
            .iter()
            .map(|e| e.content.as_str())
            .collect();
        assert_eq!(got, ["old", "o", "two lines", "y"]);
        assert!(
            out.notes
                .iter()
                .any(|n| n.starts_with("2 messages already captured")),
            "{:?}",
            out.notes
        );
    }

    #[test]
    fn unclear_live_matches_keep_both_copies() {
        let again = |time| prompt("again", time, &[CHAT], Some("<p>x</p>"));
        let export = || run(&[again("2026-12-01T10:00:00Z"), again("2026-12-01T10:01:00Z")]);
        // One live exchange, two candidates; then two live exchanges, one candidate.
        let mut out = export();
        drop_live_captured(
            &mut out,
            &live(&[("a", "again", "2026-12-01T10:01:30Z", true)]),
        )
        .unwrap();
        assert_eq!(out.chats[0].transcript.events.len(), 4);
        assert!(
            out.notes.iter().any(|n| n.starts_with("1 live exchanges")),
            "{:?}",
            out.notes
        );
        let mut out = run(&[again("2026-12-01T10:00:00Z")]);
        drop_live_captured(
            &mut out,
            &live(&[
                ("a", "again", "2026-12-01T10:00:30Z", true),
                ("b", "again", "2026-12-01T10:01:30Z", true),
            ]),
        )
        .unwrap();
        assert_eq!(out.chats[0].transcript.events.len(), 2);
        // A live prompt whose reply was missed still gets the exported reply.
        let mut out = run(&[again("2026-12-01T10:00:00Z")]);
        drop_live_captured(
            &mut out,
            &live(&[("a", "again", "2026-12-01T10:00:30Z", false)]),
        )
        .unwrap();
        let got: Vec<_> = out.chats[0]
            .transcript
            .events
            .iter()
            .map(|e| e.content.as_str())
            .collect();
        assert_eq!(got, ["x"]);
    }

    #[test]
    fn html_reply_becomes_readable_text() {
        let html = "<h3>Plan</h3>\n<p>Use <strong>a</strong> &amp;lt; <code>b&lt;c</code>.</p>\n<ol>\n<li><p>One</p>\n<ul>\n<li>sub</li>\n</ul>\n</li>\n<li>Two</li>\n</ol>\n<pre><code>if x &lt; 1:\n\n    go()\n</code></pre>\n<table><thead><tr><th>k</th><th>v</th></tr></thead></table><p>5 < 6 <a href=\"https://e.test/?a=1&amp;b=2\">link</a></p>";
        assert_eq!(
            html_to_text(html),
            "### Plan\n\nUse a &lt; `b<c`.\n\n1. One\n  - sub\n2. Two\n\n```\nif x < 1:\n\n    go()\n```\n\n| k | v |\n\n5 < 6 link (https://e.test/?a=1&b=2)"
        );
        // Malformed markup never panics or loses the text around it.
        assert_eq!(html_to_text("a <b é"), "a <b é");
        assert_eq!(html_to_text("x &#x1F600; &bogus; &"), "x 😀 &bogus; &");
        assert_eq!(html_to_text("<style>p{}</style>ok"), "ok");
    }
}
