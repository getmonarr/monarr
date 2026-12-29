# Inspect a Calibre library or deliver an EPUB

[Documentation](README.md) · [Media commands](NATIVE_MEDIA.md#local-media-and-book-commands) · [Upgrade checklist](OPERATIONS.md#upgrading-the-runtime)

Monarr can inspect a Calibre book locally or add a verified EPUB to an existing book through Calibre Content Server. The Rust client runs inside Monarr. Calibre still manages its own library, database, locks and filenames. Monarr never starts a Calibre executable.

| Task | Access needed | Expected result |
| --- | --- | --- |
| [Inspect one book](#inspect-a-local-library) | Read access to the local Calibre library | Identifiers and formats, or an empty array if the ID is absent |
| [Check a delivery receipt](#inspect-or-resume-a-delivery) | Access to the Monarr database | The last saved state, without a server request |
| [Add a missing EPUB](#deliver-an-epub) | A verified Monarr file and an authorized Content Server account | A confirmed receipt or a pending result to reconcile |

## Inspect a local library

Use a build with `media-books`. Point the command at a library directory that contains `metadata.db` and supply the numeric book ID.

```sh
monarr calibre-inspect /absolute/path/to/CalibreLibrary 42
```

Local inspection opens SQLite read-only and returns identifiers and formats for one numeric book ID. The directory must be canonical, local and free of symlinks. On Unix it must not be group- or world-writable. A local inspection checks metadata only. It cannot certify the book's contents or add a format.

## Migrate from a local executable

The old `calibredb` adapter has been retired. Monarr rejects configurations with an executable path or an opt-in to a local write before it claims a delivery. It never interprets a library path as a network destination. Existing `native` read-only configurations continue to work.

* For local inspection, use the command above. Rust integrations can use `ReaderCalibreConfig::native(principal, instance, library_dir)`. No Calibre configuration directory is needed.
* If an earlier local delivery lost its reply, use the same local library and preserve the original principal, instance, target, file ID, identity and digest. In Rust, call `with_pinned_identity` on the native config and `with_expected_digest` on `ReaderCalibreTransport`, then repeat the original `ReaderDelivery::deliver` request. Monarr can reconcile the old receipt without uploading anything. An unconfirmed receipt stays pending until the exact book, identifier and format are visible.
* For new uploads, start or select a Calibre Content Server, choose its library ID, and explicitly authorize the operation below. Server receipts are separate from former local receipts. Resolve any pending local delivery before authorizing a new one. Monarr refuses an upload if the book already has an EPUB.

## Deliver an EPUB

The [delivery CLI](../bin/monarr/src/reader_delivery.rs) opens Monarr’s database directly. Stop the daemon that owns it before running delivery or receipt commands. Local `calibre-inspect` only reads Calibre’s catalog and can run independently.

Use a build with `media-books` and set `book_catalog = true` in the existing `[modules]` section of `monarr.toml`. Publish the EPUB in Monarr and identify the existing book in Calibre.

Record the Monarr media file ID, its SHA-256, its catalog item ID, the server's library ID, the numeric Calibre book ID and a matching identifier such as an ISBN. Use the same stable `--instance` value for this server on every invocation. Each library has its own receipts. Add `--edition` before `calibre` when the Monarr file has a verified edition association.

Use an account with permission to add a format in that library. The client uses HTTP Basic authentication over HTTPS. A server behind a TLS proxy may need `--auth-mode basic` as described in [Calibre's Content Server reference](https://manual.calibre-ebook.com/generated/en/calibre-server.html#options). Use an origin without credentials, query parameters or a fragment. Redirects are disabled. The password comes from standard input and is excluded from delivery records and error messages.

This example assumes the Monarr identifiers, digest and ISBN are available as shell variables. Keep the password in a private file or pipe it from a secret manager.

```sh
monarr --config /etc/monarr/monarr.toml reader-delivery \
  --file-id "$FILE_ID" --sha256 "$SHA256" --identity "$CATALOG_ID" \
  --principal monarr --instance home-books \
  --origin https://books.example.org --token-stdin \
  calibre --library Books --book-id 42 \
  --identifier-key isbn --identifier-value "$ISBN" \
  --allow-add-format < /run/secrets/calibre-password
```

For a private HTTPS origin add `--allow-private-lan` before `calibre`. Disposable tests can use `--loopback-fixture` with a literal loopback address such as `http://127.0.0.1:8080`. That is the only mode that accepts plain HTTP. Use a test account in this mode. If runtime mutations are locked, only offline status is available.

The client checks the published source and exact target before sending up to 128 MiB of EPUB data. It verifies the upload against the pinned digest and sends one [add-format command with replacement disabled](https://manual.calibre-ebook.com/generated/en/calibredb.html#add-format). It cannot create a book, overwrite a format, upload arbitrary paths or scan a library. The server and any proxy must accept the request size within the 30-second request timeout.

## Inspect or resume a delivery

Use the same identifiers for an offline status check. This command sends no credentials and makes no network request.

```sh
monarr --config /etc/monarr/monarr.toml reader-delivery \
  --file-id "$FILE_ID" --sha256 "$SHA256" --identity "$CATALOG_ID" \
  --principal monarr --instance home-books \
  calibre --library Books --book-id 42 \
  --identifier-key isbn --identifier-value "$ISBN"
```

* `unsent` means no upload has been recorded. `readback_required` means Monarr needs to check the target. If the receipt is `confirmed`, stop here.
* After an interrupted upload, repeat the original network command with the same IDs and digest and omit `--allow-add-format`. Monarr checks the server for the pinned book, identifier and EPUB format. The receipt survives restarts. A pending attempt is never automatically uploaded a second time.
* A missing or mismatched response remains unresolved. Inspect the intended book and server permissions. A confirmation verifies the server's reported book, identifier and format. The server does not return a remote file digest in this check.

The client uses Calibre's [versioned Content Server commands](https://github.com/kovidgoyal/calibre/blob/master/src/calibre/srv/cdb.py) for [list](https://github.com/kovidgoyal/calibre/blob/master/src/calibre/db/cli/cmd_list.py) and [add_format](https://github.com/kovidgoyal/calibre/blob/master/src/calibre/db/cli/cmd_add_format.py). It expects command version 0 and rejects incompatible response shapes.
