# Backup and restore comparison · 12 December 2026

[Execution record](../EXECUTION.md) · [P00 observations](../00-scope-and-evidence.md) · [P07 commands](../07-tv-and-movies.md) · [P17 restore](../17-release-readiness.md)

**Keep the existing backup and restore paths.** The two reference applications recovered their database and configuration from their own artifacts. Both Monarr compatibility routes produced usable database copies, but required a separate configuration. Both left the command that created the copy in `started` after two boots of that copy. P07-E and P17-C remain partial.

## Boundaries

These were four independent profiles in two disposable Linux AMD64 containers. Each reference and its corresponding Monarr process used separate directories. Each test used an API client with an ephemeral key, private tmpfs, UID and GID 1000, no capabilities, a read-only root, no host mounts and only loopback networking. No original configuration, user library, production service or real credential was used. Both containers were removed after the trials.

The [integrated build](delivery-2026-12-12.md#integrated-replay-after-the-tv-and-movie-changes) supplied the Linux executable, SHA-256 `43f09c75c67204f24e3d93e12a99eafe68a2eab0b51ab1351d1956d56d44601b`. Its source digest was `f7df9bf0792e10ef12130850b64e8fde8116b74934da529975ea1a3eefc4ac84`. TV, movies and web were enabled. Each profile exposed only the selected compatibility route. Automatic imports and media searches were disabled. The clients used curl 8.22.0 and jq 1.8.2.

| Application | Image ID | Reference assembly SHA-256 | Version advertised by Monarr |
|---|---|---|---|
| Sonarr 4.0.20.3014 | `076be80fcab2bd0acdea4c8c5f604318f2feb61aeeaacd71cfcb1983a8fb50bf` | `311c0a71d7ec4d149f0d55d75d46a09182921d16eb7eb90f1e5f2365323c7edb` | 4.0.14.2939 |
| Radarr 6.4.4.10685 | `facfc6ca07b7c93fbd0a7b9741d42896cf439082945fc1cf5fce44294508412d` | `e6723cf9ccb04d022f506dacd946fc96409895c933ccf87fc545419b38884018` | 5.14.0.9383 |

The observations apply to these versions. The compatibility version string cannot identify the binary or prove that either protocol is complete.

## Repeat the comparison

Use the reference base `/api/v3` and the Monarr bases `/sonarr/api/v3` and `/radarr/api/v3`. Use the X-Api-Key header, an initially empty manual backup directory and a separate restore destination. Check the status code and independently read both the command and the files. Rows below report the same behavior in each pair unless specified.

| Action | Reference applications | Monarr |
|---|---|---|
| List without a key, then request Backup with an invalid key | 401 twice. No artifact. | 401 twice. No artifact. |
| Deny scratch or destination writes and POST `{"name":"Backup"}` to `/command` | The initial read-only container left the default scratch directory unwritable. Both returned 201 and an ID. Polling ID 1 showed failure. | With a private 0500 backup directory, both returned 500 and an error object. Command history recorded ID 1 as failed. |
| Restore writable storage, confirm an empty list and retry | Setting TMPDIR to private writable temporary storage fixed the scratch failure. ID 2 started, then completed successfully. | At 0700 both returned 201 with ID 2 already completed successfully. |
| Inspect `GET /system/backup` and the artifact | One manual ZIP with INFO, the domain database and config.xml. The listing contained `id`, `name`, `path`, `size`, `time` and `type`. Following the path with or without the API key redirected to login. The ZIP was read directly from private storage. | One 2,334,720-byte SQLite file and a private receipt per profile. The listing included `monarrScope=database` and omitted `path`. Configuration was absent. |
| Restart the original profile, read ID 2 and repeat the request | The listing stayed byte-identical. ID 2 retained `completed`, with result `unknown` after restart. ID 3 produced a second ZIP without overwriting the first. | The listing stayed byte-identical. ID 2 retained `completed` and `successful`. ID 3 produced a second SQLite file. The first digest stayed unchanged. |
| Start a separate profile from the first artifact | Extract the ZIP into an empty directory. The settings matched byte for byte and the original API key worked. Status identified the restored directory. ID 1 remained failed and ID 3 returned 404. | Copy the SQLite file and check its hash before boot. Supply a separate copy of the test configuration with the database and data directories redirected. ID 1 remained failed and ID 3 returned 404. |
| Read ID 2 on the restored copy, restart again and request a new backup | Both reported `orphaned` with an end time on the restored profile. A new ID 3 completed. | Both reported `started` with no result or end time after two boots. A new ID 3 completed. ID 2 still appeared active. |
| Change the original backup directory from 0700 to 0500 with two existing files | The list remained readable. The new request returned 201 and ID 4 failed. Both prior entries were unchanged. | Listing and creation returned 500. History recorded ID 4 as failed. Returning to 0700 exposed both prior entries with unchanged hashes. |

The original profiles and restored copies had separate command histories. The matching ID 3 on each side of the restore belongs to a different database. No test requested a production rollback or relied on a redirect as proof of a downloaded backup.

## First artifact digests

| Scope | SHA-256 of the original artifact | SHA-256 of the database placed in the restore directory |
|---|---|---|
| Sonarr reference | `40aa86cc880ebecd79c9b87f8f936c2347a88897fcc83f80cf6c7855477e046c` | `97dec6d0824f801b6793de5bac5a595e31bf4ca150c46ccaacfed0081a1ddc27` |
| Radarr reference | `a2b83a62dc0fd2615805d74aebe4afb28f133d8920f8cb40520098bf4c656f36` | `6a139a3a91e183605bd02f3d6d9f63688cf375ddd780a215d5d9439982ede0cf` |
| Monarr TV | `ae4cdacbdad400f994d5fb6abffa4fa836c6609ae37af1584c05325a3b1b7e02` | Same as the artifact |
| Monarr movies | `4973b2e3fcd78257b0c73689558b9d71ac5a00a51f0bd822cef81a03e8ea9de8` | Same as the artifact |

For each reference, hash the database bytes followed by the settings bytes directly from the ZIP. Compare with the same pair from a fresh extraction. Both comparisons matched. For Monarr the complete restored pair is missing. A configuration copied from outside the backup cannot satisfy that measurement.

## P00-C evidence checks

The [observation protocol](README.md#local-observations) kept private data outside the checkout. Each listing and backup had its own input digest including the image, version, executable or assembly, helper and settings hashes, directory ownership and permissions, caller role and operation. The reference backup observations depended on the matching listing hashes. The Monarr observations recorded the two missing configuration restores and the two listing discrepancies as failures. The controls describe reference software only.

Both evaluators received the same eight observations with `--candidate --json --overlay`. Their full JSON results matched after key sorting. All of the following controls also agreed.

| Input | Decision |
|---|---|
| Measured results | Both reference listings and backups passed. All four Monarr observations failed. |
| Change only the Sonarr reference listing digest to the measured 0500 directory state | That listing and its dependent backup became unknown. Both Radarr reference observations retained their original hashes. |
| Omit the Sonarr receiver and mark Radarr inventory unavailable | Both dependent reference backups became unknown. |
| Supply the same before and after artifact hashes | Both claimed reference backups failed. |
| Submit asserted success with the actual missing Monarr configuration restores | Both backup claims still failed. The result matched the measured failure report. |

The measured overlay SHA-256 was `8bb5c422f1a6f14c0a41af4ab8e70c8788f9a6d05b0cd813d5785b8969e4c644`. The canonical reports, rendered by `jq -cS .` with a trailing newline, were `fbc17e968bb6a4d84a91f31a0b835bfea35d7d9617850f824e953fd7db0ebfbe` before the permission change and `f67fdcc1469d252bc2d733f74dac3264cb8002d2e7adb22fab1b0c77ec49034f` after it. These exercises establish how evidence expires for the selected paths. Other consumers still require their own references.

## Implementation follow-up

1. The [command handler](../../../crates/monarr-media/src/domain_automation.rs#L2970) inserts a started command before [copying the database](../../../crates/monarr-db/src/arr_backup.rs#L302). It finalizes the live row later. Reconcile the copied command against ownership on restore. The [command store](../../../crates/monarr-db/src/ecosystem.rs#L1488) already recognizes orphaned commands. Preserve terminal rows and prove that repeated startup neither reruns work nor ends a live job.
2. Provide a configuration recovery path with explicit scope, owner checks and independent key recovery. Prove a restore with the original profile unavailable. A compatibility key for one domain must never grant download access to the entire shared Monarr database and secrets.
3. Match command polling and failed-request behavior. Revisit [directory access](../../../crates/monarr-db/src/arr_backup.rs#L214) separately for listing and publication. Preserve checks for ownership, symlinks, substituted files and foreign access. Repeat the 0500 case with two prior artifacts.
