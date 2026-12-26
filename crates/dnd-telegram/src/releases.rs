use std::time::Duration;

use dnd_storage::Storage;
use dnd_telemetry::{Metrics, log_biz_event};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, info, warn};

use crate::TgBot;
use crate::bot::escape_html;
use crate::target::{ChatTarget, is_chat_gone, send_text_html};

const CHANGELOG: &str = include_str!("../../../CHANGELOG.md");
const CHANGELOG_LINK: &str = "<a href=\"https://github.com/websanya/ironscribe/blob/main/CHANGELOG.md\">Полный список изменений</a>";
const USER_NOTES_HEADING: &str = "### Для пользователей";

/// Current crate/workspace release version embedded at compile time.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

fn escape_attr(s: &str) -> String {
    escape_html(s).replace('"', "&quot;")
}

fn version_parts(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some([major, minor, patch])
}

/// Iterate over `(version, section_body)` pairs in `CHANGELOG.md` (newest first).
fn releases() -> impl Iterator<Item = (&'static str, &'static str)> {
    CHANGELOG.split("\n## [").skip(1).filter_map(|section| {
        let (heading, notes) = section.split_once('\n')?;
        let (version, _) = heading.split_once(']')?;
        version_parts(version)?;
        Some((version, notes))
    })
}

/// Extract bullet points strictly under `### Для пользователей` so developer notes
/// (`### Added`/`### Fixed`) are never broadcast to player chats.
fn extract_user_notes(section: &str) -> Vec<&str> {
    if let Some((_, tail)) = section.split_once(USER_NOTES_HEADING) {
        let mut lines = Vec::new();
        for line in tail.lines().skip(1) {
            let trimmed = line.trim();
            if trimmed.starts_with("### ") || trimmed.starts_with("## ") {
                break;
            }
            if let Some(bullet) = trimmed.strip_prefix("- ") {
                lines.push(bullet.trim());
            }
        }
        return lines;
    }
    Vec::new()
}

/// Render inline Markdown (`code`, `**bold**`, and `[label](https://...)`) safely to Telegram HTML.
fn push_inline_html(out: &mut String, text: &str) {
    let mut rest = text;
    while !rest.is_empty() {
        let code_pos = rest.find('`');
        let bold_pos = rest.find("**");
        let link_pos = rest.find('[');
        let next_pos = [code_pos, bold_pos, link_pos].into_iter().flatten().min();
        let Some(pos) = next_pos else {
            out.push_str(&escape_html(rest));
            break;
        };
        if Some(pos) == code_pos {
            let (before, after_open) = rest.split_at(pos);
            let after_open = &after_open[1..];
            if let Some((literal, tail)) = after_open.split_once('`') {
                out.push_str(&escape_html(before));
                out.push_str("<code>");
                out.push_str(&escape_html(literal));
                out.push_str("</code>");
                rest = tail;
                continue;
            }
        }
        if Some(pos) == bold_pos {
            let (before, after_open) = rest.split_at(pos);
            let after_open = &after_open[2..];
            if let Some((bold_inner, tail)) = after_open.split_once("**") {
                out.push_str(&escape_html(before));
                out.push_str("<b>");
                push_inline_html(out, bold_inner);
                out.push_str("</b>");
                rest = tail;
                continue;
            }
        }
        if Some(pos) == link_pos
            && let Some((label, url, tail)) = parse_md_link(&rest[pos..])
        {
            out.push_str(&escape_html(&rest[..pos]));
            if url.starts_with("https://") || url.starts_with("http://") {
                out.push_str("<a href=\"");
                out.push_str(&escape_attr(url));
                out.push_str("\">");
                out.push_str(&escape_html(label));
                out.push_str("</a>");
            } else {
                out.push_str(&escape_html(label));
            }
            rest = tail;
            continue;
        }
        // Unclosed marker at `pos`: emit up to and including one character and continue.
        let step = rest[pos..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&escape_html(&rest[..pos + step]));
        rest = &rest[pos + step..];
    }
}

fn parse_md_link(s: &str) -> Option<(&str, &str, &str)> {
    let rest = s.strip_prefix('[')?;
    let close_bracket = rest.find(']')?;
    let label = &rest[..close_bracket];
    if label.contains('[') {
        return None;
    }
    let after_label = rest[close_bracket + 1..].strip_prefix('(')?;
    // Match balanced parentheses inside URLs (e.g. Wikipedia links).
    let mut depth = 0usize;
    let mut end_idx = None;
    for (idx, ch) in after_label.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    end_idx = Some(idx);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let end = end_idx?;
    let url = &after_label[..end];
    let tail = &after_label[end + 1..];
    Some((label, url, tail))
}

/// Format the latest `limit` releases for `/changelog` (calm `slovobot-pro` style).
#[must_use]
pub fn format_recent_changelog(limit: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for (version, body) in releases() {
        let notes = extract_user_notes(body);
        if notes.is_empty() {
            continue;
        }
        out.push_str("<b>v");
        out.push_str(&escape_html(version));
        out.push_str("</b>\n");
        for item in notes {
            out.push_str("• ");
            push_inline_html(&mut out, item);
            out.push('\n');
        }
        out.push('\n');
        count += 1;
        if count >= limit {
            break;
        }
    }
    if count == 0 {
        out.push_str("Пока нет записей об обновлениях.\n\n");
    }
    out.push_str(CHANGELOG_LINK);
    out
}

/// Format the single-release announcement for `CURRENT_VERSION` (calm `slovobot-pro` style).
/// Returns `None` if `CURRENT_VERSION` has no user-facing notes in `CHANGELOG.md`.
#[must_use]
pub fn format_release_announcement(version: &str) -> Option<String> {
    let (_, body) = releases().find(|(v, _)| *v == version)?;
    let notes = extract_user_notes(body);
    if notes.is_empty() {
        return None;
    }
    let mut out = format!(
        "<b>Ironscribe обновился до v{}</b>\nЧто нового:\n\n",
        escape_html(version)
    );
    for item in notes {
        out.push_str("• ");
        push_inline_html(&mut out, item);
        out.push('\n');
    }
    out.push('\n');
    out.push_str(CHANGELOG_LINK);
    Some(out)
}

/// Background startup task: delivers a one-time release announcement to all
/// active group chats subscribed to changelog updates that have not yet seen
/// `CURRENT_VERSION`.
#[allow(clippy::too_many_lines)]
pub async fn announce_current_release(
    bot: TgBot,
    storage: std::sync::Arc<dyn Storage>,
    metrics: std::sync::Arc<Metrics>,
    cancel: CancellationToken,
) {
    tokio::select! {
        () = cancel.cancelled() => return,
        () = tokio::time::sleep(Duration::from_secs(10)) => {}
    }
    let Some(text) = format_release_announcement(CURRENT_VERSION) else {
        info!(
            version = CURRENT_VERSION,
            "no user-facing changelog entry for current version, skipping startup announcement"
        );
        return;
    };

    let chats = match storage.list_chats_needing_changelog(CURRENT_VERSION).await {
        Ok(list) => list,
        Err(err) => {
            warn!(error = %err, "failed to list chats needing changelog announcement");
            return;
        }
    };

    if chats.is_empty() {
        return;
    }

    info!(
        version = CURRENT_VERSION,
        chats = chats.len(),
        "announcing release changelog to subscribed chats"
    );

    let current_parts = version_parts(CURRENT_VERSION);
    for (mut chat_id, thread_id) in chats {
        if cancel.is_cancelled() {
            return;
        }
        // Never re-announce an older or equal version (e.g. after a deploy rollback).
        if let Some(cur) = current_parts
            && let Ok(settings) = storage.get_chat_settings(chat_id).await
            && let Some(last) = settings
                .last_announced_version
                .as_deref()
                .and_then(version_parts)
            && cur <= last
        {
            continue;
        }
        let span = tracing::info_span!(
            "release.announce",
            chat_id = dnd_telemetry::redact_chat_id_for_log(chat_id),
            version = CURRENT_VERSION
        );
        async {
            let mut target = ChatTarget::from_db(chat_id, thread_id);
            let mut send_res = send_text_html(&bot, &metrics, target, &text, None).await;
            if let Err(teloxide::RequestError::RetryAfter(wait)) = &send_res {
                let dur = wait.duration().min(Duration::from_secs(60));
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(dur) => {}
                }
                send_res = send_text_html(&bot, &metrics, target, &text, None).await;
            }
            if let Err(teloxide::RequestError::MigrateToChatId(new_id)) = send_res {
                let _ = storage.migrate_chat(chat_id, new_id.0).await;
                chat_id = new_id.0;
                target = ChatTarget::from_db(chat_id, thread_id);
                send_res = send_text_html(&bot, &metrics, target, &text, None).await;
            }
            match send_res {
                Ok(_) => {
                    if let Err(err) = storage
                        .mark_chat_changelog_announced(chat_id, CURRENT_VERSION)
                        .await
                    {
                        warn!(
                            chat_id = dnd_telemetry::redact_chat_id_for_log(chat_id),
                            error = %err,
                            "failed to mark changelog announced"
                        );
                    } else {
                        metrics.record_changelog_announced();
                        log_biz_event("changelog_announced", chat_id, None, None, CURRENT_VERSION);
                    }
                }
                Err(err) => {
                    if is_chat_gone(&err) {
                        crate::delivery::abandon_chat_and_mark_left(&storage, &metrics, chat_id)
                            .await;
                    }
                    warn!(
                        chat_id = dnd_telemetry::redact_chat_id_for_log(chat_id),
                        version = CURRENT_VERSION,
                        error = %err,
                        "failed to send release announcement to chat"
                    );
                }
            }
        }
        .instrument(span)
        .await;
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(Duration::from_millis(150)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_changelog_and_formats_recent_releases() {
        let html = format_recent_changelog(2);
        assert!(html.contains(&format!("<b>v{CURRENT_VERSION}</b>")));
        assert_eq!(html.matches("<b>v").count(), 2);
        assert!(!html.contains('📜'));
        assert!(!html.contains('✨'));
        assert!(html.contains("Полный список изменений"));
    }

    #[test]
    fn inline_html_escapes_and_renders_code_bold_and_links() {
        let mut out = String::new();
        push_inline_html(
            &mut out,
            "**Команда** `/cleanup 300` <tag> и [сайт](https://example.com)",
        );
        assert_eq!(
            out,
            "<b>Команда</b> <code>/cleanup 300</code> &lt;tag&gt; и <a href=\"https://example.com\">сайт</a>"
        );
    }
}
