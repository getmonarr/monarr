//! Only render fields a member needs for the decision. Never echo the request,
//! voucher, signed order or a nested copy of them in a preview response.
use super::{get_bool, get_str, get_val, metric, repairs};
use wasm_bindgen::JsValue;

fn points(data: &JsValue, field: &str) -> String {
    metric(data, field, |v| format!("{} BP", v / 1000.0))
}

pub(super) fn summary(
    path: &str,
    payload: &JsValue,
    preview: &JsValue,
) -> Option<(&'static str, String)> {
    let expires = get_str(preview, "expires_at");
    let until = if expires.is_empty() {
        String::new()
    } else {
        format!(" Expires {expires}.")
    };
    let member = get_str(payload, "member_id");
    let hash = get_str(payload, "info_hash_v1");
    let action = match path {
        repairs::ENDPOINT => ("Rebuild files", repairs::preview_text(preview)),
        "/api/v1/swarm/subtree-freeze" => ("Freeze invitations",format!("Stop new invitations from {member} and its branch. Existing memberships stay active.{until}")),
        "/api/v1/swarm/adopt" => ("Change parent",format!("Move {member} under {}. Renew the membership lease afterwards.",get_str(preview,"new_parent_id"))),
        "/api/v1/swarm/invites" => ("Create invite",format!("Create one single-use invite. Copy it privately after confirming.{until}")),
        "/api/v1/swarm/cryo-freeze" if get_bool(payload,"enabled") => ("Pause sharing activity","Pause downloads, checks and automatic sharing. Existing seeding obligations continue.".into()),
        "/api/v1/swarm/cryo-freeze" => ("Lift hold","Allow downloads, checks and automatic sharing again. Resume paused transfers individually.".into()),
        "/api/v1/swarm/vouchers/redeem" => {
            let kind=get_str(preview,"kind");
            let kind=if kind.is_empty(){String::new()}else{format!(" ({kind})")};
            ("Redeem voucher",format!("Submit this voucher{kind} for redemption. Check pending vouchers if the reply is interrupted.{until}"))
        }
        "/api/v1/swarm/vouchers/reconcile" => ("Check pending voucher","Ask the billing service for the result of the previous redemption and update the local record.".into()),
        "/api/v1/swarm/requests" => {
            let cost=get_val(preview,"cost_preview");
            if get_val(&cost,"pledge_mbp").as_f64().is_none(){return None;}
            ("Post request",format!("Request “{}” ({}). Hold {} of your points. Projected fee {} · payout {}.",
                get_str(payload,"title"),get_str(payload,"media_kind"),points(&cost,"pledge_mbp"),
                points(&cost,"projected_burn_mbp"),points(&cost,"projected_net_payout_mbp")))
        }
        "/api/v1/swarm/bounties/fill" => ("Submit release",format!("Submit {hash} for request {}. Payment depends on acceptance.",get_str(preview,"request_id"))),
        "/api/v1/swarm/retract" => ("Withdraw release",format!("Withdraw your release {hash} from the shared catalog.")),
        "/api/v1/swarm/flags" => ("Report release",format!("Report {hash} for “{}”. Reporting requires a bond of {}.", super::requests::report_reason(&get_str(payload,"reason_code")),points(preview,"bond_mbp"))),
        "/api/v1/swarm/ingest/backfill" if get_bool(payload,"stop") => ("Stop backfill","Finish the current file and keep existing seeds.".into()),
        "/api/v1/swarm/ingest/backfill" => {
            let n=|key|metric(preview,key,|n|n.to_string());
            let mode=if get_val(preview,"publish").as_bool()?{
                format!("Matching files will join existing releases. Unmatched files can become new releases, up to {} per hour.",n("limit"))
            }else{"Only matching files will join existing releases.".to_string()};
            ("Start backfill",format!("Reviewed {} qBittorrent imports. {} already staged. Check {} candidates against saved rules. {mode} Original video bytes, including embedded details, will be shared.",n("scanned"),n("existing"),n("total")))
        }
        "/api/v1/swarm/ingest/policy" => {
            let policy=get_val(preview,"policy");
            let toggle=|key| match get_val(&policy,key).as_bool(){Some(true)=>"on",Some(false)=>"off",None=>"unavailable"};
            let min=get_val(&policy,"min_height_px").as_f64().filter(|v|*v>0.0).map(|n|format!("{n} px")).unwrap_or_else(||"none".into());
            let qb=if super::get_arr(&policy,"allowed_source_backends").iter().any(|v|v.as_string().as_deref()==Some("qbittorrent")){"included"}else{"excluded"};
            ("Save sharing rules",format!("Private qBittorrent imports {qb}. Automatic library backfill {}. Automatic publishing {} · automatic cross-seeding {}. Up to {} new releases per hour. Minimum video height {min}.",
              toggle("auto_backfill_enabled"),toggle("auto_publish_enabled"),toggle("auto_cross_seed_enabled"),metric(&policy,"max_auto_publishes_per_hour",|n|n.to_string())))
        }
        _ => return None,
    };
    Some(action)
}
