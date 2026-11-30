# CAIX privacy notice

You can use CAIX locally without an account, email or invitation. It works with Claude Code, Codex and the Antigravity CLI. Joining the Allowance Index panel requires an invitation. [Request an invite](https://allowanceindex.tech/join/)

## What CAIX reads

Claude Code, Codex and Antigravity keep usage numbers in the same session files as your conversations, so CAIX opens those files for your local report and, if you join, for collection. It keeps only times, model names, settings such as effort, token counts and quota readings, plus session IDs that stay on your device to avoid double counting. A health check also reads which Claude Code client made each call (terminal, script or desktop app), because only the terminal shows the status line; it is neither stored nor sent. It skips everything else without decoding it. The source is public: [caix-collector](https://github.com/fus3r/caix-collector).

## Your choice

The installer downloads and verifies the programs, then shows your local report and a preview of the data that joining would share. With an invitation, it asks once whether to join. Installing without an invitation, choosing no, giving no answer or running without an interactive terminal leaves a fresh install local-only. If you provided an invitation and did not join, CAIX saves it on your device for `caix join`. After the download, local-only CAIX stays offline and runs no background jobs. The download host sees the usual HTTPS connection metadata.

After you choose yes, CAIX registers its installation key using your invitation. It sets up collection from that point, connects the Claude Code and Antigravity CLI status lines when they are installed, and checks for signed updates. It backs up their settings first and restores them when you leave or uninstall. It reads the session files described above and the quota readings saved from status lines. Collection spends no provider quota.

## What joining sends

Run `caix preview` to see examples from your own data before signing. Meter interval and health uploads carry the schema and client versions, methods hash, random installation public key, creation time, message kind, payload length and Ed25519 signature. HTTPS protects the connection. The inbox and owner can read the signed records.

- **Meter intervals** carry provider, plan, window type, a window pseudonym, precise UTC start and end times, meter point change, a silent-rise flag, and work at API list prices by allowlisted model. Model entries carry fast and long-context flags.
- **Health reports** carry counts of calls and readings and counts of failed meter, coverage and parsing checks. They can include a provider mask and the previous UTC day’s median and p95 upload latency when available.
- **Check-ins.** The collector checks in every 15 minutes while it runs, even without AI tool use. A check-in carries only the client version, timestamp, installation public key and signature, with no usage data or health details.
- **Local data** includes per-call numeric rows and local usage history. Uploads exclude prompts, conversations, code, file contents, private signing keys, credentials, account IDs, emails, machine names, paths, project names and raw session IDs. HTTPS infrastructure sees the connection address.

## Who sees it and how long it stays

The inbox server in the EU keeps monitoring copies for 90 days after receipt. Pending uploads stay on the server until the owner’s pull acknowledges them. Pulled records remain in the owner’s private inbox until withdrawal or manual deletion. Raw envelopes include exact interval times, which the owner can read.

The private owner page shows live activity totals across all installations and a combined live feed without installation IDs. For each installation, it shows health and failing checks, client version, last UTC day seen, daily totals, whether the collector checked in during the last 30 minutes, and when it last checked in.

The server keeps enrollment times, the latest check-in metadata and the UTC dates with a check-in until withdrawal. The owner page uses these to show daily joins, daily installations that checked in and how many checked in seven UTC dates after joining. The owner’s pull contains meter and health uploads. The check-in state is stored separately on the server.

The public live page shows service status. Joining allows CAIX to use your contributions in reviewed aggregate releases. Public aggregate cells use at least five independent people whose data are used in the same released cell. The pilot’s release rules are in [METHODS.md](METHODS.md#12-reliability-and-display).

## Leaving

`caix leave` signs a request with your installation key. The inbox revokes the key, deletes its pending and monitoring copies and check-in history, and keeps the key fingerprint and revocation time. The next successful owner pull deletes matching copies in the owner’s inbox. Your background jobs and CAIX’s local data are removed after the server confirms. Published aggregates stay. If the inbox is unavailable, retry `caix leave` later using the same installation.

`caix uninstall` removes local setup without contacting the inbox. For a previously enrolled installation it clears pending uploads and enrollment. The default installation keeps its numeric history and key on local uninstall. Use `leave` first if you want the inbox and owner copies erased. You can delete the program files after either command. Provider logs remain in place.

| Action | macOS or Linux | Windows PowerShell |
| --- | --- | --- |
| Leave | `~/.local/bin/caix leave` | `& "$env:LOCALAPPDATA\Programs\caix\caix.exe" leave` |
| Uninstall locally | `~/.local/bin/caix uninstall` | `& "$env:LOCALAPPDATA\Programs\caix\caix.exe" uninstall` |

If you have already uninstalled or lost your signing key, give the maintainer your installation fingerprint so they can locate the records. Manual `caix export --consent` writes a separate signed file on your device. You decide where to share it and can ask the recipient to delete their copy.
