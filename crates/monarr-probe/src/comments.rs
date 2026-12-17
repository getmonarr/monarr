//! Comments shared by FLAC, Opus and Vorbis. Return the remainder
//! so each container can enforce its own rules about padding.
fn size(data: &mut &[u8]) -> Option<u32> {
    let (n, rest) = data.split_at_checked(4)?;
    *data = rest;
    Some(u32::from_le_bytes(n.try_into().ok()?))
}

fn string<'a>(data: &mut &'a [u8]) -> Option<&'a str> {
    let len = size(data)? as usize;
    let (text, rest) = data.split_at_checked(len)?;
    *data = rest;
    std::str::from_utf8(text).ok().filter(|s| !s.contains('\0'))
}

pub(super) fn parse(
    mut data: &[u8],
    mut visit: impl FnMut(&str, &str) -> Option<()>,
) -> Option<&[u8]> {
    string(&mut data)?;
    let count = size(&mut data)?;
    if count > 512 {
        return None;
    }
    for _ in 0..count {
        let (key, value) = string(&mut data)?.split_once('=')?;
        if key.is_empty()
            || !key.bytes().all(|v| (0x20..=0x7d).contains(&v))
            // A picture in a comment can appear as an extra FFprobe stream.
            || key.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE")
            || key.eq_ignore_ascii_case("COVERART")
        {
            return None;
        }
        visit(key, value)?;
    }
    Some(data)
}
