//! A handoff adds a listener without changing the original receive pins.
//! Only complete, signed receipts belonging to this member may be offered.
use super::*;
use crate::journal::Entry;
use monarr_swarm_crypto::validate_hex32;

pub(super) fn recipient(
    journal: &Journal,
    local: &str,
    peer: &str,
    signer: &str,
) -> io::Result<String> {
    let mut cursor = String::new();
    loop {
        let entries = journal.list(&cursor, 128, None).map_err(io::Error::other)?;
        if entries.is_empty() {
            return Err(invalid());
        }
        for entry in entries {
            cursor.clone_from(&entry.id);
            let Some((context, source)) = entry.paired_receipt() else {
                continue;
            };
            validate_hex32(&context.recipient, "recipient").map_err(|_| invalid())?;
            let (incoming, publisher, key, isolated): (String, String, String, bool) =
                serde_json::from_str(&context.tls).map_err(|_| invalid())?;
            if isolated
                || [local, peer].contains(&incoming.as_str())
                || [local, peer].contains(&publisher.as_str())
                || key == signer
                || source == signer
            {
                return Err(invalid());
            }
            for (kind, value) in [
                ("tls", context.tls.as_str()),
                ("peer", source),
                ("storage", &entry.pool),
                ("recipient", &context.recipient),
            ] {
                if !journal.check_pin(kind, value).map_err(io::Error::other)? {
                    return Err(invalid());
                }
            }
            return Ok(context.recipient.clone());
        }
    }
}

impl Pair {
    pub(crate) fn allows_member(
        &self,
        role: &str,
        member: &crate::auth::Member,
        permit: &Permit,
    ) -> bool {
        !self.handoff
            || (role == "export"
                && !permit.receive
                && self.original_recipient.as_ref() == Some(&member.transport_subject()))
    }

    pub(crate) fn approval(
        &self,
        auth: &Auth,
        role: &str,
    ) -> Result<(crate::auth::Member, Permit, Arc<()>)> {
        let (member, permit, continuity) =
            auth.stream_approval(role, &self.local_pin, &self.peer_pin)?;
        if !self.allows_member(role, &member, &permit) {
            return Err("authority_changed");
        }
        Ok((member, permit, continuity))
    }

    pub(crate) fn check_handoff(&self, entry: &Entry, subject: &str) -> Result<()> {
        if self.handoff
            && !entry
                .paired_receipt()
                .is_some_and(|(context, _)| context.recipient == subject)
        {
            return Err("handoff_receipt_required");
        }
        Ok(())
    }
}
