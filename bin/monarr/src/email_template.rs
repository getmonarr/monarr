use chrono::{DateTime, Utc};
use monarr_core::events::MonarrEvent;
use monarr_core::types::MediaKind;
use std::path::Path;

/// Optional catalog and filesystem metadata used to enrich notification emails.
#[derive(Debug, Clone, Default)]
pub struct EmailEventContext {
    pub item_title: Option<String>,
    pub item_year: Option<u16>,
    pub network_or_studio: Option<String>,
    pub poster_url: Option<String>,
    pub overview: Option<String>,
    pub quality_profile: Option<String>,
    pub file_size_bytes: Option<u64>,
}

/// Rendered email output containing subject, plain-text fallback, and HTML body.
#[derive(Debug, Clone)]
pub struct RenderedEmail {
    pub subject: String,
    pub text: String,
    pub html: String,
}

/// Parsed structural components extracted from an imported media filename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedImportMedia {
    pub title: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub ep_code: Option<String>,
    pub season_episode_label: Option<String>,
    pub episode_title: Option<String>,
    pub quality_tags: Vec<String>,
    pub container: Option<String>,
}

/// Parse a media filename (and optional catalog title) into clean display fields.
pub fn parse_imported_filename(file_name: &str, catalog_title: Option<&str>) -> ParsedImportMedia {
    let trimmed = file_name.trim();
    let path = Path::new(trimmed);
    let container = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|e| !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(|e| e.to_ascii_uppercase());

    let stem = if container.is_some() {
        path.file_stem().and_then(|s| s.to_str()).unwrap_or(trimmed)
    } else {
        trimmed
    };

    let clean_catalog_title = catalog_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    if let Some((se_start, se_end, season, episode)) = find_season_episode_span(stem) {
        let before = &stem[..se_start];
        let after = &stem[se_end..];

        let parsed_title = clean_title_segment(before);
        let title = clean_catalog_title.filter(|_| true).unwrap_or_else(|| {
            if parsed_title.is_empty() {
                clean_title_segment(stem)
            } else {
                parsed_title
            }
        });

        let (ep_title, mut tags) = parse_after_episode_tokens(after);
        if tags.is_empty() {
            tags = extract_quality_tags(stem);
        }

        let ep_code = format!("S{season:02}E{episode:02}");
        let season_episode_label = format!("Season {season}, Episode {episode}");

        ParsedImportMedia {
            title: if title.is_empty() {
                trimmed.to_string()
            } else {
                title
            },
            season: Some(season),
            episode: Some(episode),
            ep_code: Some(ep_code),
            season_episode_label: Some(season_episode_label),
            episode_title: ep_title,
            quality_tags: tags,
            container,
        }
    } else {
        let quality_tags = extract_quality_tags(stem);
        let parsed_title = strip_trailing_release_tokens(stem);
        let title = clean_catalog_title.unwrap_or_else(|| {
            if parsed_title.is_empty() {
                clean_title_segment(stem)
            } else {
                parsed_title
            }
        });

        ParsedImportMedia {
            title: if title.is_empty() {
                trimmed.to_string()
            } else {
                title
            },
            season: None,
            episode: None,
            ep_code: None,
            season_episode_label: None,
            episode_title: None,
            quality_tags,
            container,
        }
    }
}

fn find_season_episode_span(input: &str) -> Option<(usize, usize, u32, u32)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    for i in 0..len {
        if !matches!(bytes[i], b's' | b'S') {
            continue;
        }
        // Require start-of-string or non-alphanumeric boundary before 'S'.
        if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut idx = i + 1;
        let s_start = idx;
        while idx < len && bytes[idx].is_ascii_digit() && idx - s_start < 2 {
            idx += 1;
        }
        if idx == s_start || idx >= len {
            continue;
        }
        if !matches!(bytes[idx], b'e' | b'E') {
            continue;
        }
        let season_str = &input[s_start..idx];
        idx += 1;
        let e_start = idx;
        while idx < len && bytes[idx].is_ascii_digit() && idx - e_start < 3 {
            idx += 1;
        }
        if idx == e_start {
            continue;
        }
        // Require end-of-string or non-digit boundary after episode digits.
        if idx < len && bytes[idx].is_ascii_alphanumeric() {
            continue;
        }
        let ep_str = &input[e_start..idx];
        if let (Ok(season), Ok(episode)) = (season_str.parse::<u32>(), ep_str.parse::<u32>()) {
            return Some((i, idx, season, episode));
        }
    }
    None
}

fn clean_title_segment(raw: &str) -> String {
    let normalized = raw.replace(['.', '_'], " ");
    let collapsed: Vec<&str> = normalized.split_whitespace().collect();
    let mut joined = collapsed.join(" ");
    while let Some(stripped) = joined.strip_suffix(['-', '–', '—', ':']) {
        joined = stripped.trim().to_string();
    }
    while let Some(stripped) = joined.strip_prefix(['-', '–', '—', ':']) {
        joined = stripped.trim().to_string();
    }
    joined.trim().to_string()
}

fn strip_trailing_release_tokens(stem: &str) -> String {
    let raw_tokens: Vec<&str> = stem
        .split(|c: char| c.is_whitespace() || c == '.')
        .filter(|t| !t.is_empty())
        .collect();
    let mut cut = raw_tokens.len();
    for (idx, tok) in raw_tokens.iter().enumerate() {
        let stripped = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']'));
        if idx > 0 && (is_year_token(stripped) || !classify_quality_tokens(stripped).is_empty()) {
            cut = idx;
            break;
        }
    }
    clean_title_segment(&raw_tokens[..cut].join(" "))
}

fn is_year_token(tok: &str) -> bool {
    tok.len() == 4
        && tok.bytes().all(|b| b.is_ascii_digit())
        && tok.parse::<u16>().is_ok_and(|y| (1900..=2099).contains(&y))
}

fn parse_after_episode_tokens(after: &str) -> (Option<String>, Vec<String>) {
    let cleaned = after
        .trim()
        .trim_start_matches(['-', '–', '—', '.', '_', ' ']);
    if cleaned.is_empty() {
        return (None, Vec::new());
    }

    // Split into whitespace/dot tokens while preserving hyphenated tags like WEBDL-720p or WEB-DL.
    let raw_tokens: Vec<&str> = cleaned
        .split(|c: char| c.is_whitespace() || c == '.')
        .filter(|t| !t.is_empty())
        .collect();

    let mut title_tokens: Vec<String> = Vec::new();
    let mut tags: Vec<String> = Vec::new();
    let mut hit_quality = false;

    for tok in raw_tokens {
        let trimmed = tok.trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | ','));
        if trimmed.is_empty() {
            continue;
        }
        let matched = classify_quality_tokens(trimmed);
        if !matched.is_empty() {
            hit_quality = true;
            for tag in matched {
                push_unique_tag(&mut tags, tag);
            }
        } else if !hit_quality {
            if trimmed == "-" || trimmed == "–" || trimmed == "—" {
                continue;
            }
            // Strip trailing release group suffix like `-SYNCOPY` if it sits at the end of non-quality tokens.
            title_tokens.push(trimmed.replace('_', " "));
        } else {
            // Check sub-tokens in case of e.g. `x264-SYNCOPY`.
            for sub in trimmed.split('-') {
                for tag in classify_quality_tokens(sub) {
                    push_unique_tag(&mut tags, tag);
                }
            }
        }
    }

    let episode_title = {
        let joined = title_tokens.join(" ").trim().to_string();
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    };

    (episode_title, tags)
}

fn extract_quality_tags(stem: &str) -> Vec<String> {
    let mut tags = Vec::new();
    for tok in stem.split(|c: char| c.is_whitespace() || c == '.') {
        let trimmed = tok.trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | ','));
        for tag in classify_quality_tokens(trimmed) {
            push_unique_tag(&mut tags, tag);
        }
    }
    tags
}

fn push_unique_tag(tags: &mut Vec<String>, tag: &'static str) {
    if !tags.iter().any(|existing| existing == tag) {
        tags.push(tag.to_string());
    }
}

fn classify_quality_tokens(token: &str) -> Vec<&'static str> {
    let upper = token.to_ascii_uppercase();
    let mut found = Vec::new();

    if let Some(tag) = match_single_quality_token(&upper) {
        found.push(tag);
        return found;
    }

    // Handle compound hyphenated tags like `WEBDL-720p`, `BluRay-1080p`, `WEB-DL`, `HDR10-x265`.
    if upper.contains('-') {
        let compact = upper.replace('-', "");
        if let Some(tag) = match_single_quality_token(&compact) {
            found.push(tag);
            return found;
        }
        let parts: Vec<&str> = upper.split('-').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2
            && parts
                .iter()
                .any(|p| match_single_quality_token(p).is_some())
        {
            for part in parts {
                if let Some(tag) = match_single_quality_token(part) {
                    found.push(tag);
                }
            }
        }
    }
    found
}

fn match_single_quality_token(upper: &str) -> Option<&'static str> {
    match upper {
        "2160P" | "4K" | "UHD" => Some("4K 2160p"),
        "1080P" | "1080I" => Some("1080p"),
        "720P" => Some("720p"),
        "480P" | "576P" => Some("SD"),
        "WEBDL" | "WEB-DL" => Some("WEB-DL"),
        "WEBRIP" | "WEB-RIP" => Some("WEBRip"),
        "BLURAY" | "BLU-RAY" | "BDRIP" | "BRRIP" => Some("BluRay"),
        "REMUX" => Some("REMUX"),
        "HDTV" | "PDTV" => Some("HDTV"),
        "DVDRIP" => Some("DVDRip"),
        "HDR" | "HDR10" | "HDR10+" => Some("HDR"),
        "DV" | "DOVI" | "DOLBYVISION" => Some("Dolby Vision"),
        "HEVC" | "X265" | "H265" | "H.265" => Some("HEVC"),
        "X264" | "H264" | "H.264" | "AVC" => Some("x264"),
        "AV1" => Some("AV1"),
        "ATMOS" => Some("Atmos"),
        "TRUEHD" => Some("TrueHD"),
        "DTS-HD" | "DTSHD" | "DTS" => Some("DTS"),
        "DDP" | "DDP5.1" | "EAC3" => Some("DDP"),
        "FLAC" => Some("FLAC"),
        "PROPER" => Some("PROPER"),
        "REPACK" => Some("REPACK"),
        _ => None,
    }
}

/// Escape special HTML characters for safe interpolation inside elements and attributes.
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Validate that a URL uses strict `https://` with no control chars, quotes, or whitespace.
pub fn safe_https_url(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") || trimmed.len() <= 8 {
        return None;
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>'))
    {
        return None;
    }
    Some(trimmed)
}

/// Return a human-friendly display label for a `MediaKind`.
pub fn media_kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Tv => "TV",
        MediaKind::Movie => "Movie",
        MediaKind::Music => "Music",
        MediaKind::Book => "Book",
        MediaKind::Subtitle => "Subtitle",
        MediaKind::Audiobook => "Audiobook",
        MediaKind::Comic => "Comic",
        MediaKind::Manga => "Manga",
        MediaKind::Adult => "Adult",
        MediaKind::ChannelFeed => "Channel Feed",
        MediaKind::LiveChannel => "Live TV",
    }
}

/// Format a UTC timestamp into a concise, readable string (e.g. `Dec 3, 2026 · 08:37 UTC`).
pub fn format_human_timestamp(at: DateTime<Utc>) -> String {
    at.format("%b %-d, %Y · %H:%M UTC").to_string()
}

/// Format a byte count into human-readable units.
pub fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Truncate a string cleanly to at most `max_chars` characters, appending `…` if truncated.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if max_chars == 0 {
        return String::new();
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = trimmed.chars().take(keep).collect();
    while out.ends_with(char::is_whitespace) {
        out.pop();
    }
    out.push('…');
    out
}

const SANS_FONT: &str =
    "-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,'Helvetica Neue',Arial,sans-serif";
const MONO_FONT: &str = "ui-monospace,SFMono-Regular,Menlo,Monaco,Consolas,monospace";

#[derive(Debug, Clone, Copy)]
struct AccentBadge<'a> {
    bar_hex: &'a str,
    pill_label: &'a str,
    pill_bg: &'a str,
    pill_border: &'a str,
    pill_fg: &'a str,
    subtitle: &'a str,
    footer_note: &'a str,
}

fn render_pill_html(label: &str, bg: &str, border: &str, fg: &str) -> String {
    format!(
        r#"<span style="display:inline-block;margin:0 6px 6px 0;padding:4px 10px;border-radius:999px;background-color:{bg};border:1px solid {border};color:{fg};font-family:{SANS_FONT};font-size:11px;font-weight:600;line-height:1.35;letter-spacing:0.02em;">{}</span>"#,
        escape_html(label)
    )
}

fn render_status_pill_html(label: &str, dot_hex: &str, bg: &str, border: &str, fg: &str) -> String {
    format!(
        r#"<span style="display:inline-block;margin:0 6px 6px 0;padding:4px 10px;border-radius:999px;background-color:{bg};border:1px solid {border};color:{fg};font-family:{SANS_FONT};font-size:11px;font-weight:600;line-height:1.35;letter-spacing:0.02em;"><span style="display:inline-block;width:6px;height:6px;border-radius:999px;background-color:{dot_hex};vertical-align:middle;margin-right:6px;"></span><span style="vertical-align:middle;">{}</span></span>"#,
        escape_html(label)
    )
}

fn render_detail_row(label: &str, value_html: &str, is_last: bool) -> String {
    let border_css = if is_last {
        ""
    } else {
        "border-bottom:1px solid #f1f5f9;"
    };
    format!(
        r#"<tr>
<td style="padding:11px 0;{border_css}width:132px;vertical-align:top;font-family:{SANS_FONT};font-size:12px;font-weight:600;color:#64748b;letter-spacing:0.02em;">{}</td>
<td style="padding:11px 0 11px 12px;{border_css}vertical-align:top;font-family:{SANS_FONT};font-size:13px;line-height:1.55;color:#0f172a;">{value_html}</td>
</tr>"#,
        escape_html(label)
    )
}

fn render_details_section(heading: &str, rows: &[(String, String)]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut rows_html = String::new();
    for (idx, (label, val_html)) in rows.iter().enumerate() {
        rows_html.push_str(&render_detail_row(label, val_html, idx + 1 == rows.len()));
    }
    format!(
        r#"<div style="font-family:{SANS_FONT};font-size:11px;font-weight:700;letter-spacing:0.08em;color:#64748b;text-transform:uppercase;margin:0 0 8px 0;">{}</div>
<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="100%" style="width:100%;border-collapse:collapse;border-top:1px solid #e2e8f0;border-bottom:1px solid #e2e8f0;">
{rows_html}
</table>"#,
        escape_html(heading)
    )
}

fn render_inline_prose(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let before = &rest[..open];
        if !before.is_empty() {
            out.push_str(&escape_html(before).replace('\n', "<br />"));
        }
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('`') {
            let code = &after_open[..close];
            if !code.is_empty() && !code.contains('\n') {
                out.push_str(&format!(
                    r#"<code style="padding:2px 6px;border-radius:5px;background-color:#f1f5f9;border:1px solid #e2e8f0;font-family:{MONO_FONT};font-size:13px;color:#0f172a;">{}</code>"#,
                    escape_html(code)
                ));
            } else {
                out.push('`');
                out.push_str(&escape_html(code).replace('\n', "<br />"));
                out.push('`');
            }
            rest = &after_open[close + 1..];
        } else {
            out.push('`');
            out.push_str(&escape_html(after_open).replace('\n', "<br />"));
            rest = "";
        }
    }
    if !rest.is_empty() {
        out.push_str(&escape_html(rest).replace('\n', "<br />"));
    }
    out
}

fn render_monarr_shell(preheader: &str, badge: AccentBadge<'_>, body_html: &str) -> String {
    let preheader_esc = escape_html(preheader);
    let pill_label_esc = escape_html(badge.pill_label);
    let subtitle_esc = escape_html(badge.subtitle);
    let footer_note_esc = escape_html(badge.footer_note);

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light">
<title>Monarr</title>
</head>
<body style="margin:0;padding:0;background-color:#eef2f7;-webkit-font-smoothing:antialiased;">
<div style="display:none;max-height:0;overflow:hidden;opacity:0;mso-hide:all;font-size:1px;line-height:1px;color:#eef2f7;">{preheader_esc}&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;&nbsp;&zwnj;</div>
<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="100%" style="width:100%;background-color:#eef2f7;border-collapse:collapse;">
<tr>
<td align="center" style="padding:36px 16px;">
<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="600" style="max-width:600px;width:100%;background-color:#ffffff;border:1px solid #dde3ec;border-radius:16px;overflow:hidden;border-collapse:separate;box-shadow:0 10px 30px rgba(15,23,42,0.07),0 1px 3px rgba(15,23,42,0.04);">
<tr>
<td style="background-color:#0b1120;background-image:linear-gradient(135deg,#0b1120 0%,#131c31 60%,#0d1b2a 100%);border-radius:16px 16px 0 0;border-bottom:2px solid {bar_hex};padding:22px 32px;">
<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="100%" style="width:100%;border-collapse:collapse;">
<tr>
<td valign="middle" style="vertical-align:middle;">
<table role="presentation" cellpadding="0" cellspacing="0" border="0" style="border-collapse:collapse;">
<tr>
<td valign="middle" style="vertical-align:middle;padding-right:12px;">
<div style="width:36px;height:36px;border-radius:10px;background-color:#35c5f4;background-image:linear-gradient(135deg,#38bdf8 0%,#0284c7 100%);text-align:center;line-height:36px;font-family:{SANS_FONT};font-size:17px;font-weight:800;color:#ffffff;box-shadow:0 2px 8px rgba(56,189,248,0.28);">M</div>
</td>
<td valign="middle" style="vertical-align:middle;">
<div style="font-family:{SANS_FONT};font-size:15px;font-weight:800;letter-spacing:0.14em;color:#f8fafc;line-height:1.2;">MONARR</div>
<div style="font-family:{SANS_FONT};font-size:11px;font-weight:500;letter-spacing:0.01em;color:#94a3b8;line-height:1.35;margin-top:2px;">{subtitle_esc}</div>
</td>
</tr>
</table>
</td>
<td align="right" valign="middle" style="vertical-align:middle;text-align:right;">
<span style="display:inline-block;padding:5px 12px;border-radius:999px;background-color:{pill_bg};border:1px solid {pill_border};color:{pill_fg};font-family:{SANS_FONT};font-size:10px;font-weight:700;letter-spacing:0.07em;line-height:1.3;white-space:nowrap;"><span style="display:inline-block;width:6px;height:6px;border-radius:999px;background-color:{bar_hex};vertical-align:middle;margin-right:6px;"></span><span style="vertical-align:middle;">{pill_label_esc}</span></span>
</td>
</tr>
</table>
</td>
</tr>
<tr>
<td style="padding:30px 32px 28px 32px;background-color:#ffffff;">
{body_html}
</td>
</tr>
<tr>
<td style="padding:16px 32px;background-color:#f8fafc;border-top:1px solid #e2e8f0;border-radius:0 0 16px 16px;">
<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="100%" style="width:100%;border-collapse:collapse;">
<tr>
<td valign="middle" style="font-family:{SANS_FONT};font-size:12px;line-height:1.5;color:#64748b;">
<strong style="color:#334155;">Monarr</strong> &middot; {footer_note_esc}
</td>
<td align="right" valign="middle" style="font-family:{SANS_FONT};font-size:11px;font-weight:600;color:#94a3b8;white-space:nowrap;text-align:right;">
getmonarr.com
</td>
</tr>
</table>
</td>
</tr>
</table>
</td>
</tr>
</table>
</body>
</html>"#,
        bar_hex = badge.bar_hex,
        pill_bg = badge.pill_bg,
        pill_border = badge.pill_border,
        pill_fg = badge.pill_fg,
    )
}

/// Render a `MonarrEvent` into a multipart (subject, plain text, HTML) notification email.
pub fn render_event_notification(
    ev: &MonarrEvent,
    ctx: Option<&EmailEventContext>,
) -> Option<RenderedEmail> {
    match ev {
        MonarrEvent::FileImported {
            catalog_item_id,
            kind,
            dest_path,
            hardlinked,
            at,
            ..
        } => {
            let file_name = dest_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("media file");
            let parsed =
                parse_imported_filename(file_name, ctx.and_then(|c| c.item_title.as_deref()));
            let kind_lbl = media_kind_label(*kind);
            let human_ts = format_human_timestamp(*at);
            let dest_str = dest_path.display().to_string();

            let subject = match (&parsed.ep_code, &parsed.episode_title) {
                (Some(ep), Some(ep_title)) => {
                    format!("[Monarr] {} · {ep} — {ep_title}", parsed.title)
                }
                (Some(ep), None) => format!("[Monarr] {} · {ep} Imported", parsed.title),
                (None, _) if *kind == MediaKind::Movie => {
                    if let Some(year) = ctx.and_then(|c| c.item_year) {
                        format!("[Monarr] {} ({year}) Imported", parsed.title)
                    } else {
                        format!("[Monarr] {} Imported", parsed.title)
                    }
                }
                _ => format!("[Monarr] Imported {kind_lbl}: {}", parsed.title),
            };

            let import_mode_str = if *hardlinked {
                "Hardlink (zero extra disk space)"
            } else {
                "File copy"
            };

            let mut text_lines = vec![
                format!("Monarr imported a {kind_lbl} file."),
                String::new(),
                format!("Title: {}", parsed.title),
            ];
            if let (Some(ep), Some(ep_title)) = (&parsed.ep_code, &parsed.episode_title) {
                text_lines.push(format!("Episode: {ep} — {ep_title}"));
            } else if let Some(ep) = &parsed.ep_code {
                text_lines.push(format!("Episode: {ep}"));
            }
            if !parsed.quality_tags.is_empty() || parsed.container.is_some() {
                let mut all_tags = parsed.quality_tags.clone();
                if let Some(cont) = &parsed.container {
                    all_tags.push(cont.clone());
                }
                text_lines.push(format!("Format: {}", all_tags.join(" · ")));
            }
            if let Some(size) = ctx.and_then(|c| c.file_size_bytes) {
                text_lines.push(format!("Size: {}", format_bytes_human(size)));
            }
            text_lines.push(format!("Import Mode: {import_mode_str}"));
            text_lines.push(format!("Destination: {dest_str}"));
            text_lines.push(format!("Catalog item: {catalog_item_id}"));
            text_lines.push(format!("Timestamp: {} ({human_ts})", at.to_rfc3339()));
            let text = text_lines.join("\n");

            // Build eyebrow
            let mut eyebrow_parts: Vec<String> = vec![match kind {
                MediaKind::Tv => "TV EPISODE".to_string(),
                MediaKind::Movie => "MOVIE".to_string(),
                _ => kind_lbl.to_ascii_uppercase(),
            }];
            if let Some(se_lbl) = &parsed.season_episode_label {
                eyebrow_parts.push(se_lbl.to_ascii_uppercase());
            } else if let Some(year) = ctx.and_then(|c| c.item_year) {
                eyebrow_parts.push(year.to_string());
            }
            if let Some(net) = ctx
                .and_then(|c| c.network_or_studio.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                eyebrow_parts.push(net.to_ascii_uppercase());
            }
            let eyebrow = eyebrow_parts.join(" · ");

            let subtitle_line = match (&parsed.ep_code, &parsed.episode_title) {
                (Some(ep), Some(ep_title)) => format!("{ep} — {ep_title}"),
                (Some(ep), None) => ep.clone(),
                _ => ctx
                    .and_then(|c| c.item_year)
                    .map(|y| format!("Released {y}"))
                    .unwrap_or_else(|| format!("{kind_lbl} library import")),
            };

            let mut pills_html = String::new();
            for tag in &parsed.quality_tags {
                pills_html.push_str(&render_pill_html(tag, "#1e293b", "#334155", "#e2e8f0"));
            }
            if let Some(cont) = &parsed.container {
                pills_html.push_str(&render_pill_html(cont, "#1e293b", "#334155", "#e2e8f0"));
            }
            if let Some(size) = ctx.and_then(|c| c.file_size_bytes) {
                pills_html.push_str(&render_pill_html(
                    &format_bytes_human(size),
                    "#0c4a6e",
                    "#0369a1",
                    "#bae6fd",
                ));
            }
            if *hardlinked {
                pills_html.push_str(&render_status_pill_html(
                    "Hardlinked",
                    "#10b981",
                    "#064e3b",
                    "#065f46",
                    "#6ee7b7",
                ));
            } else {
                pills_html.push_str(&render_status_pill_html(
                    "Copied", "#f59e0b", "#451a03", "#78350f", "#fcd34d",
                ));
            }

            let title_block_html = format!(
                r#"<div style="font-family:{SANS_FONT};font-size:11px;font-weight:700;letter-spacing:0.08em;color:#38bdf8;margin-bottom:6px;">{}</div>
<div style="font-family:{SANS_FONT};font-size:22px;font-weight:700;letter-spacing:-0.02em;line-height:1.25;color:#f8fafc;margin-bottom:5px;">{}</div>
<div style="font-family:{SANS_FONT};font-size:15px;font-weight:500;line-height:1.45;color:#cbd5e1;margin-bottom:14px;">{}</div>
<div style="line-height:1;">{pills_html}</div>"#,
                escape_html(&eyebrow),
                escape_html(&parsed.title),
                escape_html(&subtitle_line),
            );

            let poster_url = ctx
                .and_then(|c| c.poster_url.as_deref())
                .and_then(safe_https_url);
            let hero_inner = if let Some(url) = poster_url {
                format!(
                    r#"<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="100%" style="width:100%;border-collapse:collapse;">
<tr>
<td width="106" valign="top" style="width:106px;vertical-align:top;padding-right:18px;">
<img src="{}" alt="{}" width="88" height="132" style="display:block;width:88px;height:132px;object-fit:cover;border-radius:8px;border:1px solid #334155;background-color:#020617;" />
</td>
<td valign="top" style="vertical-align:top;">
{title_block_html}
</td>
</tr>
</table>"#,
                    escape_html(url),
                    escape_html(&parsed.title),
                )
            } else {
                title_block_html
            };

            let hero_html = format!(
                r#"<div style="background-color:#0f172a;background-image:linear-gradient(135deg,#0f172a 0%,#1e293b 100%);border:1px solid #1e293b;border-radius:12px;padding:22px;margin-bottom:22px;">{hero_inner}</div>"#
            );

            let overview_html = ctx
                .and_then(|c| c.overview.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|ov| {
                    let snippet = truncate_chars(ov, 200);
                    format!(
                        r#"<p style="margin:0 0 22px 0;font-family:{SANS_FONT};font-size:14px;line-height:1.65;color:#475569;">{}</p>"#,
                        escape_html(&snippet)
                    )
                })
                .unwrap_or_default();

            let mut detail_rows = vec![
                (
                    "Destination".to_string(),
                    format!(
                        r#"<span style="display:inline-block;padding:4px 8px;border-radius:6px;background-color:#f1f5f9;font-family:{MONO_FONT};font-size:12px;color:#0f172a;word-break:break-all;">{}</span>"#,
                        escape_html(&dest_str)
                    ),
                ),
                ("Import Mode".to_string(), escape_html(import_mode_str)),
            ];
            if let Some(qp) = ctx
                .and_then(|c| c.quality_profile.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                detail_rows.push(("Quality Profile".to_string(), escape_html(qp)));
            }
            detail_rows.push((
                "Catalog ID".to_string(),
                format!(
                    r#"<span style="font-family:{MONO_FONT};font-size:12px;color:#475569;">{}</span>"#,
                    escape_html(catalog_item_id)
                ),
            ));
            detail_rows.push(("Imported".to_string(), escape_html(&human_ts)));

            let body_html = format!(
                "{hero_html}{overview_html}{}",
                render_details_section("Import Details", &detail_rows)
            );
            let pill_label = match kind {
                MediaKind::Tv => "TV IMPORTED",
                MediaKind::Movie => "MOVIE IMPORTED",
                _ => "MEDIA IMPORTED",
            };
            let preheader = format!("{} — {} ({})", parsed.title, subtitle_line, import_mode_str);
            let html = render_monarr_shell(
                &preheader,
                AccentBadge {
                    bar_hex: "#35c5f4",
                    pill_label,
                    pill_bg: "#0e2a38",
                    pill_border: "#164e63",
                    pill_fg: "#67e8f9",
                    subtitle: "Media Automation",
                    footer_note: "Manage event alerts in Setup Guide → Email Alerts.",
                },
                &body_html,
            );

            Some(RenderedEmail {
                subject,
                text,
                html,
            })
        }

        MonarrEvent::IndexerHealthChanged {
            indexer_id,
            healthy: false,
            reason,
            at,
        } => {
            let reason_str = reason.as_deref().unwrap_or("unspecified");
            let human_ts = format_human_timestamp(*at);
            let subject = format!("[Monarr] Indexer degraded: {indexer_id}");
            let text = format!(
                "Indexer '{indexer_id}' became unhealthy.\nReason: {reason_str}\nTimestamp: {}",
                at.to_rfc3339()
            );

            let detail_rows = vec![
                (
                    "Indexer".to_string(),
                    format!(
                        r#"<span style="font-family:{MONO_FONT};font-size:12px;font-weight:600;color:#0f172a;">{}</span>"#,
                        escape_html(indexer_id)
                    ),
                ),
                ("Reason".to_string(), escape_html(reason_str)),
                ("Detected".to_string(), escape_html(&human_ts)),
            ];

            let body_html = format!(
                r#"<div style="padding:16px 18px;margin-bottom:22px;border-left:4px solid #ef4444;border-radius:0 10px 10px 0;background-color:#fef2f2;">
<div style="font-family:{SANS_FONT};font-size:11px;font-weight:700;letter-spacing:0.08em;color:#b91c1c;margin-bottom:4px;">HEALTH ALERT</div>
<div style="font-family:{SANS_FONT};font-size:20px;font-weight:700;letter-spacing:-0.015em;color:#7f1d1d;line-height:1.3;">Indexer '{}' is unhealthy</div>
</div>
{}"#,
                escape_html(indexer_id),
                render_details_section("Details", &detail_rows),
            );

            let html = render_monarr_shell(
                &format!("Indexer {indexer_id} degraded: {reason_str}"),
                AccentBadge {
                    bar_hex: "#ef4444",
                    pill_label: "INDEXER DEGRADED",
                    pill_bg: "#3b1219",
                    pill_border: "#7f1d1d",
                    pill_fg: "#fca5a5",
                    subtitle: "Media Automation",
                    footer_note: "Manage event alerts in Setup Guide → Email Alerts.",
                },
                &body_html,
            );

            Some(RenderedEmail {
                subject,
                text,
                html,
            })
        }

        MonarrEvent::ReleaseBlocklisted {
            release_title,
            reason,
            at,
            ..
        } => {
            let human_ts = format_human_timestamp(*at);
            let subject = format!("[Monarr] Release blocklisted: {release_title}");
            let text = format!(
                "Monarr blocklisted release '{release_title}'.\nReason: {reason}\nTimestamp: {}",
                at.to_rfc3339()
            );

            let detail_rows = vec![
                (
                    "Release".to_string(),
                    format!(
                        r#"<span style="display:inline-block;padding:4px 8px;border-radius:6px;background-color:#f1f5f9;font-family:{MONO_FONT};font-size:12px;color:#0f172a;word-break:break-all;">{}</span>"#,
                        escape_html(release_title)
                    ),
                ),
                ("Reason".to_string(), escape_html(reason)),
                ("Blocklisted".to_string(), escape_html(&human_ts)),
            ];

            let body_html = format!(
                r#"<div style="padding:16px 18px;margin-bottom:22px;border-left:4px solid #f59e0b;border-radius:0 10px 10px 0;background-color:#fffbeb;">
<div style="font-family:{SANS_FONT};font-size:11px;font-weight:700;letter-spacing:0.08em;color:#b45309;margin-bottom:4px;">ACQUISITION BLOCKLIST</div>
<div style="font-family:{SANS_FONT};font-size:20px;font-weight:700;letter-spacing:-0.015em;color:#78350f;line-height:1.3;">Release blocklisted</div>
</div>
{}"#,
                render_details_section("Details", &detail_rows),
            );

            let html = render_monarr_shell(
                &format!("Blocklisted {release_title}: {reason}"),
                AccentBadge {
                    bar_hex: "#f59e0b",
                    pill_label: "BLOCKLISTED",
                    pill_bg: "#3b280b",
                    pill_border: "#78350f",
                    pill_fg: "#fcd34d",
                    subtitle: "Media Automation",
                    footer_note: "Manage event alerts in Setup Guide → Email Alerts.",
                },
                &body_html,
            );

            Some(RenderedEmail {
                subject,
                text,
                html,
            })
        }

        MonarrEvent::GuardianAction {
            info_hash,
            action,
            dry_run: false,
            reason,
            at,
        } => {
            let human_ts = format_human_timestamp(*at);
            let subject = format!("[Monarr] Guardian action '{action}'");
            let text = format!(
                "Guardian executed '{action}' on transfer {info_hash}.\nReason: {reason}\nTimestamp: {}",
                at.to_rfc3339()
            );

            let detail_rows = vec![
                (
                    "Action".to_string(),
                    render_pill_html(action, "#eef2ff", "#c7d2fe", "#3730a3"),
                ),
                (
                    "Transfer Hash".to_string(),
                    format!(
                        r#"<span style="display:inline-block;padding:4px 8px;border-radius:6px;background-color:#f1f5f9;font-family:{MONO_FONT};font-size:12px;color:#0f172a;word-break:break-all;">{}</span>"#,
                        escape_html(info_hash)
                    ),
                ),
                ("Reason".to_string(), escape_html(reason)),
                ("Executed".to_string(), escape_html(&human_ts)),
            ];

            let body_html = format!(
                r#"<div style="padding:16px 18px;margin-bottom:22px;border-left:4px solid #6366f1;border-radius:0 10px 10px 0;background-color:#eef2ff;">
<div style="font-family:{SANS_FONT};font-size:11px;font-weight:700;letter-spacing:0.08em;color:#4338ca;margin-bottom:4px;">HNR &amp; HARDLINK GUARDIAN</div>
<div style="font-family:{SANS_FONT};font-size:20px;font-weight:700;letter-spacing:-0.015em;color:#1e1b4b;line-height:1.3;">Guardian executed '{}'</div>
</div>
{}"#,
                escape_html(action),
                render_details_section("Details", &detail_rows),
            );

            let html = render_monarr_shell(
                &format!("Guardian executed {action} on {info_hash}"),
                AccentBadge {
                    bar_hex: "#6366f1",
                    pill_label: "GUARDIAN ACTION",
                    pill_bg: "#1e1b4b",
                    pill_border: "#4338ca",
                    pill_fg: "#c7d2fe",
                    subtitle: "Media Automation",
                    footer_note: "Manage event alerts in Setup Guide → Email Alerts.",
                },
                &body_html,
            );

            Some(RenderedEmail {
                subject,
                text,
                html,
            })
        }

        MonarrEvent::IrcMentioned {
            network,
            channel,
            sender,
            is_direct_message,
            message,
            at,
            ..
        } => {
            let human_ts = format_human_timestamp(*at);
            let (subject, text, eyebrow, heading, loc_label) = if *is_direct_message {
                (
                    format!("[Monarr] IRC DM from {sender} on {network}"),
                    format!(
                        "Direct message received on IRC network '{network}'.\n\nSender: {sender}\nMessage: {message}\nTimestamp: {}\n\n(Monarr is running in listen-only mode and did not reply.)",
                        at.to_rfc3339()
                    ),
                    format!("IRC DIRECT MESSAGE · {}", network.to_ascii_uppercase()),
                    format!("DM from {sender}"),
                    "Direct Message".to_string(),
                )
            } else {
                (
                    format!("[Monarr] IRC mention by {sender} in {channel} ({network})"),
                    format!(
                        "Your nick was mentioned on IRC network '{network}'.\n\nChannel: {channel}\nSender: {sender}\nMessage: {message}\nTimestamp: {}\n\n(Monarr is running in listen-only mode and did not reply.)",
                        at.to_rfc3339()
                    ),
                    format!("IRC CHANNEL MENTION · {}", network.to_ascii_uppercase()),
                    format!("Mentioned by {sender}"),
                    channel.clone(),
                )
            };

            let detail_rows = vec![
                ("Network".to_string(), escape_html(network)),
                ("Location".to_string(), escape_html(&loc_label)),
                ("Sender".to_string(), escape_html(sender)),
                ("Received".to_string(), escape_html(&human_ts)),
            ];

            let body_html = format!(
                r#"<div style="font-family:{SANS_FONT};font-size:11px;font-weight:700;letter-spacing:0.08em;color:#7c3aed;margin-bottom:4px;">{}</div>
<div style="font-family:{SANS_FONT};font-size:22px;font-weight:700;letter-spacing:-0.02em;color:#0f172a;line-height:1.3;margin-bottom:16px;">{}</div>
<div style="padding:14px 18px;margin-bottom:20px;background-color:#faf5ff;border-left:4px solid #8b5cf6;border-radius:0 10px 10px 0;font-family:{MONO_FONT};font-size:13px;line-height:1.6;color:#1e1b4b;word-break:break-word;"><strong>&lt;{}&gt;</strong> {}</div>
{}
<div style="margin-top:16px;padding:12px 16px;border-radius:10px;background-color:#f8fafc;border:1px solid #e2e8f0;font-family:{SANS_FONT};font-size:12px;color:#64748b;">Monarr is running in listen-only mode and did not reply.</div>"#,
                escape_html(&eyebrow),
                escape_html(&heading),
                escape_html(sender),
                escape_html(message),
                render_details_section("Context", &detail_rows),
            );

            let html = render_monarr_shell(
                &format!("{sender}: {message}"),
                AccentBadge {
                    bar_hex: "#8b5cf6",
                    pill_label: if *is_direct_message {
                        "IRC DM"
                    } else {
                        "IRC MENTION"
                    },
                    pill_bg: "#2e1065",
                    pill_border: "#6d28d9",
                    pill_fg: "#ddd6fe",
                    subtitle: "Media Automation",
                    footer_note: "Manage event alerts in Setup Guide → Email Alerts.",
                },
                &body_html,
            );

            Some(RenderedEmail {
                subject,
                text,
                html,
            })
        }

        _ => None,
    }
}

/// Render an IRC two-way bridge notification email with both plain text and styled HTML.
#[allow(clippy::too_many_arguments)]
pub fn render_irc_bridge_email(
    network: &str,
    channel: &str,
    sender: &str,
    is_direct_message: bool,
    message: &str,
    context_lines: &[String],
    ai_summary: Option<&str>,
    thread_id: &str,
) -> RenderedEmail {
    let loc_label = if is_direct_message {
        format!("DM:{sender}")
    } else {
        channel.to_string()
    };
    let subject = format!("[IRC {loc_label} #{thread_id}] Message from {sender} ({network})");
    let reply_target = if is_direct_message { sender } else { channel };
    let location_display = if is_direct_message {
        "Direct Message"
    } else {
        channel
    };

    let mut sections = Vec::new();
    sections.push(format!(
        "Location: {location_display} on {network}\nFrom: {sender}\nThread: #{thread_id}"
    ));
    sections.push(format!("Triggering message:\n<{sender}> {message}"));
    let clean_summary = ai_summary.map(str::trim).filter(|s| !s.is_empty());
    if let Some(summary) = clean_summary {
        sections.push(format!("AGY 50-Line Context Summary:\n{summary}"));
    } else {
        sections.push(
            "AGY 50-Line Context Summary: (AGY unavailable or not yet signed in; showing raw transcript below)"
                .to_string(),
        );
    }
    if context_lines.is_empty() {
        sections
            .push("Recent channel history (last 50 lines): (no prior lines captured)".to_string());
    } else {
        sections.push(format!(
            "Recent channel history (last {} lines):\n{}",
            context_lines.len(),
            context_lines.join("\n")
        ));
    }
    sections.push(format!(
        "Reply directly to this email to post back into {reply_target} as your IRC nick. (Up to 3 lines; Monarr strips quoted history automatically.)"
    ));
    let text = sections.join("\n\n---\n\n");

    let summary_html = if let Some(summary) = clean_summary {
        format!(
            r#"<div style="padding:15px 18px;margin-bottom:18px;border-radius:10px;background-color:#f5f3ff;border:1px solid #ddd6fe;">
<div style="font-family:{SANS_FONT};font-size:11px;font-weight:700;letter-spacing:0.08em;color:#6d28d9;margin-bottom:6px;">AGY CONTEXT SUMMARY</div>
<div style="font-family:{SANS_FONT};font-size:13px;line-height:1.65;color:#2e1065;">{}</div>
</div>"#,
            escape_html(summary).replace('\n', "<br />")
        )
    } else {
        format!(
            r#"<div style="padding:12px 16px;margin-bottom:18px;border-radius:10px;background-color:#f8fafc;border:1px solid #e2e8f0;font-family:{SANS_FONT};font-size:12px;color:#64748b;">AGY summary unavailable — showing raw recent transcript below.</div>"#
        )
    };

    let transcript_inner = if context_lines.is_empty() {
        "<span style=\"color:#64748b;\">(no prior lines captured)</span>".to_string()
    } else {
        context_lines
            .iter()
            .map(|ln| escape_html(ln))
            .collect::<Vec<_>>()
            .join("<br />")
    };

    let pill_label = format!("#{thread_id}");
    let body_html = format!(
        r#"<div style="font-family:{SANS_FONT};font-size:11px;font-weight:700;letter-spacing:0.08em;color:#7c3aed;margin-bottom:4px;">{} &middot; {}</div>
<div style="font-family:{SANS_FONT};font-size:22px;font-weight:700;letter-spacing:-0.02em;color:#0f172a;line-height:1.3;margin-bottom:16px;">Message from {}</div>
<div style="padding:14px 18px;margin-bottom:18px;background-color:#faf5ff;border-left:4px solid #8b5cf6;border-radius:0 10px 10px 0;font-family:{MONO_FONT};font-size:13px;line-height:1.6;color:#1e1b4b;word-break:break-word;"><strong>&lt;{}&gt;</strong> {}</div>
{summary_html}
<div style="margin-bottom:18px;border-radius:12px;overflow:hidden;background-color:#0f172a;border:1px solid #1e293b;">
<div style="padding:10px 16px;background-color:#1e293b;font-family:{SANS_FONT};font-size:11px;font-weight:700;letter-spacing:0.08em;color:#94a3b8;">RECENT CHANNEL TRANSCRIPT ({} LINES)</div>
<div style="padding:14px 16px;font-family:{MONO_FONT};font-size:12px;line-height:1.65;color:#cbd5e1;word-break:break-word;">{transcript_inner}</div>
</div>
<div style="padding:13px 16px;border-radius:10px;background-color:#eff6ff;border:1px solid #bfdbfe;font-family:{SANS_FONT};font-size:13px;line-height:1.55;color:#1e3a8a;">
<strong>Reply to post:</strong> Reply directly to this email to post back into <span style="font-family:{MONO_FONT};">{}</span> as your IRC nick (up to 3 lines; quoted history is stripped automatically).
</div>"#,
        escape_html(&network.to_ascii_uppercase()),
        escape_html(location_display),
        escape_html(sender),
        escape_html(sender),
        escape_html(message),
        context_lines.len(),
        escape_html(reply_target),
    );

    let html = render_monarr_shell(
        &format!("<{sender}> {message}"),
        AccentBadge {
            bar_hex: "#8b5cf6",
            pill_label: &pill_label,
            pill_bg: "#2e1065",
            pill_border: "#6d28d9",
            pill_fg: "#ddd6fe",
            subtitle: "IRC Email Bridge",
            footer_note: "Monarr Two-Way IRC Bridge · DKIM/SPF verified.",
        },
        &body_html,
    );

    RenderedEmail {
        subject,
        text,
        html,
    }
}

fn parse_bullet_line(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("• "))
        .or_else(|| trimmed.strip_prefix("* "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Wrap a manual or test email in the standard Monarr HTML card shell.
pub fn render_generic_email(subject: &str, text_body: &str) -> RenderedEmail {
    let normalized = text_body.replace("\r\n", "\n").replace('\r', "\n");
    let blocks: Vec<&str> = normalized
        .split("\n\n")
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .collect();

    let mut content_html = String::new();
    if blocks.is_empty() {
        content_html = format!(
            r#"<p style="margin:0;font-family:{SANS_FONT};font-size:15px;line-height:1.7;color:#64748b;">(No message body)</p>"#
        );
    } else {
        for (idx, block) in blocks.iter().enumerate() {
            let is_last = idx + 1 == blocks.len();
            let margin_bottom = if is_last { "0" } else { "16px" };
            let lines: Vec<&str> = block
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            let all_bullets =
                !lines.is_empty() && lines.iter().all(|l| parse_bullet_line(l).is_some());

            if all_bullets {
                let mut rows_html = String::new();
                for (b_idx, line) in lines.iter().enumerate() {
                    if let Some(item_text) = parse_bullet_line(line) {
                        let pad_bottom = if b_idx + 1 == lines.len() {
                            "0"
                        } else {
                            "10px"
                        };
                        rows_html.push_str(&format!(
                            r#"<tr>
<td width="16" valign="top" style="width:16px;vertical-align:top;padding:7px 8px {pad_bottom} 0;">
<div style="width:6px;height:6px;border-radius:999px;background-color:#35c5f4;"></div>
</td>
<td valign="top" style="vertical-align:top;padding:0 0 {pad_bottom} 0;font-family:{SANS_FONT};font-size:14px;line-height:1.6;color:#334155;">{}</td>
</tr>"#,
                            render_inline_prose(item_text)
                        ));
                    }
                }
                content_html.push_str(&format!(
                    r#"<div style="margin:0 0 {margin_bottom} 0;padding:16px 20px;border-radius:12px;background-color:#f8fafc;border:1px solid #e2e8f0;">
<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="100%" style="width:100%;border-collapse:collapse;">
{rows_html}
</table>
</div>"#
                ));
            } else {
                content_html.push_str(&format!(
                    r#"<p style="margin:0 0 {margin_bottom} 0;font-family:{SANS_FONT};font-size:15px;line-height:1.7;color:#334155;">{}</p>"#,
                    render_inline_prose(block)
                ));
            }
        }
    }

    let clean_heading = subject
        .trim()
        .strip_prefix("[Monarr]")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| subject.trim());

    let body_html = format!(
        r#"<h1 style="margin:0 0 14px 0;font-family:{SANS_FONT};font-size:24px;font-weight:700;letter-spacing:-0.025em;line-height:1.25;color:#0f172a;">{}</h1>
<div style="width:36px;height:3px;border-radius:999px;background-color:#35c5f4;margin:0 0 20px 0;"></div>
{content_html}"#,
        escape_html(clean_heading),
    );

    let html = render_monarr_shell(
        clean_heading,
        AccentBadge {
            bar_hex: "#35c5f4",
            pill_label: "NOTIFICATION",
            pill_bg: "#0e2a38",
            pill_border: "#164e63",
            pill_fg: "#67e8f9",
            subtitle: "Media Automation",
            footer_note: "Manage event alerts in Setup Guide → Email Alerts.",
        },
        &body_html,
    );

    RenderedEmail {
        subject: subject.to_string(),
        text: text_body.to_string(),
        html,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_tv_and_movie_filenames_cleanly() {
        let tv = parse_imported_filename(
            "Abbott Elementary - S06E07 - One Hundred WEBDL-720p.mkv",
            None,
        );
        assert_eq!(tv.title, "Abbott Elementary");
        assert_eq!(tv.season, Some(6));
        assert_eq!(tv.episode, Some(7));
        assert_eq!(tv.ep_code.as_deref(), Some("S06E07"));
        assert_eq!(
            tv.season_episode_label.as_deref(),
            Some("Season 6, Episode 7")
        );
        assert_eq!(tv.episode_title.as_deref(), Some("One Hundred"));
        assert_eq!(tv.quality_tags, vec!["WEB-DL", "720p"]);
        assert_eq!(tv.container.as_deref(), Some("MKV"));

        let movie = parse_imported_filename("Dune.Part.Two.2024.2160p.REMUX.HEVC.mkv", None);
        assert_eq!(movie.title, "Dune Part Two");
        assert_eq!(movie.ep_code, None);
        assert!(movie.quality_tags.contains(&"4K 2160p".to_string()));
        assert!(movie.quality_tags.contains(&"REMUX".to_string()));
        assert!(movie.quality_tags.contains(&"HEVC".to_string()));
        assert_eq!(movie.container.as_deref(), Some("MKV"));

        let plain = parse_imported_filename("ambient-mix.flac", Some("Ambient Mix"));
        assert_eq!(plain.title, "Ambient Mix");
        assert_eq!(plain.ep_code, None);
        assert_eq!(plain.container.as_deref(), Some("FLAC"));
    }

    #[test]
    fn renders_file_imported_with_and_without_context_and_escapes_xss() {
        let ev = MonarrEvent::FileImported {
            catalog_item_id: "sonarr:400123".into(),
            kind: MediaKind::Tv,
            source_path: PathBuf::from("/downloads/src.mkv"),
            dest_path: PathBuf::from(
                "/media/tv/Abbott Elementary/Season 06/Abbott Elementary - S06E07 - One Hundred WEBDL-720p.mkv",
            ),
            hardlinked: true,
            media_file_id: None,
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: Utc::now(),
        };

        let basic = render_event_notification(&ev, None).unwrap();
        assert_eq!(
            basic.subject,
            "[Monarr] Abbott Elementary · S06E07 — One Hundred"
        );
        assert!(!basic.subject.contains("Imported Tv:"));
        assert!(!basic.html.contains("<svg"));
        assert!(basic.html.contains("background-color:#0f172a"));
        assert!(basic.html.contains("background-color:#10b981"));
        assert!(basic.html.contains("Import Details"));
        assert!(basic.html.contains("Hardlinked"));
        assert!(basic.html.contains("WEB-DL"));
        assert!(basic.html.contains("720p"));
        assert!(basic.html.contains("MKV"));
        assert!(!basic.html.contains("<img "));

        // Unsafe poster URL must be dropped; XSS in title/overview must be escaped.
        let unsafe_ctx = EmailEventContext {
            item_title: Some("Abbott <script>alert(1)</script>".into()),
            item_year: Some(2021),
            network_or_studio: Some("ABC".into()),
            poster_url: Some("javascript:alert(1)".into()),
            overview: Some("<b>Plot</b> & more".into()),
            quality_profile: Some("HD-720p".into()),
            file_size_bytes: Some(1_073_741_824),
        };
        let escaped = render_event_notification(&ev, Some(&unsafe_ctx)).unwrap();
        assert!(!escaped.html.contains("<script>"));
        assert!(escaped
            .html
            .contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(escaped.html.contains("&lt;b&gt;Plot&lt;/b&gt; &amp; more"));
        assert!(!escaped.html.contains("javascript:alert"));
        assert!(!escaped.html.contains("<img "));
        assert!(escaped.html.contains("1.00 GB"));

        // Plain http:// poster URL must also be rejected; https:// must be embedded.
        let http_ctx = EmailEventContext {
            poster_url: Some("http://image.tmdb.org/t/p/w500/poster.jpg".into()),
            ..Default::default()
        };
        assert!(!render_event_notification(&ev, Some(&http_ctx))
            .unwrap()
            .html
            .contains("<img "));

        let https_ctx = EmailEventContext {
            poster_url: Some("https://image.tmdb.org/t/p/w500/poster.jpg".into()),
            ..Default::default()
        };
        let with_poster = render_event_notification(&ev, Some(&https_ctx)).unwrap();
        assert!(with_poster
            .html
            .contains("src=\"https://image.tmdb.org/t/p/w500/poster.jpg\""));
    }

    #[test]
    fn renders_alert_variants_and_irc_bridge_safely() {
        let indexer_ev = MonarrEvent::IndexerHealthChanged {
            indexer_id: "btn".into(),
            healthy: false,
            reason: Some("HTTP 503 <timeout>".into()),
            at: Utc::now(),
        };
        let idx_mail = render_event_notification(&indexer_ev, None).unwrap();
        assert_eq!(idx_mail.subject, "[Monarr] Indexer degraded: btn");
        assert!(idx_mail.html.contains("INDEXER DEGRADED"));
        assert!(idx_mail.html.contains("HTTP 503 &lt;timeout&gt;"));

        let block_ev = MonarrEvent::ReleaseBlocklisted {
            info_hash: "abc".into(),
            catalog_item_id: None,
            release_title: "Bad.Release.1080p".into(),
            reason: "stalled".into(),
            at: Utc::now(),
        };
        let blk_mail = render_event_notification(&block_ev, None).unwrap();
        assert!(blk_mail.html.contains("BLOCKLISTED"));
        assert!(blk_mail.html.contains("Bad.Release.1080p"));

        let guard_ev = MonarrEvent::GuardianAction {
            info_hash: "deadbeef".into(),
            action: "pause".into(),
            dry_run: false,
            reason: "hnr_risk".into(),
            at: Utc::now(),
        };
        let g_mail = render_event_notification(&guard_ev, None).unwrap();
        assert!(g_mail.html.contains("GUARDIAN ACTION"));
        assert!(g_mail.html.contains("deadbeef"));

        let bridge = render_irc_bridge_email(
            "btn",
            "#BTN",
            "alice<script>",
            false,
            "ping <b>you</b>",
            &["[00:10] <bob> hi & welcome".into()],
            Some("Alice pinged you."),
            "a1b2c3d4",
        );
        assert_eq!(
            bridge.subject,
            "[IRC #BTN #a1b2c3d4] Message from alice<script> (btn)"
        );
        assert!(!bridge.html.contains("<script>"));
        assert!(bridge.html.contains("AGY CONTEXT SUMMARY"));
        assert!(bridge.html.contains("RECENT CHANNEL TRANSCRIPT"));
        assert!(bridge.html.contains("&lt;bob&gt; hi &amp; welcome"));
    }

    #[test]
    fn renders_generic_email_with_bullets_inline_code_and_xss_escaping() {
        let mail = render_generic_email(
            "[Monarr] Upgraded HTML Email Notifications",
            "Intro with `safe_token` and `<script>alert(1)</script>`.\n\n- First item with `irc@getmonarr.com`\n- Second item <b>bold</b>",
        );
        assert!(!mail.html.contains("MONARR NOTIFICATION"));
        assert!(!mail.html.contains("<svg"));
        assert!(!mail.html.contains("<script>"));
        assert!(mail.html.contains("<h1 "));
        assert!(mail.html.contains("Upgraded HTML Email Notifications"));
        assert!(mail.html.contains("<code "));
        assert!(mail.html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(mail.html.contains("&lt;b&gt;bold&lt;/b&gt;"));
        assert!(mail.html.contains("irc@getmonarr.com"));
        assert!(mail.html.contains("Media Automation"));
    }
}
