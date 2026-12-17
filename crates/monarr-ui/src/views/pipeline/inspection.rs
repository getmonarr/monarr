//! The read-only inspector uses the same scoped lookup as the live inspector.
//! A name, a release ID or a positional file offset is never an identity.
use super::*;

pub(super) fn checked_transfer(
    reply: Result<Value, crate::api::ApiError>,
    hash: &str,
    instance: Option<&str>,
) -> Value {
    let reason = match reply {
        Ok(v) => {
            if v.get("info").is_some_and(|info| {
                s_field(info, &["info_hash"]).eq_ignore_ascii_case(hash)
                    && instance.is_none_or(|id| s_field(info, &["instance_id"]) == id)
            }) {
                return v;
            }
            "The returned transfer does not match this hash and client."
        }
        Err(e) => match e.status {
            401 | 403 => "You do not have access to this transfer.",
            404 | 410 => {
                "No current transfer found. This does not indicate whether import succeeded."
            }
            409 => "Transfer could not be uniquely identified across clients.",
            _ if e.message.to_ascii_lowercase().contains("multiple") => {
                "Multiple clients match this hash. No transfer selected."
            }
            _ => "Transfer lookup failed. Check client connectivity and try again.",
        },
    };
    json!({"inspect_error":reason})
}

pub(super) fn retry_panel(reason: &str, retry: impl Fn() + 'static) -> AnyView {
    d::el(
        "stack",
        vec![
            d::div_t("field-hint", reason.to_string()),
            d::btn("btn sm", "Retry lookup", retry),
        ],
    )
}

pub(crate) fn transfer_preview(
    hash: String,
    instance: Option<String>,
    index: Option<usize>,
) -> AnyView {
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return d::div_t(
            "field-hint",
            "No torrent hash recorded. Live inspection unavailable.".into(),
        );
    }
    let data = d::sig_null();
    let refresh = RwSignal::new(0u32);
    k::effect(Box::new(move || {
        let ticket = refresh.get();
        let h = hash.clone();
        let client = instance.clone();
        spawn_req_res(
            "GET",
            transfer_ep(&h, ""),
            None,
            Box::new(move |res| {
                if refresh.try_get_untracked() == Some(ticket) {
                    let _ = data.try_set(checked_transfer(res, &h, client.as_deref()));
                }
            }),
        );
    }));
    d::dyn_v(move || {
        let v = data.get();
        if let Some(reason) = v.get("inspect_error").and_then(Value::as_str) {
            return retry_panel(reason, move || {
                data.set(Value::Null);
                refresh.update(|n| *n += 1);
            });
        }
        let Some(info) = v.get("info") else {
            return d::div_t("field-hint", "Checking transfer…".into());
        };
        let mut items = vec![
            d::div_t("field-label", "Live transfer · Read only".into()),
            sk::sensitive(s_field(info, &["name"]).to_string()),
            sk::sensitive(s_field(info, &["instance_id"]).to_string()),
            d::div_t(
                "field-hint",
                format!(
                    "{} · {} · {}% downloaded",
                    s_field(info, &["state"]),
                    fmt_bytes(i_field(info, &["total_bytes"]).max(0) as u64),
                    fmt_fixed1(norm_pct(f_field(info, &["progress"])))
                ),
            ),
        ];
        let files = arr_field(info, &["files"]);
        let matched: Vec<_> = files
            .iter()
            .filter(|file| {
                index.is_none_or(|slot| {
                    file.get("index").and_then(Value::as_u64) == Some(slot as u64)
                })
            })
            .collect();
        if matched.is_empty() || (index.is_some() && matched.len() != 1) {
            items.push(d::div_t(
                "field-hint",
                "File detail unavailable or ambiguous.".into(),
            ));
        } else {
            for file in matched {
                items.push(d::el(
                    "flex wrap",
                    vec![
                        sk::sensitive(s_field(file, &["path"]).to_string()),
                        d::div_t(
                            "field-hint",
                            fmt_bytes(i_field(file, &["size_bytes"]).max(0) as u64),
                        ),
                        verification::file_badge(file),
                    ],
                ));
            }
        }
        d::el("stack", items)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mismatched_transfer_cannot_open_actions() {
        let payload = json!({"info":{"info_hash":"ABC", "instance_id":"a"}});
        assert!(checked_transfer(Ok(payload.clone()), "abc", Some("a"))
            .get("info")
            .is_some());
        assert!(checked_transfer(Ok(payload.clone()), "abc", Some("b"))
            .get("info")
            .is_none());
        assert!(checked_transfer(Ok(payload), "def", None)
            .get("info")
            .is_none());
    }
}
