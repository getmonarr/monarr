//! Review one separate subtitle file at a time. Blocking is independent of deleting.
use super::*;

pub(crate) fn allow_subtitle_download(app: AppState, block_id: &str, description: &str) {
    if app.incognito.get_untracked() || block_id.trim().is_empty() {
        return;
    }
    app.danger_confirm.set(Some(DangerConfirmReq {
        title: "Allow this subtitle download again?".into(),
        subtitle: description.to_owned(),
        blast_summary: "Monarr can choose this result again when it searches for subtitles for this video. This does not start a download or change any files.".into(),
        confirm_label: "Allow download".into(),
        ack_label: Some("Allow this result in future automatic searches.".into()),
        endpoint: format!("/api/v1/subtitles/blacklist/{}", url_encode(block_id)),
        method: "DELETE".into(),
        payload: Value::Null,
        on_done_msg: "Subtitle download allowed".into(),
    }));
}

fn automatic_result(provider: &str, key: &str) -> bool {
    matches!(
        provider,
        "opensubtitles" | "subdl" | "podnapisi" | "gestdown"
    ) && !key.trim().is_empty()
}

fn timing_receipt(reply: &Value) -> (&'static str, String) {
    let status = s_field(reply, &["status"]);
    if matches!(status, "planned" | "queued" | "running" | "retry_wait") {
        return (
            "info",
            "Timing adjustment queued. Check subtitle history for the result.".into(),
        );
    }
    let outcome = reply.get("result_json").unwrap_or(reply);
    if matches!(status, "" | "succeeded") && outcome["synced"].as_bool() == Some(true) {
        let offset = i_field(outcome, &["sync_offset_ms", "offset_ms"]);
        return (
            "ok",
            if offset == 0 {
                "Subtitle timing checked".into()
            } else {
                format!("Subtitle timing adjusted. Initial offset {offset} ms")
            },
        );
    }
    if matches!(status, "blocked" | "dead_letter" | "cancelled")
        || outcome["synced"].as_bool() == Some(false)
    {
        return (
            "warn",
            "Timing adjustment failed. Check subtitle history before retrying.".into(),
        );
    }
    (
        "warn",
        "Couldn’t confirm the timing change. Refresh the subtitle list.".into(),
    )
}

pub(super) fn row(
    app: AppState,
    video: &Value,
    track: &Value,
    languages: RwSignal<Vec<Value>>,
    local_tick: RwSignal<u64>,
) -> AnyView {
    let tid = s_field(track, &["id"]);
    let path = s_field(track, &["path"]);
    let filename = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut lang = captions::language_name(languages, s_field(track, &["language"]));
    if lang.is_empty() {
        lang = "Unknown language".into();
    }
    if b_field(track, &["forced"]) {
        lang.push_str(" · Forced");
    }
    if b_field(track, &["hearing_impaired"]) {
        lang.push_str(" · Hearing impaired");
    }
    let provider = s_field(track, &["provider"]);
    let name = match provider {
        "manual_upload" => "Uploaded",
        "youtube_creator" => "YouTube creator",
        "youtube_auto" => "YouTube automatic",
        "whisper" => "Whisper",
        "opensubtitles" => "OpenSubtitles",
        "subdl" => "SubDL",
        "podnapisi" => "Podnapisi",
        "gestdown" => "Gestdown",
        "" => "Separate file",
        other => other,
    };
    let label = format!("{lang} · {name}");
    if tid.trim().is_empty() || filename.trim().is_empty() {
        return dom::div_t("field-hint", format!("{label} · File details unavailable"));
    }
    let description = format!("{label} · {filename}");
    let block_id = s_field(&video["download_blocks"], &[tid]).to_string();
    let mut summary = format!("Manage {label}");
    if !block_id.is_empty() {
        summary.push_str(" · Download blocked");
    }
    let mut detail = filename.to_string();
    let score = i_field(track, &["score"]);
    if score > 0 {
        detail.push_str(&format!(" · Match {score}%"));
    }
    if b_field(track, &["synced"]) {
        let offset = i_field(track, &["sync_offset_ms"]);
        detail.push_str(match s_field(track, &["sync_engine"]) {
            "rust_ref" => " · Matched to subtitles",
            "rust_audio" => " · Matched to audio",
            _ => " · Timing adjusted",
        });
        if offset != 0 {
            detail.push_str(&format!(" (initial offset {offset} ms)"));
        }
    } else {
        detail.push_str(" · Original timing");
    }
    let review = json!({"expected":{
        "media_file_id":track["media_file_id"],
        "provider":track["provider"],
        "provider_sub_id":track["provider_sub_id"],
        "updated_at":track["updated_at"]
    }});
    let timing = review.clone();
    let tid_sy = tid.to_string();
    let sync_busy = dom::sig_bool(false);
    let mut actions = vec![k::btn_dis(
        "btn sm",
        "Adjust timing",
        Box::new(move || sync_busy.get()),
        "",
        Box::new(move || {
            if sync_busy.get_untracked() {
                return;
            }
            let body = timing.clone();
            spawn_req_cb(
                app,
                "POST",
                crate::api::fmt_wrap("/api/v1/subtitles/tracks/", &(url_encode(&tid_sy)), "/sync"),
                Some(body),
                Some(sync_busy),
                "Subtitle sync failed",
                Box::new(move |v| {
                    let (kind, message) = timing_receipt(&v);
                    app.toast(kind, message);
                    let _ = local_tick.try_update(|n| *n += 1);
                }),
            );
        }),
    )];
    let result_id = s_field(track, &["provider_sub_id"]);
    let file_id = s_field(video, &["media_file_id"]);
    if !block_id.is_empty() {
        let text = description.clone();
        actions.push(dom::btn("btn sm", "Allow download", move || {
            allow_subtitle_download(app, &block_id, &text)
        }));
    } else if video["download_blocks"].as_object().is_some()
        && automatic_result(provider, result_id)
        && !file_id.is_empty()
        && s_field(track, &["media_file_id"]) == file_id
    {
        let text = description.clone();
        let endpoint = format!("/api/v1/subtitles/tracks/{}/blacklist", url_encode(tid));
        let payload = json!({"reason":"Blocked by user","expected":{
            "media_file_id":file_id,"provider":provider,"provider_sub_id":result_id
        }});
        actions.push(dom::btn("btn sm", "Block download", move || {
            app.danger_confirm.set(Some(DangerConfirmReq {
                title: "Block this subtitle download?".into(),
                subtitle: text.clone(),
                blast_summary: "Monarr will skip this provider result in automatic searches for this video. The current subtitle file stays on disk. You can allow it again in Blocked subtitles.".into(),
                confirm_label: "Block download".into(),
                ack_label: Some("Skip this result in future automatic searches.".into()),
                endpoint: endpoint.clone(),
                method: "POST".into(),
                payload: payload.clone(),
                on_done_msg: "Download blocked. Subtitle file kept.".into(),
            }));
        }));
    }
    let endpoint = format!("/api/v1/subtitles/tracks/{}", url_encode(tid));
    actions.push(dom::btn("btn sm danger","Delete file", move || {
        app.danger_confirm.set(Some(DangerConfirmReq {
            title: "Permanently delete this subtitle?".into(),
            subtitle: description.clone(),
            blast_summary: "This permanently removes the separate subtitle file. The video and its built-in subtitles stay in place.".into(),
            confirm_label: "Delete file".into(),
            ack_label: Some("Permanently delete this subtitle file.".into()),
            endpoint: endpoint.clone(),
            method: "DELETE".into(),
            payload: review.clone(),
            on_done_msg: "Subtitle file deleted".into(),
        }));
    }));
    dom::details_box(
        "work-disclosure sub-track",
        "brk-word",
        dom::text_s(summary),
        vec![
            dom::div_t("brk-word sensitive-text", detail),
            dom::div_s(
                "field-hint",
                "Adjust timing rewrites this subtitle file to align the text with the video.",
            ),
            dom::el("flex wrap", actions),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timing_receipts_distinguish_queued_finished_and_unconfirmed() {
        let result = json!({"synced":true,"sync_offset_ms":110});
        assert_eq!(timing_receipt(&json!({"status":"queued"})).0, "info");
        let done = timing_receipt(&json!({"status":"succeeded","result_json":result.clone()}));
        assert_eq!(done.0, "ok");
        assert!(done.1.contains("110 ms"));
        assert_eq!(
            timing_receipt(&json!({"status":"blocked","result_json":result})).0,
            "warn"
        );
        assert_eq!(timing_receipt(&json!({"status":"succeeded"})).0, "warn");
    }

    #[test]
    fn block_only_reusable_subtitle_results() {
        for source in ["opensubtitles", "subdl", "podnapisi", "gestdown"] {
            assert!(automatic_result(source, "123"));
            assert!(!automatic_result(source, "  "));
        }
        for source in [
            "manual_upload",
            "youtube_creator",
            "youtube_auto",
            "whisper",
            "",
        ] {
            assert!(!automatic_result(source, "job-123"));
        }
    }
}
