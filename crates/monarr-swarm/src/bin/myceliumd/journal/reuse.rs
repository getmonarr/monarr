//! An authorized receive can match a file that was already bound manually.
//! Attest the agreement in the signed journal without changing its local
//! binding, ownership, or the origin of the physical bytes.
use super::{Entry, Journal, Manifest, Object, Phase, ReceiveContext, Result};

impl Entry {
    fn receipt_parts(&self) -> Option<(&ReceiveContext, &str)> {
        let manifest = self.manifest.as_ref()?;
        let context = self.paired.as_ref()?;
        let (signer, root) = self
            .receipt_origin()
            .strip_prefix("peer:")?
            .split_once(":paired:")?;
        (!signer.is_empty()
            && self.offset == self.size
            && self.size == manifest.size
            && root == manifest.pieces_root
            && self.digest == manifest.sha256
            && self.id == manifest.id)
            .then_some((context, signer))
    }

    pub(crate) fn paired_receipt(&self) -> Option<(&ReceiveContext, &str)> {
        self.active().ok()?;
        self.receipt_parts()
    }

    // Releasing and detached rows keep their historical receipt, but it
    // must no longer authorize an export or a proof.
    pub(super) fn valid_reuse(&self) -> bool {
        matches!(
            self.phase,
            Phase::Verified | Phase::Releasing | Phase::Detached
        ) && self
            .manifest
            .as_ref()
            .is_some_and(|m| self.source.strip_prefix("bind:") == Some(m.object_id.as_str()))
            && self
                .receipt_parts()
                .is_some_and(|(ctx, _)| ctx.recipient != "isolated")
    }
}

impl Journal {
    // receive_verified has just rechecked both the signed transfer manifest's
    // authenticated recipient and the live broker binding. Never promote a
    // legacy peer record, an isolated transfer, or an unfinished intent.
    pub(crate) fn record_reuse(
        &self,
        entry: &Entry,
        source: &Manifest,
        obj: &Object,
    ) -> Result<()> {
        if entry.paired_source() {
            return entry.check_source(source);
        }
        if !entry.source.starts_with("bind:") {
            return Ok(());
        }
        let context = source.paired.as_ref().ok_or("invalid_saved_peer")?;
        if entry.paired.is_some()
            || !source.object_id.is_empty()
            || !entry.active()?.matches(obj)
            || source.sha256 != obj.sha256
            || source.pieces_root != obj.pieces_root
            || source.size != obj.size
            || !self.check_pin("peer", &source.public_key)?
            || !self.check_pin("storage", &entry.pool)?
        {
            return Err("invalid_saved_peer");
        }
        self.check_context(context, true)?;
        let mut updated = entry.clone();
        updated.paired = Some(context.clone());
        updated.reuse_origin = Some(source.origin());
        if !updated.valid_reuse() {
            return Err("invalid_saved_peer");
        }
        self.save(&updated)
    }
}
