CREATE TABLE IF NOT EXISTS secrets_vault (
    key TEXT PRIMARY KEY,
    ciphertext BLOB NOT NULL,
    nonce BLOB NOT NULL,
    label TEXT NOT NULL,
    hint TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
