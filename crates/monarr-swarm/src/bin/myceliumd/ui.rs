//! A terminal panel over the same private protocol as the CLI. Keep payload
//! blocks, keys and credentials out of operator history.

use super::{control::Request, local};
use serde_json::Value;
use std::{
    io::{self, IsTerminal, Write},
    path::Path,
};
use tokio::io::{AsyncBufReadExt, BufReader};

mod offer;

fn prompt() -> io::Result<()> {
    print!("Mycelium › ");
    io::stdout().flush()
}

fn action(input: &str, pending: Option<offer::Preview>, now: i64) -> Option<Request> {
    let tokens: Vec<_> = input.split_whitespace().collect();
    match tokens.as_slice() {
        ["status"] | [] => Some(Request::Status {}),
        ["authenticate"] => Some(Request::Authenticate {}),
        ["progress"] => Some(Request::Rewards {
            command: crate::rewards::Command::Progress {},
        }),
        ["rewards"] => Some(Request::Rewards {
            command: crate::rewards::Command::Status {},
        }),
        ["offers", rest @ ..]
            if rest.len() <= 1 && rest.first().is_none_or(|id| crate::control::valid_id(id)) =>
        {
            Some(Request::Rewards {
                command: crate::rewards::Command::Offers {
                    after: rest.first().map(|id| id.to_string()),
                },
            })
        }
        ["offer", id] if crate::control::valid_id(id) => Some(Request::Rewards {
            command: crate::rewards::Command::Offer { id: id.to_string() },
        }),
        ["accept", id, "confirm"] => pending?.accept(id, now),
        ["commitment", id] if crate::control::valid_id(id) => Some(Request::Rewards {
            command: crate::rewards::Command::Commitment { id: id.to_string() },
        }),
        ["exports", rest @ ..] if rest.len() <= 1 => Some(Request::Exports {
            after: rest.first().map(|s| s.to_string()),
        }),
        ["grant", id, ttl, "confirm"] => Some(Request::Grant {
            id: id.to_string(),
            ttl_seconds: ttl.parse().ok()?,
        }),
        ["revoke", id] => Some(Request::Revoke { id: id.to_string() }),
        ["catalog", query @ ..] => Some(Request::Catalog {
            query: query.join(" "),
        }),
        ["bindings", rest @ ..] => Some(Request::Bindings {
            after: rest.first().map(|s| s.to_string()),
        }),
        ["transfers", rest @ ..] => Some(Request::Transfers {
            after: rest.first().map(|s| s.to_string()),
        }),
        ["inspect", id] => Some(Request::Inspect { id: id.to_string() }),
        ["bind", object, digest] => Some(Request::Bind {
            object_id: object.to_string(),
            sha256: digest.to_string(),
        }),
        ["receive", id, digest] => Some(Request::Receive {
            id: id.to_string(),
            sha256: digest.to_string(),
            max_blocks: None,
        }),
        ["receive", id, digest, n] => Some(Request::Receive {
            id: id.to_string(),
            sha256: digest.to_string(),
            max_blocks: Some(n.parse().ok()?),
        }),
        ["season", mode @ ("preview" | "execute"), files @ ..] if !files.is_empty() => {
            Some(Request::Season {
                files: files
                    .iter()
                    .map(|s| s.parse())
                    .collect::<Result<_, _>>()
                    .ok()?,
                expected_layout: None,
                execute: *mode == "execute",
                max_blocks: None,
            })
        }
        ["detach", id, "confirm"] => Some(Request::Detach { id: id.to_string() }),
        _ => None,
    }
}

fn show(reply: Value) {
    if reply["ok"] != true {
        if reply["error"] == "storage_content_conflict" {
            println!("Transfer held to prevent a duplicate. Keep the existing seeds and review the file in shared storage.");
            return;
        }
        if matches!(
            reply["error"].as_str(),
            Some("storage_protection_failed" | "season_protection_failed")
        ) {
            println!("Transfer held before writing. Check the original storage service, its version and journal. Keep existing seeds in place.");
            return;
        }
        println!("Held · {}", reply["error"]);
        return;
    }
    if reply["service"] == "myceliumd" {
        let flag = |name: &str| if reply[name] == true { "ready" } else { "off" };
        println!(
            "Catalog {}   Storage {}   Writes {}   Source {}   Bindings {}",
            flag("catalog_ready"),
            flag("storage_ready"),
            flag("storage_writable"),
            flag("peer_configured"),
            reply["binding_count"]
        );
        if reply["paired_ready"] == true {
            let mode = if reply["isolated_pair"] == true {
                "isolated qualification"
            } else {
                "CAPMail"
            };
            println!(
                "Paired TLS   ·   {mode}   ·   Peer certificate SHA-256 {}",
                reply["tls_peer_sha256"]
            );
            if reply["paired_listen"].is_string() {
                println!(
                    "Listening on {}   ·   Only explicitly granted files are available",
                    reply["paired_listen"]
                );
            }
        }
        if reply["capmail"]["configured"] == true {
            println!(
                "CAPMail authenticated   {}",
                reply["capmail"]["authenticated"]
            );
        }
        return;
    }
    if let Some(rows) = reply["files"].as_array() {
        let label = if reply["preview"] == true {
            "Preview"
        } else if reply["complete"] == true {
            "Complete"
        } else {
            "Paused"
        };
        println!("{label}   ·   {} references   ·   {} B local at start   ·   {} B received   ·   {} B remaining",
            rows.len(),reply["reusable_bytes"],reply["received_bytes"],reply["remaining_bytes"]);
        if let Some(recovered) = reply["reconciled_bytes"].as_u64().filter(|n| *n > 0) {
            println!("Already saved in storage   ·   {recovered} B recovered since preview");
        }
        for (i, r) in rows.iter().enumerate() {
            println!(
                "{:>3}   {}   {} B   {}",
                i + 1,
                r["id"],
                r["size"],
                if reply["bindings"][i].is_object() {
                    "verified"
                } else {
                    reply["progress"][i]["state"]
                        .as_str()
                        .or_else(|| r["state"].as_str())
                        .unwrap_or("held")
                }
            );
        }
    } else if let Some(rows) = reply["transfers"].as_array() {
        println!("Local job                            State     Durable bytes / size");
        for r in rows {
            println!(
                "{}  {}  {} / {}",
                r["id"], r["state"], r["offset"], r["size"]
            );
        }
    } else if let Some(rows) = reply["bindings"].as_array() {
        println!("Verified binding                     File ID                               Size");
        for r in rows {
            println!("{}  {}  {} B", r["id"], r["object_id"], r["size"]);
        }
    } else if let Some(rows) = reply["releases"].as_array() {
        if rows.is_empty() {
            println!("No active catalog matches.");
        }
        for r in rows {
            println!("{} · {} B", r["title"], r["size"]);
        }
        if let Some(matches) = reply["local_matches"].as_array().filter(|v| !v.is_empty()) {
            println!(
                "\nLocal availability   ·   {}",
                reply["local_note"].as_str().unwrap_or_default()
            );
            for r in matches {
                println!("{} · {} B · SHA-256 {}", r["id"], r["size"], r["sha256"]);
            }
        }
        if reply["local_unavailable"] == true {
            println!("Some local bindings could not be verified.");
        }
    } else {
        // JSON string escaping prevents terminal control sequences.
        println!(
            "{}",
            serde_json::to_string_pretty(&reply).unwrap_or_default()
        );
    }
    if reply["next"].is_string() {
        println!("Next page after {}", reply["next"]);
    }
}

pub async fn panel(socket: &Path) -> io::Result<()> {
    println!("Mycelium  /  Local operator   ·   No automatic exports");
    show(local::call(socket, &Request::Status {}).await?);
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    println!(
        "status  ·  catalog [text]  ·  transfers [cursor]  ·  bindings [cursor]  ·  inspect ID"
    );
    println!(
        "bind OBJECT SHA256  ·  receive PEER_ID SHA256 [blocks]  ·  detach ID confirm  ·  quit"
    );
    println!("season preview ID:SHA256 …  ·  season execute ID:SHA256 …");
    println!("exports [cursor]  ·  grant ID SECONDS confirm  ·  revoke EXPORT_ID  ·  authenticate  ·  rewards  ·  progress");
    println!("offers [cursor] to list rescue bonuses  ·  offer ID to review  ·  commitment ID to verify a receipt");
    let mut pending = None;
    loop {
        prompt()?;
        let Some(input) = lines.next_line().await? else {
            break;
        };
        if matches!(input.trim(), "quit" | "exit") {
            break;
        }
        // Only the very next command can use the previous preview. A typo,
        // failed request, another preview or login consumes it as well.
        if let Some(request) = action(&input, pending.take(), chrono::Utc::now().timestamp()) {
            let reply = local::call(socket, &request).await?;
            let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
            if let Some((text, preview)) = offer::display(
                &request,
                &reply,
                chrono::Utc::now().timestamp(),
                interactive,
            ) {
                println!("{text}");
                pending = preview;
            } else {
                show(reply);
            }
        } else if input.split_whitespace().next() == Some("accept") {
            println!("Nothing signed. Review the current offer with ‘offer ID’ before confirming.");
        } else {
            println!("Unrecognized command or missing arguments.");
        }
    }
    Ok(())
}
