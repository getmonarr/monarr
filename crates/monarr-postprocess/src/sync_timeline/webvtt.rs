//! Standalone WebVTT only. Segmented clocks and karaoke need their own transforms.
use super::{invalid, timestamp, MonarrError, Result, Timestamp, MAX_CUES, MAX_SUBTITLE_BYTES};
use crate::subtitles::validate_subtitle_envelope;

fn stamp(token: &str, pos: usize) -> Result<Timestamp> {
    if !token.contains('.') || token.trim() != token {
        return Err(invalid());
    }
    match token.len() {
        12 => timestamp(token, pos),
        9 => {
            let mut t = timestamp(&format!("00:{token}"), pos)?;
            t.span.end = pos + token.len();
            Ok(t)
        }
        _ => Err(invalid()),
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn percent(s: &str) -> bool {
    let Some(number) = s.strip_suffix('%') else {
        return false;
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
    digits(whole)
        && digits(fraction)
        && match whole.parse::<u8>() {
            Ok(0..=99) => true,
            Ok(100) => fraction.bytes().all(|b| b == b'0'),
            _ => false,
        }
}

// Give each understood setting a distinct bit so duplicates fail closed.
fn setting(field: &str) -> Result<u8> {
    let (key, val) = field.split_once(':').ok_or_else(invalid)?;
    let (base, anchor) = val
        .split_once(',')
        .map_or((val, None), |(v, a)| (v, Some(a)));
    match key {
        "vertical" if matches!(val, "rl" | "lr") => Ok(1),
        "align" if matches!(val, "start" | "center" | "end" | "left" | "right") => Ok(2),
        "size" if percent(val) => Ok(4),
        "position"
            if percent(base)
                && matches!(anchor, None | Some("line-left" | "center" | "line-right")) =>
        {
            Ok(8)
        }
        "line"
            if (percent(base) || digits(base.strip_prefix('-').unwrap_or(base)))
                && matches!(anchor, None | Some("start" | "center" | "end")) =>
        {
            Ok(16)
        }
        _ => Err(invalid()),
    }
}

fn timing(line: &str, pos: usize) -> Result<[Timestamp; 2]> {
    let (left, right) = line.split_once("-->").ok_or_else(invalid)?;
    let space = [' ', '\t'];
    if !left.ends_with(space) || !right.starts_with(space) {
        return Err(invalid());
    }
    let first = stamp(left.trim_end_matches(space), pos)?;
    let right = right.trim_start_matches(space);
    let mut fields = right.split_ascii_whitespace();
    let last = stamp(
        fields.next().ok_or_else(invalid)?,
        pos + line.len() - right.len(),
    )?;
    let mut seen = 0;
    for field in fields {
        let bit = setting(field)?;
        if seen & bit != 0 {
            return Err(invalid());
        }
        seen |= bit;
    }
    Ok([first, last])
}

fn marker(line: &str, name: &str) -> bool {
    line.strip_prefix(name)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
}

pub(super) fn parse(text: &str) -> Result<Vec<Timestamp>> {
    if text.len() > MAX_SUBTITLE_BYTES {
        return Err(invalid());
    }
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    validate_subtitle_envelope(content)?;
    enum State {
        Header,
        Separator,
        Start,
        Id,
        Timing,
        Text,
        Note,
    }
    let mut state = State::Header;
    let mut pos = text.len() - content.len();
    let mut previous = 0;
    let mut result = Vec::new();
    for raw in content.split_inclusive('\n') {
        let line = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(raw);
        if line.len() > 16 * 1024
            || line.chars().any(|c| {
                (c.is_control() && c != '\t')
                    || matches!(c, '\u{feff}' | '\u{fffd}' | '\u{fffe}' | '\u{ffff}')
            })
        {
            return Err(invalid());
        }
        let arrow = line.contains("-->");
        state = match state {
            State::Header
                if marker(line, "WEBVTT") && !arrow && !line.contains("X-TIMESTAMP-MAP") =>
            {
                State::Separator
            }
            State::Separator | State::Start | State::Text | State::Note if line.is_empty() => {
                State::Start
            }
            State::Start if marker(line, "NOTE") && !arrow => State::Note,
            State::Note if !arrow => State::Note,
            State::Start
                if !arrow
                    && !line.trim().is_empty()
                    && !matches!(line.trim(), "STYLE" | "REGION")
                    && !line.starts_with("X-TIMESTAMP-MAP") =>
            {
                State::Id
            }
            State::Start | State::Id if arrow => {
                if result.len() >= 2 * MAX_CUES {
                    return Err(MonarrError::Policy("sync cue limit exceeded".into()));
                }
                let pair = timing(line, pos)?;
                if pair[0].ms < previous || pair[1].ms - pair[0].ms < 100 {
                    return Err(invalid());
                }
                previous = pair[0].ms;
                result.extend(pair);
                State::Timing
            }
            State::Timing | State::Text
                if !arrow
                    && !line.trim().is_empty()
                    && !line
                        .as_bytes()
                        .windows(2)
                        .any(|w| w[0] == b'<' && w[1].is_ascii_digit()) =>
            {
                State::Text
            }
            _ => return Err(invalid()),
        };
        pos += raw.len();
    }
    if !matches!(state, State::Start | State::Text | State::Note) {
        return Err(invalid());
    }
    Ok(result)
}
