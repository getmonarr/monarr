use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;

const MAX_FILES: usize = 4096;
const MAX_XML_DEPTH: usize = 12;
const MAX_ARRAY_DEPTH: usize = 2;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_XML_EVENTS: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum XmlRpcValue {
    String(String),
    Int(i64),
    Array(Vec<XmlRpcValue>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagKind {
    MethodResponse,
    Params,
    Param,
    Value,
    Array,
    Data,
    String,
    Int,
    Boolean,
}

struct StackFrame {
    kind: TagKind,
    child_count: usize,
}

struct ValueFrame {
    has_typed_child: bool,
    typed_value: Option<XmlRpcValue>,
    bare_text: String,
}

pub(super) async fn inspect(
    http: &reqwest::Client,
    endpoint: &url::Url,
    target: &super::Target,
) -> monarr_core::Result<super::Observation> {
    if target.peer.is_some() {
        return Err(super::held());
    }

    let account = target
        .account
        .as_deref()
        .filter(|s| {
            !s.trim().is_empty() && !s.contains(':') && !s.bytes().any(|b| b.is_ascii_control())
        })
        .ok_or_else(super::held)?;

    let secret = target.secret.expose_secret();
    if secret.is_empty() || secret.bytes().any(|b| b.is_ascii_control()) {
        return Err(super::held());
    }

    if target.job_id.len() != 40 || !target.job_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(super::held());
    }
    let expected_hash = target.job_id.to_ascii_uppercase();

    let returned_hash =
        match rpc_call(http, endpoint, account, secret, "d.hash", &[&expected_hash]).await? {
            XmlRpcValue::String(s) => s,
            _ => return Err(super::held()),
        };
    if returned_hash.len() != 40
        || !returned_hash.bytes().all(|b| b.is_ascii_hexdigit())
        || returned_hash.to_ascii_uppercase() != expected_hash
    {
        return Err(super::held());
    }

    let is_active = parse_flag(
        rpc_call(
            http,
            endpoint,
            account,
            secret,
            "d.is_active",
            &[&expected_hash],
        )
        .await?,
    )?;
    let is_complete = parse_flag(
        rpc_call(
            http,
            endpoint,
            account,
            secret,
            "d.complete",
            &[&expected_hash],
        )
        .await?,
    )?;

    let multicall = rpc_call(
        http,
        endpoint,
        account,
        secret,
        "f.multicall",
        &[
            &expected_hash,
            "",
            "f.path=",
            "f.size_bytes=",
            "f.priority=",
        ],
    )
    .await?;

    let rows = match multicall {
        XmlRpcValue::Array(rows) => rows,
        _ => return Err(super::held()),
    };
    if rows.is_empty() || rows.len() > MAX_FILES {
        return Err(super::held());
    }

    let mut files = Vec::with_capacity(rows.len());
    for row in rows {
        let cols = match row {
            XmlRpcValue::Array(cols) if cols.len() == 3 => cols,
            _ => return Err(super::held()),
        };
        let mut iter = cols.into_iter();
        let path = match iter.next() {
            Some(XmlRpcValue::String(p)) if !p.is_empty() => p,
            _ => return Err(super::held()),
        };
        let bytes = match iter.next() {
            Some(XmlRpcValue::Int(sz)) => u64::try_from(sz).map_err(|_| super::held())?,
            _ => return Err(super::held()),
        };
        let selected = match iter.next() {
            Some(XmlRpcValue::Int(prio)) if (0..=2).contains(&prio) => prio > 0,
            _ => return Err(super::held()),
        };
        files.push(super::Part {
            path,
            bytes,
            selected,
        });
    }

    let state = if is_complete {
        super::State::Complete
    } else if is_active {
        super::State::Active
    } else {
        super::State::Stopped
    };

    Ok(super::Observation {
        identity: expected_hash,
        state,
        files,
    })
}

fn parse_flag(val: XmlRpcValue) -> monarr_core::Result<bool> {
    match val {
        XmlRpcValue::Int(0) => Ok(false),
        XmlRpcValue::Int(1) => Ok(true),
        _ => Err(super::held()),
    }
}

enum XmlRpcParam<'a> {
    Str(&'a str),
    Base64(&'a str),
}

fn build_xml_rpc_call_typed(method: &str, params: &[XmlRpcParam<'_>]) -> String {
    let mut out = String::with_capacity(192);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?><methodCall><methodName>");
    push_xml_escaped(&mut out, method);
    out.push_str("</methodName><params>");
    for param in params {
        match param {
            XmlRpcParam::Str(s) => {
                out.push_str("<param><value><string>");
                push_xml_escaped(&mut out, s);
                out.push_str("</string></value></param>");
            }
            XmlRpcParam::Base64(b64) => {
                out.push_str("<param><value><base64>");
                push_xml_escaped(&mut out, b64);
                out.push_str("</base64></value></param>");
            }
        }
    }
    out.push_str("</params></methodCall>");
    out
}

fn push_xml_escaped(out: &mut String, raw: &str) {
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

async fn rpc_call_typed(
    http: &reqwest::Client,
    endpoint: &url::Url,
    account: &str,
    secret: &str,
    method: &str,
    params: &[XmlRpcParam<'_>],
) -> monarr_core::Result<XmlRpcValue> {
    let payload = build_xml_rpc_call_typed(method, params);
    let resp = http
        .post(endpoint.clone())
        .basic_auth(account, Some(secret))
        .header(reqwest::header::CONTENT_TYPE, "text/xml; charset=utf-8")
        .body(payload)
        .send()
        .await
        .map_err(|_| super::held())?;
    let bytes = super::body(resp).await?;
    let text = std::str::from_utf8(&bytes).map_err(|_| super::held())?;
    parse_xml_rpc_response(text)
}

async fn rpc_call(
    http: &reqwest::Client,
    endpoint: &url::Url,
    account: &str,
    secret: &str,
    method: &str,
    params: &[&str],
) -> monarr_core::Result<XmlRpcValue> {
    let typed: Vec<XmlRpcParam<'_>> = params.iter().copied().map(XmlRpcParam::Str).collect();
    rpc_call_typed(http, endpoint, account, secret, method, &typed).await
}

fn parse_xml_rpc_response(xml: &str) -> monarr_core::Result<XmlRpcValue> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    reader.config_mut().expand_empty_elements = true;

    let mut stack: Vec<StackFrame> = Vec::with_capacity(MAX_XML_DEPTH);
    let mut value_stack: Vec<ValueFrame> = Vec::with_capacity(4);
    let mut array_stack: Vec<Vec<XmlRpcValue>> = Vec::with_capacity(MAX_ARRAY_DEPTH);
    let mut scalar_buf = String::new();
    let mut root_seen = false;
    let mut root_value: Option<XmlRpcValue> = None;
    let mut event_count = 0usize;
    let mut buf = Vec::new();

    loop {
        event_count += 1;
        if event_count > MAX_XML_EVENTS {
            return Err(super::held());
        }

        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                if stack.len() >= MAX_XML_DEPTH {
                    return Err(super::held());
                }
                let tag = match e.name().as_ref() {
                    b"methodResponse" => TagKind::MethodResponse,
                    b"params" => TagKind::Params,
                    b"param" => TagKind::Param,
                    b"value" => TagKind::Value,
                    b"array" => TagKind::Array,
                    b"data" => TagKind::Data,
                    b"string" => TagKind::String,
                    b"i4" | b"i8" | b"int" => TagKind::Int,
                    b"boolean" => TagKind::Boolean,
                    _ => return Err(super::held()),
                };

                match stack.last_mut() {
                    None => {
                        if root_seen || tag != TagKind::MethodResponse {
                            return Err(super::held());
                        }
                        root_seen = true;
                    }
                    Some(parent) => {
                        let valid_child = match (parent.kind, tag) {
                            (TagKind::MethodResponse, TagKind::Params) => parent.child_count == 0,
                            (TagKind::Params, TagKind::Param) => parent.child_count == 0,
                            (TagKind::Param, TagKind::Value) => parent.child_count == 0,
                            (
                                TagKind::Value,
                                TagKind::Array | TagKind::String | TagKind::Int | TagKind::Boolean,
                            ) => parent.child_count == 0,
                            (TagKind::Array, TagKind::Data) => parent.child_count == 0,
                            (TagKind::Data, TagKind::Value) => true,
                            _ => false,
                        };
                        if !valid_child {
                            return Err(super::held());
                        }
                        parent.child_count += 1;
                    }
                }

                if tag == TagKind::Value {
                    value_stack.push(ValueFrame {
                        has_typed_child: false,
                        typed_value: None,
                        bare_text: String::new(),
                    });
                } else if matches!(
                    tag,
                    TagKind::Array | TagKind::String | TagKind::Int | TagKind::Boolean
                ) {
                    let vf = value_stack.last_mut().ok_or_else(super::held)?;
                    if !vf.bare_text.trim().is_empty() {
                        return Err(super::held());
                    }
                    vf.bare_text.clear();
                    vf.has_typed_child = true;
                    if tag == TagKind::Array {
                        if array_stack.len() >= MAX_ARRAY_DEPTH {
                            return Err(super::held());
                        }
                        array_stack.push(Vec::new());
                    } else {
                        scalar_buf.clear();
                    }
                }

                stack.push(StackFrame {
                    kind: tag,
                    child_count: 0,
                });
            }
            Ok(ref event @ (XmlEvent::Text(_) | XmlEvent::CData(_))) => {
                let text = std::str::from_utf8(event).map_err(|_| super::held())?;
                match stack.last().map(|f| f.kind) {
                    Some(TagKind::String | TagKind::Int | TagKind::Boolean) => {
                        append_bounded(&mut scalar_buf, text)?;
                    }
                    Some(TagKind::Value) => {
                        let vf = value_stack.last_mut().ok_or_else(super::held)?;
                        if vf.has_typed_child {
                            if !text.trim().is_empty() {
                                return Err(super::held());
                            }
                        } else {
                            append_bounded(&mut vf.bare_text, text)?;
                        }
                    }
                    Some(_) => {
                        if !text.trim().is_empty() {
                            return Err(super::held());
                        }
                    }
                    None => {
                        if !text.trim().is_empty() {
                            return Err(super::held());
                        }
                    }
                }
            }
            Ok(XmlEvent::GeneralRef(ref e)) => {
                let resolved = if let Ok(Some(ch)) = e.resolve_char_ref() {
                    ch.to_string()
                } else {
                    let raw = e.decode().map_err(|_| super::held())?;
                    quick_xml::escape::resolve_xml_entity(&raw)
                        .ok_or_else(super::held)?
                        .to_string()
                };
                match stack.last().map(|f| f.kind) {
                    Some(TagKind::String | TagKind::Int | TagKind::Boolean) => {
                        append_bounded(&mut scalar_buf, &resolved)?;
                    }
                    Some(TagKind::Value) => {
                        let vf = value_stack.last_mut().ok_or_else(super::held)?;
                        if vf.has_typed_child {
                            return Err(super::held());
                        }
                        append_bounded(&mut vf.bare_text, &resolved)?;
                    }
                    _ => return Err(super::held()),
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                let tag = match e.name().as_ref() {
                    b"methodResponse" => TagKind::MethodResponse,
                    b"params" => TagKind::Params,
                    b"param" => TagKind::Param,
                    b"value" => TagKind::Value,
                    b"array" => TagKind::Array,
                    b"data" => TagKind::Data,
                    b"string" => TagKind::String,
                    b"i4" | b"i8" | b"int" => TagKind::Int,
                    b"boolean" => TagKind::Boolean,
                    _ => return Err(super::held()),
                };
                let frame = stack.pop().ok_or_else(super::held)?;
                if frame.kind != tag {
                    return Err(super::held());
                }

                match tag {
                    TagKind::MethodResponse | TagKind::Params | TagKind::Param | TagKind::Array => {
                        if frame.child_count != 1 {
                            return Err(super::held());
                        }
                        if tag == TagKind::Array {
                            let arr = array_stack.pop().ok_or_else(super::held)?;
                            let vf = value_stack.last_mut().ok_or_else(super::held)?;
                            vf.typed_value = Some(XmlRpcValue::Array(arr));
                        }
                    }
                    TagKind::String => {
                        let vf = value_stack.last_mut().ok_or_else(super::held)?;
                        vf.typed_value = Some(XmlRpcValue::String(std::mem::take(&mut scalar_buf)));
                    }
                    TagKind::Int => {
                        let n = scalar_buf
                            .trim()
                            .parse::<i64>()
                            .map_err(|_| super::held())?;
                        scalar_buf.clear();
                        let vf = value_stack.last_mut().ok_or_else(super::held)?;
                        vf.typed_value = Some(XmlRpcValue::Int(n));
                    }
                    TagKind::Boolean => {
                        let n = match scalar_buf.trim() {
                            "0" => 0,
                            "1" => 1,
                            _ => return Err(super::held()),
                        };
                        scalar_buf.clear();
                        let vf = value_stack.last_mut().ok_or_else(super::held)?;
                        vf.typed_value = Some(XmlRpcValue::Int(n));
                    }
                    TagKind::Value => {
                        let vf = value_stack.pop().ok_or_else(super::held)?;
                        let val = if vf.has_typed_child {
                            vf.typed_value.ok_or_else(super::held)?
                        } else {
                            XmlRpcValue::String(vf.bare_text)
                        };
                        if let Some(arr) = array_stack.last_mut() {
                            if arr.len() >= MAX_FILES {
                                return Err(super::held());
                            }
                            arr.push(val);
                        } else {
                            if root_value.is_some() {
                                return Err(super::held());
                            }
                            root_value = Some(val);
                        }
                    }
                    TagKind::Data => {}
                }
            }
            Ok(XmlEvent::Eof) => {
                if !root_seen || !stack.is_empty() {
                    return Err(super::held());
                }
                break;
            }
            Ok(XmlEvent::Decl(_)) if !root_seen => {}
            Ok(XmlEvent::Comment(_)) => {}
            Ok(XmlEvent::Decl(_) | XmlEvent::DocType(_) | XmlEvent::PI(_) | XmlEvent::Empty(_)) => {
                return Err(super::held());
            }
            Err(_) => return Err(super::held()),
        }
        buf.clear();
    }

    root_value.ok_or_else(super::held)
}

fn append_bounded(buf: &mut String, s: &str) -> monarr_core::Result<()> {
    if buf.len().saturating_add(s.len()) > MAX_TEXT_BYTES {
        return Err(super::held());
    }
    buf.push_str(s);
    Ok(())
}

fn validate_rtorrent_creds_and_hash(
    req: &super::ScopedHandoffRequest,
) -> monarr_core::Result<(&str, &str, String)> {
    let account = req
        .account
        .as_deref()
        .filter(|s| {
            !s.trim().is_empty() && !s.contains(':') && !s.bytes().any(|b| b.is_ascii_control())
        })
        .ok_or_else(super::held)?;
    let secret = req.secret.expose_secret();
    if secret.is_empty() || secret.bytes().any(|b| b.is_ascii_control()) {
        return Err(super::held());
    }
    if req.job_id.len() != 40 || !req.job_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(monarr_core::MonarrError::Policy(
            "rtorrent refuses unknown or invalid info_hash identity".into(),
        ));
    }
    Ok((account, secret, req.job_id.to_ascii_uppercase()))
}

fn encode_and_validate_rtorrent_payload(raw: &str) -> monarr_core::Result<String> {
    use base64::Engine as _;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(super::held());
    }
    if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        return Err(monarr_core::MonarrError::Policy(
            "rtorrent load.raw requires raw .torrent bytes (magnets refused)".into(),
        ));
    }
    let bytes = if trimmed.len().is_multiple_of(2) && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        hex::decode(trimmed).map_err(|_| super::held())?
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(trimmed)
            .map_err(|_| super::held())?
    };
    if let Ok(meta) = monarr_metainfo::metainfo::TorrentMetainfo::from_bytes(&bytes) {
        let strict_hosts: Vec<String> = meta
            .all_announce_urls()
            .into_iter()
            .filter_map(|u| crate::extract_tracker_host(&u))
            .filter(|h| crate::is_strict_whitelist_tracker_domain(h))
            .collect();
        if !strict_hosts.is_empty() {
            if !meta.is_private {
                return Err(monarr_core::MonarrError::Policy(
                    "refusing non-private strict-tracker torrent in rtorrent scoped submit".into(),
                ));
            }
            if let Some(first) = strict_hosts.first() {
                for ann in meta.all_announce_urls() {
                    let h = crate::extract_tracker_host(&ann).ok_or_else(super::held)?;
                    if !crate::tracker_hosts_same_family(&h, first) {
                        return Err(monarr_core::MonarrError::Policy(
                            "refusing mixed/rogue tracker in rtorrent scoped submit".into(),
                        ));
                    }
                }
            }
        }
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

pub async fn scoped_submit_paused_and_verify(
    req: &super::ScopedHandoffRequest,
) -> monarr_core::Result<super::ScopedHandoffReceipt> {
    let payload_b64 = encode_and_validate_rtorrent_payload(&req.payload_uri_or_hex)?;
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Rtorrent, req)?;
    let (account, secret, expected_hash) = validate_rtorrent_creds_and_hash(req)?;
    // Fail closed if torrent already exists so we never hijack custom1 or erase an unrelated torrent.
    if let Ok(XmlRpcValue::String(existing)) = rpc_call(
        &http,
        &endpoint,
        account,
        secret,
        "d.hash",
        &[&expected_hash],
    )
    .await
    {
        if existing.eq_ignore_ascii_case(&expected_hash) {
            return Err(monarr_core::MonarrError::Policy(format!(
                "rtorrent refuses submit: info_hash '{expected_hash}' already exists"
            )));
        }
    }
    // Always submit paused (`load.raw` with `<base64>`), never `load.raw_start`.
    let _ = rpc_call_typed(
        &http,
        &endpoint,
        account,
        secret,
        "load.raw",
        &[XmlRpcParam::Str(""), XmlRpcParam::Base64(&payload_b64)],
    )
    .await?;
    let _ = rpc_call(
        &http,
        &endpoint,
        account,
        secret,
        "d.custom1.set",
        &[&expected_hash, &req.marker],
    )
    .await?;
    verify_slots_and_stopped_state(&http, &endpoint, account, secret, req, &expected_hash, true)
        .await
}

pub async fn scoped_recover_lost_response(
    req: &super::ScopedHandoffRequest,
) -> monarr_core::Result<super::ScopedHandoffReceipt> {
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Rtorrent, req)?;
    let (account, secret, expected_hash) = validate_rtorrent_creds_and_hash(req)?;
    verify_slots_and_stopped_state(&http, &endpoint, account, secret, req, &expected_hash, true)
        .await
}

pub async fn scoped_resume_verified(
    req: &super::ScopedHandoffRequest,
    receipt: &super::ScopedHandoffReceipt,
) -> monarr_core::Result<()> {
    if receipt.workflow_key != "rtorrent.transfer" || !receipt.paused || !receipt.files_verified {
        return Err(super::held());
    }
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Rtorrent, req)?;
    let (account, secret, expected_hash) = validate_rtorrent_creds_and_hash(req)?;
    let verified = verify_slots_and_stopped_state(
        &http,
        &endpoint,
        account,
        secret,
        req,
        &expected_hash,
        false,
    )
    .await?;
    if verified.manifest_sha256 != receipt.manifest_sha256 {
        return Err(monarr_core::MonarrError::Policy(
            "rtorrent file slots changed before start; refusing resume".into(),
        ));
    }
    let _ = rpc_call(
        &http,
        &endpoint,
        account,
        secret,
        "d.open",
        &[&expected_hash],
    )
    .await?;
    let _ = rpc_call(
        &http,
        &endpoint,
        account,
        secret,
        "d.start",
        &[&expected_hash],
    )
    .await?;
    Ok(())
}

pub async fn scoped_rollback_attempt(
    req: &super::ScopedHandoffRequest,
    receipt: &super::ScopedHandoffReceipt,
) -> monarr_core::Result<()> {
    if !receipt.created_by_attempt {
        return Err(super::held());
    }
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Rtorrent, req)?;
    let (account, secret, expected_hash) = validate_rtorrent_creds_and_hash(req)?;
    let marker = match rpc_call(
        &http,
        &endpoint,
        account,
        secret,
        "d.custom1",
        &[&expected_hash],
    )
    .await?
    {
        XmlRpcValue::String(s) => s,
        _ => return Err(super::held()),
    };
    if marker != req.marker {
        return Err(monarr_core::MonarrError::Policy(
            "rtorrent rollback refused: marker mismatch".into(),
        ));
    }
    let _ = rpc_call(
        &http,
        &endpoint,
        account,
        secret,
        "d.erase",
        &[&expected_hash],
    )
    .await?;
    Ok(())
}

async fn verify_slots_and_stopped_state(
    http: &reqwest::Client,
    endpoint: &url::Url,
    account: &str,
    secret: &str,
    req: &super::ScopedHandoffRequest,
    expected_hash: &str,
    created: bool,
) -> monarr_core::Result<super::ScopedHandoffReceipt> {
    let returned_hash =
        match rpc_call(http, endpoint, account, secret, "d.hash", &[expected_hash]).await? {
            XmlRpcValue::String(s) => s,
            _ => return Err(super::held()),
        };
    if returned_hash.to_ascii_uppercase() != expected_hash {
        return Err(monarr_core::MonarrError::Policy(
            "rtorrent returned unknown or mismatched transfer identity".into(),
        ));
    }
    let marker = match rpc_call(
        http,
        endpoint,
        account,
        secret,
        "d.custom1",
        &[expected_hash],
    )
    .await?
    {
        XmlRpcValue::String(s) => s,
        _ => return Err(super::held()),
    };
    if marker != req.marker {
        return Err(monarr_core::MonarrError::Policy(
            "rtorrent identity marker mismatch".into(),
        ));
    }
    let is_active = parse_flag(
        rpc_call(
            http,
            endpoint,
            account,
            secret,
            "d.is_active",
            &[expected_hash],
        )
        .await?,
    )?;
    if is_active {
        return Err(monarr_core::MonarrError::Policy(
            "rtorrent transfer not stopped as required".into(),
        ));
    }
    let multicall = rpc_call(
        http,
        endpoint,
        account,
        secret,
        "f.multicall",
        &[expected_hash, "", "f.path=", "f.size_bytes=", "f.priority="],
    )
    .await?;
    let rows = match multicall {
        XmlRpcValue::Array(rows) => rows,
        _ => return Err(super::held()),
    };
    let mut files = Vec::with_capacity(rows.len());
    for row in rows {
        let cols = match row {
            XmlRpcValue::Array(cols) if cols.len() == 3 => cols,
            _ => return Err(super::held()),
        };
        let mut iter = cols.into_iter();
        let path = match iter.next() {
            Some(XmlRpcValue::String(p)) if !p.is_empty() => p,
            _ => return Err(super::held()),
        };
        let bytes = match iter.next() {
            Some(XmlRpcValue::Int(sz)) => u64::try_from(sz).map_err(|_| super::held())?,
            _ => return Err(super::held()),
        };
        let selected = match iter.next() {
            Some(XmlRpcValue::Int(prio)) if (0..=2).contains(&prio) => prio > 0,
            _ => return Err(super::held()),
        };
        files.push(super::Part {
            path,
            bytes,
            selected,
        });
    }
    super::verify_scoped_slots(&req.expected_slots, &files)?;
    let manifest_sha256 =
        super::scoped_manifest_digest("rtorrent.transfer", &req.instance, expected_hash, &files);
    Ok(super::ScopedHandoffReceipt {
        workflow_key: "rtorrent.transfer",
        instance: req.instance.clone(),
        identity: expected_hash.to_string(),
        paused: true,
        files_verified: true,
        manifest_sha256,
        created_by_attempt: created,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::post,
        Router,
    };
    use base64::Engine as _;
    use monarr_core::SecretString;
    use std::sync::{Arc, Mutex};

    const LOWER_HASH: &str = "0123456789abcdef0123456789abcdef01234567";
    const UPPER_HASH: &str = "0123456789ABCDEF0123456789ABCDEF01234567";
    const OTHER_HASH: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[derive(Default)]
    struct MockRtorrentState {
        returned_hash: String,
        is_active: i64,
        is_complete: i64,
        requests: Vec<String>,
        fault_on_call: Option<String>,
        status_override: Option<StatusCode>,
        raw_body_override: Option<String>,
    }

    async fn mock_rpc(
        State(state): State<Arc<Mutex<MockRtorrentState>>>,
        headers: HeaderMap,
        body: String,
    ) -> Response {
        let mut st = state.lock().unwrap();
        let expected_auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("rtuser:rtpass")
        );
        assert_eq!(
            headers
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some(expected_auth.as_str())
        );

        st.requests.push(body.clone());

        if let Some(status) = st.status_override {
            return (status, "err").into_response();
        }
        if let Some(raw) = &st.raw_body_override {
            return (StatusCode::OK, raw.clone()).into_response();
        }

        let method = extract_tag(&body, "methodName").unwrap_or_default();
        if st.fault_on_call.as_deref() == Some(method.as_str()) {
            return (
                StatusCode::OK,
                "<?xml version=\"1.0\"?><methodResponse><fault><value><struct><member><name>faultCode</name><value><int>-501</int></value></member></struct></value></fault></methodResponse>",
            )
                .into_response();
        }

        let xml = match method.as_str() {
            "d.hash" => {
                assert!(body.contains(&format!("<string>{UPPER_HASH}</string>")));
                format!(
                    "<?xml version=\"1.0\"?><methodResponse><params><param><value><string>{}</string></value></param></params></methodResponse>",
                    st.returned_hash
                )
            }
            "d.is_active" => {
                assert!(body.contains(&format!("<string>{UPPER_HASH}</string>")));
                format!(
                    "<?xml version=\"1.0\"?><methodResponse><params><param><value><i8>{}</i8></value></param></params></methodResponse>",
                    st.is_active
                )
            }
            "d.complete" => {
                assert!(body.contains(&format!("<string>{UPPER_HASH}</string>")));
                format!(
                    "<?xml version=\"1.0\"?><methodResponse><params><param><value><i8>{}</i8></value></param></params></methodResponse>",
                    st.is_complete
                )
            }
            "f.multicall" => {
                assert!(body.contains(&format!("<string>{UPPER_HASH}</string>")));
                assert!(body.contains("<string></string>"));
                assert!(body.contains("<string>f.path=</string>"));
                assert!(body.contains("<string>f.size_bytes=</string>"));
                assert!(body.contains("<string>f.priority=</string>"));
                "<?xml version=\"1.0\"?><methodResponse><params><param><value><array><data>\
                    <value><array><data>\
                        <value><string>Release/movie.mkv</string></value>\
                        <value><i8>4096</i8></value>\
                        <value><i8>1</i8></value>\
                    </data></array></value>\
                    <value><array><data>\
                        <value><string>Release/sample.mkv</string></value>\
                        <value><i8>512</i8></value>\
                        <value><i8>0</i8></value>\
                    </data></array></value>\
                    <value><array><data>\
                        <value><string>Release/subs &amp; notes.srt</string></value>\
                        <value><i4>128</i4></value>\
                        <value><i4>2</i4></value>\
                    </data></array></value>\
                </data></array></value></param></params></methodResponse>"
                    .to_string()
            }
            other => panic!("unexpected XML-RPC method: {other}"),
        };

        (StatusCode::OK, xml).into_response()
    }

    fn extract_tag(xml: &str, tag: &str) -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = xml.find(&open)? + open.len();
        let end = xml[start..].find(&close)? + start;
        Some(xml[start..end].to_string())
    }

    async fn spawn_mock(state: Arc<Mutex<MockRtorrentState>>) -> url::Url {
        let app = Router::new()
            .route("/RPC2", post(mock_rpc))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        url::Url::parse(&format!("http://{addr}/RPC2")).unwrap()
    }

    fn test_http() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    fn test_target(endpoint: &url::Url) -> super::super::Target {
        super::super::Target {
            provider: "rtorrent".to_string(),
            instance: "rt-1".to_string(),
            endpoint: endpoint.to_string(),
            job_id: LOWER_HASH.to_string(),
            secret: SecretString::new("rtpass"),
            account: Some("rtuser".to_string()),
            peer: None,
            expected_manifest_sha256: None,
        }
    }

    #[tokio::test]
    async fn rtorrent_loopback_selected_manifest_and_states() {
        let state = Arc::new(Mutex::new(MockRtorrentState {
            returned_hash: UPPER_HASH.to_string(),
            is_active: 0,
            is_complete: 0,
            ..Default::default()
        }));
        let endpoint = spawn_mock(Arc::clone(&state)).await;
        let http = test_http();
        let target = test_target(&endpoint);

        let obs = inspect(&http, &endpoint, &target).await.unwrap();
        assert_eq!(obs.identity, UPPER_HASH);
        assert_eq!(obs.state, super::super::State::Stopped);
        assert_eq!(obs.files.len(), 3);
        assert_eq!(obs.files[0].path, "Release/movie.mkv");
        assert_eq!(obs.files[0].bytes, 4096);
        assert!(obs.files[0].selected);
        assert_eq!(obs.files[1].path, "Release/sample.mkv");
        assert_eq!(obs.files[1].bytes, 512);
        assert!(!obs.files[1].selected);
        assert_eq!(obs.files[2].path, "Release/subs & notes.srt");
        assert_eq!(obs.files[2].bytes, 128);
        assert!(obs.files[2].selected);
        assert_eq!(state.lock().unwrap().requests.len(), 4);

        {
            let mut st = state.lock().unwrap();
            st.is_active = 1;
            st.is_complete = 0;
        }
        let obs_active = inspect(&http, &endpoint, &target).await.unwrap();
        assert_eq!(obs_active.state, super::super::State::Active);

        {
            let mut st = state.lock().unwrap();
            st.is_active = 0;
            st.is_complete = 1;
        }
        let obs_complete = inspect(&http, &endpoint, &target).await.unwrap();
        assert_eq!(obs_complete.state, super::super::State::Complete);
    }

    #[tokio::test]
    async fn rtorrent_loopback_mismatched_hash_stops() {
        let state = Arc::new(Mutex::new(MockRtorrentState {
            returned_hash: OTHER_HASH.to_string(),
            is_active: 1,
            is_complete: 1,
            ..Default::default()
        }));
        let endpoint = spawn_mock(Arc::clone(&state)).await;
        let http = test_http();
        let target = test_target(&endpoint);

        let err = inspect(&http, &endpoint, &target)
            .await
            .err()
            .expect("mismatched hash should be rejected");
        assert_eq!(err.to_string(), super::super::held().to_string());
        // Must stop immediately after d.hash mismatch without querying status or files.
        assert_eq!(state.lock().unwrap().requests.len(), 1);
    }

    #[tokio::test]
    async fn rtorrent_loopback_fault_and_dtd_rejected() {
        let state = Arc::new(Mutex::new(MockRtorrentState {
            returned_hash: UPPER_HASH.to_string(),
            fault_on_call: Some("d.is_active".to_string()),
            ..Default::default()
        }));
        let endpoint = spawn_mock(Arc::clone(&state)).await;
        let http = test_http();
        let target = test_target(&endpoint);

        let err = inspect(&http, &endpoint, &target)
            .await
            .err()
            .expect("xml-rpc fault should be rejected");
        assert_eq!(err.to_string(), super::super::held().to_string());

        {
            let mut st = state.lock().unwrap();
            st.fault_on_call = None;
            st.raw_body_override = Some(
                "<?xml version=\"1.0\"?><!DOCTYPE methodResponse SYSTEM \"http://127.0.0.1/x\"><methodResponse><params><param><value><string>ok</string></value></param></params></methodResponse>"
                    .to_string(),
            );
        }
        let err = inspect(&http, &endpoint, &target)
            .await
            .err()
            .expect("doctype xml response should be rejected");
        assert_eq!(err.to_string(), super::super::held().to_string());
    }

    #[test]
    fn xml_parser_rejects_external_entities_structs_and_deep_nesting() {
        let entity_xml = "<?xml version=\"1.0\"?><methodResponse><params><param><value><string>&xxe;</string></value></param></params></methodResponse>";
        assert!(parse_xml_rpc_response(entity_xml).is_err());

        let struct_xml = "<?xml version=\"1.0\"?><methodResponse><params><param><value><struct><member><name>a</name><value><string>b</string></value></member></struct></value></param></params></methodResponse>";
        assert!(parse_xml_rpc_response(struct_xml).is_err());

        let deep_array = "<?xml version=\"1.0\"?><methodResponse><params><param><value><array><data><value><array><data><value><array><data><value><i4>1</i4></value></data></array></value></data></array></value></data></array></value></param></params></methodResponse>";
        assert!(parse_xml_rpc_response(deep_array).is_err());
    }

    #[tokio::test]
    async fn rtorrent_rejects_missing_auth_or_unexpected_peer() {
        let endpoint = url::Url::parse("http://127.0.0.1:9/RPC2").unwrap();
        let http = test_http();

        let mut no_account = test_target(&endpoint);
        no_account.account = None;
        assert!(inspect(&http, &endpoint, &no_account).await.is_err());

        let mut with_peer = test_target(&endpoint);
        with_peer.peer = Some("peer-1".to_string());
        assert!(inspect(&http, &endpoint, &with_peer).await.is_err());

        let mut bad_hash = test_target(&endpoint);
        bad_hash.job_id = "not-a-hash".to_string();
        assert!(inspect(&http, &endpoint, &bad_hash).await.is_err());
    }

    #[tokio::test]
    async fn rtorrent_rejects_out_of_range_priority_and_preserves_stopped_state_across_probes() {
        let state = Arc::new(Mutex::new(MockRtorrentState {
            returned_hash: UPPER_HASH.to_string(),
            is_active: 0,
            is_complete: 0,
            ..Default::default()
        }));
        let endpoint = spawn_mock(Arc::clone(&state)).await;
        let http = test_http();
        let target = test_target(&endpoint);

        let first = inspect(&http, &endpoint, &target).await.unwrap();
        let second = inspect(&http, &endpoint, &target).await.unwrap();
        assert_eq!(first.state, super::super::State::Stopped);
        assert_eq!(first.state, second.state);
        assert_eq!(first.identity, second.identity);
        assert_eq!(first.files.len(), 3);
        assert_eq!(state.lock().unwrap().requests.len(), 8);

        // Out-of-range f.priority (3 > 2) must be rejected fail-closed.
        let bad_app = Router::new().route(
            "/RPC2",
            post(move |body: String| async move {
                let method = extract_tag(&body, "methodName").unwrap_or_default();
                let xml = match method.as_str() {
                    "d.hash" => format!(
                        "<?xml version=\"1.0\"?><methodResponse><params><param><value><string>{UPPER_HASH}</string></value></param></params></methodResponse>"
                    ),
                    "d.is_active" | "d.complete" => {
                        "<?xml version=\"1.0\"?><methodResponse><params><param><value><i8>0</i8></value></param></params></methodResponse>".to_string()
                    }
                    "f.multicall" => {
                        "<?xml version=\"1.0\"?><methodResponse><params><param><value><array><data>\
                            <value><array><data>\
                                <value><string>Release/movie.mkv</string></value>\
                                <value><i8>4096</i8></value>\
                                <value><i8>3</i8></value>\
                            </data></array></value>\
                        </data></array></value></param></params></methodResponse>".to_string()
                    }
                    other => panic!("unexpected method {other}"),
                };
                (StatusCode::OK, xml).into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, bad_app).await;
        });
        let bad_ep = url::Url::parse(&format!("http://{addr}/RPC2")).unwrap();
        let bad_target = test_target(&bad_ep);
        assert!(inspect(&http, &bad_ep, &bad_target).await.is_err());
    }

    #[tokio::test]
    async fn rtorrent_scoped_contract_verifies_slots_refuses_unknown_identity_and_reverses_safely()
    {
        use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::post};
        use std::sync::{Arc, Mutex};

        const HASH_HEX: &str = "0123456789abcdef0123456789abcdef01234567";
        struct RtMock {
            present: bool,
            active: i64,
            wrong_slot_size: bool,
            erased: bool,
            started: bool,
            load_methods: Vec<String>,
        }
        let st = Arc::new(Mutex::new(RtMock {
            present: false,
            active: 0,
            wrong_slot_size: false,
            erased: false,
            started: false,
            load_methods: Vec::new(),
        }));

        let app = Router::new()
            .route(
                "/RPC2",
                post(move |State(st): State<Arc<Mutex<RtMock>>>, body: String| async move {
                    let mut g = st.lock().unwrap();
                    let m = body
                        .split("<methodName>")
                        .nth(1)
                        .and_then(|s| s.split("</methodName>").next())
                        .unwrap_or("");
                    let reply = match m {
                        "load.raw" => {
                            g.load_methods.push(m.to_string());
                            g.present = true;
                            g.active = 0;
                            "<?xml version=\"1.0\"?><methodResponse><params><param><value><i4>0</i4></value></param></params></methodResponse>".to_string()
                        }
                        "d.custom1.set" => {
                            "<?xml version=\"1.0\"?><methodResponse><params><param><value><i4>0</i4></value></param></params></methodResponse>".to_string()
                        }
                        "d.custom1" => {
                            "<?xml version=\"1.0\"?><methodResponse><params><param><value><string>marker-rt</string></value></param></params></methodResponse>".to_string()
                        }
                        "d.hash" => {
                            let h = if g.present && !g.erased { HASH_HEX.to_ascii_uppercase() } else { String::new() };
                            format!("<?xml version=\"1.0\"?><methodResponse><params><param><value><string>{h}</string></value></param></params></methodResponse>")
                        }
                        "d.is_active" => {
                            format!("<?xml version=\"1.0\"?><methodResponse><params><param><value><i4>{}</i4></value></param></params></methodResponse>", g.active)
                        }
                        "d.complete" => {
                            "<?xml version=\"1.0\"?><methodResponse><params><param><value><i4>0</i4></value></param></params></methodResponse>".to_string()
                        }
                        "f.multicall" => {
                            let sz = if g.wrong_slot_size { 9999 } else { 4096 };
                            format!("<?xml version=\"1.0\"?><methodResponse><params><param><value><array><data><value><array><data><value><string>Show/ep01.mkv</string></value><value><i8>{sz}</i8></value><value><i8>1</i8></value></data></array></value></data></array></value></param></params></methodResponse>")
                        }
                        "d.open" | "d.start" => {
                            g.started = true;
                            g.active = 1;
                            "<?xml version=\"1.0\"?><methodResponse><params><param><value><i4>0</i4></value></param></params></methodResponse>".to_string()
                        }
                        "d.erase" => {
                            g.erased = true;
                            "<?xml version=\"1.0\"?><methodResponse><params><param><value><i4>0</i4></value></param></params></methodResponse>".to_string()
                        }
                        other => panic!("unexpected rtorrent method: {other}"),
                    };
                    (StatusCode::OK, reply).into_response()
                }),
            )
            .with_state(Arc::clone(&st));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base_req = super::super::ScopedHandoffRequest {
            instance: "rt-1".into(),
            endpoint: format!("http://{addr}/RPC2"),
            secret: monarr_core::SecretString::new("rt-pw"),
            account: Some("rt-user".into()),
            job_id: HASH_HEX.into(),
            marker: "marker-rt".into(),
            save_dir: "/downloads".into(),
            payload_uri_or_hex: "00112233".into(),
            expected_slots: vec![super::super::ScopedManifestSlot {
                path: "Show/ep01.mkv".into(),
                bytes: 4096,
                selected: true,
            }],
        };

        // 1. Unknown/malformed identity is refused before contacting rTorrent.
        let mut bad_id = base_req.clone();
        bad_id.job_id = "not-a-valid-hash".into();
        assert!(scoped_submit_paused_and_verify(&bad_id).await.is_err());

        // 2. Paused submission uses load.raw (never load.raw_start) & verifies f.multicall slots.
        let rec = scoped_submit_paused_and_verify(&base_req).await.unwrap();
        assert!(rec.paused && rec.files_verified);
        assert_eq!(st.lock().unwrap().load_methods, vec!["load.raw"]);

        // 3. Slot mismatch refuses start and reversible rollback erases only fresh attempt.
        st.lock().unwrap().wrong_slot_size = true;
        assert!(scoped_resume_verified(&base_req, &rec).await.is_err());
        assert!(!st.lock().unwrap().started);
        scoped_rollback_attempt(&base_req, &rec).await.unwrap();
        assert!(st.lock().unwrap().erased);
    }
}
