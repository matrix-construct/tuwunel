# Tuwunel 2.1.1

December 15, 2026

> [!NOTE]
> Before upgrading, note the following:
>
> - **Native LiveKit no longer lets callers from other servers send audio and video by default (MSC4595).** They can still see and hear the call, but nobody sees or hears them **until you list their server** in `remote_publish_servers` under `[global.livekit]`. Use `['.*']` to keep the 2.1.0 behavior. Your own users are unaffected. lk-jwt-service has its own setting, `LIVEKIT_REMOTE_CAN_PUBLISH_HOMESERVERS`, and made the same change in 0.11.0. [Native Mode](https://matrix-construct.github.io/tuwunel/calls/matrix_rtc/native.html) has examples.

### New Features & Enhancements

- **Web Push (MSC4174)** brings notifications to your browser straight from Tuwunel, with no push gateway. Suggested by @p1gp1g in (#223). Sable-next in a browser registers with Tuwunel directly, confirms the test push itself and sends `append: true`, so several accounts can share one browser. Back up the database's VAPID key: if it is lost or replaced, every client must subscribe again. A Web Push registration carried over in a migrated database stays idle until its client registers again and confirms the test push; HTTP gateway registrations keep their gateway until the client switches. Nothing to configure (3b7831aa05, 2eccee6199).

- **Synapse-antispam hooks** let Meowlnir and Draupnir stop unwanted invites and joins before they happen. Add a `[global.antispam.<ID>]` table with `base_url` and `authorization`; the IDs `meowlnir` and `draupnir` pick those bots' defaults, and Meowlnir also needs `management_room` unless `base_url` is its full callback path. By default an incoming invite must pass Meowlnir and then Draupnir, only Draupnir checks invites your own users send, and local admins are exempt. Checks on messages, room creation, listing and login are opt-in through `enabled_callbacks`, and `check_all_joins` (default `false`) vets every join. A bot that does not answer within `timeout` (10 seconds) blocks the invites it checks but lets ordinary joins through. 2.1.0 warned about `global.antispam` and ignored it, so an old entry for a retired bot now takes effect and can stop invites; remove it before upgrading. See [Antispam Bot Callbacks](https://matrix-construct.github.io/tuwunel/moderation/antispam.html) (912482bab3, 4d27105100).

- **Changing your name or photo at your sign-in provider now updates your Matrix profile the next time you sign in.** Thank you @moj02090 for asking in (#755) and for two rounds of testing against Authentik. It applies to existing providers: `update_displayname` and `update_avatar` on each `[[global.identity_provider]]` default to `"if_matching"`, which refreshes a field only while it still matches what the provider last supplied, so a name or photo set in Matrix stays. Set both to `"never"` to keep the old import-at-registration behavior. The first sign-in after upgrading can fill an empty photo (c622c35f96, bc421d98b6).

- **You can now check which Tuwunel build produced a download or container image.** From 2.1.1 the release workflows attach signed Sigstore attestations to each file listed in `SHA256SUMS`, each platform image and the multi-platform tags on GHCR and Docker Hub. The signed tag and checksums already existed in 2.1.0. Releases now stay in draft while assets are prepared, so a mirror should wait for the published release. Raised by @LordKalEl in (#691); [Verifying Releases](https://matrix-construct.github.io/tuwunel/deploying/verifying.html) has the commands (c562534f26, ba796cf11b).

- People returning to your own web client can now skip clicking Continue on every sign-in, a change graciously contributed by @erikvanzijst in (#749). List its host in `approved_redirect_hosts` under `[global.authentication.oidc]` (default `[]`), for example `["matrix.example.com"]` for Element Web served there. Other clients can still register and still get the prompt; before, waiving it meant locking unlisted clients out with `registration_allowed_redirect_hosts`. Legacy SSO reads the list too, so list only hosts you fully control (2db0dc545c).

- Operators can limit other servers' device and key queries to users they share a room with (MSC4263), with appreciation to @justin13888 for asking in (#742). Set `limit_inbound_federation_key_queries_to_shared_rooms = true` under `[global.encryption]` (default `false`) and a server sharing no room or invitation with a user gets the same empty answer as for an unknown account. Clients fetching keys before inviting someone to an encrypted chat can come back empty (d0fc95bdcc).

- FreeBSD operators can run Tuwunel in a jail from a ready-made OCI image with Podman; the guide now links [daemonless](https://daemonless.io/images/tuwunel/)'s FreeBSD-native build. Opened by @joh-ku in (#743), who also added the link in (#744). The image is maintained apart from Tuwunel releases.

- A bridge can replace a person's whole profile, name, picture and other fields, in one request (MSC4437). `PUT /_matrix/client/v3/profile/{userId}` is open to the user and to an appservice inside its namespace, not to guests; the unstable `com.beeper.msc4437` path works too. Fields left out are deleted, `{}` clears an editable profile, and one invalid field rejects everything, so send every field to keep. A joined room gets one membership update when name and picture change together (85ca793501).

- Release binaries are smaller: compiling shared service code once cut about 17 MB from the code section of one build, and most API handlers share routing code (67b57fc43d).

- The guides now cover starting after a full disk, a container's database path on the host, list settings from the environment, and MatrixRTC and Cinny calls.

### Bug Fixes

- Users of an identity provider whose ID tokens fail the new checks are now turned away at sign-in, accounts linked earlier included. Reported by @binski-inc, with thanks. The token must match the issuer, client, requested nonce and expiry, so a provider that always omits the nonce fails every sign-in; correct the provider, or set `check_id_token = false` for it alone. A provider with `discovery = false` now uses its configured endpoints (daed0ece73, 2210bff5da).

- If you set `well_known.livekit_url`, it must now be a full HTTPS URL, or Tuwunel will not start. An empty `livekit_url = ""` line no longer passes. @jrl-oss reported in (#689) that Element on the web sent a bare hostname's call-token request to the site hosting the client; shipped by @boevoigoogleplex in (#745). Remove an unused value or give the whole URL, such as `https://matrix-rtc.example.com` (afffa2e895).

- An admin's approval to link a sign-in to an existing account now works for one sign-in and expires after 24 hours. Tip of the hat to @basnijholt for reporting it. Run `!admin query oauth associate` close to the person's first sign-in: an approval entered on Friday no longer links someone who first signs in on Monday (ad7fe9ad52).

- Operators with a mail relay on port 587 now get a startup warning when `smtp.connection_uri` would send the password over plain SMTP; add `tls=required` for STARTTLS. @elpozewaunig reported failing notification email in (#750) and confirmed that fixes it; thank you! The mail library update also makes startup refuse a URI with an unencoded `#` (write `%23`) or any query setting other than a single `tls` (cf32f1a5e4, eb7f3d05e9).

- Someone who has left a room can no longer delete its aliases on the strength of the power level they held there. Credit to @basnijholt for (#717). They are refused until they rejoin, while the alias's creator and server admins can still remove it without joining (f825b28648).

- A server read error no longer makes your client believe its room-key backup is gone and stop backing up. Courtesy of @changl, who reported it in (#752) and fixed it in (#753). Only a missing version answers 404 `M_NOT_FOUND`; an unreadable one is a server error the client can retry (8dd18b9e70).

- Sending to a room this server does not know now gets 403 `M_FORBIDDEN` instead of a 500 that clients retry as a server failure. Thank you @martinezrafael for reporting it in (#747). Another server's join, knock or leave attempt at a room purged meanwhile gets 404 (b515f26c0d, 1ce9879537).

- Source builds now work with Rust 1.91.1, the compiler Ubuntu 22.04 packages as `rustc-1.91`; 2.1.0 needed 1.95.0. With appreciation to @afiskon for reporting it in (#679). The `.deb` still needs glibc 2.39 or newer, which 22.04 lacks; there, use the container or a static binary (1529576f18).

- Operators on a logging build can now trace an unreadable leave request from another server to its sender, room and event ID. Graciously contributed by @boevoigoogleplex in (#746). The default release build does not show the warning (14995133ac).

- People whose full Matrix ID starts with two @ signs can sign in with their password again, such as `@@historical:example.org` (2b1ee37e31).

- A database read error no longer lets Tuwunel restart its counter at zero or number a room, event or state key twice. A server that cannot read its saved counter stops at startup with `initialize global counter`; look at the database before restarting (84f0e8a8ed, 14499a865f, f0d34ea82e, 3bd62cbd77).

- After a crash or power loss, a room's member list and its history agree again about who joined. Each event now commits together with its room state, membership changes, read position and notifications, so an interrupted write cannot leave a new topic in the timeline while the room still shows the old one. Retrying a send after a lost answer returns the original event ID, not a second message (94cdd7ba3d, 5bdd7b6a0b, 2b3539c1ee).

- A message saved just before a restart is now made searchable and handed to other servers and bridges once Tuwunel is back. Push alerts and bridge messages that 2.1.0 left queued also go out on the first start after upgrading. If a bridge registration fails to load, matching events wait for a start that succeeds; a reload does not release them (e982d5637f, bbd3aae336, 0742f2de48).

- Callers from other servers who send audio and video through your native LiveKit server are now receive-only unless you list their server (MSC4595). Add a pattern such as `remote_publish_servers = ['^friends\.example\.org$']` under `[global.livekit]` (default empty), or `['.*']` for the 2.1.0 behavior. Local users are unchanged, and an external lk-jwt-service issues its own tokens (8245c066c3).

- Source builds no longer stop on a compiler recursion error in the room join code that 2.1.0 introduced. Sincere apologies to anyone it caught (b0da749477, 7b5e4ffa8c).

- A browser shared by two accounts can now notify only the last one that registered. A push registration without `append: true` replaces other accounts' registrations for the same key, app and kind; clients such as Sable-next send `append: true` to keep both. Signing out everywhere or deactivating an account now removes its registrations too (4d264913d4, 78519d69c6).

- People signing in through legacy SSO now click Continue before returning to a web client on the homeserver's own site, unless you list its host in `approved_redirect_hosts`. Only the server's own sign-in pages skip the prompt on their own, and the return URL now carries a single fresh `loginToken` (1fc6e5eb55, 91a2e1efff).

- An email address the provider marks unverified can no longer link a new sign-in to an existing account. An admin's email approval is kept and sign-in stops, and automatic matching can create a separate account instead. Have the user verify the address, or approve the provider's stable `sub`; a provider set `trusted = true` can still link when it omits `email_verified` (b82935a7b2, f00e9591bb).

- The browser's approval page now asks to continue signing in to the named app, with Continue and Cancel, and the session details page shows braces in a device name such as `Laptop {id}` as typed (cc0ae0e153, 5f84794d6f). Anyone mid sign-in when the server upgrades may need to start again, since a login token now works only at the page it was issued for (c9332b5b5c). Sign-in cookies are now cleared with `Secure` too (da22a5786c).

- When registration is closed, a client checking whether a username is free now gets the same 403 `M_FORBIDDEN` for every name (1d3de032d8). A password tried on an account that signs in another way now gets "Invalid username or password" and counts against the failed-login limit like a typo, on `/login` and the built-in page alike (0ed61e3d2e).

- Some JWT sign-in tokens and LiveKit webhook requests that used to pass are now refused: an unsupported `crit` header, a false or non-boolean `b64`, or an audience that is not a string or list. JWT login gets 403 and the webhook 401 until the signer issues compatible tokens (c62d0f07f6). Native LiveKit tokens also allow data publishing exactly when they allow media (MSC4576, 3f6f495012).

- The newer QR sign-in (MSC4388) now gives a fixed time to approve the login, ten minutes by default (`session_ttl`), counted from its start. A session takes 100 sends; the 101st is refused with 404 `M_NOT_FOUND` and ends it, so start a fresh QR sign-in if approval runs long (d96fea993a).

- Ending a session in Matrix Authentication Service (MAS) no longer signs you out of other clients whose sessions Tuwunel issued, such as a phone MAS leaves off its device list (a9ac7b62e4). An unreadable stored dehydrated device now returns a server error (5a01569582).

- A moderator who has left a room can no longer list it in the public directory or take it out until they rejoin (3e2e27cef5). Restricted rooms check that a person qualifies when they join, even for a join scheduled earlier (20081594ee). A suspended user can reply in an invite-only room shared only with server admins, and changing their account email returns 403 (MSC3823, 68f189e81f, 7782a6a89b).

- A message redacted before your server received it now arrives with its text already gone, backfill included, and a removal sent by another user on the original sender's server takes effect (MSC1659, a5bbddcfa3, f60ed2c699).

- Old-format invites from other servers now carry only `type`, `state_key`, `sender` and `content` for each room detail, and a version 12 invite without a usable create event is refused (MSC4311, 8e0ba699cc). A join or knock that leaves `origin` out is accepted (c94a0db133). Looking up a remote alias answers 403 for a blocked server, 404 for a missing alias and 502 for an unusable reply, not 500 (cd3e3ef5da, d68c609721).

- When you send from your phone, your other devices no longer receive its `transaction_id` with the event (MSC3970, 7e621be41a). A client that reuses a transaction ID for a different type of to-device message now has both delivered; retrying a send that succeeded before the upgrade can deliver it once more (c689582c34).

- Paging history in the other direction no longer skips the message at the turning point (MSC4492); a backward token saved before the upgrade can repeat one event once (20b000cf6e). A malformed `from` on threads and relations now answers 400 `M_INVALID_PARAM`, not 500 (MSC3856, 15efaaf031).

- A client reading room state from the end of a sync (MSC4222) now sees its own join (49187b3377), and an invitation from someone you ignore stays hidden even when your user ID is JSON-escaped in it (6f37f46aef). `/versions` stops advertising the unstable `org.matrix.msc3773` flag, so clients should check for Matrix v1.4 (MSC3773, 3f859e2f2f).

- Retrying a fallback key upload no longer makes a used key look fresh (MSC2732, MSC4543, f6209c3329, 17825df667). Saving a sync filter can no longer overwrite one the account already uses (241978c485). Only the sender sees an event's stable `delay_id` (MSC4140, fb5d69a147), and an event of exactly 65,536 bytes passes the size check (f9c982243b).

- You can run an offline integrity check in read-only mode without also turning off migrations, and an unreachable S3 or Google Cloud Storage bucket no longer makes a maintenance run exit with an error (9cd8a91184, 00325bdbde).

- Admin commands that run from SIGUSR2 or at startup now log whether they worked, at INFO or ERROR, in packaged services instead of writing to stdout (064bae5795). A full admin queue refuses the extra command with a logged warning instead of stalling the room (e67b68eaa5).

- A restart no longer hangs on one kind of damaged write-ahead log record, and closing a log after a partial write no longer cuts off later data (RocksDB 11.14.0, 20b11fa78f). Recovery can still lose writes after a failed log write.

- Names and avatars now come along when you import a Conduit database, read from its `userid_profile` table, leaving alone any profile cleared or erased here (36e03b15f8, 947a51f758). Startup now refuses a database that records migration steps this build does not know (bcabf58e4b). An imported lock or suspension you lifted may need lifting once more after upgrading, since imports now copy them once (7459bf826a).

- People whose private read position got stuck after an import can mark newer messages read again (1d681984eb). The first start with migrations on also moves a thread receipt saved without its thread, so a room-wide read leaves it alone (3e95fd15fc), and restores the previous topic and its setter on an imported topic change (c1cc275226). The integrity check also keeps room state a saved sliding sync connection still needs (675c61b97c).
