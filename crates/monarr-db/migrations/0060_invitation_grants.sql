-- Durable invitation grant receipts for P16-C.
-- Tracks per-redemption, per-server, per-remote-account, per-library grants
-- with opaque stable identifiers and UTC RFC3339 timestamps.
-- No foreign keys to users, user_invites, or user_invite_redemptions and no
-- ON DELETE CASCADE so grant receipts survive deleted invitations/users for
-- revocation and history retention.
CREATE TABLE IF NOT EXISTS invitation_grants (
    id TEXT PRIMARY KEY NOT NULL CHECK (length(trim(id)) > 0),
    redemption_id TEXT NOT NULL CHECK (length(trim(redemption_id)) > 0),
    invite_id TEXT NOT NULL CHECK (length(trim(invite_id)) > 0),
    user_id TEXT NOT NULL CHECK (length(trim(user_id)) > 0),
    server_id TEXT NOT NULL CHECK (length(trim(server_id)) > 0),
    remote_user_id TEXT NOT NULL CHECK (length(trim(remote_user_id)) > 0),
    library_id TEXT NOT NULL CHECK (length(trim(library_id)) > 0),
    expires_at TEXT NOT NULL CHECK (length(trim(expires_at)) > 0),
    state TEXT NOT NULL CHECK (
        state IN ('pending', 'claimed', 'preexisting', 'owned', 'revoking', 'revoked')
    ),
    created_at TEXT NOT NULL CHECK (length(trim(created_at)) > 0),
    updated_at TEXT NOT NULL CHECK (length(trim(updated_at)) > 0),
    UNIQUE (redemption_id, server_id, remote_user_id, library_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_invitation_grants_active_scope
    ON invitation_grants(server_id, remote_user_id, library_id)
    WHERE state != 'revoked';

CREATE INDEX IF NOT EXISTS idx_invitation_grants_state_expires
    ON invitation_grants(state, expires_at);

CREATE INDEX IF NOT EXISTS idx_invitation_grants_user
    ON invitation_grants(user_id);

CREATE INDEX IF NOT EXISTS idx_invitation_grants_invite
    ON invitation_grants(invite_id);

CREATE TRIGGER IF NOT EXISTS trg_invitation_grants_immutable_scope
BEFORE UPDATE ON invitation_grants
FOR EACH ROW
WHEN NEW.id != OLD.id
  OR NEW.redemption_id != OLD.redemption_id
  OR NEW.invite_id != OLD.invite_id
  OR NEW.user_id != OLD.user_id
  OR NEW.server_id != OLD.server_id
  OR NEW.remote_user_id != OLD.remote_user_id
  OR NEW.library_id != OLD.library_id
BEGIN
    SELECT RAISE(ABORT, 'invitation_grants scope is immutable');
END;
