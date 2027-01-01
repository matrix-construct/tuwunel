# Tuwunel 2.1.2

January 2, 2027

**Tuwunel now [supports](https://matrix-construct.github.io/tuwunel/development/compliance/spec.html) Matrix [Specification 1.20](https://spec.matrix.org/v1.20/).** Thank you to everyone who supported and contributed to another successful milestone in communication standards by assisting with the specification's publication and implementation.

### Compliance Enhancements

- Once you leave a room, the members' history you can read stays the same: a new invitation takes none of it away, and a later ban adds nothing to it. This holds for rooms left from now on. Thank you @basnijholt for showing the problem in (#731). Bots asking for a single state event they may not see now get 403, not 404 (MSC4222; a9ef01e8de, 89a120c383, 4eb8fd2ccd).

- People no longer receive edits they are not allowed to see on servers that attach edits to messages. Room history carries the latest visible edit it finds, now with the room ID needed to decrypt it. Bundled references are checked too. Both settings are off by default. @basnijholt contributed the edit check in (#707) (MSC2675, MSC3267, MSC3440, MSC3856, MSC3925; 9ccb671f14, f011483176, 9a59dc6fe6).

- Apps and bots that switch off typing notices, read receipts, account data or presence in their sync filter now really stop getting them. Sliding sync also stops showing who is typing or reading in rooms you have left, thanks to @basnijholt, who brought that to light in (#730) (MSC4508, MSC4551; dff425f604, 12d4dc6d2d, 18ddd00be7).

- When someone's deletion of their own message reaches your server first, the message now arrives already deleted. A deletion fetched late also applies to a message already shown. Those lost before the upgrade stay lost (MSC1659; 457c63157a, b730f3e27d).

- Jumping to an old date no longer cuts off the messages between then and now. A far jump may now land well after the date you picked, and rooms already cut off stay that way. Version 12 rooms scroll back to their creation, and other members' servers are asked when the usual ones cannot be (a17c3c5389, 3d6a4a04ad, 958954ce35).

- Browsing a space now lists its rooms in the order the space sets, even across pages. Rooms you may read are no longer left out, and removed ones drop out. By default old listings can linger up to 18 hours unless you run `!admin server clear-caches`. A restricted room whose rule names no room now shows only to members and invitees, unless its history is public (da802772ba, 85c2649d47, ec9d9845ae, d0bb71994b, ac36f7d72a).

- Bridges now see each invitation from another server as a new one, where they could discard later ones as repeats. Declining a fresh invitation to a room you once left now tells the inviter. Invites with a bad signature or format are refused, and accepting one can try up to ten of the servers it names (MSC4125, MSC4311; 7277a9519a, 06f3370452, 3e3c4197d6, 09cb1db8ad, 6e23db68a2).

- People already in a call are less likely to be missing from its participant list. It helps calls using sticky events (MSC4354, MSC4480) when your server first sees a caller in older history. The Matrix 1.20 names work too. A duration over an hour is now signed as asked, which Rust SDK clients do not accept, so request between one millisecond and an hour (1f7b005a8e, 9f718114b9, 11635b956e).

- A room whose server access list allows nobody is now really closed to other servers. Redacting the list from another server closes the room too. A list set here must allow your own server; to close a room, allow only yours. With `delete_after_leave`, Tuwunel now tries to tell other servers when the last person leaves (b72268fa9d, ae33400a1b, c6da981038, c3ae761a86).

- Tuwunel can now reach servers whose proxies insist on the exact name they publish. If your own proxy matches the whole `Host` header, let it accept your server name, or the name you delegate to, both with and without a port, and serve the delegation file with status 200. Delegations are checked again when their cache headers say, from 5 minutes to 48 hours, and a room address on an unreachable server fails clearly within 15 seconds (MSC1708; 215a144fa8, 084ec6dc58, 5d96736035, 9916c4ea0b).

- Scripts must now send both `msgtype` and `body`, or the message is refused. FluffyChat can show "Could not be sent" for the same reason when you forward a sticker or poll into an unencrypted room. A reply in a thread whose first message never arrived no longer looks failed. Room admins can replace a broken name or topic, and power levels written as text, like `"50"`, no longer block an upgrade (f3b5c066b2, bcc6b1913d, bd56379916, ca9c286721).

- New passwords now need at least eight characters. That covers sign-ups, changes and email resets (`authentication.password_min_length`, `0` turns it off), but not existing or administrator-set ones. With password login off, people can no longer change their own password, and apps can hide actions an account cannot use (fef4280578, 4a67c44d33).

- Administrators now receive reports about people on other servers and about rooms no local user is in. Expect more during invite spam. Long reasons are cut short instead of refused, and a script reporting a room must now send `reason`, even if empty (MSC4277; 79cefcb433, e324b93d4a, 98b6ecd924).

### New Features & Enhancements

- **Replying in a thread or fixing a typo no longer has to mark the whole room as read.** Two new `[global.push]` settings default to `true`, so sending works as before until one is turned off. With `send_clears_threads = false`, a message clears only the timeline or thread it was written in. With `send_clears_on_every_event = false`, reactions, edits, redactions and most state changes mark nothing as read, a departure from the Matrix specification. An app that marks only the main timeline as read no longer marks thread replies too. Warm thanks to @csd-oss, who contributed the thread setting in (#777) for their own (#776) and raised the second in (#783) (MSC3771, MSC3773; a1bd8d1fa9, 9a9e88c1dd, 5521dfda45).

- **An operator can now stop any app from resetting a chosen user's identity in encrypted chats.** List full user IDs in `cross_signing_protected_users` under `[global.encryption]` (empty by default) once they have set encryption up. Update their apps first, as some delete the key backup before asking and a refusal cannot restore it. To allow a wanted reset, remove the ID and reload. Raised by @jsmarble in (#756), which stays open for protecting backups and secret storage (f05ff5d0b9).

- **Accounts you import from Synapse or Matrix Authentication Service (MAS) with your own tool can keep their passwords and stay signed in.** Tuwunel ships no importer. If bcrypt passwords used a Synapse pepper or a MAS secret, put it in `authentication.imported_bcrypt_pepper`. MAS passwords hashed with Argon2 and a secret need `authentication.imported_argon2_secret`, and your tool must mark them with `keyid`. Imported refresh tokens now work too; those of MAS OAuth sessions need Tuwunel's built-in OAuth server, off by default. All three are @Hexay's work, in (#766), (#782) and (#780) (3c2ae697c0, ef58c4edc7, 54595ddd9b).

- Element Web can now send newcomers straight to your identity provider's sign-up form, if you allow it. Set `forward_action_prompt = true` (default `false`) on your default provider, which must support `prompt=create`, with `native_auth` off. Servers on the built-in OAuth server that already set it for SSO redirects get this at once. Graciously added by @maranda in (#775) (MSC2964; 68a4cd18b8, d60839cce6).

- People can now sign in with the email address on their account instead of their username, in apps that offer it. With `native_auth` on, once you next sign in through the built-in login page, you confirm an encryption identity reset on your account page instead of typing your password into the app (MSC4312; 24a36d8950, 97e123a3d0).

- Server administrators can now delete local users' messages in any room they have joined themselves, without being moderators there, as long as the room lets them delete their own. Element Web still hides Remove for this. And `!admin users reactivate` brings a deactivated account back without setting a password (ddaad1fff6, 4fcd59273b).

### Bug Fixes

- Very old rooms (versions 1 and 2) imported from Synapse show their history again, and other servers accept what people write there. This covers rooms a server already has. Tuwunel still cannot create one, or join one through another server, so (#12), opened by @dupondje, stays open, and rooms an old release created here may still fail to reach other servers. Going back to an earlier release hides what these rooms stored after the upgrade, though nothing is erased. @Hexay shipped this in (#781) (693d8fbede, 5ff4fe72b7).

- New previews of phone photos no longer show them sideways or upside down. Older previews stay as they are, so re-upload a lopsided avatar. @az4521 reported this in (#757) and @lumpenop fixed it in (#761); thank you both (2ba1f1c727).

- Administrators can now move one single sign-on link to the right account without removing that account's other links. Forcing `query oauth associate` used to remove them all; now it unlinks only the identity whose `sub` you give. To clear an account, force `query oauth delete` with its user ID. @Jojonintendo reported a link that outlived its deactivated account in (#758) (57da2cb2bb).

- Signing in with only a device code, as the Matrix Rust SDK can, no longer fails when the app registers itself with your server. Such apps need no made-up callback address, even where redirect hosts are restricted, and you still approve each device. Tip of the hat to @Curious-r, who reported (#764) and (#765) (MSC2966; 4554d34404, d7ccb238ab).

- An email address moved to another account through the admin API no longer stays listed on the old one. Clear older duplicates with `!admin users del-email` on the stale account. With appreciation to @grinapo for reporting (#768) (11892e01b6).

- Failures to reach other servers drop off the admin's destinations list after 72 hours. A long enough gap also stops old failures from stretching the next retries, and a client looking up a mistyped server name adds none. @grinapo reported this too (#769) (c0f10ad1fe, 3cb27d4da1, 57342ab0ff).

- Bridge registrations now reload with the rest of your configuration, from the config file or a YAML folder, where changing one used to need a restart. If one entry is broken, a reload keeps all the old ones. A bridge that keeps its ID keeps its queue, even at a new URL, and a full reload releases room events held after a failed load. Thanks to @villetacore for (#763), to @MisterRager, who opened (#345), and to @maximilize for confirming the cause (e3959eff80, f354bb6ed6).

- The account page's session list now fits a phone, long device IDs included, as do device and email pages. Credit to @The-Glassy for reporting (#774) (97fd0dcb40, 4d04175fd5).

- Servers with a small database cache can stop rereading the same large index from disk on every lookup. One on 2.1.1 reported 1.77 TB of disk reads in 6.5 hours against a 2.4 GB database; cache slices are now at least 4 MiB where possible (#778) (c2987d6b1c).

- Giving a room an address now requires being in it. Server admins and bridges are exempt, but a bot with an ordinary account must join first. Thanks to @Morro888 for the report. Overlapping requests no longer overwrite an address, and a room upgrade leaves the right to remove it with whoever added it. Addresses over 255 bytes are refused, existing ones included; remove those with `!admin rooms alias remove` (13bdf0b42c, 3aff650d2b, 2e0af5aacb, b602514bbe).

- Two people registering the same name at once can no longer overwrite each other's account, and two signing up together no longer both become the first administrator. @Morro888 reported both; thank you. The standard Matrix calls to lock or suspend an account now also work on most guests and bridge users, who have no password (MSC4323; 60291fc860, db665d767c, 9c111c2b31).

- A script that signs in through LDAP on every run can now be told to wait, even with the right password. By default five quick sign-ins pass, then about one every 5.5 minutes, so reuse the session or raise `per_second` under `[global.rate_limiting.login.account]`. Every rate limit now says how long to wait. Email requests count clients as password sign-in does, so behind a proxy set `http.ip_source` to the option for the header it sends, and restart. Credit to @Morro888 for the LDAP and email reports (1011e4ac8f, 9acd8d9667, 8fe77038ae).

- Joining a room can now succeed when another server signs with several keys and Tuwunel can verify only one of them. Federation requests signed with a key known to be retired now get 403. An event failing its content hash must also carry the signatures its redacted form needs, as @Av7danger's report on invites showed (5f59ee060d, ee3cd0e67e, e48410d004).

- People are less likely to be missing from the member list of a room your server has just joined. Releases 2.1.0 and 2.1.1 could drop them; one room was missing 33 memberships. Damaged lists are not rebuilt, but a room that refused joins after an old knock may now let you in (MSC3706; 87e49c4ca4, fb5540dffa, dc84eaed84).

- One broken message no longer holds up everything else your server is sending to another server. A queued item that cannot be signed is now skipped, and may be lost, so nobody has to clear a queue. A new event nested too deeply to send is refused (30c2e6e137, 53fe227b59, bfe2e87b2d).

- Element Web now waits if you submit the new password before opening the emailed reset link. When a mail never went out, asking again resends it, for requests first made after the upgrade. A locked account's password can no longer be reset by email (e338ddb4ee, 5fdb20f0d2, 0dbbf7ca56).

- Element Web now shows the encryption switch locked on for new private rooms where your server requires it, instead of one you can flip to no effect (baad921616).

- A blocked username can no longer be taken by typing it with capitals. For ordinary sign-ups, rules in `forbidden_usernames` now see only the lowercase name, so before upgrading change any that need capitals or a full user ID: `^Admin$` becomes `^admin$`. Apps can open browser pages for the token and terms steps, and scripts must take sign-up steps in order. If a token file turns blank or unreadable, sign-ups keep asking for a token instead of opening to all, and a closed server refuses token and email checks too (7341c589d4, de2f8e44a9, 04776755be, f2a320a2c9, 0c37ffed1e).

- Cancelling a sign-in on the approval screen now offers a link back to the app, which tells it you cancelled. With several providers and none marked default, a general SSO link now offers a choice. Two things can break: apps asking for no Matrix API access are refused, and a provider whose tokens and discovery document spell its issuer differently by a trailing slash stops signing people in until fixed there (b373442638, 3ede133e63, e945375614, 4482a7d91f).

- Two programs sharing an account and device ID no longer both stay signed in: the newer sign-in ends the older. A bot still sending a dead token can sign in again, and `/refresh` answers a dead token with 401 so apps sign out. Bridges logging in one of their own users who does not exist get 403, and JWT tokens dated over a minute ahead or naming another server's user are refused (b050b1d720, 4424fe99f2, e9c607e7e3, af5f1d7335, ae94b42648).

- People you verified on other servers stay verified when their server announces the same keys again. Guests receive room keys from other servers, an app's overlapping retry sends a device message once, other servers stop getting device IDs as device names, and a failed read of a room-key backup gives an error instead of an empty backup (6f4ad91572, 5bdd5b579c, f0f92e0fda, 8f16f9e81f, eca52bfa86).

- Accounts created through JWT login, MAS or the admin API can mute a room right away. Old display-name mention rules stop firing, busy status survives a second device coming online (sent as `org.matrix.msc3026.busy`), and marking as read no longer removes the marker of someone whose ID ends with yours (MSC4210, MSC3026, MSC3771; 50d0e0e0b0, 3874e29854, 4256639d13, 2080b79418).

- Scrolling back in a room shared with other servers, an old name or picture change no longer reads as that person joining again, in history fetched from now on. Members with a broken name or picture stay in member lists, unnamed chats can show whom you invited under classic sync, and fetching by ID an old event the timeline never held now returns 404 (227f4b0021, 55c30bcada, 25ccb86396, 2e8261a2d2).

- Searching for someone's exact username now lists them first. The newest server notice message is pinned, and a missing name or picture on someone else's profile returns 404. Scripts: a directory update lacking `visibility` now publishes the room, and deleting a pusher takes `"kind": null` (MSC4133; b0b7229a06, 317b1ef35a, daf9bee03e, bfe08796d2).

- Files uploaded from now on keep names like `Report 10:30?.pdf` when downloaded. Small previews can show a whole wide picture, and one naming no method is now scaled, not cropped. A file still uploading says so instead of seeming missing, abandoned uploads stop blocking new ones once expired, and when disk space runs low other servers' files are served without being kept (3126d5033e, cca28c4ada, 84628cc106, e8bbad9043, 93e3b177c3).

- A script that sends a save with no body can no longer wipe settings by accident. Account data must now be a JSON object, timeouts and stalled uploads answer 504 with a readable error, and a scheduled join no longer enters a room the server has since banned, unless a server admin made it (MSC4140; ce8575c1e6, de4f7991f0, 973b4df905, 46867b949c).

- Inviting an IRC or Slack user can now prompt the bridge to create an account for them. New messages no longer cut short the wait before an offline bridge is tried again. Third-party lookups that find nothing now answer 404, which scripts must read as no match, and bridges with `receive_ephemeral` on now get their users' private read receipts, so narrow broad user rules (253b4c84ad, 2b332f2675, 922f258a7c, 91ba1d1e6b).

- Sign-in provider changes now take effect on reload, without a restart. Mail is the reverse: a reload that changes the SMTP relay or sender is refused whole, other edits included, until you restart. Regenerating the config also handles providers written as named tables (83e7ad04c5, 6e5d84a57b, f7bbadd36e).

- If Tuwunel cannot read its signing key at startup, it now stops and keeps the key instead of making a new one. Before a read-only check of an upgraded database, start 2.1.2 normally once and stop it again; the check now refuses a database naming another server. A media import that found none of its files retries next start. Unusual spaces in size settings, such as non-breaking ones, and non-ASCII preview headers now stop startup (3522d97df9, 1317f8afbb, ef9a427289, b6b3f82c8f).

- On an x86_64 processor or virtual machine that lacks instructions the build needs, Tuwunel now stops at launch and names the ones it finds missing. Switch to the same release's `x86_64-v1` build, also if it exits with code 132 and no message. After a failed storage or bridge check at boot, `!admin server restart` now works, but the exit status no longer reports the failure, so watch the log (92719a0400, 10212c0c23).

- Tuwunel's package page on GitHub no longer fills up with attestation tags. Only Docker Hub's multi-platform image still has its proof of origin in the registry, so a check that reads any other image's proof there must ask GitHub instead. The default commands in [Verifying Releases](https://matrix-construct.github.io/tuwunel/deploying/verifying.html) work as before. Debian packages are now xz-compressed (f1866d7938, 310fc08243).

- Examples in the calling, Caddy and Docker guides are corrected (ccab9547c5, ead2706f8c, 41c8f4cedd).
