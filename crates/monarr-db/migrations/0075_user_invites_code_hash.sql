-- Wave 1 (REL-M3): Persist SHA-256 digest (`code_hash`) alongside `user_invites.code`
-- for constant-time / digest-indexed lookup and snapshot sealing verification.

ALTER TABLE user_invites ADD COLUMN code_hash TEXT NOT NULL DEFAULT '';

UPDATE user_invites
SET code_hash = monarr_sha256_hex(lower(trim(code)))
WHERE code_hash = '';

CREATE INDEX IF NOT EXISTS idx_user_invites_code_hash ON user_invites(code_hash);

CREATE TRIGGER IF NOT EXISTS trg_user_invites_code_hash_ins
AFTER INSERT ON user_invites
WHEN NEW.code_hash = ''
BEGIN
    UPDATE user_invites
    SET code_hash = monarr_sha256_hex(lower(trim(NEW.code)))
    WHERE id = NEW.id;
END;

CREATE TRIGGER IF NOT EXISTS trg_user_invites_code_hash_upd
AFTER UPDATE OF code ON user_invites
BEGIN
    UPDATE user_invites
    SET code_hash = monarr_sha256_hex(lower(trim(NEW.code)))
    WHERE id = NEW.id;
END;
