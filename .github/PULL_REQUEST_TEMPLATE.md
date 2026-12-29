<!--
Keep suspected vulnerabilities and credential leaks private.
https://github.com/getmonarr/monarr/security/advisories/new
Remove identifying details from the diff, commit messages, logs and screenshots.
-->

## What changed and why?

<!-- Describe the problem and the observable difference. Link a related issue if applicable. -->

## Scope and compatibility

<!-- Select all that apply. Mention affected Cargo profiles and any migration or rollback steps. -->

- [ ] Daemon, CLI or configuration
- [ ] Discovery, downloads, clients or Swarm
- [ ] Library, media processing, readers or playback
- [ ] Web app, REST, compatibility routes or MCP
- [ ] CI, scripts, packages or containers
- [ ] Documentation, website or brand assets

## How to verify

<!-- Give reviewers one reproducible example. Include redacted before/after images for visual changes. -->

| Command or manual step | Expected result | Observed result |
| --- | --- | --- |
| | | |

<!-- Add the checks you ran after your final edit. Explain any skipped checks relevant to this change.
See https://github.com/getmonarr/monarr/blob/main/CONTRIBUTING.md#verification-gates
for workspace tests, feature combinations, UI validation, docs parity and script tests. -->

## Review checklist

- [ ] I removed credentials, private tracker URLs, personal information, private paths, LAN addresses and local planning files.
- [ ] I updated affected tests, examples, documentation and release notes where applicable.
- [ ] Rust changes preserve the unsafe-code and dependency policies and build under the applicable default and lean profiles.
- [ ] API changes keep existing clients working. Client changes preserve tracker version checks, write permissions, blocked preferences and URL redaction.
- [ ] UI changes preserve the strict CSP and meet the compressed bundle limits, including the 2 MiB startup limit.
- [ ] I agree to the contribution terms and DCO in [CONTRIBUTING.md](https://github.com/getmonarr/monarr/blob/main/CONTRIBUTING.md#licensing--dco) under MIT OR Apache-2.0.
