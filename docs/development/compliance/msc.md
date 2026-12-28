# Tuwunel MSC Implementation Status

## Columns

- **Inv**: inventory status (matrix-spec-proposals state). One of
  `merged`, `open`, `closed`, `unknown`.
- **Status**: ✅ `yes` / 🟨 `partial` / 🟥 `no` / ⬛ `n/a` /
  ❔ `?` (never assessed; a question not yet asked, which is
  not the same claim as `no`),
  followed by a confidence glyph (● high / ◐ med / ○ low /
  · unknown) that reflects confidence in the assessment, not
  in the implementation.
- **Impl**: two percentages, `correct/impl`, e.g. `70/80`.
  - **correct**: the share Tuwunel adheres to correctly.
  - **impl**: the share with any code path attempting adherence,
    so `correct` never exceeds `impl`. Either may be `?`.
  - **denominator**: the MSC's homeserver-applicable scope, the
    requirements a homeserver itself must satisfy.
  - **requirement**: any requirement-shaped statement, not just
    MUST/SHOULD. Proposals are loosely normative, so "the server
    returns X" and "this field is added to Y" both count.
- ⚙️ in the Status cell: a default of Tuwunel turns off, or
  changes, something the MSC asks for. The note names the setting.
  A default never moves a score: the percentages say what the
  server does once that setting follows the MSC.
- 🤝 in the Status cell: doing what the MSC says would break
  software in use. The row is scored on what that software needs,
  and the note says what would break.
- **Spec**: the Matrix spec version that first published the MSC,
  in the [Spec compliance gaps](#spec-compliance-gaps) section
  only. `1.0` is the spec before `1.1`, when each API carried its
  own version. `next` is merged but in no release yet; the newest
  release is `1.20`. `none` was merged before `1.1` and has
  been in no release since.

## Counts

| ✅ `yes` | 🟨 `part` | 🟥 `no` | ⬛ `n/a` | total |
|---:|---:|---:|---:|---:|
| 322 | 54 | 438 | 316 | 1130 |

38 rows are marked ⚙️: a setting has to change from its
default before the server does all that the row scores.

### Status by inventory bucket

| Inv | yes | part | no | n/a | total |
|---|---|---|---|---|---|
| merged | 202 | 15 | 10 | 58 | 285 |
| open | 83 | 25 | 340 | 181 | 629 |
| closed | 37 | 14 | 88 | 77 | 216 |

## Merged

Sorted by MSC number, highest first. Out-of-scope rows are listed
in the [Out of scope](#out-of-scope) section.

| MSC | Status | Impl | Title | Note |
|---|---|---:|---|---|
| MSC4576 | ✅ ● | 100/100 | Only allow data publishing when also allowing audio/video publishing on LiveK... | Join grant writes canPublishData equal to canPublish |
| MSC4551 | 🟨 ● | 70/80 | Sliding Sync Extensions: Receipts | Older endpoint only; a new room brings all its receipts, not just recent ones |
| MSC4548 | 🟨 ◐ | 70/90 | Sliding Sync Extensions: Account data | Older endpoint only; enabling it late sends changes only, not all account data |
| MSC4543 | ✅ ● | 90/90 | Sliding Sync Extensions: End-to-end encryption | Older endpoint only; device updates leave out members of a new remote room |
| MSC4538 | ✅ ● | 90/90 | Sliding Sync Extensions: To-Device messages | Older endpoint only, no /v4/sync; a never-issued since token is not refused |
| MSC4508 | 🟨 ● | 70/90 | Sliding Sync Extensions: Common format and Typing | Older endpoint only; a room back in view does not show who is already typing |
| MSC4492 | ✅ ◐ | 100/100 | Clarify that pagination tokens are directionless | Tokens from sync, messages, relations and context work in both directions |
| MSC4458 | ✅ ● | 80/100 | Handling incoming JSON in the server-server API | Canonical parse before auth; -0 refused; bad transaction items verified as sent |
| MSC4452 | ✅ ● | 100/100 | Preview URL capabilities API | Stable m.preview_url and unstable alias from one gate; disabled routes 403 |
| MSC4437 | ✅ ● | 90/100 | Endpoint to replace entire profile | Whole-profile PUT on v3 and unstable paths; a stored invalid key blocks it |
| MSC4436 | ✅ ● | 100/100 | Make server ACLs case insensitive | Room server bans match names whatever their upper or lower case |
| MSC4423 | ✅ ● | 100/100 | Undefine order of room directory | Rooms are listed largest first, which the proposal still calls reasonable |
| MSC4402 | ✅ ◐ | 100/100 | Consistent redirects for .well-known-files | [→ MSC2499?] Global CORS layer covers any 30x; well-known client returns 200 ... |
| MSC4388 | ✅&nbsp;◐&nbsp;⚙️ | 90/100 | Secure out-of-band channel for sign in with QR | Works; a write through the older MSC4108 path prolongs a session's life ⚙️ `rendezvous.session_ttl` |
| MSC4380 | ✅ ● | 100/100 | Invite blocking | Blocked invites are refused, and hidden from sync |
| MSC4376 | ✅ ● | 100/100 | Remove /v1/send_join and /v1/send_leave | v1 send_join and v1 send_leave routes are not registered |
| MSC4356 | ✅ ● | 100/100 | Recently used emoji | global account-data passthrough (2026-06-22 ruling); m.recent_emoji round-trips |
| MSC4354 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | Sticky Events | Sticky events from a server whose clock is over 5 minutes fast can be missed ⚙️ `sending.startup_netburst` |
| MSC4341 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | Support for RFC 8628 Device Authorization Grant | Full device grant with refresh; polling too fast is told to slow down ⚙️ `authentication.access_token_ttl`, `authentication.refresh_token.reuse_grace` |
| MSC4335 | 🟥 ● | 0/0 | M_USER_LIMIT_EXCEEDED error code | M_USER_LIMIT_EXCEEDED error code not used |
| MSC4326 | ✅ ● | 100/100 | Device masquerading for appservices | Works. A bridge can act as any device one of its users already has. |
| MSC4323 | ✅ ◐ | 100/100 | User suspension &amp; locking endpoints | Works, but a bridge's deactivated users are not reported as unknown |
| MSC4319 | 🟨 ● | 50/50 | Room member events for invite and knock rooms in the `/sync` response | Invites show who sent them, but not the full invite event with its time |
| MSC4312 | ✅&nbsp;◐&nbsp;⚙️ | 90/100 | Resetting cross-signing keys in the OAuth world | Key reset works; a password sent with the first request is accepted too ⚙️ `authentication.oidc.native_auth` |
| MSC4311 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | Ensuring the create event is available on invites | Invites are checked in full; knocks still show details sent in the old form ⚙️ `federation.enforce_stripped_state_pdu_validation` |
| MSC4307 | ✅ ● | 100/100 | Validate that `auth_events` are in the correct room | auth_event room_id mismatch rejected |
| MSC4304 | ✅ ● | 100/100 | Room Version 12 | V12 stable and the default room version |
| MSC4297 | ✅ ● | 100/100 | State Resolution v2.1 | Both changes are in place and used by every version 12 room |
| MSC4291 | ✅ ● | 100/100 | Room IDs as hashes of the create event | v12 upgrade create event omits deprecated predecessor.event_id |
| MSC4289 | ✅ ● | 100/100 | Explicitly privilege room creators | Room v12 creator privilege; complement 22 pass, 0 fail across six named tests |
| MSC4287 | ✅ ● | 100/100 | Sharing key backup preference between clients | global account-data passthrough (2026-06-22 ruling); m.key_backup round-trips |
| MSC4284 | ✅ ● | 90/90 | Policy Servers | on by default: /sign incl. remote invites, verify, refetch, soft-fail |
| MSC4278 | ✅ ● | 100/100 | Media preview controls | Server's part is account data, global and per room. Clients do the hiding. |
| MSC4277 | ✅ ◐ | 100/100 | Harmonizing the reporting endpoints | The old score field is ignored; the optional anti-probing steps are not counted |
| MSC4267 | ✅ ● | 90/100 | Automatically forgetting rooms on leave | auto-forget on Leave/Ban; stable + unstable capability advertised |
| MSC4260 | ✅ ● | 90/90 | Reporting users (Client-Server API) | Any user can be reported, but guest accounts are not refused |
| MSC4254 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | Usage of [RFC7009] Token Revocation for Matrix client logout | Works. Revoking either token ends the session and removes the device. ⚙️ `authentication.oidc.native_auth` |
| MSC4239 | ✅ ● | 100/100 | Room version 11 as the default room version | default is V12, at or above the v11 the MSC suggests |
| MSC4225 | ✅ ● | 100/100 | Specification of an order in which one-time-keys should be issued | One-time keys are handed out in the order they were uploaded |
| MSC4222 | ✅ ● | 90/100 | Adding `state_after` to `/sync` | dialects honored; own join kept in state_after; legacy retry on bad boundary |
| MSC4213 | ✅ ● | 90/90 | Remove `server_name` parameter | join/knock use via; server_name still accepted via Ruma fallback |
| MSC4210 | ✅ ● | 100/100 | Remove legacy mentions | deprecated mention push rules removed at /pushrules read time |
| MSC4195 | ✅ ● | 90/100 | MatrixRTC Transport using LiveKit Backend | JWTs, fed, kicks, delegation, stable flag; no rate limit; remote publish opt-in |
| MSC4191 | ✅&nbsp;◐&nbsp;⚙️ | 90/100 | Account management for OAuth 2.0 API | All six actions work; profile page edits the name only, no contact details ⚙️ `authentication.oidc.native_auth` |
| MSC4190 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | Device management for application services | Bridges can create, rename and delete devices without signing in ⚙️ `io.element.msc4190` in the bridge's registration |
| MSC4189 | ✅ ◐ | 80/100 | Allowing guests to access uploaded media | guest tokens accepted on authenticated media routes |
| MSC4186 | 🟨&nbsp;●&nbsp;⚙️ | 70/90 | Simplified Sliding Sync | Older endpoint only, no /v4/sync; a raised timeline limit adds no older events ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.bundle_references` |
| MSC4183 | 🟥 ● | 0/0 | Additional Error Codes for submitToken endpoints | mixed MSC; the submit_url half is homeserver scope and we emit no submit_url |
| MSC4180 | ✅ ● | 100/100 | Add a stable flag to MSC3916 | stable feature flag for MSC3916 advertised |
| MSC4178 | ✅ ● | 100/100 | Error codes for requestToken | Both codes at 400. Phone numbers are always refused as unsupported |
| MSC4175 | ✅ ● | 100/100 | Profile field for user time zone | Users can set a time zone in their profile, and other servers can read it |
| MSC4170 | ✅ ◐ | 100/100 | 403 error responses for profile APIs | profile lookup unrestricted; MUST minimum satisfied |
| MSC4169 | ✅ ● | 90/100 | Backwards-compatible redaction sending using `/send` | Works in every version, delayed sends too. A malformed target is not refused |
| MSC4163 | ✅ ● | 100/100 | Make ACLs apply to EDUs | ACLs applied on receipt and typing EDUs |
| MSC4156 | ✅ ● | 100/100 | Migrate `server_name` to `via` | via parameter handled via Ruma |
| MSC4151 | ✅ ● | 100/100 | Reporting rooms (Client-Server API) | Any room can be reported; the answer never tells whether the room is known |
| MSC4143 | ✅ ● | 100/100 | MatrixRTC | Both transports paths, token or guest, ordered, typed; sticky rtc.member |
| MSC4140 | ✅ ● | 90/90 | Cancellable delayed events | A failed early send ends the event instead of keeping it. No send rate limit. |
| MSC4138 | ✅ ● | 100/100 | Update allowed HTTP methods in CORS responses | CORS METHODS list includes HEAD and PATCH; excludes CONNECT/TRACE |
| MSC4133 | ✅&nbsp;●&nbsp;⚙️&nbsp;🤝 | 90/100 | Extending User Profile API with Custom Key:Value Pairs | Unset own name: 200, or Element Classic iOS fails. Removed remote fields linger ⚙️ `profile.max_remote_fields` |
| MSC4127 | ✅ ● | 100/100 | Removal of query string auth | client tokens come from the Authorization header only; boot-tested |
| MSC4115 | ✅ ● | 80/90 | membership metadata on events | Added in encrypted rooms only, as allowed; missing in threads and searches |
| MSC4041 | ✅ ● | 100/100 | Use http header Retry-After to enable library-assisted retry handling | Every 429 this server raises names its wait in Retry-After, in whole seconds |
| MSC4040 | ✅ ● | 100/100 | Update SRV service name to IANA registration | Tuwunel queries _matrix-fed first then falls back to _matrix. |
| MSC4026 | ✅ ◐ | 80/90 | Allow /versions to optionally accept authentication | versions endpoint accepts optional auth via Ruma |
| MSC4025 | ✅ ● | 90/90 | Local user erasure requests | Messages are blanked for later joiners; room state the user set is not |
| MSC4010 | ✅ ● | 100/100 | Push rules and account data | Setting `m.push_rules` or `m.fully_read` gets a 405; both can still be read |
| MSC4009 | ✅ ● | 100/100 | Expanding the Matrix ID grammar to enable E.164 IDs | E.164 + character allowed via Ruma localpart validation |
| MSC3989 | ✅ ● | 100/100 | Redact `origin` property on events | V11 redaction drops origin via Ruma RedactionRules |
| MSC3987 | ✅ ● | 90/90 | Push actions clean-up | unknown push actions ignored as no-ops |
| MSC3981 | ✅ ● | 90/100 | `/relations` recursion | Follows 3 levels, but misses fetched history; no depth for `recurse=false` |
| MSC3980 | ✅ ● | 90/90 | Dotted Field Consistency | event_fields trim on /sync; dotted paths use the MSC3873 escape grammar |
| MSC3970 | ✅ ◐ | 90/100 | Scope transaction IDs to devices | Idempotent per device and path; echo device scoped, old events user scoped |
| MSC3967 | ✅ ● | 100/100 | Do not require UIA when first uploading cross signing keys | keys/device_signing/upload skips UIA when user has no existing cross-signing ... |
| MSC3966 | ✅ ● | 100/100 | `event_property_contains` push rule condition | event_property_contains supported via Ruma push conditions |
| MSC3958 | ✅ ● | 100/100 | Suppress notifications from message edits | SuppressEdits push rule provided via Ruma server_default ruleset |
| MSC3952 | ✅ ● | 100/100 | Intentional Mentions | Both mention rules are served and evaluated. The old text rules are gone. |
| MSC3943 | ✅ ● | 100/100 | Partial joins to nameless rooms should include heroes' memberships. | send_join partial-state response includes hero memberships and their auth chains |
| MSC3939 | ✅ ● | 90/100 | Account locking | Lock gates login, /refresh and OIDC sign-in; OAuth refresh grant still mints |
| MSC3938 | ✅ ● | 100/100 | Remove deprecated `keyId` parameters from `/keys` endpoints | only the keyless /key/v2/server is routed; no notary /query left to change |
| MSC3930 | ✅ ● | 100/100 | Polls push rules/notifications | Default poll push rules via ruma server_default; seeded at registration |
| MSC3925 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | m.replace aggregation with full event | Bundles the full newest edit; content is kept. Backfill gap is on MSC2676. ⚙️ `rooms.relations.bundle_edits` |
| MSC3916 | ✅&nbsp;●&nbsp;⚙️ | 90/90 | Authentication for media access, and new endpoint names | New endpoints work. The old ones still serve new uploads when turned on. ⚙️ `media.allow_legacy`, `media.request_legacy`, `media.freeze_legacy` |
| MSC3905 | ✅ ● | 100/100 | Application services should only be interested in local users | Only local users match a bridge's user patterns; remote users never do |
| MSC3904 | ✅ ● | 100/100 | Room version 10 as the default room version | default is V12, at or above the v10 the MSC suggests |
| MSC3882 | ✅ ● | 90/100 | Allow an existing session to sign in a new session | POST /login/get_token implemented with UIA |
| MSC3873 | ✅ ● | 100/100 | event_match dotted keys | dotted-key escape semantics handled in ruma flattened JSON |
| MSC3861 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | Next-generation auth for Matrix, based on OAuth 2.0/OIDC | All five core parts are served beside the legacy login. ⚙️ `authentication.oidc.native_auth` |
| MSC3860 | ✅ ◐ | 95/100 | Media Download Redirects | 307 to a presigned object-store URL on allow_redirect, if the operator opts in |
| MSC3856 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | Threads List API | Lists threads by latest reply; a made-up numeric page token is not refused ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.bundle_references` |
| MSC3828 | ✅ ● | 100/100 | Content Repository Cross Origin Resource Policy (CORP) Headers | media endpoints return Cross-Origin-Resource-Policy: cross-origin |
| MSC3827 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | Filtering of `/publicRooms` by room type | Rooms can be filtered by type, also over federation, and show their type ⚙️ `directory.rooms.allow_over_federation` |
| MSC3824 | ✅&nbsp;◐&nbsp;⚙️ | 90/100 | OAuth 2.0 API aware clients | Works with an outside login provider; built-in accounts have no SSO login. ⚙️ `authentication.login.oidc_aware_preferred`, `identity_provider.forward_action_prompt` |
| MSC3823 | ✅ ◐ | 100/100 | Account Suspension | Suspension gates; admin-channel messages via /send, not state or delayed fire |
| MSC3821 | ✅ ● | 90/100 | Update redaction rules, again | redact_in_place uses Ruma RedactionRules.V11 with keep third_party_invite.signed |
| MSC3820 | ✅ ● | 90/100 | Room Version 11 | v11 stable; redaction and auth rules dispatch via Ruma RoomVersionRules |
| MSC3818 | ✅ ● | 100/100 | Copy room type on upgrade | upgrade reuses old m.room.create content; type preserved by default |
| MSC3816 | ✅ ● | 90/100 | Clarify Thread Participation | Stays true after the user's only reply is redacted, if other replies remain |
| MSC3787 | ✅ ● | 100/100 | Allowing knocks to restricted rooms | Knock-restricted fully wired; remote re-knock reconciles the room server |
| MSC3786 | ✅ ● | 100/100 | Add a default push rule to ignore `m.room.server_acl` events | server_acl predefined push rule via Ruma defaults |
| MSC3773 | ✅ ● | 100/100 | Notifications for threads | Per-thread counts; unread_thread_notifications on filter opt-in; v1.4 |
| MSC3771 | 🟨 ● | 70/100 | Read receipts for threads | Threaded receipts work, but one on an older event clears newer unread counts |
| MSC3765 | ✅ ● | 90/100 | Rich text in room topics | reader prefers m.topic text/plain; topic text now indexed for search |
| MSC3758 | ✅ ● | 90/100 | Add `event_property_is` push rule condition kind | event_property_is dispatched via Ruma Ruleset::get_actions |
| MSC3743 | ✅ ● | 90/100 | Standardized error response for unknown endpoints | M_UNRECOGNIZED 404/405 fallback wired in router |
| MSC3715 | ✅ ● | 100/100 | Add a pagination direction parameter to `/relations` | `dir` on all three routes, newest first by default |
| MSC3706 | ✅ ● | 90/100 | Extensions to `/_matrix/federation/v2/send_join/{roomId}/{eventId}` for parti... | send_join supports omit_members, members_omitted, servers_in_room |
| MSC3667 | ✅ ● | 100/100 | Enforce integer power levels | integer_power_levels enforced via RoomVersionRules from V10+ |
| MSC3666 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | Bundled aggregations for server side search | Results carry relations; a search asking for 5 events of context gets none ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.bundle_references` |
| MSC3604 | ✅ ● | 100/100 | Room Version 10 | V10 supported; integer_power_levels and knock_restricted enforced |
| MSC3589 | ✅ ● | 100/100 | Room version 9 as a default | Default room version is V12, well past V9 |
| MSC3567 | ✅ ● | 100/100 | Allow requesting events from the start/end of the room history | from is optional; defaults to start/end based on dir |
| MSC3550 | ✅ ◐ | 100/100 | Add HTTP 403 to possible profile lookup responses | Can answer 403 to people who share no room with the user they look up |
| MSC3442 | ✅ ● | 100/100 | move the `prev_content` key to `unsigned` | prev_content placed under unsigned in created/appended PDUs |
| MSC3440 | ✅&nbsp;●&nbsp;⚙️ | 80/100 | MSC3440 Threading via `m.thread` relation | [→ MSC3856] Omits older history; a redacted reply still counts as taking part ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.edit_search_limit`, `rooms.relations.bundle_references`, `rooms.relations.thread_summary_search_limit`, `rooms.redaction.thread_latest_reply_search_limit` |
| MSC3419 | ✅ ○ | 100/100 | Guest State Events | no guest-specific gate on state-event send path; PL/auth_check applies unifor... |
| MSC3383 | ✅ ● | 100/100 | Include destination in X-Matrix Auth Header | Always names the destination; refuses a wrong one, accepts a missing one |
| MSC3375 | ✅ ● | 100/100 | Room Version 9 | room v9 stable; redaction keeps join_authorised_via_users_server |
| MSC3316 | ✅ ● | 100/100 | Proposal to add timestamp massaging to the spec | appservice ts honored on /send and /state |
| MSC3289 | ✅ ● | 100/100 | Room Version 8 | room v8 listed stable; restricted join rule auth implemented |
| MSC3288 | 🟥 ● | 0/0 | Add room type to `/_matrix/identity/v2/store-invite` API | sole clause is addressed to homeservers, so not n/a; no 3PID invite at all |
| MSC3283 | ✅ ● | 100/100 | Expose enable_set_displayname, enable_set_avatar_url and enable_3pid_changes ... | Always says whether names, avatars and email addresses can be changed |
| MSC3267 | ✅&nbsp;●&nbsp;⚙️ | 80/100 | reference relationships | References to or from events fetched as older history are left out ⚙️ `rooms.relations.bundle_references`, `rooms.relations.reference_search_limit` |
| MSC3266 | ✅ ● | 90/90 | Room Summary API | Works. Federated lookups without a token have no stricter limit |
| MSC3231 | ✅ ● | 100/100 | Token Authenticated Registration | Works. With no usable token, the validity check says 403, not `valid: false`. |
| MSC3226 | ✅ ● | 100/100 | Per-room spell check | room account data passthrough (m.input_language, fractal type); UI excluded |
| MSC3173 | ✅ ● | 100/100 | Expose stripped state events to any potential joiner | summary_stripped includes recommended events incl create |
| MSC3083 | ✅&nbsp;●&nbsp;🤝 | 100/100 | Restricting room membership based on membership in other rooms | An unknown join condition gets 400: at a 403 Synapse asks no other server |
| MSC3069 | ✅ ◐ | 80/100 | Allow guests to use /account/whoami | whoami returns is_guest; uses is_deactivated heuristic |
| MSC3030 | ✅ ● | 90/100 | Jump to date API endpoint | Works; if the closest event is hidden from you, answers 403 and stops there |
| MSC2998 | ✅ ● | 100/100 | Room Version 7 | V7 listed in STABLE_ROOM_VERSIONS; full knock support present |
| MSC2967 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | API scopes | Works. A client that names no device gets a generated one by default. ⚙️ `authentication.oidc.native_auth`, `authentication.oidc.require_device_scope` |
| MSC2966 | ✅&nbsp;●&nbsp;⚙️ | 90/90 | Usage of OAuth 2.0 Dynamic Client Registration in Matrix | Works. A registration is dropped after about 180 days even with a live session. ⚙️ `authentication.oidc.native_auth` |
| MSC2965 | ✅ ● | 100/100 | OAuth 2.0 Authorization Server Metadata discovery | Works. The discovery endpoint gives every field clients need. |
| MSC2964 | ✅&nbsp;◐&nbsp;⚙️ | 90/100 | Usage of OAuth 2.0 authorization code grant and refresh token grant | Failed logins need a click to return; only the last old token's reuse is caught ⚙️ `authentication.oidc.native_auth`, `authentication.access_token_ttl`, `authentication.refresh_token.reuse_grace` |
| MSC2946 | ✅ ● | 90/100 | Spaces Summary | Works. Rooms another server reports as inaccessible are asked for again. |
| MSC2918 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | Refresh tokens | Old refresh token lasts 15 s after a refresh, not until a new token is used ⚙️ `authentication.access_token_ttl`, `authentication.refresh_token.reuse_grace` |
| MSC2874 | ✅ ● | 100/100 | Single SSSS | SSSS key and default_key account data passthrough; client key choice excluded |
| MSC2870 | 🟥 ● | 0/0 | Protect server ACLs from redaction | No room version keeps ACL fields on redaction; only a local redaction refusal |
| MSC2867 | ✅ ◐ | 100/100 | Marking rooms as unread | client convention; account data type stored generically |
| MSC2858 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | Multiple SSO Identity Providers | Works. Apple sign-in needs brand `appleoidc`, so clients never see `apple`. ⚙️ `media.allow_legacy` |
| MSC2844 | ✅ ● | 90/90 | Using a global version number for the entire specification | Announces v1.1 to v1.19, though a few endpoints of those versions are missing |
| MSC2832 | ✅ ● | 100/100 | Homeserver -&gt; Application Service authorization header | Bridges get the token as a Bearer header, and in the URL too for older ones |
| MSC2788 | ✅ ● | 100/100 | Room version 6 as a default | Default room version is V12, well past V6 |
| MSC2778 | ✅ ● | 90/100 | Providing authentication method for appservice users | Bridge login works. A wrong token gets 401 `M_UNKNOWN_TOKEN`, not `M_FORBIDDEN` |
| MSC2765 | ✅ ● | 100/100 | Widget avatars | avatar_url in m.widgets kept verbatim; rendering and room widget state excluded |
| MSC2732 | ✅ ● | 100/100 | Olm fallback keys | upload, claim, used mark kept on re-upload, sync unused list, device cleanup |
| MSC2705 | ✅ ● | 90/90 | Animated thumbnails | animated honored and animated GIF generated; webp output preference unmet |
| MSC2702 | ✅ ● | 80/100 | `Content-Disposition` usage in the media repo | Works, but a thumbnail may have no file name, or be an attachment (SVG) |
| MSC2701 | ✅ ● | 100/100 | Media and the `Content-Type` relationship | Files keep the type they were sent with; untyped ones are octet-stream |
| MSC2689 | ✅ ◐ | 100/100 | Allow guests to operate in encrypted rooms | Auth treats guests like users; /members open |
| MSC2677 | ✅ ● | 90/100 | Annotations and Reactions | A duplicate reaction to an event from fetched history is not caught |
| MSC2676 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | Message editing | Edits of or in backfilled history are not bundled. Client rendering excluded. ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.edit_search_limit` |
| MSC2675 | ✅&nbsp;●&nbsp;⚙️ | 80/100 | Serverside aggregations of message relationships | Relations of events fetched as older history are missing, also in `/relations` ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.edit_search_limit`, `rooms.relations.bundle_references`, `rooms.relations.reference_search_limit`, `rooms.relations.thread_summary_search_limit`, `rooms.redaction.thread_latest_reply_search_limit` |
| MSC2674 | ✅ ● | 100/100 | Event relationships | Read from `m.relates_to`; incomplete or cross-room relations are ignored |
| MSC2666 | ✅ ● | 90/90 | Get rooms in common with another user | Works on the stable and unstable paths; guests are not refused |
| MSC2663 | ✅ ● | 100/100 | Errors for dealing with non-existent push rules | All six push rule reads and edits answer 404 `M_NOT_FOUND` for a missing rule |
| MSC2659 | ✅ ● | 95/100 | Application service ping endpoint | ping surfaces M_CONNECTION_TIMEOUT/FAILED and M_BAD_STATUS per spec |
| MSC2604 | ✅ ● | 100/100 | Parameters for Login Fallback | Forwards the device ID, the device name and the refresh token choice |
| MSC2545 | ✅ ◐ | 100/100 | Image Packs (Emoticons &amp; Stickers) | image_pack.rooms passthrough; federated packs never grammar-checked; UX excluded |
| MSC2540 | 🟨 ◐ | 67/67 | Stricter event validation: JSON compliance | canonical JSON enforced at the parse boundary, not keyed off room version |
| MSC2526 | ✅ ● | 100/100 | Add ability to delete key backups | Deletes a backup and its keys; 200 again on a repeat, 404 if it never existed |
| MSC2472 | ✅ ● | 100/100 | Symmetric SSSS | SSSS key metadata and secrets kept verbatim; client crypto and trust excluded |
| MSC2457 | ✅ ● | 100/100 | Invalidating devices during password modification | Changing the password signs out other devices unless the app asks to keep them |
| MSC2454 | ✅ ● | 90/90 | User-Interactive Authentication for SSO-backed homeserver | The confirmation page does not say which action is being approved |
| MSC2451 | ✅ ● | 100/100 | Remove the `query_auth` federation endpoint | The removed endpoint does not exist here; a request to it gets a 404 |
| MSC2432 | ✅ ◐ | 80/90 | Updated semantics for publishing room aliases | alt_aliases wired; canonical_alias resolve check; rooms/{}/aliases route present |
| MSC2414 | ✅ ● | 100/100 | Make `reason` and `score` optional for reporting content | A report needs neither a reason nor a score; a score that is sent is ignored |
| MSC2409 | 🟨 ● | 70/80 | Proposal to send typing, presence and receipts to appservices | Typing and read receipts reach bridges; presence is never sent. |
| MSC2403 | ✅ ● | 100/100 | Add "knock" feature | A repeated knock in a local room is accepted but sends no new event or reason. |
| MSC2367 | ✅ ● | 100/100 | Allowing Reasons in all Membership Events | reason field handled in invite/leave/kick/ban/unban/join membership routes |
| MSC2334 | ✅ ● | 100/100 | [MSC2334](https://github.com/matrix-org/matrix-doc/pull/2334) - Change defaul... | Default room version is V12, well past V5 |
| MSC2324 | ✅ ◐ | 100/100 | Facilitating early releases of software dependent on spec | SSO callback under /_tuwunel; legacy alias only for config-pinned IdPs |
| MSC2313 | 🟥 ● | 0/0 | Moderation policies as rooms (ban lists) | no server-side policy-list consumption; bot/client subscribers excluded |
| MSC2290 | 🟨 ● | 50/50 | Separate Endpoints for Binding Threepids | Email can be added to an account; binding to an identity server is missing |
| MSC2285 | ✅ ● | 80/90 | Private read receipts | Works, but a receipt on an older message clears all of the room's unread counts |
| MSC2265 | 🟨 ● | 75/100 | Proposal for mandating case folding when processing e-mail addresses | HS case-folds whole email (ss-fold) before storage; IS migration out of scope |
| MSC2264 | ✅ ● | 90/100 | Add an unstable feature flag to MSC2140 for clients to detect support | flag not advertised; r0.6.0 and later advertised instead, as Synapse does |
| MSC2263 | 🟨 ● | 70/70 | Give homeservers the ability to handle their own 3PID registrations/password ... | Email needs no id_server; no msisdn requestToken for register or password |
| MSC2249 | ✅ ● | 100/100 | Require users to have visibility on an event when submitting reports | Only joined users can report an event; every refusal gives the same answer |
| MSC2246 | ✅&nbsp;●&nbsp;🤝 | 90/100 | Asynchronous media uploads | A peer asking early gets 404: at a 504 Synapse stops sending. Waits can add up |
| MSC2244 | 🟥 ● | 0/0 | Mass redactions | Single-target redactions only; no array redacts handling |
| MSC2240 | ✅ ● | 100/100 | Room Version 6 | V6 in STABLE_ROOM_VERSIONS; v6 auth rules and rules engine implemented |
| MSC2230 | ✅ ● | 100/100 | Store Identity Server in Account Data | m.identity_server kept verbatim, base_url null too; client IS choice excluded |
| MSC2209 | ✅ ● | 100/100 | Update auth rules to check notifications key in m.room.power_levels | limit_notifications_power_levels enforced for v6+ |
| MSC2197 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | Search Filtering in Public Room Directory over Federation | Works, but a room is not found by a canonical alias on another server ⚙️ `directory.rooms.allow_over_federation`, `directory.rooms.allow_unlisted_search_by_id` |
| MSC2181 | ✅ ● | 100/100 | Add an Error Code for Signaling a Deactivated User | M_USER_DEACTIVATED (403) on login paths that authenticate the account |
| MSC2176 | ✅ ● | 100/100 | Update the redaction rules | redact_in_place uses room_version_rules.redaction |
| MSC2175 | ✅ ● | 100/100 | Remove the `creator` field from `m.room.create` events | creator() falls back to sender when use_room_create_sender |
| MSC2174 | ✅&nbsp;●&nbsp;🤝 | 90/100 | move the `redacts` property to `content` | Ours carry a top-level `redacts` too, or Dendrite would not apply them |
| MSC2140 | 🟨 ● | 50/60 | Terms of Service API for Identity Servers and Integration Managers | no 3pid/unbind or IS relay; accepted_terms and register cleanup present |
| MSC2134 | 🟥 ● | 0/0 | Identity Hash Lookups | no IS lookup client; no hash_details, pepper or v1 fallback code |
| MSC2078 | ✅ ● | 90/100 | Sending Third-Party Request Tokens via the Homeserver | HS sends and validates email request tokens itself via magic-link, no id server |
| MSC2077 | 🟨 ● | 30/40 | Room version 5 | Version 5 rooms work, but expired signing keys are still trusted |
| MSC2076 | 🟥 ◐ | 0/10 | Enforce key-validity periods when validating event signatures | minimum_valid_until_ts passed for fetches; per-event ts check absent |
| MSC2033 | ✅ ● | 100/100 | Proposal to include device IDs in `/account/whoami` | Tells an app which device its access token belongs to |
| MSC2002 | ✅ ● | 100/100 | MSC 2002 - Rooms V4 | v4 in supported_room_versions; ruma rules implement v4 |
| MSC1957 | 🟨 ● | 50/50 | Integration manager discovery | account-data passthrough only; no m.integrations key in well-known client |
| MSC1954 | ✅ ● | 100/100 | Remove prev_content from the essential keys list | merged; identical to MSC1953; ruma redact omits prev_content |
| MSC1946 | ✅ ◐ | 80/90 | Secure Secret Storage and Sharing | generic account_data + to-device pipe carry secret storage/sharing |
| MSC1930 | ✅ ● | 100/100 | Proposal to add a default push rule for m.room.tombstone events | ruma Ruleset::server_default includes ConditionalPushRule::tombstone() |
| MSC1929 | ✅ ● | 100/100 | MSC1929 Homeserver Admin Contact and Support page | Any number of contacts and a support page; answers 404 until one is set |
| MSC1915 | 🟨 ● | 40/40 | MSC 1915 - Add unbind 3PID APIs | The identity server is never told when an address or account is removed |
| MSC1884 | ✅ ● | 100/100 | Proposal to replace slashes in event IDs | room v4 supported via ruma EventIdFormatVersion::V3 (URL-safe base64) |
| MSC1866 | ✅ ◐ | 100/100 | MSC 1866 - Unsupported Room Version Error Code for Invites | client invite maps remote unsupported-version to M_UNSUPPORTED_ROOM_VERSION |
| MSC1831 | ✅ ● | 100/100 | Proposal to do SRV lookups after .well-known to discover homeservers | Looks for a .well-known file first and falls back to SRV records in DNS |
| MSC1819 | ✅ ● | 100/100 | Remove references to presence lists | duplicate of MSC1818; presence lists not implemented |
| MSC1812 | ✅ ● | 100/100 | MSC 1813 - Federation Make Membership Room Version | Always sends the room version; refuses answers without one, which mean 1 or 2 |
| MSC1804 | ✅ ● | 90/100 | Proposal for advertising capable room versions to clients | Lists versions and the default, but calls 3 to 5 unstable though they are stable |
| MSC1802 | ✅ ● | 100/100 | Remove the '200' value from some federation responses | Answers joins and leaves in the new format, without the old leading 200 |
| MSC1794 | ✅ ● | 100/100 | MSC 1794 - Federation v2 Invite API | Invites to and from other servers use the version 2 API |
| MSC1772 | ✅ ● | 100/100 | Proposal for Matrix "spaces" (formerly known as "groups as rooms (take 2)") | Spaces can be created and browsed; invites show that a room is a space |
| MSC1767 | 🟥 ◐ | 0/0 | Extensible events in Matrix | no extensible-events handling; relies on generic event relay |
| MSC1759 | 🟥 ◐ | 10/20 | MSC 1759 - Rooms V2 | v2 algorithm in use for v3+; v2 itself not in supported_room_versions |
| MSC1756 | ✅ ◐ | 90/100 | Cross-signing devices with device signing keys | Works. `/sync` misses key changes in rooms the client's filter leaves out. |
| MSC1753 | ✅ ● | 90/100 | client-server capabilities API | Also lists some unstable features, which belong in `/versions` |
| MSC1730 | ✅ ● | 100/100 | Mechanism for redirecting to an alternative server during login | Login answers include the server's client URL once one is configured |
| MSC1721 | ✅ ● | 100/100 | Rename `m.login.cas` to `m.login.sso` | Works, on the fallback login page too. The old CAS address is not served |
| MSC1711 | ✅ ◐ | 100/100 | X.509 certificate verification for federation connections | reqwest+rustls; tls_fingerprints not exposed; standard CA validation |
| MSC1708 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | .well-known support for server name resolution | Old delegation stays up to 48 h if the site fails; cache times are 5 min or more ⚙️ `network.http.ip_range_denylist` |
| MSC1693 | ✅ ● | 100/100 | Specify how to handle rejected events in new state res | rejected event handling in iterative auth check matches MSC1442 amendment |
| MSC1692 | ✅ ● | 90/100 | Terms of service at registration | Terms stage, params and page served; accepted URLs are kept, not versions |
| MSC1659 | ✅&nbsp;●&nbsp;🤝 | 90/100 | Changing Event IDs to be Hashes | Never redacts `m.room.create`, or Synapse servers could not join through it |
| MSC1501 | ✅ ● | 90/90 | Room version upgrades | upgrade endpoint present; tombstone, predecessor, PL freeze all implemented |
| MSC1466 | ✅ ● | 100/100 | Soft Remote Logout Proposal | soft_logout=true returned for expired tokens in 401 responses |
| MSC1442 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | State Resolution: Reloaded | Works, but an event refused earlier can still be used to approve another ⚙️ `compatibility.hydra_backports` |
| MSC1219 | ✅ ● | 100/100 | Storing megolm keys serverside | All backup endpoints work. Client crypto and the recovery key are out of scope. |

## Spec compliance gaps

Merged MSCs (in the live Matrix spec) that Tuwunel does not
fully implement. These are the highest-priority items to fix
for spec compliance.

| MSC | Status | Impl | Spec | Title | Note |
|---|---|---:|---:|---|---|
| MSC2265 | 🟨 ● | 75/100 | 1.1 | Proposal for mandating case folding when processing e-mail addresses | HS case-folds whole email (ss-fold) before storage; IS migration out of scope |
| MSC2263 | 🟨 ● | 70/70 | 1.0 | Give homeservers the ability to handle their own 3PID registrations/password ... | Email needs no id_server; no msisdn requestToken for register or password |
| MSC2409 | 🟨 ● | 70/80 | 1.13 | Proposal to send typing, presence and receipts to appservices | Typing and read receipts reach bridges; presence is never sent. |
| MSC3771 | 🟨 ● | 70/100 | 1.4 | Read receipts for threads | Threaded receipts work, but one on an older event clears newer unread counts |
| MSC4186 | 🟨&nbsp;●&nbsp;⚙️ | 70/90 | next | Simplified Sliding Sync | Older endpoint only, no /v4/sync; a raised timeline limit adds no older events ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.bundle_references` |
| MSC4508 | 🟨 ● | 70/90 | next | Sliding Sync Extensions: Common format and Typing | Older endpoint only; a room back in view does not show who is already typing |
| MSC4548 | 🟨 ◐ | 70/90 | next | Sliding Sync Extensions: Account data | Older endpoint only; enabling it late sends changes only, not all account data |
| MSC4551 | 🟨 ● | 70/80 | next | Sliding Sync Extensions: Receipts | Older endpoint only; a new room brings all its receipts, not just recent ones |
| MSC2540 | 🟨 ◐ | 67/67 | 1.0 | Stricter event validation: JSON compliance | canonical JSON enforced at the parse boundary, not keyed off room version |
| MSC1957 | 🟨 ● | 50/50 | none | Integration manager discovery | account-data passthrough only; no m.integrations key in well-known client |
| MSC2140 | 🟨 ● | 50/60 | 1.0 | Terms of Service API for Identity Servers and Integration Managers | no 3pid/unbind or IS relay; accepted_terms and register cleanup present |
| MSC2290 | 🟨 ● | 50/50 | 1.0 | Separate Endpoints for Binding Threepids | Email can be added to an account; binding to an identity server is missing |
| MSC4319 | 🟨 ● | 50/50 | next | Room member events for invite and knock rooms in the `/sync` response | Invites show who sent them, but not the full invite event with its time |
| MSC1915 | 🟨 ● | 40/40 | 1.0 | MSC 1915 - Add unbind 3PID APIs | The identity server is never told when an address or account is removed |
| MSC2077 | 🟨 ● | 30/40 | 1.0 | Room version 5 | Version 5 rooms work, but expired signing keys are still trusted |
| MSC1759 | 🟥 ◐ | 10/20 | 1.0 | MSC 1759 - Rooms V2 | v2 algorithm in use for v3+; v2 itself not in supported_room_versions |
| MSC1767 | 🟥 ◐ | 0/0 | next | Extensible events in Matrix | no extensible-events handling; relies on generic event relay |
| MSC2076 | 🟥 ◐ | 0/10 | 1.0 | Enforce key-validity periods when validating event signatures | minimum_valid_until_ts passed for fetches; per-event ts check absent |
| MSC2134 | 🟥 ● | 0/0 | 1.0 | Identity Hash Lookups | no IS lookup client; no hash_details, pepper or v1 fallback code |
| MSC2244 | 🟥 ● | 0/0 | none | Mass redactions | Single-target redactions only; no array redacts handling |
| MSC2313 | 🟥 ● | 0/0 | 1.0 | Moderation policies as rooms (ban lists) | no server-side policy-list consumption; bot/client subscribers excluded |
| MSC2870 | 🟥 ● | 0/0 | next | Protect server ACLs from redaction | No room version keeps ACL fields on redaction; only a local redaction refusal |
| MSC3288 | 🟥 ● | 0/0 | 1.2 | Add room type to `/_matrix/identity/v2/store-invite` API | sole clause is addressed to homeservers, so not n/a; no 3PID invite at all |
| MSC4183 | 🟥 ● | 0/0 | 1.18 | Additional Error Codes for submitToken endpoints | mixed MSC; the submit_url half is homeserver scope and we emit no submit_url |
| MSC4335 | 🟥 ● | 0/0 | 1.18 | M_USER_LIMIT_EXCEEDED error code | M_USER_LIMIT_EXCEEDED error code not used |

## Open

Sorted by MSC number, highest first. Out-of-scope rows are listed
in the [Out of scope](#out-of-scope) section.

| MSC | Status | Impl | Title | Note |
|---|---|---:|---|---|
| MSC4600 | 🟨 ◐ | 50/60 | Requiring remote signatures on invites | v2 invite handshake except initial_state invites; no msc4600 room version |
| MSC4599 | ✅ ◐ | 100/100 | Safety considerations for freeform profile fields | Admin set-profile-key edits or clears local fields; client hiding excluded |
| MSC4597 | 🟥 ● | 0/0 | Post-Quantum Hybrid Server Signing Keys | No mldsa65 keys, dual signing, request_algorithms or msc4597 room version |
| MSC4596 | 🟥 ● | 0/0 | Selective ignores | No mode or overrides; every listed user is hard-ignored; client hiding excluded |
| MSC4595 | ✅ ● | 100/100 | Don't recommend allowing remote users to publish on a server's own SFU | Remote canPublish only for listed servers; empty by default |
| MSC4594 | ✅ ● | 100/100 | Relax the transaction ID ordering requirement for rendezvous sessions | A repeated send gets its first answer again, never a write conflict |
| MSC4593 | ✅ ● | 100/100 | Clarify allowed OAuth response modes | Apps may use query or fragment with any redirect address; neither is forced |
| MSC4592 | ✅ ◐ | 100/100 | Extensible User Pronouns | Profile passthrough; m.pronouns object stored via generic MSC4133 path |
| MSC4591 | 🟥 ● | 0/0 | Formatted room names | No m.formatted_name in publicRooms, hierarchy, summary; rendering excluded |
| MSC4589 | 🟨 ◐ | 20/20 | Formatted display names | Generic profile store only; no member propagation or limits; client UI excluded |
| MSC4588 | ✅ ◐ | 100/100 | Exactly 256 bits for m.secret_storage.v1.aes-hmac-sha2 | Account-data passthrough; m.secret_storage.key.* content stored verbatim |
| MSC4587 | ✅ ● | 100/100 | Relaxing requirements for reauthentication on cross-signing-key upload | No master key skips UIA; replacing one needs UIA, an OAuth grant or MSC4190 |
| MSC4586 | 🟥 ● | 0/0 | Flag to explicitly persist URL preview assets | No persist_assets or msc4586 flag; staged previews expire; client rules excluded |
| MSC4584 | ✅ ◐ | 100/100 | Soft-ignoring | Account-data passthrough; soft-ignore config stored by the generic endpoint |
| MSC4583 | 🟥 ● | 0/0 | Minimum power level to send state | No state_minimum or dev.zirco.msc4583.v1 room version; client PL UX excluded |
| MSC4582 | ✅ ● | 100/100 | Require the `m.room_versions` capability | Every answer lists the supported room versions and the default one |
| MSC4581 | ✅ ◐ | 100/100 | Media annotations and universal alt text | m.media_annotations profile key kept by generic profile store; mixin relayed |
| MSC4578 | ✅ ◐ | 100/100 | Cross-client Shared Search Indexes of encrypted messages | Account-data passthrough; client indexing and encryption excluded. |
| MSC4577 | ✅ ◐ | 100/100 | Soundboards for MatrixRTC calls | m.soundboard.rooms global account data passthrough; playback client-side |
| MSC4574 | 🟥 ● | 0/0 | linked state events | No m.state_content resolution or linked_event delivery |
| MSC4573 | 🟥 ● | 0/0 | Atomically increasing versioned account data | No versioned account-data API; client conflict resolution excluded. |
| MSC4569 | ✅ ◐ | 100/100 | Calendar | m.jscalendar.patch.* room account data passthrough; calendar logic client-side |
| MSC4565 | 🟥 ● | 0/0 | Share additional invite state | Invite handler lacks shared_state selection and wildcard support |
| MSC4563 | 🟥 ● | 0/0 | `direct_message` push rule | No direct_message push condition or .m.rule.direct defaults; client excluded |
| MSC4560 | 🟥 ● | 0/0 | Stripped state requests over federation | No stripped_state endpoints in Tuwunel; ruma types unused and feature off |
| MSC4559 | 🟥 ● | 0/0 | Sliding Sync Extensions: Presence | No sliding-sync presence extension. Client state handling excluded. |
| MSC4558 | 🟥 ● | 0/0 | Thread names | No thread-name validation, bundles or push rule; client UI excluded |
| MSC4556 | 🟥 ● | 0/0 | Notary request limits | No authenticated v3 query or v3 fallback; bare permissions excluded |
| MSC4547 | 🟥 ● | 0/0 | Atomic Account Data Updates via Compare-and-Swap | No expect_revision_id CAS on account-data PUT; client revision choice excluded |
| MSC4545 | 🟨 ◐ | 20/20 | Subprofiles as rooms | Generic subprofiles profile-key storage only; subprofile APIs absent |
| MSC4544 | ✅ ◐ | 100/100 | Rich Presences in Matrix | Profile-field passthrough; MediaURL, IPC, expiry and rendering are client |
| MSC4540 | 🟥 ● | 0/0 | `m.admin` capability | Admin capability absent; client UI and OAuth step-up excluded. |
| MSC4537 | ✅ ◐ | 100/100 | Restore `200 {}` for unset profile fields | Unset legacy fields return {}; custom fields return 404; client scope excluded |
| MSC4536 | 🟥 ● | 0/0 | Additional endpoint for fetching user profiles | Bulk profile query endpoint and feature advertisement are absent. |
| MSC4534 | ✅ ● | 100/100 | Simple room rules | Account-data passthrough; m.room.rules.accepted room data stored and synced |
| MSC4532 | 🟥 ● | 0/0 | Revised Social Presence | Revised presence absent; client activity and controls excluded. |
| MSC4529 | ✅ ◐ | 100/100 | Client-side profile overrides | Opaque account-data storage and sync; client display and encryption excluded |
| MSC4528 | 🟥 ● | 0/0 | `M_INCOMPATIBLE_SERVER` error code | M_INCOMPATIBLE_SERVER absent from Tuwunel and from the ruma fork |
| MSC4527 | 🟥 ● | 0/0 | State event power levels | No state map in power levels and no dev.zirco.msc4527.v1 room version |
| MSC4526 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | Improve OAuth 2.0 refresh token grant error handling | A failed database read still answers invalid_grant ⚙️ `authentication.refresh_token.reuse_grace`, `authentication.refresh_token.reuse_revoke` |
| MSC4525 | 🟥 ● | 0/0 | Paginated Sync | no paginated sync endpoint; only MSC4186 simplified sliding sync exists |
| MSC4524 | 🟥 ● | 0/0 | Federation Bi-directional Ping | No federation ping or pong route in Tuwunel |
| MSC4522 | ✅ ● | 100/100 | Username colors | Colors are stored in the profile and served; showing them is up to clients |
| MSC4521 | 🟥 ● | 0/0 | Adaptive set reconciliation | no PinSketch, minisketch or algebraic_v1 digest anywhere in the tree |
| MSC4519 | ✅ ● | 80/80 | MatrixRTC Transports Registry | Unstable transports path, token or guest, typed array; unregistered types pass |
| MSC4517 | 🟥 ● | 0/0 | Federated thirdparty lookups | no server= parameter and no federation thirdparty routes; local lookups only |
| MSC4514 | 🟥 ● | 0/0 | EDU size limit | no 65536 byte EDU cap; only the 24 MiB global request body limit applies |
| MSC4513 | ✅ ◐ | 90/90 | Standard HTTP status codes for all endpoints, current and future | central kind to status map emits 413, 429, 502, 504 with Matrix error bodies |
| MSC4512 | ✅ ● | 90/90 | Delegating parts of the Client-Server and Server-Server API to application se... | Unstable keys and paths, rtc/livekit prefix only, TRACE refused |
| MSC4511 | 🟥 ● | 0/0 | Topological query API with sparse fieldsets and Merkleized metadata | no topological query endpoint, sparse fieldsets or Merkleized metadata |
| MSC4509 | 🟥 ● | 0/0 | Auto join on accepted knock | no auto-join on accepted knock; prev_sender emission is pre-existing |
| MSC4507 | 🟥 ● | 0/0 | Return additional room state from `/_matrix/federation/v1/hierarchy/{roomId}` | federation /hierarchy has no additional_state param or m.public_state |
| MSC4506 | 🟥 ● | 0/0 | Push Rules for Knocking | no recipient_permission condition and no .m.rule.knock default rule |
| MSC4505 | 🟥 ● | 0/0 | Push Rules for Live Location Sharing | no beacon push rules; ruma's default ruleset defines none |
| MSC4504 | 🟨 ◐ | 50/100 | Using a global version number for the entire specification (v2) | Drops spec removals in Y%6 releases it advertises (v1.6, v1.18); not yet live |
| MSC4503 | 🟥 ● | 0/0 | External Protocol Handles | m.external_handle unrecognized; generic MSC4133 passthrough only |
| MSC4502 | ✅ ● | 90/90 | Targeted and unrestricted room member queries | AS registration scope only; no OAuth scopes, so admins cannot hold it |
| MSC4501 | ✅ ◐ | 100/100 | Social Media on Matrix | m.social.profile_room kept by generic profile fields; client naming excluded |
| MSC4500 | 🟥 ● | 0/0 | State accumulator endpoint and transaction digests | no LtHash accumulator, state_hashes payload or reconciliation endpoint |
| MSC4499 | 🟨&nbsp;◐&nbsp;⚙️ | 10/40 | Strict server signing key caching and key ID uniqueness | Only the newest key under each key ID is kept, and key expiry is not checked ⚙️ `federation.keys.query_trusted_servers_first_on_join` |
| MSC4498 | 🟥 ● | 0/0 | Holding messages pending moderation (via policy servers) | policy server client handles 200 and 400 only; no 202 M_HELD path |
| MSC4497 | 🟥 ● | 0/0 | Filter state events by type in /state endpoint | /state returns full room state; no types query parameter |
| MSC4496 | 🟥 ● | 0/0 | Calendar Events, Invites, and Availability in Matrix | Availability APIs absent; client, bridge and optional carrier excluded |
| MSC4495 | 🟥 ● | 0/0 | Selective Presence | no sharing config, no EDU recipients or stream_id, no query endpoint |
| MSC4494 | 🟥 ● | 0/0 | Membership-based invite blocking | no deny_public action; msc4380 filter has no mutual-room evaluation |
| MSC4491 | 🟥 ● | 0/0 | Invite reasons in room creation | createRoom passes reason None to invite; no invite_reason field |
| MSC4490 | 🟥 ● | 0/0 | Surfacing room contacts when a join or knock does not succeed | no contact field on join or knock rejections; MSC4489 also absent |
| MSC4486 | 🟥 ● | 0/0 | Listing delayed events with filtering &amp; pagination | Only MSC4140's old list of scheduled events exists. No filters or pages. |
| MSC4485 | 🟥 ● | 0/0 | Homeserver feature controls | no .well-known/matrix/featured route |
| MSC4484 | 🟥 ● | 0/0 | Server Administration OAuth Scope | Admin OAuth scope absent; client scope-request and step-up UX excluded |
| MSC4483 | ✅ ● | 100/100 | Encrypted Account Data | Account-data passthrough; ADK secret and encrypted envelopes stored opaque |
| MSC4482 | ✅ ● | 100/100 | Ability to bookmark messages | Account-data passthrough; m.bookmarks_room stored, served, synced opaque |
| MSC4480 | ✅ ● | 80/90 | MSC4480 Sliding Sync Extension: Sticky Events | `limit` is ignored. Enabling it later on a connection omits earlier events. |
| MSC4476 | ✅ ● | 100/100 | Image pack rooms | Account-data passthrough; m.image_pack.rooms stored, served, synced opaque |
| MSC4473 | 🟥 ● | 0/0 | Proxied room alias resolution | No federation v2 query/directory; no signing/proxy logic. |
| MSC4472 | 🟥 ● | 0/0 | Deprecated room version kind | No `deprecated` stability kind in room_versions capability. |
| MSC4470 | 🟥 ● | 0/0 | Routing reports to non-local destinations | `/report` does not accept `must_send_to`; no fan-out. |
| MSC4469 | 🟥 ● | 0/0 | Reporting to remote servers (EDU approach) | `m.report` EDU not defined or routed. |
| MSC4467 | 🟥 ● | 0/0 | Improved Room Upgrade API | v3 upgrade only; no v4 endpoint, capability, or migration_schema. |
| MSC4466 | ✅ ◐ | 80/80 | Altering profile change propagation | Per-field propagate_to and key copying; no propagate_to on the MSC4437 PUT |
| MSC4464 | 🟥 ● | 0/0 | verifiable links in profile | No /verify_profile_connection endpoint or verification backend |
| MSC4462 | 🟥 ◐ | 10/10 | Links in Profile | Incidental MSC4133 passthrough; no m.connections parsing. |
| MSC4461 | ✅ ◐ | 100/100 | Storing per-message profiles for users | Pure account data passthrough; generic CS account-data covers it |
| MSC4457 | 🟥 ● | 0/0 | Generic reporting API | No /_matrix/client/v1/safety/report endpoint or harm handling |
| MSC4456 | 🟥 ● | 0/0 | Harms taxonomy | No endpoint accepts or emits harm identifiers; consumers MSC4457/4387 absent |
| MSC4453 | 🟥 ● | 0/0 | Deprecate old room versions | No deprecated-version policy; client notices and upgrade UI excluded |
| MSC4450 | 🟥 ● | 0/0 | Identity Provider selection for User-Interactive Authentication with Legacy S... | UIAA SSO fallback derives idp from session, not idp_id query |
| MSC4449 | 🟥 ● | 0/0 | Updated /members filtering | Single membership filter only; no array support, no mutual-exclusion error |
| MSC4448 | 🟥 ● | 0/0 | Preview URL Site Logos | No matrix:site_logo or msc4448:site_logo in preview_url response |
| MSC4446 | ✅ ● | 90/100 | Allow moving the fully read marker to older events | Fully-read gated; allow_backward on both routes; racing writes unordered |
| MSC4445 | 🟥 ◐ | 0/0 | Clarify `/sync` timeline order | No msc4445 unstable_features flags advertised |
| MSC4441 | ✅ ● | 100/100 | Encrypted User Profile Annotations via Account Data | Account-data passthrough; owner-only global store, GET, v3 and v5 sync |
| MSC4440 | 🟥 ● | 0/0 | Profile Biography via Global Profiles | Generic MSC4133 passthrough only; no m.biography validation |
| MSC4439 | ✅ ● | 100/100 | Encryption key URIs in `/.well-known/matrix/support` | Key sent under the unstable name. A key without an email only logs a warning. |
| MSC4438 | ✅ ● | 100/100 | Message bookmarks via account data | Pure account-data convention; existing endpoints store arbitrary types |
| MSC4433 | 🟥 ● | 0/0 | Image Packs and Room Upgrades | Room upgrade does not transfer m.room.image_pack or update m.image_pack.rooms |
| MSC4432 | 🟥 ● | 0/0 | Server-wide room name overrides | No m.room.name.server_wide propagation; no capability |
| MSC4431 | 🟥 ● | 0/0 | Personalised room name overrides | Server side passively allows m.room.name.private as account data |
| MSC4430 | 🟥 ● | 0/0 | Member Keys | Member-key signing and lookup absent; client identity handling excluded |
| MSC4429 | ✅ ● | 85/85 | Profile Updates for Legacy Sync | Filtered legacy profile updates; no atomic snapshots or whole-user drops. |
| MSC4428 | 🟥 ● | 0/0 | Stable identifiers for Room Members | No member_info or unsigned.stable_id added to events or sync |
| MSC4427 | 🟥 ● | 10/10 | Custom banners for user profiles | No m.banner_url handling; MSC4133 plumbing accepts it opaquely |
| MSC4426 | ✅ ◐ | 90/90 | User Status Profile Fields | Status storage and byte limits work; client presentation excluded |
| MSC4425 | 🟥 ● | 0/0 | Ephemeral media | no ephemeral query param; no DELETE on /_matrix/client/v1/media/.../.... |
| MSC4420 | 🟥 ● | 0/0 | Duplicate one-time key error response for /keys/upload | A reused key ID with a different key is skipped and answered 200, no error |
| MSC4417 | 🟥 ● | 0/0 | URL Previews via Appservices | client preview_url exists; no appservice fan-out or namespace check. |
| MSC4416 | 🟥 ● | 0/0 | Optionally requiring policy server signatures in a room | depends on MSC4284; no policy-server signature checks anywhere. |
| MSC4406 | 🟨 ● | 40/70 | `M_SENDER_IGNORED` error code | UK.TIMEDOUT.MSC4406.SENDER_IGNORED with sender on /event,/context,/relations |
| MSC4401 | 🟥 ◐ | 0/0 | Publishing client capabilities via profiles | generic profile keys exist; logout cleanup of client_capability missing. |
| MSC4397 | ✅ ● | 100/100 | Tags as Spaces | global account-data passthrough (2026-06-22 ruling); m.tag_space round-trips |
| MSC4396 | 🟥 ● | 0/0 | Inline linked media | no multipart/mixed event-with-media; no m.media mixin or M_GONE wired. |
| MSC4387 | 🟥 ● | 0/0 | `M_SAFETY` error code | M_SAFETY errcode not used anywhere in src/; no harms field handling. |
| MSC4383 | ✅ ● | 100/100 | Client-Server Discovery of Server Version | The versions answer tells clients the server's name and version |
| MSC4382 | 🟥 ● | 0/0 | Peppered hash verification for E2EE content moderation | No verification_hash check on report endpoint |
| MSC4377 | ✅ ● | 100/100 | Clarify Image Pack Ordering | account-data passthrough (2026-06-22 ruling); nested order keys kept verbatim |
| MSC4371 | 🟥 ● | 0/0 | On the elimination of federation transactions. | No PUT /_matrix/federation/v2/send/{eventId\|eduId} endpoint |
| MSC4370 | 🟥 ● | 0/0 | Federation endpoint for retrieving current extremities | No /_matrix/federation/v1/extremities endpoint |
| MSC4369 | 🟥 ● | 0/10 | M_CAPABILITY_NOT_ENABLED error code for when capability is not enabled on an ... | Endpoints exist but return M_FORBIDDEN/Unknown not M_CAPABILITY_NOT_ENABLED |
| MSC4368 | 🟨 ● | 50/50 | Combine definitions of M_RESOURCE_LIMIT_EXCEEDED error code and m.server_noti... | admin_contact is a URI; limit_type is never sent |
| MSC4367 | 🟥 ● | 0/0 | via routes in the published room directory | PublishedRoomsChunk has no via field |
| MSC4366 | 🟥 ● | 0/0 | Resident servers in and around the room directory | publicRooms not filtered to rooms with joined members |
| MSC4365 | 🟥 ● | 0/0 | Canonical ignore list rooms | No ignored_user_list_rooms server-side filtering |
| MSC4363 | 🟥 ● | 0/0 | OAuth step up authentication | No M_INSUFFICIENT_USER_AUTHENTICATION error or acr_values |
| MSC4361 | ✅ ● | 100/100 | Non-federating Membership Authorization Rule Amendments | Members from other servers are refused in rooms closed to federation |
| MSC4360 | 🟥 ● | 0/0 | Threads extension to Sliding Sync | No /thread_updates endpoint or threads sliding sync extension |
| MSC4359 | 🟨 ● | 50/50 | "Do not Disturb" notification settings | DnD account data passes through; device removal leaves the per device key |
| MSC4358 | 🟥 ● | 0/0 | Out of room server discovery | No /discover_common_rooms federation endpoint |
| MSC4357 | 🟥 ● | 0/0 | Live Messages via Event Replacement | no live-marker or live_messaging handling; rejection capability absent |
| MSC4353 | 🟥 ● | 0/0 | Per-origin linear chain | No origin_predecessor field or per-origin chain validation |
| MSC4352 | 🟥 ● | 0/0 | Customizable HTTPS permalink base URLs via server discovery | No permalink_base_url in /.well-known/matrix/client output |
| MSC4351 | ✅ ● | 100/100 | Odd Context Limits | Context handler biases remainder to events_after via div_ceil(2) |
| MSC4350 | ✅ ● | 80/80 | Permitting encryption impersonation for appservices | Another server's bridge signature is stripped from client key queries |
| MSC4348 | 🟥 ● | 0/0 | Portable and serverless accounts in rooms | portable accounts (account keys); not implemented |
| MSC4345 | 🟥 ● | 0/0 | Server key identity and room membership | server key as room identity; massive auth-rule changes; not implemented |
| MSC4344 | 🟥 ● | 0/0 | Strike deprecated SRV service name. | deprecated _matrix._tcp SRV still queried |
| MSC4343 | 🟥 ● | 0/0 | Making mass redactions use a new event type | m.room.redactions (mass redactions) event not used; depends on MSC2244 |
| MSC4342 | 🟥 ● | 0/0 | Limiting the number of devices per user ID | 30-device limit and M_TOO_MANY_DEVICES not enforced |
| MSC4339 | 🟥 ● | 0/0 | Allow the user directory to return full profiles | user_directory v4 with profile_fields not implemented |
| MSC4337 | 🟥 ● | 0/0 | Appservice API to supplement user profiles | appservice profile supplement endpoint not queried |
| MSC4331 | 🟥 ● | 0/0 | Device Account Data | per-device account data routes not implemented |
| MSC4330 | ✅ ◐ | 90/100 | specify HTTP and TLS versions which must be supported | HTTP/2 with TLS 1.2 and 1.3; unencrypted requests to bridges use HTTP/1.1 |
| MSC4325 | 🟥 ● | 0/0 | Presence privacy | presence privacy filtering by m.presence_sharing_config not implemented |
| MSC4322 | 🟥 ● | 0/0 | Simple Media Self-Redaction | [→ MSC3911?] media self-redaction; no /media/redact endpoint or EDU |
| MSC4320 | 🟥 ● | 0/0 | Rich Presence | Rich Presence m.rpc; no support for activity/media profile field |
| MSC4309 | 🟥 ● | 0/0 | Finalised delayed events on sync | finalised delayed events on /sync; depends on MSC4140; no impl |
| MSC4308 | 🟥 ● | 0/0 | Thread Subscriptions extension to Sliding Sync | No subscription extension or pagination; client reconciliation excluded |
| MSC4306 | 🟥 ● | 0/0 | Thread Subscriptions | No thread subscription endpoints, push condition or postcontent kind |
| MSC4305 | 🟥 ● | 0/0 | Pushed Authorization Requests (PARs) for OAuth authentication | OIDC auth_metadata lacks PAR endpoint fields |
| MSC4303 | 🟥 ● | 0/0 | Disallowing non-compliant user IDs in rooms | no future room version banning non-compliant user IDs |
| MSC4298 | 🟥 ● | 0/0 | Room version components for 'Redact on ban' | no future room version protecting redact_events from redaction |
| MSC4293 | 🟥 ● | 0/0 | Redact on kick/ban | cited commit lives only on another server's branches; no redact_events handling |
| MSC4282 | 🟥 ● | 0/0 | Hint that a /rooms/{room_id}/messages request is interactive | no interactive query parameter on /messages |
| MSC4279 | 🟥 ● | 0/0 | Server notice rooms | no notice room presets, no leave_rules, no server_notice room type filter |
| MSC4271 | 🟥 ◐ | 0/0 | Recommended enabled-ness for default push rules | no admin override knob; uses Ruma defaults verbatim |
| MSC4266 | 🟨 ● | 70/70 | Policies in /.well-known/matrix/support | Policies are published, but not the version a signed-in user agreed to |
| MSC4265 | ✅ ◐ | 100/100 | Data Protection Officer contact in /.well-known/matrix/support | Contacts take m.role.dpo, published as org.matrix.msc4265.role.dpo |
| MSC4264 | 🟥 ● | 0/0 | Tokens for Contacting Accounts or Joining Semi-Public Rooms | Tokens for contact / semi-public-room joins not implemented |
| MSC4263 | 🟨 ● | 50/70 | Preventing MXID enumeration via key queries | MAYs scored: federation can withhold (200, not 403), client queries cannot |
| MSC4262 | 🟨 ● | 70/70 | Sliding Sync Extension: Profile Updates | Visible updates and selected initial bases; no atomic snapshots or user drops. |
| MSC4261 | ✅ ● | 100/100 | "Do not encrypt for device" flag | Key upload and query keep the field; skipping the device is client work |
| MSC4259 | 🟥 ● | 0/0 | Profile Update EDUs for Federation | m.profile EDU broadcast not implemented |
| MSC4258 | 🟥 ● | 0/0 | Federated User Directory | Federated user_directory/search not implemented |
| MSC4257 | 🟥 ● | 0/0 | Profiles Arent Auth: Move profile contents to a separate event | m.room.member.profile separate event not supported |
| MSC4256 | 🟥 ● | 0/0 | RFC 9420 MLS mode Matrix | MLS mode rooms not implemented |
| MSC4255 | 🟥 ● | 0/0 | Bulk Profile Updates | Bulk PUT/PATCH /profile not implemented |
| MSC4250 | 🟥 ● | 0/0 | Authenticated media v2 (Cookie authentication for Client-Server API) | set_auth_cookie media auth not implemented |
| MSC4249 | ✅ ● | 100/100 | Removal of legacy media endpoints | Removed endpoints answer 403 M_FORBIDDEN unless media.allow_legacy is on |
| MSC4247 | ✅ ◐ | 100/100 | User Pronouns | Pronouns use generic profile storage; client language and rendering excluded |
| MSC4246 | 🟥 ● | 0/0 | Sending to-device messages as/to a server | Empty-localpart server addressing for to-device absent |
| MSC4244 | 🟥 ● | 0/0 | RFC 9420 MLS for Matrix | MLS for Matrix not implemented |
| MSC4243 | 🟥 ● | 0/0 | User ID localparts as Account Keys | Account keys / federation query/accounts not implemented |
| MSC4242 | 🟥 ● | 0/0 | State DAGs | No state DAG: prev_state_events absent in src and ruma; Complement 0/4 pass |
| MSC4238 | ✅ ● | 100/100 | Pinned events read marker | room account-data passthrough (2026-06-22 ruling); stored, served, synced |
| MSC4235 | 🟥 ● | 0/0 | `via` query param for hierarchy endpoint | hierarchy endpoint lacks via query parameter |
| MSC4234 | 🟥 ● | 0/0 | Update app badge counts when rooms are read | cleared_notifs read-receipt flag not handled |
| MSC4233 | 🟥 ● | 0/0 | Remembering which server a user knocked through | Knocked-through server not remembered; leave and rejection paths unchanged |
| MSC4232 | 🟥 ● | 0/0 | Attribute-Based Access Control (ABAC) | ABAC permissions model; no room version implements it |
| MSC4228 | 🟥 ● | 0/0 | Search Redirection | optional 403 search redirection not used |
| MSC4226 | 🟥 ● | 0/0 | Reports as rooms | reports-as-rooms (m.report room type) not implemented |
| MSC4224 | 🟥 ● | 0/0 | CBOR Serialization | application/cbor content negotiation not implemented |
| MSC4223 | 🟥 ● | 0/0 | Error code for disallowing threepid unbinding | 3pid unbind/delete endpoints not implemented at all |
| MSC4218 | 🟥 ● | 0/0 | Improving performance of profile changes | synthetic events / m.room.user_profile not implemented |
| MSC4208 | 🟨 ◐ | 50/60 | Adding User-Defined Custom Fields to User Global Profiles | `u.*` fields can be set and read. No content filter, rate limit or off switch. |
| MSC4207 | 🟥 ● | 0/0 | Media identifier moderation policy | m.policy.rule.mxc not interpreted |
| MSC4204 | 🟥 ● | 0/0 | `m.takedown` moderation policy recommendation | no m.takedown recommendation handling |
| MSC4203 | ✅ ● | 100/100 | Sending to-device events to appservices | Bridges receive the to-device messages sent to their users |
| MSC4201 | 🟥 ● | 0/10 | Profiles as Rooms v2 | only generic /profile/{user} exists; no roomID profile lookup |
| MSC4198 | 🟥 ● | 0/0 | Usage of OIDC login_hint | login_hint not parsed on authorization, device or account-management paths |
| MSC4194 | 🟥 ● | 0/0 | Batch redaction of events by sender within a room (including soft failed events) | POST /rooms/{}/redact/user/{} not wired |
| MSC4188 | 🟥 ● | 0/0 | Handling HTTP 410 Gone Status in Matrix Server Discovery | 410 Gone not specially handled in well-known resolver |
| MSC4185 | 🟥 ● | 0/0 | Event Visibility API | no can_user_see_event endpoint |
| MSC4179 | 🟥 ● | 0/0 | Moderation event hiding | No m.moderation_hidden; edit fold demands same sender and type as the parent |
| MSC4177 | 🟥 ● | 0/0 | Add upload location hints proposal | no m.upload.locations or location query param |
| MSC4176 | 🟥 ● | 0/0 | Translatable Errors | no localized error messages map |
| MSC4174 | ✅&nbsp;●&nbsp;⚙️ | 90/100 | Web push | Web Push works; a push service's request to wait is forgotten at a restart ⚙️ `sending.retry_backoff_limit` |
| MSC4173 | 🟥 ● | 0/0 | test pusher | no /pushers/push test endpoint |
| MSC4168 | 🟨 ● | 20/40 | Update `m.space.*` state on room upgrade | Links are copied into the new room only, with `via` rewritten. Others stay old. |
| MSC4167 | 🟥 ● | 0/0 | Copy bans on room upgrade | bans not copied during room upgrade |
| MSC4166 | ✅ ● | 100/100 | Specify `/turnServer` response when no TURN servers are available | turnServer returns 404 M_NOT_FOUND when no TURN URIs configured |
| MSC4165 | ✅ ● | 100/100 | Remove own power level on deactivation | power level entry removed for self on deactivation |
| MSC4164 | ✅ ● | 100/100 | Leave all rooms on deactivation | deactivation leaves all joined/invited/knocked rooms |
| MSC4162 | 🟥 ● | 0/0 | One-Time Key Reset Endpoint | No /keys/reset endpoint; claims go by upload order, not by lowest key ID |
| MSC4155 | ✅ ● | 90/100 | Invite filtering | Six glob lists evaluated per sender; blanket block outranks the ignore list |
| MSC4154 | ✅ ● | 100/100 | Request max body size | max_request_size default 24MB, M_TOO_LARGE returns 413 |
| MSC4152 | 🟥 ● | 0/0 | Room labeling and filtering | room labels and /rooms/{roomId}/labels not implemented |
| MSC4149 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | Update CSP Directives for Media Repository | Media downloads and thumbnails can carry the whole proposed security policy ⚙️ `media.deny_framing`, `media.deny_inline_styles` |
| MSC4145 | 🟥 ● | 0/0 | Simple verified accounts | m.verified profile field and endpoint not implemented |
| MSC4141 | 🟥 ● | 0/0 | Time based notification filtering | time_and_day push rule condition not supported |
| MSC4136 | 🟥 ● | 0/0 | Shared retry hints between servers | retry_hints in /send_join response not implemented |
| MSC4128 | 🟨 ● | 70/70 | Error on invalid auth where it is optional | Invalid tokens are refused; appservices still act as a user on /versions |
| MSC4125 | ✅ ● | 80/100 | Specify servers to join via for federated invites | Sends, checks and uses `via`; ten servers at most, own inviter asked first |
| MSC4121 | ✅ ● | 100/100 | `m.role.moderator` `/.well-known/matrix/support` role. | m.role.moderator served via Ruma ContactRole alias and config |
| MSC4120 | 🟥 ● | 0/0 | Allow `HEAD` on `/download` | HEAD on /download not wired; routes mounted via Ruma metadata GET only |
| MSC4117 | 🟥 ● | 0/0 | Reinstating Events (Reversible Redactions) | m.room.reinstate (reversible redactions) not implemented |
| MSC4109 | 🟥 ● | 0/0 | Appservices &amp; soft-failed events | appservice v2/transactions endpoint with soft-failed events absent |
| MSC4108 | ✅ ◐ | 90/90 | Mechanism to allow OAuth 2.0 API sign in and E2EE set up via QR code | Device grant, other-device consent, signed keys; no login alert; client excluded |
| MSC4106 | 🟥 ● | 0/0 | Join as Muted | join-as-muted default_membership not implemented |
| MSC4104 | 🟥 ● | 0/0 | Auth Lock: Soft-failure-be-gone! | m.auth_lock event and auth-rule not implemented |
| MSC4103 | 🟥 ◐ | 0/0 | Make threaded read receipts opt-in in /sync | threaded_read_receipts sync filter not implemented |
| MSC4102 | 🟥 ◐ | 0/0 | Clarifying precedence in threaded and unthreaded read receipts in EDUs | unthreaded-takes-precedence aggregation rule not enforced |
| MSC4100 | 🟥 ● | 0/0 | Scoped signing keys | scoped signing keys / X-Matrix-Scoped not implemented |
| MSC4096 | 🟥 ● | 0/0 | Proposal to make forceTurn option configurable server-side | forceTurn not advertised in well-known |
| MSC4094 | 🟥 ● | 0/0 | Sync Server and Client Times with endpoint | GET /_matrix/client/v3/get_server_now endpoint missing |
| MSC4089 | 🟥 ● | 0/0 | Delivery Receipts | m.delivery receipts not implemented |
| MSC4084 | 🟥 ● | 0/0 | Improving security of MSC2244 | v4 send endpoint with UIA for redactions not implemented |
| MSC4083 | 🟥 ● | 0/0 | Delta-compressed E2EE file transfers | delta-compressed media transfers not implemented |
| MSC4081 | 🟥 ● | 0/0 | Eagerly sharing fallback keys with federated servers | eager fallback key sharing not implemented |
| MSC4080 | 🟥 ● | 0/0 | Cryptographic Identities (Client-Owned Identities) | cryptographic identities/send_pdus endpoint not implemented |
| MSC4079 | 🟥 ● | 0/0 | Server-Defined Client Landing Pages | landing_page in well-known not implemented |
| MSC4078 | 🟥 ● | 0/0 | Registering pushers against push notification services should forward back fa... | upstream_errcode/upstream_error not surfaced from /pushers/set |
| MSC4075 | 🟥 ● | 0/0 | MatrixRTC Notification Event (call ringing) | New RTC push defaults absent; client signalling excluded |
| MSC4074 | 🟥 ● | 0/0 | Server side annotation aggregation | server-side annotation aggregation not implemented |
| MSC4071 | 🟥 ● | 0/0 | Pagination Token Headers | No X-Matrix-Pagination-* header handling. |
| MSC4062 | 🟨 ◐ | 50/50 | Add a push rule tweak to disable email notification | Custom tweak round trips through ruma; email pusher ignores dont_email |
| MSC4060 | 🟥 ● | 0/0 | Accept room rules before speaking | No m.room.rules state event or acceptance gating. |
| MSC4057 | 🟥 ● | 0/0 | Static Room Aliases | No .well-known/matrix/rooms lookup before federation directory. |
| MSC4056 | 🟥 ● | 0/0 | Role-Based Access Control (mk II) | No m.role / m.role_map RBAC support. |
| MSC4053 | 🟥 ◐ | 0/0 | Extensible Events - Mentions mixin | No mixin push rules with room_version_supports condition. |
| MSC4049 | 🟥 ● | 0/0 | Sending events as a server or room | No room version permitting non-user-ID senders. |
| MSC4048 | 🟥 ● | 0/0 | Authenticated key backup | No m.backup.v2.curve25519-aes-sha2 algorithm or backup_mac handling. |
| MSC4047 | 🟥 ● | 0/0 | Send Keys | No m.room.send_key state event or send-key auth path. |
| MSC4046 | 🟥 ● | 0/0 | Make &amp; send PDU endpoints | None of the four make_pdu/send_pdu endpoints implemented. |
| MSC4045 | 🟥 ● | 0/0 | Deprecating the use of IP addresses in server names | No room version banning IP-literal server names. |
| MSC4044 | 🟥 ● | 0/0 | Enforcing user ID grammar in rooms | No room version enforcing strict user ID grammar. |
| MSC4043 | 🟥 ● | 0/0 | Presence Override API | No /presence/{userId}/override endpoint. |
| MSC4042 | 🟥 ● | 0/0 | Disabled Presence State | No fourth presence state; Tuwunel serves online, offline, unavailable, busy |
| MSC4038 | 🟥 ● | 0/0 | Key backup for MLS | No MLS or m.dmls_backup.v1.aes-hmac-sha2 backup algorithm support. |
| MSC4034 | 🟥 ● | 0/0 | Media limits | No /usage endpoint and no m.storage.* fields in /config. |
| MSC4033 | 🟥 ● | 0/0 | Explicit ordering of events for receipts | No order field on events or receipts. |
| MSC4032 | ✅ ● | 100/100 | Asset Collections | account-data passthrough (2026-06-22 ruling); both keys stored, served, synced |
| MSC4031 | 🟥 ● | 0/0 | Pre-generating invites and room invite codes | pre-generated invites and m.room.invite state event not implemented |
| MSC4029 | 🟨&nbsp;◐&nbsp;⚙️ | 40/50 | Fixing `X-Matrix` request authentication | Every request's signature is checked, but an expired key still passes ⚙️ `federation.keys.trusted_servers` |
| MSC4028 | 🟥 ● | 0/0 | Push all encrypted events except for muted rooms | No .m.rule.encrypted_event override in the default ruleset Tuwunel serves |
| MSC4027 | 🟥 ● | 0/0 | Custom Images in Reactions | shortcode 100-byte limit unenforced on send; rendering itself is client scope |
| MSC4023 | 🟥 ● | 0/0 | Thread ID for second-order relation | unsigned.thread_id not added to events |
| MSC4021 | 🟥 ● | 0/0 | Archive client controls | m.room.archive_controls not relayed in /publicRooms |
| MSC4020 | 🟥 ● | 0/0 | Room model configuration | m.room.create model object flagging not supported |
| MSC4019 | 🟥 ● | 0/0 | Encrypted event relationships | m.room.relationship_encryption flag not handled by server |
| MSC4016 | 🟥 ● | 0/0 | Streaming and resumable E2EE file transfer with random access | No tus, no Range, no incremental serve; MSC2246 async upload still buffers |
| MSC4014 | 🟥 ● | 0/0 | Pseudonymous Identities | pseudonymous identities (sender_key, mxid_mapping) not implemented |
| MSC4011 | 🟥 ● | 0/0 | Thumbnail media negotiation | thumbnail Accept header negotiation not implemented |
| MSC4005 | 🟥 ◐ | 0/0 | Explicit read receipts for sent events | Server does not auto-generate read receipt on send |
| MSC4002 | 🟥 ● | 0/0 | Walkie talkie | No server side speaker lock; walkie, ptt, floor lock absent from src and ruma |
| MSC4001 | 🟥 ● | 0/0 | Return start of room state at context endpoint | context returns state at LAST event, MSC asks for state at FIRST |
| MSC4000 | 🟥 ● | 0/0 | Forwards fill (`/backfill` forwards) | forwards_fill federation endpoint not implemented |
| MSC3999 | 🟥 ● | 0/0 | Add causal parameter to `/timestamp_to_event` | timestamp_to_event causal event_id parameter not supported |
| MSC3998 | 🟥 ● | 0/0 | Add timestamp massaging to `/join` and `/knock` | join/knock ts query param not honored |
| MSC3997 | 🟥 ● | 0/0 | Add timestamp massaging to `/createRoom` | createRoom ts query param not honored (always timestamp: None) |
| MSC3996 | 🟥 ● | 0/0 | Encrypted mentions-only rooms | m.has_mentions cleartext flag and is_encrypted_mention rule not present |
| MSC3995 | 🟥 ● | 0/0 | Linearized Matrix | Linearized Matrix hub/participant architecture not implemented |
| MSC3994 | 🟥 ● | 0/0 | Display why an event caused a notification | rule_kind/rule_id not added to /notifications |
| MSC3993 | 🟥 ● | 0/0 | Room takeover | room takeover variants not implemented |
| MSC3991 | 🟥 ● | 0/0 | Power level up! Taking the room to new heights | raise own power level above max not allowed |
| MSC3984 | 🟥 ● | 0/0 | Sending key queries to appservices | Sending key queries to appservices intentionally removed |
| MSC3983 | 🟥 ● | 0/0 | Sending One-Time Key (OTK) claims to appservices | OTK claim proxy to appservice intentionally removed |
| MSC3982 | 🟥 ● | 0/0 | Limit maximum number of events sent to an AS | no 100-event cap on appservice transactions |
| MSC3964 | 🟥 ● | 0/0 | Notifications for room tags | room_tag push condition not implemented |
| MSC3963 | 🟥 ● | 0/0 | Oblivious Matrix over HTTPS | Oblivious MoH endpoints absent |
| MSC3947 | 🟥 ● | 0/0 | Allow Clients to Request Searching the User Directory Constrained to Only Hom... | exclude_sources parameter on user_directory/search not implemented. |
| MSC3944 | 🟥 ● | 0/0 | Dropping stale send-to-device messages | Stale-to-device cancellation/dedup logic not implemented. |
| MSC3934 | 🟥 ● | 0/0 | Bulk push rules change endpoint | PUT /pushrules_bulk/.../actions and /enabled endpoints not implemented. |
| MSC3933 | 🟥 ● | 0/0 | Core push rules for Extensible Events | Extensible-event default underride push rules not added. |
| MSC3932 | 🟥 ● | 0/0 | Extensible events room version push rule feature flag | Extensible-event room version push rule gating not enabled. |
| MSC3931 | 🟥 ● | 0/0 | Push rule condition for room version features | room_version_supports push condition not enabled in tuwunel. |
| MSC3926 | 🟥 ● | 0/0 | Disable server-default notifications for bot users by default | enable_predefined_push_rules registration body field not implemented. |
| MSC3922 | 🟥 ● | 0/0 | Removing SRV records from homeserver discovery | SRV record discovery still active; would need code removal. |
| MSC3917 | 🟥 ● | 0/0 | Cryptographically Constrained Room Membership | Cryptographic membership (RRK / RSK / signed memberships) not implemented. |
| MSC3914 | 🟥 ● | 0/0 | Matrix native group call push rule | .m.rule.room.call push rule + call_started condition not implemented. |
| MSC3911 | 🟥 ● | 0/0 | Linking media to events | attach_media query, /media/copy, restrictions block in federation media not p... |
| MSC3909 | 🟥 ● | 0/0 | Membership based mutes | Membership-based mutes via new mute/leave-mute states; not implemented. |
| MSC3908 | 🟥 ● | 0/0 | Expiring Policy List Recommendations | no policy-list consumer; expiry never read, no expiry-driven reversal |
| MSC3907 | 🟥 ● | 0/0 | Mute Policy Recommendation | no policy-list consumer, so m.mute is never applied (suspension exists, unwired) |
| MSC3901 | 🟥 ◐ | 0/0 | Deleting State | meta-MSC of sub-proposals; obsolete-state cleanup not implemented |
| MSC3896 | 🟥 ● | 0/0 | Appservice media | appservice media namespace not implemented |
| MSC3895 | 🟥 ● | 0/0 | Federation API Behaviour of Partial-State Resident Servers | M_UNABLE_DUE_TO_PARTIAL_STATE error code not implemented |
| MSC3890 | ✅ ● | 100/100 | Remotely silence local notifications | device removal deletes local_notification_settings via MSC3391 tombstone |
| MSC3883 | 🟥 ● | 0/0 | Fundamental state changes | draft proposal, no concrete API; would require new room version |
| MSC3881 | 🟥 ● | 0/0 | Remotely toggling push notifications for another client | pusher enabled and device_id fields not exposed |
| MSC3874 | 🟥 ● | 0/0 | MSC3874 Loading Messages excluding Threads | rel_types and not_rel_types filters absent; org.matrix.msc3874 not advertised |
| MSC3872 | 🟥 ◐ | 0/0 | Order of rooms in Spaces | manual room ordering in spaces; vague proposal, no API defined |
| MSC3871 | 🟥 ● | 0/0 | Gappy timeline | No gaps field on /messages and no org.matrix.msc3871 versions flag |
| MSC3870 | 🟥 ● | 0/0 | Async media upload extension: upload to URL | upload_url field and /complete endpoint not implemented |
| MSC3865 | ✅ ● | 100/100 | User-given attributes for users | client-side; uses generic account_data endpoints already implemented |
| MSC3864 | ✅ ● | 100/100 | User-given attributes for rooms | client-side; uses generic account_data endpoints already implemented |
| MSC3851 | 🟥 ● | 0/0 | Allow custom room presets when creating a room | only standard RoomPreset variants accepted; no custom string presets |
| MSC3848 | 🟥 ● | 0/0 | Introduce errcodes for specific event sending failures. | no M_INSUFFICIENT_POWER/M_NOT_JOINED/M_ALREADY_JOINED errcodes emitted |
| MSC3847 | 🟥 ● | 0/0 | Ignoring invites with policy rooms | no policy room handling for m.policies account data |
| MSC3843 | 🟥 ● | 0/0 | Reporting content over federation | Federated report endpoint absent; client report handling is separate |
| MSC3840 | 🟥 ◐ | 0/0 | Ignore invites | client-side ignored invites account data; no server behavior required |
| MSC3839 | 🟥 ● | 0/0 | primary-identity-as-key | No public-key identity or challenge login; five login types, none key-based |
| MSC3837 | 🟥 ● | 0/0 | Cascading profile tags for push rules | no profile_tags array; only single profile_tag handled |
| MSC3834 | 🟥 ● | 0/0 | Opportunistic user key pinning (TOFU) | TOFU signing key is client-side; no server hooks |
| MSC3815 | ✅ ● | 100/100 | 3D Worlds | m.world.profile global account data passthrough; 3D and world state excluded |
| MSC3814 | ✅ ● | 90/90 | Dehydrated devices with SSSS | Events served over GET with from paging; POST kept for older clients |
| MSC3803 | ✅ ● | 100/100 | Matrix Widget API v2 | m.widgets account data passthrough; widget protocol and room state excluded |
| MSC3767 | 🟥 ● | 0/0 | Time based notification filtering | time_and_day push condition not present |
| MSC3759 | 🟥 ● | 0/0 | Leave event metadata for deactivated users | deactivation leaves omit m.deactivated metadata |
| MSC3744 | 🟥 ● | 0/0 | Support for flexible authentication | no flexible-auth /register or /account/authenticator endpoints |
| MSC3726 | 🟥 ● | 0/0 | Safer Password-based Authentication with BS-SPEKE | open MSC; no BS-SPEKE login/register/password flows |
| MSC3723 | 🟥 ● | 0/0 | Federation `/versions` | open MSC; no /_matrix/federation/versions endpoint |
| MSC3713 | 🟥 ● | 0/0 | Alleviating ACL exhaustion with ACL Slots | open MSC; no ACL slot state-key handling |
| MSC3682 | 🟥 ● | 0/0 | Sending Account Data to Application Services | AS transactions do not include account_data field |
| MSC3673 | 🟥 ● | 0/0 | Encrypting ephemeral data units | branch MSC; no encrypted EDU envelope support |
| MSC3672 | 🟥 ● | 0/0 | Sharing ephemeral streams of location data | branch MSC; no m.beacon EDU support or location streaming |
| MSC3664 | ✅&nbsp;●&nbsp;⚙️ | 80/90 | Pushrules for relations | Reply and reaction rules work; a rule with only a key or pattern is accepted ⚙️ `push.msc3664_related_event_match` |
| MSC3644 | 🟥 ◐ | 0/0 | Extensible Events: Edits and replies | Plain edits lacking m.new_content or changing type go unbundled; rest is client |
| MSC3618 | 🟥 ◐ | 0/0 | Simplify federation `/send` response | branch MSC; tuwunel returns full pdus map per current spec |
| MSC3593 | 🟥 ● | 0/0 | Safety Controls through a generic Administration API | none of the proposed /admin/* endpoints exist; tuwunel uses admin room |
| MSC3571 | 🟥 ● | 0/0 | Aggregation pagination | no /aggregations endpoint; no aggregation pagination |
| MSC3570 | 🟥 ◐ | 0/0 | Relation history visibility changes | no special history visibility for relations; new room version needed |
| MSC3547 | 🟥 ● | 0/0 | Allow appservice bot user to read any rooms the appservice is part of | Only /joined_members admits an AS; no versions flag, other 6 routes unchanged |
| MSC3488 | 🟥 ◐ | 10/10 | m.location: Extending events with location data | location event types pass through; no m.tile_server in well-known |
| MSC3480 | 🟨 ● | 50/60 | Make device names private | Other servers get no device names, but users here still see each other's. |
| MSC3469 | 🟥 ○ | 0/0 | Mandate HTTP Range on Content Repository Endpoints | depends on object_store / hyper response writer for ranges |
| MSC3468 | 🟥 ● | 0/0 | MXC to Hashes | no MXC-to-hash endpoints; no /clone or /hash routes |
| MSC3414 | 🟥 ● | 0/0 | Encrypted state events | no encrypted state event handling or encrypted_state in publicRooms |
| MSC3395 | 🟥 ● | 0/0 | Synthetic Appservice Events | no synthetic appservice events emitted on register/login/logout |
| MSC3394 | 🟥 ● | 0/0 | New auth rule that only allows someone to post a message in relation to anoth... | no auth rule restricting top-level vs threaded messages |
| MSC3389 | 🟥 ● | 0/0 | Redaction changes for events with a relation | no m.relates_to preservation in redactions |
| MSC3386 | 🟥 ● | 0/0 | Unified Join Rules | no unified allow_join/allow_knock; no new room version |
| MSC3385 | 🟨 ◐ | 50/60 | Bulk small improvements to room upgrades | Tags and direct chats carry over; pinned messages and much other state do not |
| MSC3361 | 🟥 ● | 0/0 | Opportunistic Direct Push | no direct pusher kind or notifications in sync |
| MSC3360 | 🟥 ● | 0/0 | Server Status | no /server/status endpoint or m.server.status event |
| MSC3359 | 🟥 ● | 0/0 | Delayed Push | no jitter pusher field; not advertised in versions |
| MSC3356 | 🟥 ● | 0/0 | Add additional OpenID user info fields | openid userinfo returns only sub |
| MSC3338 | 🟥 ● | 0/0 | Adding iframe specifics to preview json | The html of an oEmbed answer is not read; no matrix:iframe tags in previews |
| MSC3325 | 🟥 ● | 0/0 | Upgrading invite-only rooms | upgrade does not switch invite-only rooms to restricted |
| MSC3277 | 🟥 ● | 0/0 | Scheduled messages | no scheduled-message at= query param support |
| MSC3269 | 🟥 ● | 0/0 | An error code for busy servers | no M_SERVER_BUSY error code |
| MSC3262 | 🟥 ● | 0/0 | aPAKE authentication | SRP6a aPAKE login/registration not implemented |
| MSC3230 | ✅ ● | 100/100 | Spaces top level order | room account data passthrough (m.space_order); ordering logic client-side |
| MSC3219 | 🟥 ● | 0/0 | Space Flair | space flair events and member flag not implemented |
| MSC3216 | 🟥 ● | 0/0 | Synchronized access control for Spaces | space-level synchronized PL replication absent |
| MSC3214 | ✅ ◐ | 90/100 | Allow overriding `m.room.power_levels` using `initial_state` | initial_state PL effectively replaces default via later append |
| MSC3202 | 🟨 ● | 70/80 | Encrypted Appservices | No device_lists.left; appservice requests never update a device's last seen |
| MSC3192 | 🟥 ● | 0/0 | Batch state endpoint | batch_state endpoint not implemented |
| MSC3189 | 🟥 ● | 0/0 | Per-room/per-space profiles | per-room/space scoped profile API not implemented |
| MSC3144 | 🟥 ● | 0/0 | Allow Widgets By Default in Private Rooms | private_chat preset does not lower widgets PL |
| MSC3079 | 🟥 ● | 0/0 | Low Bandwidth Client-Server API | branch; no CoAP/CBOR/DTLS support |
| MSC3051 | 🟥 ◐ | 0/0 | A scalable relation format | open; m.relations array not handled |
| MSC3038 | 🟥 ● | 0/0 | Typed Typing Notifications | branch; no events field on typing |
| MSC3032 | 🟥 ◐ | 20/20 | Thoughts on updating presence | effective presence; busy supported, profile-as-rooms absent |
| MSC3020 | 🟥 ◐ | 0/0 | Support for private federation networks | branch; same proposal as MSC3018, not implemented |
| MSC3018 | 🟥 ◐ | 0/0 | Support for private federation networks | branch; no m.networks capability or network query |
| MSC3015 | ✅ ● | 100/100 | Room state personal overrides | override.* room account data rides the generic per-room endpoint and sync |
| MSC3014 | 🟥 ● | 0/0 | HTTP Pushers for the full event with extra rooms information | open; no full_event_with_rooms pusher format |
| MSC3009 | ✅ ● | 100/100 | Websocket transport for client &lt;--&gt; widget communications | m.widgets account data passthrough; transports field opaque; client ws excluded |
| MSC3008 | ✅ ● | 100/100 | Scoped access for widgets | m.widgets account data passthrough; auth.scopes opaque; OAuth, client excluded |
| MSC2970 | 🟨 ◐ | 30/40 | Remove pusher path requirement | The standard path is still added to push URLs, so other paths never work |
| MSC2962 | 🟥 ● | 0/0 | Managing power levels via Spaces | no auto_users or m.room.power_level_mappings handling |
| MSC2961 | 🟥 ◐ | 0/10 | External Signatures | endpoint accepts arbitrary signature keys; object form discarded |
| MSC2949 | ✅ ◐ | 100/100 | Proposal to clarify "Requires auth" and "Rate-limited" in the spec | own auth and rate policy diverges from spec annotations; client advice excluded |
| MSC2943 | 🟥 ● | 0/0 | Return an event ID for membership endpoints | membership endpoint responses lack event_id |
| MSC2938 | 🟥 ● | 0/0 | Report content to moderators | Moderator report delivery absent; reporting client UX excluded. |
| MSC2923 | 🟥 ◐ | 0/0 | Matrix to Matrix connections | speculative idea-stage; no concrete API |
| MSC2895 | 🟨 ● | 20/30 | Improving the way membership lists are queried | membership filter present but single valued; no /rooms, joined_* not deprecated |
| MSC2883 | 🟥 ● | 0/0 | [WIP] Matrix-flavoured MLS | WIP MLS; no DMLS support |
| MSC2882 | 🟥 ◐ | 0/0 | [WIP] Tempered Transitive Trust | WIP; new public_user_signing key, m.device.signature EDU not implemented |
| MSC2872 | ✅ ● | 100/100 | Move the widget `title` to the root | m.widgets account data passthrough; top-level title opaque; client UI excluded |
| MSC2855 | 🟥 ◐ | 0/0 | Server-Initiated Client Clear-Cache &amp; Reload | no clear-cache signal mechanism |
| MSC2848 | 🟥 ● | 0/10 | Globally unique event IDs | only legacy GET /event/:eventId; new room-scoped path absent |
| MSC2846 | 🟥 ● | 0/0 | Decentralizing media through CIDs | open; CID-based MXC URLs not implemented |
| MSC2845 | ✅ ● | 100/100 | Thirdparty Lookup API for Telephone Numbers | Phone lookups reach any bridge that declares the protocol, as sent. |
| MSC2836 | 🟥 ● | 0/0 | Threading | no event_relationships endpoint |
| MSC2828 | 🟥 ◐ | 0/0 | Proposal to restrict allowed user IDs over federation | no extended_user_id_char auth rule restriction |
| MSC2815 | ✅ ● | 90/100 | Proposal to allow room moderators to view redacted event content | Works. Content that never arrived is reported as deleted |
| MSC2812 | 🟥 ● | 0/0 | Role-based power structures | role-based power proposal still draft; no m.role events |
| MSC2802 | 🟥 ● | 0/0 | Full Room Abstraction | open meta proposal to redesign spec; not implementable as-is |
| MSC2787 | 🟥 ● | 0/0 | Portable Identities | no UPK/UDK/attestation infrastructure |
| MSC2785 | 🟥 ● | 0/0 | Event notification attributes and actions | no notification_attribute_data or notifications_profile endpoints |
| MSC2782 | ✅ ● | 90/90 | Pushers with the full event content | full_event opt-in works; membership absent, user_is_target now correct |
| MSC2772 | 🟥 ◐ | 0/0 | Notifications for Jitsi Calls | no .m.jitsi default underride push rules |
| MSC2757 | 🟥 ● | 0/0 | Sign Events | No event_signing key type; no client signature plumbing |
| MSC2755 | 🟥 ● | 0/0 | Lazy load rooms | No room_limit_by_complexity filter handling |
| MSC2753 | 🟥 ● | 0/0 | Peeking via Sync (Take 2) | No /peek or /unpeek; no peek section in sync |
| MSC2749 | 🟥 ● | 0/0 | Per-user E2EE on/off setting | No m.encryption capability; no force/preference logic |
| MSC2730 | 🟥 ● | 0/0 | Verifiable forwarded events | No /forward/{targetRoomId}; no signature validation |
| MSC2716 | 🟥 ● | 0/0 | Incrementally importing history into existing rooms | No /batch_send; no m.room.insertion/batch/marker handling |
| MSC2695 | 🟨 ● | 40/40 | Get event by ID over federation | Federation /event exists; no client /events/{eventId} revival |
| MSC2673 | 🟥 ● | 0/0 | Notification Levels | No notification_levels concept; push rules used |
| MSC2596 | 🟥 ◐ | 0/0 | Proposal to always allow rescinding invites | Vendor room version net.maunium.msc2596 not registered; no rescind exception ... |
| MSC2513 | 🟥 ◐ | 0/10 | Allow clients to specify content for membership events | Membership endpoints accept reason only; no content body param |
| MSC2499 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | Fixes for Well-known URIs | Server discovery and served files; client flow and identity API excluded ⚙️ `network.http.ip_range_denylist` |
| MSC2487 | 🟥 ◐ | 0/0 | Filtering for Appservices | No filter field on appservice registration |
| MSC2477 | 🟥 ◐ | 0/0 | User-defined ephemeral events in rooms | No PUT /rooms/{roomId}/ephemeral/{type}/{txnId} route |
| MSC2474 | ✅ ● | 100/100 | Add key backup version to SSSS account data | plaintext version in m.megolm_backup.v1 kept verbatim; client matching excluded |
| MSC2448 | 🟨 ● | 10/20 | Using BlurHash as a Placeholder for Matrix Media | The server makes no BlurHash and drops one that is sent with an avatar |
| MSC2444 | 🟨 ● | 30/30 | Proposal for implementing peeking over federation (peek API) | world_readable allowed on some federation reads; no /peek subscription API |
| MSC2438 | 🟥 ● | 0/10 | Local and Federated User Erasure Requests | deactivate present but no erase param, no fed/AS erase endpoints |
| MSC2437 | ✅ ◐ | 100/100 | Store tagged events in Room Account Data | m.tagged_events stored via existing room account_data routes |
| MSC2413 | 🟥 ● | 0/0 | Remove client_secret | requestToken routes served, but client_secret stays required by the ruma type |
| MSC2391 | 🟥 ● | 0/0 | Federation point-queries. | No federation point-query state endpoint |
| MSC2388 | 🟥 ● | 0/0 | Toward the EDU-to-PDU transition: Read Receipts. | Receipts are EDU only; no m.receipt PDU and no m.read rel_type in either tree |
| MSC2380 | 🟥 ● | 0/0 | Matrix Media Information API | No /media/r0/info/{origin}/{media_id} endpoint |
| MSC2379 | 🟥 ● | 0/0 | MSC 2379: Add /versions endpoint to Appservice API. | No /_matrix/app/versions probe code |
| MSC2375 | 🟥 ◐ | 0/0 | Appservice Invite States | Appservice transactions send raw PDU JSON without invite_room_state injection |
| MSC2370 | 🟥 ● | 0/0 | Resolve URL API | No /resolve_url endpoint in source |
| MSC2326 | 🟥 ● | 0/0 | Label based filtering | Label filtering absent; client hashtags and hashing excluded. |
| MSC2316 | 🟥 ● | 0/0 | Federation queries to aid with database recovery | No /_matrix/federation/v1/query/members route |
| MSC2315 | ✅ ● | 100/100 | Allow users to select "none" as an integration manager | m.integrations kept verbatim incl. unstable name; client rendering excluded |
| MSC2301 | 🟥 ● | 0/0 | Proposal for an /info endpoint on the CS API | No /info merger of /versions; no branding fields exposed |
| MSC2300 | 🟥 ● | 0/0 | Proposal for a /ping endpoint on the CS API | No GET /_matrix/client/r0/ping route |
| MSC2278 | 🟥 ◐ | 0/10 | Proposal for deleting content for expired and redacted messages | No DELETE /media client API; only admin-only delete helper |
| MSC2270 | 🟨 ● | 30/30 | Proposal for ignoring invites | m.ignored_room_list absent; generic account-data store only, no sync filter |
| MSC2228 | 🟥 ● | 0/0 | Proposal for self-destructing messages | self_destruct fields not honored |
| MSC2214 | 🟥 ● | 0/0 | Joining upgraded private rooms | m.room.previous_member event not implemented |
| MSC2213 | 🟥 ● | 0/0 | Rejoinability of private rooms | rejoin_rule field not implemented |
| MSC2212 | 🟥 ● | 0/0 | Third party user power levels | third_party_users not present in PL handling or auth rules |
| MSC2211 | 🟥 ● | 0/0 | Identity Servers Storing Threepid Hashes at Rest | no identity-server client at all; IS hash-at-rest storage and API excluded |
| MSC2199 | 🟥 ● | 0/0 | Canonical DMs (server-side middle ground edition) | no m.kind in sync summary; uses legacy m.direct account data |
| MSC2190 | ✅ ◐ | 80/80 | Allow appservice bots to use /sync | appservice token defaults to sender_localpart user |
| MSC2162 | 🟥 ● | 0/0 | Signaling Errors at Bridges | no m.bridge_error on appservice delivery failure; absent in src and ruma |
| MSC2127 | 🟥 ● | 0/0 | Proposal for a federation capabilities API | federation /capabilities and per-room capabilities not present |
| MSC2108 | 🟥 ● | 0/0 | Sync over Server Sent Events | no /sync/sse or text/event-stream paths |
| MSC2102 | 🟥 ◐ | 0/0 | Enforce Canonical JSON on the wire for the S2S API | no canonical-JSON wire enforcement on inbound S2S |
| MSC1974 | 🟥 ● | 0/0 | Crypto Puzzle Challenge | open; hashcash-style proof-of-work never adopted |
| MSC1973 | 🟥 ● | 0/0 | Hash Key User ID | open; speculative scheme never adopted |
| MSC1921 | 🟥 ◐ | 0/0 | Cancellation of 3pid validation tokens | 3pid cancelToken endpoints not implemented; 3pid stack stubbed |
| MSC1862 | 🟥 ◐ | 20/20 | Presence flag for capabilities API | presence on/off enforced; m.presence not in /capabilities response |
| MSC1797 | 🟥 ● | 0/0 | Proposal for more granular profile error codes | branch; M_USER_NOT_FOUND/M_PROFILE_* error codes not used |
| MSC1780 | 🟥 ● | 0/0 | Add DIDs and DID names as admin accounts to HS | open; m.did medium not supported in 3pid endpoints |
| MSC1768 | 🟥 ● | 0/0 | Proposal to authenticate with public keys | open; m.login.proof.* not implemented |
| MSC1763 | 🟥 ● | ?/0 | Proposal for specifying configurable per-room message retention periods. | no m.room.retention support; /retention/configuration endpoint absent |
| MSC1762 | 🟥 ● | 0/0 | Support user-owned identifiers as new 3PID type | no m.did mediums; ruma Medium is email or msisdn; 3PID invites rejected |
| MSC1740 | 🟥 ◐ | ?/0 | Using the Accept header to select an encoding | no Accept-based content negotiation; only application/json supported |
| MSC1607 | 🟥 ◐ | 0/0 | Proposal for room alias grammar | alias parsing delegated to Ruma RoomAliasId; no NFKC/punycode/blacklist logic |
| MSC1236 | ✅ ● | 100/100 | Matrix Widget API v2 | [→ MSC4411] m.widgets via generic account data; widget API/UI and room state ... |
| MSC1228 | 🟥 ● | ?/0 | Removing MXIDs from events | removing mxids never merged; no user_room_key or pseudo IDs in src |

## Closed

Sorted by MSC number, highest first. Out-of-scope rows are listed
in the [Out of scope](#out-of-scope) section.

| MSC | Status | Impl | Title | Note |
|---|---|---:|---|---|
| MSC4465 | 🟥 ● | 0/0 | On-Demand Fetch for Missing Events | GET /event/{eventId} returns M_NOT_FOUND; no federation fallback. |
| MSC4463 | 🟥 ◐ | 0/0 | Backfilling Pinned Events | No pinned-events backfill on join or on pinned_events update. |
| MSC4447 | 🟥 ● | 0/0 | Move OpenID userinfo endpoint out of `/_matrix/federation` | Old /federation/v1/openid/userinfo present; new /_matrix/openid/v1/userinfo n... |
| MSC4435 | 🟥 ● | 0/0 | Room slowmode | No m.room.slowmode handling |
| MSC4418 | 🟥 ● | 0/0 | Make `destination` a required server authentication field | A request without a destination is accepted, as the current spec asks |
| MSC4415 | 🟨 ● | 0/50 | Make `/_matrix/client/v3/admin/whois/{userId}` only available to admins | whois is served, but a non admin may still look up their own user |
| MSC4403 | 🟥 ● | 0/0 | Forbid `event_id` on PDUs received over federation | new room version forbidding event_id on PDUs; com.nhjkl.msc4403.opt2 absent. |
| MSC4400 | 🟥 ● | 0/0 | Remove the depth field from PDUs | new room version removing depth field; com.nhjkl.msc4400.opt1 absent. |
| MSC4390 | 🟥 ● | 0/0 | Room Blocking API | [→ MSC4375?] no client admin endpoints for room block/delete; only federation... |
| MSC4384 | 🟨 ◐ | ?/50 | Supporting alternative room directory sorting | Largest-first sort is hardcoded; no alt-sort hook |
| MSC4375 | 🟥 ● | 0/0 | Admin Room Management | No /_matrix/client/v1/admin/rooms/* endpoints |
| MSC4373 | 🟥 ● | 0/0 | Server opt-out of specific EDU types | No federation EDU-type preference endpoint is registered |
| MSC4329 | 🟥 ● | 0/0 | Inviting with authorization | federation /v3/invite with create event in `state` not implemented |
| MSC4324 | ✅ ◐ | 80/80 | Fixing MSC4289's power level for tombstones | tombstone PL=150 set; matches highest-anchored intent for default config |
| MSC4317 | 🟥 ● | 0/0 | Signed profile data | signed profile data; no `m.signed` profile field handling |
| MSC4316 | 🟥 ● | 0/0 | External cross-signing signatures with X.509 certificates and (semi-)automate... | X.509 cross-signing; no `external` signature support |
| MSC4299 | ✅ ◐ | 100/100 | trusted users | Generic account data stores and syncs m.trusted_users; no trust logic to break |
| MSC4294 | 🟥 ● | 0/0 | Ignore and mass ignore invites | no ignored_inviters list, no auto invite cleanup |
| MSC4276 | 🟥 ● | 0/0 | Soft unfailure for self redactions | no self-redaction soft-fail bypass |
| MSC4231 | ✅ ● | 100/100 | Backwards compatibility for media captions | Threads off a caption fallback are refused; the rest is client work |
| MSC4214 | 🟥 ● | 0/0 | Embedding Widgets in Messages | closed MSC; m.widget event/capability not implemented |
| MSC4202 | 🟥 ◐ | 20/20 | Reporting User Profiles | client report endpoint exists; federation forwarding absent |
| MSC4184 | 🟥 ● | 0/0 | Dynamic Notification Suppression | no m.push_rules_executed field on events |
| MSC4158 | ✅ ◐ | 80/100 | MatrixRTC focus information in .well-known | rtc_foci exposed in .well-known/matrix/client |
| MSC4148 | 🟥 ● | 0/0 | Permitting HTTP(S) URLs for SSO IdP icons | SSO IdP icon limited to mxc URIs in config; HTTP(S) not allowed |
| MSC4124 | 🟥 ● | 0/0 | Simple Server Authorization | m.server.knock/participation auth events not implemented |
| MSC4123 | 🟥 ● | 0/0 | Allow `knock` -&gt; `join` transition | new room version with knock to join transition not implemented |
| MSC4107 | 🟥 ● | 0/0 | Feature-focused versioning | features key on /versions not added |
| MSC4098 | 🟥 ● | 0/0 | Use the SCIM protocol for provisioning | SCIM user provisioning endpoints absent (closed MSC) |
| MSC4097 | 🟥 ● | 0/0 | Interactions between media redirection and authentication | media redirect symmetric encryption not implemented |
| MSC4086 | 🟥 ● | 0/0 | Event media reference counting | event-media reference counting not implemented |
| MSC4076 | ✅ ● | 80/100 | Let E2EE clients calculate app badge counts themselves (disable_badge_count) | Apps can opt out of badge counts; `unread` counts notifications, not rooms |
| MSC4072 | 🟥 ● | 0/0 | Handling devices with no one-time keys in `/keys/claim` | Missing/exhausted devices are filtered out, not returned as empty objects. |
| MSC4059 | 🟥 ● | 0/0 | Mutable event content | No mutable-event EDU or hashes-omitted detection. |
| MSC4058 | 🟥 ● | 0/0 | Additive Events | No m.additive EDU or unsigned.m.additive metadata pipeline. |
| MSC4051 | ✅ ◐ | 80/80 | Using the create event as the room ID | V12 RoomVersionRules.room_create_event_id_as_room_id dispatched. |
| MSC4037 | ✅ ○ | 90/100 | Thread root is not in the thread | Receipts allowed for thread roots; spec wording is mostly client-facing. |
| MSC4018 | 🟥 ● | 0/0 | Reliable call membership | Reliable call membership endpoints (PUT/DELETE) not present |
| MSC4015 | 🟨 ◐ | 70/70 | Voluntary Bot indicators | MSC4133 profile serves the bot key; no copy into m.room.member on join |
| MSC3975 | 🟥 ● | 0/0 | rel_type for Replies | m.reply rel_type not handled |
| MSC3968 | 🟥 ● | 0/0 | Poorer features | m.room.event_features state event not enforced |
| MSC3961 | ✅ ● | 90/100 | Sliding Sync Extension: Typing Notifications | [→ MSC4508] sliding sync typing extension implemented |
| MSC3960 | ✅ ● | 90/100 | Sliding Sync Extension: Receipts | [→ MSC4551] sliding sync receipts extension implemented |
| MSC3959 | ✅ ● | 90/100 | Sliding Sync Extension: Account Data | [→ MSC4548] sliding sync account_data extension implemented |
| MSC3945 | 🟨 ● | 50/60 | Private device names | Hidden from other servers, but users here still see each other's device names. |
| MSC3915 | 🟥 ● | 0/0 | Owner power level | PL150 owner role / creator-defaults-to-150 not implemented. |
| MSC3912 | 🟥 ● | 0/0 | Redaction of related events | with_rel_types / with_relations on /redact not implemented. |
| MSC3902 | 🟥 ◐ | 20/20 | Faster remote room joins over federation (overview) | sends omit_members but immediately fetches full state |
| MSC3887 | 🟥 ◐ | 0/0 | List matching push rules | closed MSC; list-matching in event_match not implemented |
| MSC3885 | ✅ ● | 90/90 | Sliding Sync Extension: To-Device | [→ MSC4538] The next token is left out when no messages wait, though required |
| MSC3884 | ✅ ● | 90/100 | Sliding Sync Extension: E2EE | [→ MSC4543] sliding sync e2ee extension implemented |
| MSC3866 | 🟥 ● | 0/0 | `M_USER_AWAITING_APPROVAL` error code | M_USER_AWAITING_APPROVAL error code not implemented |
| MSC3862 | 🟥 ● | 0/0 | event_match (almost) anything | event_match only matches strings; non-string primitives not converted |
| MSC3859 | 🟥 ● | 0/0 | Add well known media domain proposal | no m.media_server in well-known responses |
| MSC3852 | 🟥 ● | 0/0 | Expose user agent information on `Device` | last_seen_user_agent not exposed on Device |
| MSC3782 | 🟥 ● | 0/0 | Matrix public key login spec | m.login.publickey login type not implemented |
| MSC3779 | 🟥 ● | 0/0 | "Owned" state events | owned state events require new room version |
| MSC3772 | 🟥 ● | 0/0 | Push rule for mutually related events | relation_match push condition not implemented |
| MSC3761 | 🟥 ● | 0/0 | State event change control | m.event.acl ACL events for state not implemented |
| MSC3760 | 🟥 ● | 0/0 | State sub-keys | state_subkey requires new room version; not present |
| MSC3754 | ✅ ● | 100/100 | Removing profile information | [→ MSC4133?] Deleting a name or avatar also removes it from rooms and presence |
| MSC3741 | 🟥 ● | 0/0 | Revealing the useful login flows to clients after a soft logout | login does not return per-user flows for soft-logout tokens |
| MSC3720 | 🟥 ● | 0/0 | Account status endpoint | branch MSC; no /account_status endpoints (CS or federation) |
| MSC3659 | 🟥 ● | 0/0 | Invite Rules | closed MSC; no invite_rules account data dispatch |
| MSC3613 | 🟥 ● | 0/0 | Combinatorial join rules | branch MSC; no combinatorial join_rules array logic in tuwunel |
| MSC3588 | ✅ ● | 100/100 | WIP: MSC3588: Encrypted Stories As Rooms | msc3588.stories.block-list rides the generic account-data store and sync |
| MSC3585 | ✅ ● | 100/100 | Allow the base event to be omitted from `/federation/v1/event_auth` response | event_auth handler omits the requested event itself per MSC |
| MSC3572 | 🟥 ◐ | 0/0 | Relation aggregation cleanup | no relations rename; m.relations only |
| MSC3523 | 🟥 ● | 0/0 | Timeboxed/ranged relations endpoint | no from_target/to_target query params on /relations |
| MSC3429 | 🟥 ● | 0/0 | Individual room preview API | no /rooms/{id}/preview endpoint |
| MSC3391 | ✅ ● | 100/100 | API to delete account data | Works on the unstable path. Deleted items read as 404 and sync as empty. |
| MSC3306 | 🟥 ● | 0/0 | How to count unread messages | notification_count uses push-rule Notify actions, not MSC3306 algo |
| MSC3302 | ✅ ● | 100/100 | Stories via To-Device-Messaging | m.stories.blocklist and m.stories.ignore ride the generic account-data path |
| MSC3270 | ✅ ● | 100/100 | Symmetric megolm backup | backup algorithm, auth_data, session_data kept raw; SSSS secret via account data |
| MSC3244 | 🟥 ● | 0/10 | Room version capabilities | capabilities lacks room_capabilities knock/restricted info |
| MSC3174 | 🟥 ● | 0/0 | An error code for spam rejections | M_ANTISPAM_REJECTION error code not used |
| MSC3137 | ✅ ● | 100/100 | Define space room type, subset of MSC1772 | type:m.space in m.room.create accepted; used in directory and spaces |
| MSC3125 | 🟥 ● | 0/0 | Limits API — Part 5: per-Instance limits | per-instance limits admin API absent |
| MSC3105 | 🟥 ● | 0/0 | Previewing user-interactive flows | OPTIONS preflight for UIA flows not implemented |
| MSC3073 | 🟥 ● | 0/0 | Role based access control | closed; rbac/m.role not implemented |
| MSC3060 | 🟥 ● | 0/0 | Room labels | branch; m.room.labels not surfaced in publicRooms |
| MSC3053 | 🟥 ● | 0/0 | Limits API — Part 2: per-Room limits | closed; no admin/limits endpoints or m.limits.* events |
| MSC3026 | ✅ ● | 100/100 | `busy` presence state | `busy` set by status or sync, shown as active, never idles; unstable name only |
| MSC3013 | 🟥 ● | 0/0 | Encrypted Push | closed; no encrypted-push algorithm support |
| MSC3012 | 🟥 ● | 0/0 | Post-registration terms of service API | branched; no /terms endpoint or m.terms account data |
| MSC3007 | 🟥 ● | 0/0 | Forced insertion and room blocking by self-banning | closed; no insert_member power or /insert endpoint |
| MSC3006 | 🟥 ● | 0/0 | Bot Interactions | closed; bot-interaction event types not implemented |
| MSC3005 | 🟥 ● | 0/0 | Streaming Federation Events | closed; no streaming federation transport |
| MSC2957 | 🟥 ● | 0/0 | Cryptographically Concealed Credentials | PAKE-style login flow; closed; not implemented |
| MSC2912 | 🟥 ● | 0/0 | Setting cross-signing keys during registration | no device_signing field accepted by /register |
| MSC2839 | 🟥 ◐ | 0/0 | Dynamic User-Interactive Authentication | closed; UIA flows are static in Tuwunel |
| MSC2835 | 🟥 ◐ | 0/10 | Add UIA to the /login endpoint | closed; /login does not consume UIA auth dict |
| MSC2821 | 🟥 ● | 0/0 | Test Pusher | POST /pushers/push test endpoint not implemented |
| MSC2810 | 🟨 ● | 70/70 | Consistent globs specification | ACL and push globs go through wildmatch; the backslash escape is unimplemented |
| MSC2773 | 🟥 ◐ | 0/0 | Room kinds | closed; no m.kind summary or m.room.kind handling |
| MSC2771 | ✅ ● | 100/100 | Bookmarks | room account data passthrough (m.bookmarks); client selection, UI excluded |
| MSC2706 | 🟥 ● | 0/0 | IPFS as a media repository | No IPFS support; no m.ipfs capability |
| MSC2704 | ✅ ◐ | 100/100 | Handling duplicate media on `/upload` + clarifying the origin of an MXC URI | Fresh MXC per upload; no dedup |
| MSC2703 | 🟨 ◐ | 70/80 | Media ID grammar | Own IDs conform; peers' IDs with . or ~ are refused, and overlong ones are not |
| MSC2700 | 🟨&nbsp;●&nbsp;⚙️ | 60/80 | Thumbnail requirements for the media repo | SVG is served whole, PDF and text get 400 M_UNKNOWN, not 501 M_UNSUPPORTED ⚙️ `media.video_thumbnail.command` |
| MSC2697 | 🟨 ● | 40/60 | Device dehydration | [→ MSC3814] Dehydration served at the MSC3814 prefix; no claim and no token r... |
| MSC2654 | 🟥 ● | 0/0 | Unread counts | No unread_count in sync; no msc2654 markers |
| MSC2638 | 🟥 ● | 0/0 | Ability for clients to request homeservers to resync device lists | No /devices/refresh endpoint; no msc2638 marker in src |
| MSC2631 | ✅ ◐ | 80/80 | Add `default_payload` to PusherData | ruma HttpPusherData flattens custom data; default_payload accepted via passth... |
| MSC2625 | 🟥 ◐ | 0/0 | Add `mark_unread` push rule action | No mark_unread action; sync exposes only highlight/notification counts |
| MSC2579 | ✅ ● | 100/100 | Improved tagging support | Generic account-data path carries `m.tag.<tag>`; ordering rules are client-side |
| MSC2463 | 🟥 ◐ | 0/0 | Exclusion of MXIDs in push rules content matching | closed MSC; no MXID exclusion in push rule content matching |
| MSC2416 | ✅&nbsp;●&nbsp;⚙️ | 100/100 | Add m.login.jwt authentication type | Served as `org.matrix.login.jwt`, the name the closed proposal sets ⚙️ `jwt.enable` |
| MSC2389 | 🟥 ● | 0/0 | Toward the EDU-to-PDU transition: Typing. | Typing is EDU only; no m.typing PDU; a later message does not end typing |
| MSC2356 | 🟥 ● | 0/0 | Bulk /joined_members endpoint | No POST /joined_members bulk endpoint in src/api |
| MSC2314 | 🟥 ● | 0/40 | Backfilling Current State | src/api/server/state.rs:14 requires event_id; no current-state branch |
| MSC2306 | ✅ ◐ | 100/100 | Removing MSISDN password resets | Phone numbers cannot reset a password; the old request answers 404 |
| MSC2271 | 🟥 ● | 0/0 | Proposal for TOTP 2FA | No TOTP endpoints, no m.login.totp UIA stage |
| MSC2261 | ✅ ● | 100/100 | Allow `m.room.aliases` events to be redacted by room admins | Subsumed by MSC2432/v6 redaction rules |
| MSC2260 | 🟨 ● | 50/50 | Update the auth rules for `m.room.aliases` events | Subsumed by MSC2432/v6 auth rules; aliases sender-domain check enforced |
| MSC2233 | 🟥 ● | 0/0 | Unauthenticated Capabilities API | no /capabilities/server unauthenticated endpoint |
| MSC2153 | ✅ ● | 100/100 | Add a default push rule to ignore m.reaction events | Ruleset::server_default() includes .m.rule.reaction via Ruma |
| MSC2061 | ✅ ● | 100/100 | make the trailing slash on `GET /_matrix/key/v2/server/` optional | Signing keys are served at /_matrix/key/v2/server, with no trailing slash |
| MSC2000 | 🟨 ● | 10/20 | MSC 2000: Proposal for server-side password policies | Minimum length only, refused as M_WEAK_PASSWORD. No password_policy endpoint |
| MSC1998 | 🟥 ● | 0/0 | Two-Factor Authentication Providers | closed; TOTP/recovery 2FA never adopted by spec |
| MSC1958 | ✅ ● | 100/100 | Widget architecture changes | revised m.widgets stored verbatim; client widget rendering and OpenID excluded |
| MSC1953 | ✅ ● | 100/100 | Remove prev_content from the essential keys list | ruma redact() does not retain prev_content |
| MSC1943 | ✅ ● | 100/100 | Set v3 to be the default room version | default room version V12 (&gt;= v3) |
| MSC1935 | 🟨 ● | 30/40 | Key validity enforcement | [→ MSC2076] Expired signing keys still work; versions 4 and 5 are unstable here |
| MSC1888 | ✅ ● | 90/90 | Proposal to send EDUs to appservices | [→ MSC2409] Bridges get typing and read receipts, but not presence |
| MSC1840 | 🟨 ● | 60/100 | Typed rooms | room_types filter on sliding sync only; v3 filter API unextended |
| MSC1796 | 🟥 ◐ | 0/0 | Proposal for improving notifications for E2E encrypted rooms | branch; m.mentions on encrypted events not honored server-side |
| MSC1777 | 🟥 ● | 0/0 | Proposal for implementing peeking over federation (server pseudousers) | branch; server pseudouser peeking not implemented |
| MSC1776 | 🟥 ● | 0/0 | Proposal for implementing peeking via /sync in the CS API | branch; POST /sync with peek not implemented |
| MSC1731 | 🟥 ◐ | 0/0 | Mechanism for redirecting to an alternative server during SSO login | branch; homeserver query param on sso loginToken redirect not added |
| MSC1714 | 🟥 ● | 0/0 | using the TLS private key to sign federation-signing keys | branch/abandoned 2018; no rsa key id, no TLS-cross-signing in src/api/server/... |
| MSC1687 | 🟥 ● | ?/0 | Proposal for storing an encrypted recovery key on the server to aid recovery ... | no PBKDF passphrase backup logic; auth_data passes through opaquely |
| MSC1597 | 🟨 ◐ | 70/80 | Grammars for identifiers in the Matrix protocol | Generated IDs fit, v3 event IDs aside; user IDs may hold /, client IDs any text |
| MSC1497 | ✅ ● | 100/100 | Advertising support of experimental features in the CS API | unstable_features map present in /_matrix/client/versions |
| MSC1425 | ✅ ● | 100/100 | Room Versioning | room versioning fully present; STABLE_ROOM_VERSIONS in core/config |
| MSC1227 | ✅ ● | 80/90 | Proposal for lazy-loading room members to improve initial sync speed and clie... | lazy_load_members supported via filter; service in rooms/lazy_loading |
| MSC1194 | 🟥 ● | 0/0 | A way for HSes to remove bindings from ISes (aka unbind) | no IS unbind; delete_3pid and deactivate always return no-support |
| MSC688 | ✅ ● | 80/100 | Room Summaries (was: Calculate room names server-side) | sync summary with heroes and counts; v3 heroes capped at 5 members |
| MSC441 | 🟨 ● | 20/20 | Support for Reactions / Aggregations | [→ MSC2675/MSC2676] relations paging only; no vote coalescing, counts or QoS ... |

## Out of scope

MSCs marked `n/a`: the homeserver-applicable scope is empty
(addressed to an identity server, integration manager, widget or
client only, or governance/process), or the MSC is unimplemented and
superseded by another MSC. Scope is a property of the proposal, not
of what Tuwunel has chosen to build. Listed here for
audit; the `Inv` column carries each row's inventory bucket in
place of the (uniformly empty) `Impl` cell.

| MSC | Status | Inv | Title | Note |
|---|---|---|---|---|
| MSC4598 | ⬛ ● | open | Short-term protocol coverage metric | Governance: Foundation protocol-coverage evaluation; no protocol requirement |
| MSC4590 | ⬛ ● | open | Sharing room history on server-initiated joins | Client-only: bundle acceptance on server-initiated joins; no new server work |
| MSC4585 | ⬛ ● | open | Encourage setting the `width` attribute for custom emotes | Client-only: emote width attribute in message HTML; no homeserver clause |
| MSC4575 | ⬛ ● | open | MatrixRTC `m.full_mesh` transport | Peer transport and opaque event relay; no new homeserver behavior |
| MSC4572 | ⬛ ● | open | Metric for server protocol coverage | Governance and website scoring process; no protocol implementation. |
| MSC4571 | ⬛ ● | open | FLOE-encrypted attachments | Client attachment encryption; opaque ciphertext storage and event relay. |
| MSC4570 | ⬛ ● | open | Remote Network Targeting Policies | Bridge metadata and moderation-policy consumers; opaque state relay. |
| MSC4568 | ⬛ ● | open | DTMF for MatrixRTC | Client keypad and bridge DTMF handling; opaque room-event relay only. |
| MSC4566 | ⬛ ● | open | MatrixRTC PSTN signalling | Client and bridge signalling; opaque room-event relay only. |
| MSC4564 | ⬛ ● | open | Agent status in room messages | Agent emitters and client UI; opaque message metadata. |
| MSC4555 | ⬛ ● | closed | Multiple Replies | Client reply arrays and rendering; opaque room-event content. |
| MSC4553 | ⬛ ● | open | Forwarded messages | Client forwarding fallback and rendering; delta changes permalink format |
| MSC4550 | ⬛ ● | open | Explicit links | Client hyperlink presentation and sender behavior only; opaque event content |
| MSC4549 | ⬛ ● | open | Audio metadata for m.audio events | Client audio metadata; opaque room-event content excluded. |
| MSC4546 | ⬛ ● | open | Circles | Client video UX flag on opaque m.video content; delta is motivation only |
| MSC4541 | ⬛ ● | open | Widget state | Widget rendering and opaque state-event schema only; no homeserver obligations |
| MSC4533 | ⬛ ● | open | MatrixRTC widget actions for authenticated livekit realted endpoints | Widget delegation excluded; endpoint authorization belongs to MSC4195 |
| MSC4531 | ⬛ ◐ | open | Deprecate legacy VoIP | spec deprecation of legacy VoIP; no server behaviour change is required |
| MSC4518 | ⬛ ● | open | Registries | process MSC for spec registries; no homeserver behaviour is defined |
| MSC4515 | ⬛ ● | open | RTC Transports discovery for widgets | widget API action; the hosting client calls the endpoint, no server scope |
| MSC4489 | ⬛ ● | open | Per-room contact state event | client and bot only; m.room.contact is ordinary room state |
| MSC4487 | ⬛ ● | open | Deprecate internal use of matrix.to navigation | client-only; server sends no matrix.to or matrix: URIs |
| MSC4481 | ⬛ ● | open | Non-sigil matrix.to | client-only URL format; server emits no matrix.to links |
| MSC4475 | ⬛ ● | open | Media galleries by inline MXC links | Inline MXC gallery rendering is client-side; link tracking deferred |
| MSC4474 | ⬛ ◐ | open | Clarify usage of content blocks in Extensible Events | Spec clarification for MSC1767 authors; no homeserver requirement |
| MSC4471 | ⬛ ● | open | Streaming ephemeral event updates for room events | MSC states no homeserver work required; to-device transport suffices |
| MSC4468 | ⬛ ◐ | open | Reporting to communities (via to-device) | Pure state-event plus to-device passthrough; no HS-specific work. |
| MSC4460 | ⬛ ● | open | Extensible Events - Alternative unstable support | Client-side hybrid extensible-events rendering rules; no Tuwunel dispatch. |
| MSC4459 | ⬛ ● | open | Image pack references | Client-side image pack reference field; homeserver passes events through tran... |
| MSC4455 | ⬛ ● | open | Catch-all property for spaces | Client orphan filtering only; opaque state relay has zero homeserver scope |
| MSC4454 | ⬛ ● | open | Deprecating Spoiler Fallback In Media Repository | Client spoiler body construction; no homeserver behavior |
| MSC4451 | ⬛ ● | open | Deprecate notifications endpoint | Spec-only deprecation; endpoint still served per MSC |
| MSC4444 | ⬛ ● | closed | Malicious PDUs | April Fools joke MSC, status closed |
| MSC4421 | ⬛ ● | closed | Standardize the spec on US English | spec house-style proposal (en-US); no protocol surface. |
| MSC4414 | ⬛ ● | open | Design decision - Errors | design-direction proposal with no technical changes. |
| MSC4413 | ⬛ ◐ | open | Remove `private` join_rule | private join_rule treated as unknown; effective semantics already aligned. |
| MSC4412 | ⬛ ● | open | Widget Base PostMessage API | Host-widget postMessage API; only an opaque uses_widget_api state field |
| MSC4411 | ⬛ ● | open | Widget State Event | Widget state is opaque room state; lifecycle, UI and permissions are client |
| MSC4409 | ⬛ ● | merged | Clarify thumbnailing behavior in E2EE | Client thumbnail guidance in E2EE; no homeserver requirement |
| MSC4407 | ⬛ ● | open | Sticky Events (Widget API) | widget API for sticky events; no homeserver involvement beyond MSC4354. |
| MSC4405 | ⬛ ● | open | Deprecate the emoji method for SAS verification | Client SAS method choice; SHOULD NOT offer emoji; no homeserver duty |
| MSC4404 | ⬛ ● | closed | Compare emoji by name rather than image | adds accept_languages to to-device verification; client SAS UI guidance. |
| MSC4392 | ⬛ ● | open | Encrypted reactions and replies | client puts m.relates_to inside encrypted payload; server forwards untouched. |
| MSC4391 | ⬛ ● | open | Simplified in-room bot commands | in-room bot command UI; state and message events forwarded opaquely. |
| MSC4389 | ⬛ ● | open | Image ordering within packs | image pack ordering is account-data; server passes through opaque blobs. |
| MSC4386 | ⬛ ● | open | Automatically sharing secrets after device verification | client-to-client to-device verification protocol; server forwards opaque events. |
| MSC4385 | ⬛ ● | open | Pushing secrets to other devices | Client to-device convention; server forwards m.secret.push opaquely |
| MSC4381 | ⬛ ◐ | merged | Remove plaintext sender key | Removal of plaintext sender_key is client-side; server is opaque |
| MSC4362 | ⬛ ● | open | Simplified Encrypted State Events | No encrypt_state_events handling in m.room.encryption |
| MSC4349 | ⬛ ● | open | Causal barriers and enforcement | causal barrier terminology and deferred authorization not adopted |
| MSC4347 | ⬛ ● | closed | Emoji verification images | client-side emoji image rendering for SAS verification; not server |
| MSC4340 | ⬛ ● | open | Prompts and partial commands for in room commands. | bot command prompts; client-side concern, no server changes |
| MSC4334 | ⬛ ● | open | Add `m.room.language` state event. | m.room.language state event; not whitelisted/handled specially |
| MSC4333 | ⬛ ● | open | Room state API for moderation bots | moderation bot state event; client-side concern |
| MSC4332 | ⬛ ● | open | In-room bot commands | in-room bot commands; client-side concern, no server changes |
| MSC4321 | ⬛ ● | open | Policy Room Upgrade Semantics | policy room upgrade `move`/`transition` semantics not handled |
| MSC4313 | ⬛ ● | merged | Require HTML `<ol>` `start` Attribute support | client HTML rendering requirement; not applicable to homeserver |
| MSC4310 | ⬛ ◐ | closed | MatrixRTC decline `m.rtc.notification` | event-only MSC; ruma feature enabled, no homeserver-specific behavior |
| MSC4302 | ⬛ ● | open | Exchanging FHIR resources via Matrix events | new event type for FHIR, no server logic |
| MSC4301 | ⬛ ● | closed | Event capability negotiation between clients | client-to-client capability negotiation |
| MSC4300 | ⬛ ● | open | Processing status requests &amp; responses | client-to-client status request/response in events |
| MSC4296 | ⬛ ● | open | Mentions for device IDs | client-side mentions field extension |
| MSC4295 | ⬛ ● | open | Bot bounce limit - a better loop prevention mechanism | Bot and bridge bounce logic excluded; event content remains opaque |
| MSC4292 | ⬛ ● | open | Handling incompatible room versions in clients | [→ MSC4331] |
| MSC4286 | ⬛ ● | open | App store compliant handling of payment links within events | client-side HTML rendering attribute |
| MSC4283 | ⬛ ● | open | Distinction between Ignore and Block | terminology MSC, no implementation surface |
| MSC4281 | ⬛ ● | closed | Mitigating Membership Mistakes, or "Invisible" Cryptography | closed April 1 joke MSC; client-only encryption mode |
| MSC4274 | ⬛ ● | open | Inline media galleries via msgtypes | Opaque gallery content; client composition and rendering excluded |
| MSC4273 | ⬛ ● | open | Approve and Disapprove ratings for moderation policies | new event type for moderation tools, no server logic |
| MSC4270 | ⬛ ● | open | Matrix Glossary | glossary/spec doc proposal, not an implementation feature |
| MSC4269 | ⬛ ● | open | Unambiguous mentions in body | client-side message body composition |
| MSC4268 | ⬛ ● | merged | Sharing room keys for past messages | client-only E2EE key sharing; server only relays to-device and stores media |
| MSC4253 | ⬛ ● | open | Modifying or rejecting accepted MSCs | Spec process MSC; no implementable behavior |
| MSC4252 | ⬛ ● | open | Extensible Events modification: State event handling | Client-side guidance for extensible state events |
| MSC4245 | ⬛ ● | open | Immutable encryption algorithm | encryption_algorithm in m.room.create not honored |
| MSC4230 | ⬛ ● | merged | 'Animated' flag for images | event-only; passthrough; merged in spec |
| MSC4229 | ⬛ ◐ | closed | Pass through `unsigned` data from `/keys/upload` to `/keys-query` | No proposal text exists; the PR closed on the unfilled template |
| MSC4227 | ⬛ ● | open | Audio based quick login | no MSC4108 rendezvous support; audio/DTMF login absent |
| MSC4221 | ⬛ ● | open | Room Banners | event-only; passthrough |
| MSC4220 | ⬛ ● | open | Local call rejection (m.call.reject_locally) | event-only; m.call.reject_locally not interpreted |
| MSC4211 | ⬛ ● | open | WebXDC on Matrix | event-only; passthrough |
| MSC4209 | ⬛ ● | open | Updating endpoints in-place | deprecation policy clarification; no code |
| MSC4206 | ⬛ ● | open | Moderation policy auditing and context | m.policy.rule.context not interpreted server-side |
| MSC4205 | ⬛ ● | open | Hashed moderation policy entities | hashed entity policies not interpreted |
| MSC4197 | ⬛ ● | open | Copy-Paste Hints | event content field; passthrough |
| MSC4196 | ⬛ ● | merged | MatrixRTC voice and video calling application `m.call` | Upgrade-copy clause removed; remaining calling behavior is client scope. |
| MSC4193 | ⬛ ● | open | Spoilers on Media | Media spoiler content and reveal behavior are client scope. |
| MSC4192 | ⬛ ● | open | Comparison of proposals for ignoring invites | comparison/research document, not a feature |
| MSC4171 | ⬛ ● | open | Service members | Client-side name and avatar computation; server filtering explicitly rejected |
| MSC4161 | ⬛ ● | open | Crypto terminology for non-technical users | crypto terminology guidance for clients |
| MSC4159 | ⬛ ● | merged | Remove the deprecated name attribute on HTML anchor elements | client-side HTML rendering recommendation |
| MSC4157 | ⬛ ● | open | Delayed Events (widget-api) | Widget actions and embedding-client translation excluded; no server change. |
| MSC4153 | ⬛ ● | merged | Exclude non-cross-signed devices | client-side cross-signing enforcement and to-device filtering |
| MSC4150 | ⬛ ● | open | m.allow recommendation for moderation policy lists | m.allow recommendation for policy lists is client-side |
| MSC4147 | ⬛ ● | merged | Including device keys with Olm-encrypted to-device messages | sender_device_keys in Olm plaintext is client-side |
| MSC4146 | ⬛ ● | closed | Shared Message Drafts | shared message drafts via m.drafts rooms is client-side |
| MSC4144 | ⬛ ● | open | Per-message profiles | Per-message profile content, limits, fallbacks and UI are client duties |
| MSC4142 | ⬛ ● | merged | Remove unintentional intentional mentions in replies | client-side guidance for m.mentions in replies |
| MSC4139 | ⬛ ● | open | Bot buttons &amp; conversations | m.prompts mixin is client-only event content |
| MSC4132 | ⬛ ● | merged | Deprecate Linking to an Event Against a Room Alias. | deprecation of event-on-room-alias URIs is client-only |
| MSC4131 | ⬛ ● | open | Handling `m.room.encryption` events | client-side guidance on handling m.room.encryption events |
| MSC4126 | ⬛ ● | merged | Deprecation of query string auth | Only the Authorization header carries a token |
| MSC4119 | ⬛ ● | open | Voluntary content flagging | client-only m.room.context flagging mixin; server is content-agnostic |
| MSC4114 | ⬛ ● | open | Matrix as a password manager | client-only password manager via rooms; no server-side requirements |
| MSC4113 | ⬛ ● | closed | Image hashes in Policy Lists | m.policy.media_hash unknown to server (closed MSC) |
| MSC4110 | ⬛ ● | open | Fewer Features | m.room.event_features state event has no special server handling |
| MSC4101 | ⬛ ● | open | Hashes for unencrypted media | hashes field on unencrypted media info not consumed by server |
| MSC4095 | ⬛ ● | merged | Bundled URL previews | Opaque event preview content; client generation and display excluded |
| MSC4092 | ⬛ ● | open | Enforce tests around sensitive parts of the specification | process MSC about test enforcement; no protocol changes |
| MSC4077 | ⬛ ● | merged | Improved process for handling deprecated HTML features | process MSC for HTML feature deprecation; no server work |
| MSC4073 | ⬛ ● | open | Shepherd teams | process MSC about SCT shepherd teams; not protocol |
| MSC4069 | ⬛ ● | closed | Inhibit profile propagation | [→ MSC4466] |
| MSC4052 | ⬛ ● | closed | Hiding read receipts UI in certain rooms | Pure client-side hint via m.hide_ui state event. |
| MSC4050 | ⬛ ● | open | MXID verification | Pure client/third-party signaling via custom event types. |
| MSC4039 | ⬛ ● | open | Access the Content repository with the Widget API | Widget API extension; entirely client-to-widget scope. |
| MSC4036 | ⬛ ● | closed | Room organization by promoting threads | Pure client UI behavior toggled by m.promote_threads state event. |
| MSC4013 | ⬛ ● | open | Poll history cache | client convention using existing relations API |
| MSC4006 | ⬛ ● | open | Answered Elsewhere for VoIP | VoIP m.call.hangup reason value, client concern |
| MSC4004 | ⬛ ● | open | unified view of identity service | identity service API, not homeserver |
| MSC4003 | ⬛ ● | open | Semantic table attributes | HTML table sanitization is client concern |
| MSC3985 | ⬛ ● | open | Break-out rooms | m.breakout state event not handled |
| MSC3979 | ⬛ ● | open | Revised feature profiles | client feature profiles, not a homeserver concern |
| MSC3978 | ⬛ ● | closed | Deprecate room tagging | room tagging not deprecated; still implemented |
| MSC3977 | ⬛ ● | open | Introduction | IETF MIMI framework draft, not a Matrix MSC |
| MSC3973 | ⬛ ● | open | Search users in the user directory with the Widget API | widget API extension; client/embedder feature |
| MSC3972 | ⬛ ● | closed | Lexicographical strings as an ordering mechanism | client-side ordering algorithm |
| MSC3971 | ⬛ ● | closed | Sharing image packs | image pack sharing/links not implemented |
| MSC3969 | ⬛ ● | closed | Size limits | m.room.size_limits state event not enforced |
| MSC3956 | ⬛ ● | open | Extensible Events - Encrypted Events | client-side extensible encrypted event format |
| MSC3955 | ⬛ ● | open | Extensible Events - Automated event mixin (notices) | m.automated mixin for extensible events not implemented |
| MSC3954 | ⬛ ● | open | Extensible Events - Text Emotes | Extensible m.emote event type not specifically handled. |
| MSC3949 | ⬛ ● | open | Power Level Tags | Power-level tag state event is client UX; no server enforcement. |
| MSC3948 | ⬛ ● | open | Repository room for Thirdroom | ThirdRoom 3D-asset repository room type; no homeserver semantics. |
| MSC3946 | ⬛ ◐ | open | Dynamic room predecessor | Opaque predecessor state and client navigation excluded; scope is empty. |
| MSC3935 | ⬛ ● | open | Cute Events against social distancing | Client-side cute event msgtype; no server behavior. |
| MSC3927 | ⬛ ● | open | Extensible Events - Audio | Extensible m.audio event type not specifically dispatched. |
| MSC3923 | ⬛ ● | merged | Bringing Matrix into the IETF process | Spec-process MSC about IETF coordination; no homeserver code. |
| MSC3919 | ⬛ ● | open | Matrix Message Format (IETF/MIMI) | IETF informational draft on Matrix message format; not a server feature. |
| MSC3918 | ⬛ ● | open | Matrix Message Transport (IETF/MIMI) | IETF informational draft about Matrix as MIMI transport; not a server feature. |
| MSC3910 | ⬛ ● | closed | Content tokens for media | [→ MSC3916] |
| MSC3906 | ⬛ ● | closed | Protocol to use an existing Matrix client session to complete login and setup... | [→ MSC4108] QR sign-in protocol depends on unimplemented rendezvous |
| MSC3903 | ⬛ ● | closed | X25519 Elliptic-curve Diffie-Hellman ephemeral for establishing secure channe... | [→ MSC4108] client-to-client X25519 ECDH; no server role |
| MSC3898 | ⬛ ● | closed | Native Matrix VoIP signalling for cascaded SFUs | VoIP SFU signalling is opaque events between clients |
| MSC3892 | ⬛ ● | open | Custom Emotes with Encryption | custom emotes are pure client/state-event feature |
| MSC3888 | ⬛ ◐ | open | Voice Broadcast | voice broadcast is opaque events, no server change required |
| MSC3886 | ⬛ ● | closed | Simple client rendezvous capability | [→ MSC4108] |
| MSC3880 | ⬛ ● | open | dummy replies for Olm | client-side Olm dummy event behavior |
| MSC3879 | ⬛ ● | closed | Trusted key forwards | E2EE key forwarding flag is client-side |
| MSC3869 | ⬛ ● | open | Read event relations with the Widget API | Widget API extension; homeservers do not implement widget API |
| MSC3868 | ⬛ ◐ | open | Room Contribution | custom state event for room contribution, no server requirements |
| MSC3857 | ⬛ ● | open | Welcome messages/screening | no m.room.welcome state event handling |
| MSC3849 | ⬛ ● | open | Observations and Reinforcement | no observation/reinforcement event handling |
| MSC3846 | ⬛ ● | open | Allowing widgets to access TURN servers | widget TURN access; client-widget API only |
| MSC3845 | ⬛ ● | open | Draft: Expanding policy rooms to reputation | no m.opinion recommendation handling |
| MSC3844 | ⬛ ● | merged | Remove "Mjolnir" (policy room) sharing mechanism | removal of unused Mjolnir share endpoint; Tuwunel never implemented it |
| MSC3842 | ⬛ ● | open | Power levels on message (extensible) events | proposal body is TBD; nothing to implement |
| MSC3825 | ⬛ ◐ | open | Obvious relation fallback location | is_falling_back location handled by Ruma types passively |
| MSC3819 | ⬛ ● | open | Allowing widgets to send/receive to-device messages | widget to-device is client-widget API only |
| MSC3817 | ⬛ ● | open | Allow widgets to create rooms | widget API only, no server-side surface |
| MSC3813 | ⬛ ● | open | Obfuscated events | obfuscated events; client-side dummy traffic |
| MSC3812 | ⬛ ● | open | Hint buttons in messages | hint buttons in messages; client UI |
| MSC3796 | ⬛ ◐ | open | Auth/linking for content repo (and enforcing GDPR erasure) | [→ MSC3916] |
| MSC3790 | ⬛ ● | closed | Register Clients | client launcher registry; client-only |
| MSC3784 | ⬛ ● | merged | Using room type of `m.policy` for policy rooms | Room type string only; the text leaves all handling to clients |
| MSC3783 | ⬛ ● | merged | Fixed base64 for SAS verification | SAS MAC scheme is client-to-client crypto |
| MSC3780 | ⬛ ● | open | Knocking on `action=join` | matrix-uri client UX fallback for knock |
| MSC3775 | ⬛ ● | open | Markup Locations for Audiovisual Media | event content schema for media markup |
| MSC3768 | ⬛ ● | open | Push rule action for in-app notifications | [→ MSC2625] |
| MSC3757 | ⬛ ● | closed | Restricting who can overwrite a state event. | [→ MSC4354] |
| MSC3755 | ⬛ ● | open | Member pronouns | pronouns are client member-content fields |
| MSC3752 | ⬛ ● | open | Markup locations for text | event content schema for text markup locations |
| MSC3751 | ⬛ ● | closed | Allowing widgets to read account data | Widget API permission, not a homeserver concern |
| MSC3746 | ⬛ ● | closed | Render image data in reactions | [→ MSC4027] image reactions are client-only event content |
| MSC3735 | ⬛ ◐ | open | Add device information to m.room_key.withheld message | client-side to-device field; server relays unchanged |
| MSC3725 | ⬛ ● | open | Content warnings | client-side content warning event content; no server changes |
| MSC3700 | ⬛ ◐ | merged | Deprecate plaintext sender_key | client-side ignoring of sender_key/device_id; server is transparent |
| MSC3676 | ⬛ ◐ | merged | Transitioning away from reply fallbacks. | client-side reply-fallback transition rules; no server gate |
| MSC3662 | ⬛ ● | open | Allow Widgets to share user MxIds to the client | widget-to-client API; no server involvement |
| MSC3647 | ⬛ ● | open | Bring Your Own Bridge - Decentralising Bridges | WIP bridge negotiation; no spec-level details, no server impl |
| MSC3639 | ⬛ ● | open | Matrix for the social media use case | client-side social media room/event conventions; no server changes |
| MSC3635 | ⬛ ● | open | Early Media for VoIP | client-side VoIP signalling; no server changes required |
| MSC3592 | ⬛ ● | open | Markup locations for PDF documents | client-side PDF markup event types; no server implementation required |
| MSC3582 | ⬛ ● | merged | Remove m.room.message.feedback | feedback removal; tuwunel never produces or dispatches on m.room.message.feed... |
| MSC3575 | ⬛ ● | closed | Sliding Sync (aka Sync v3) | [→ MSC4186] |
| MSC3574 | ⬛ ● | open | Marking up resources | no m.markup.resource or annotation handling |
| MSC3554 | ⬛ ● | open | Extensible Events - Translatable Messages | no lang field handling; ruma feature not enabled |
| MSC3553 | ⬛ ● | open | Extensible Events - Videos | unstable-msc3553 not enabled in ruma features |
| MSC3552 | ⬛ ● | open | Extensible Events - Images and Stickers | unstable-msc3552 not enabled in ruma features |
| MSC3551 | ⬛ ● | open | Extensible Events - Files | unstable-msc3551 not enabled; no extensible m.file event |
| MSC3531 | ⬛ ● | open | Letting moderators hide messages pending moderation | client-only m.visibility event; server explicitly unchanged |
| MSC3517 | ⬛ ● | closed | "Mention" Pushrule | [→ MSC3952] |
| MSC3510 | ⬛ ● | closed | Let users with the same power level kick/ban/demote each other. | [→ MSC3915] |
| MSC3489 | ⬛ ◐ | open | m.beacon: Sharing streams of location data with history | Beacons are plain state and message events; no homeserver clause in the text |
| MSC3464 | ⬛ ● | closed | Allow Users to Post on Behalf of Other Users | no m.on_behalf_of or m.allows_on_behalf_of handling |
| MSC3417 | ⬛ ● | open | Call room room type | creation_content type=m.call passes through createRoom |
| MSC3401 | ⬛ ● | closed | Native Group VoIP signalling | [→ MSC4496] only default PL for m.call/m.call.member; no to-device signaling |
| MSC3382 | ⬛ ● | closed | Inline message Attachments | PR-style amendment to MSC2881, not a standalone proposal |
| MSC3381 | ⬛ ● | merged | Chat Polls | Polls are client-side by design; the poll push rules belong to MSC3930 |
| MSC3368 | ⬛ ● | open | Message Content Tags | no message-content tag awareness |
| MSC3309 | ⬛ ● | open | Room Counters | no m.room.counter event handling |
| MSC3291 | ⬛ ● | merged | Muting in VoIP calls | server passes call events opaquely; ruma has the type |
| MSC3286 | ⬛ ● | closed | Media spoilers | server passes events opaquely; no spoiler-aware code |
| MSC3282 | ⬛ ● | closed | Expose enable_set_displayname in capabilities response | [→ MSC3283] |
| MSC3279 | ⬛ ● | closed | Expose enable_set_displayname in capabilities response | [→ MSC3283] |
| MSC3265 | ⬛ ● | closed | Login and SSSS with a Single Password | client-only construction; explicitly no server-side changes |
| MSC3255 | ⬛ ● | closed | Use SRV record for homeservers discovery by clients | client-side discovery via SRV; closed proposal |
| MSC3246 | ⬛ ● | open | Audio waveforms (extensible events) | client message-content field; no server role |
| MSC3245 | ⬛ ● | open | Voice messages (using extensible events) | client message type; ruma feature enabled but server has no role |
| MSC3217 | ⬛ ● | open | Clientside hints for a soft kick | m.softkick hint on member event not implemented |
| MSC3215 | ⬛ ● | closed | Aristotle - Moderation in all things | decentralized moderation room scheme not implemented |
| MSC3184 | ⬛ ● | open | Challenges Messages | client-only challenge message types |
| MSC3160 | ⬛ ● | open | Attach timezone metadata to time information in messages | client-only HTML &lt;time&gt; markup in messages |
| MSC3131 | ⬛ ● | open | Verifying with QR codes v2 | client-only QR verification v2 method names |
| MSC3124 | ⬛ ● | closed | Handling spoilers in plain-text message fallback | client-only spoiler fallback handling |
| MSC3122 | ⬛ ● | merged | Deprecate starting key verifications without requesting first | client-only deprecation of to-device verification start |
| MSC3089 | ⬛ ● | open | File trees | client-only data trees on m.space; no server change required |
| MSC3088 | ⬛ ● | open | Room subtyping | client-only m.room.purpose state event; no server change required |
| MSC3086 | ⬛ ● | open | Asserted Identity for VoIP Calls | client VoIP event content; server transparent |
| MSC3077 | ⬛ ● | merged | Support for multi-stream VoIP | merged; sdp_stream_metadata is event content |
| MSC3074 | ⬛ ● | closed | Proposal for URIs conforming to RFC 3986 syntax. | client URI scheme; not a server feature |
| MSC3068 | ⬛ ● | closed | Compliance tiers | informational compliance terminology only |
| MSC3067 | ⬛ ● | closed | Prevent/remove legacy groups from being in the spec | meta MSC; spec-process decision to drop legacy groups |
| MSC3062 | ⬛ ● | open | Bot verification | client-only verification method |
| MSC3061 | ⬛ ● | merged | Sharing room keys for past messages | client-only; sender-flagged room key property |
| MSC2997 | ⬛ ● | open | Add t-shirt | joke proposal; t-shirt design |
| MSC2974 | ⬛ ● | open | Widgets: Re-exchange capabilities | widget-side request_capabilities; client-only |
| MSC2931 | ⬛ ● | open | Widget navigate permission | widget navigate capability; client-only |
| MSC2881 | ⬛ ● | closed | Message Attachments | new event content schema (m.attachment relation); generic event passthrough |
| MSC2876 | ⬛ ● | closed | Allowing widgets to read events in a room | widget read_events action; client-only |
| MSC2873 | ⬛ ● | open | Identifying clients and user settings in widgets | widget URL template variables and theme_change; client-only |
| MSC2871 | ⬛ ● | open | Sending approved capabilities back to the widget | widget-only feature; homeserver not involved |
| MSC2813 | ⬛ ● | open | Handling invalid Widget API requests | client/widget error handling rules |
| MSC2801 | ⬛ ● | merged | Make it explicit that event bodies are untrusted data | spec note: clients should treat events as untrusted |
| MSC2790 | ⬛ ● | open | Widgets - Prompting for user input within the client | client-side widget modal API |
| MSC2781 | ⬛ ● | merged | Remove reply fallbacks from the specification | removes client-side reply fallback; client behavior change |
| MSC2779 | ⬛ ● | closed | Clarify that event IDs are globally unique | spec clarification issue; closed; no server behavior change |
| MSC2775 | ⬛ ◐ | closed | Lazy loading room membership over federation | [→ MSC3706/MSC3902] |
| MSC2774 | ⬛ ● | merged | Giving widgets their ID so they can communicate | [→ MSC4411] client widget URL template variable |
| MSC2762 | ⬛ ● | open | Allowing widgets to send/receive events | client-side widget API; homeserver not involved |
| MSC2758 | ⬛ ● | merged | Common grammar for textual identifiers | meta grammar guideline for future identifiers; not directly implementable |
| MSC2747 | ⬛ ● | open | Transferring VoIP Calls | Client-only m.call.replaces event semantics |
| MSC2746 | ⬛ ● | merged | Improved Signalling for 1:1 VoIP | Client-side VoIP; HS relays m.call.* and serves unsigned.age on all read paths |
| MSC2723 | ⬛ ● | open | Forwarded message metadata | Client-side m.forwarded content field only |
| MSC2713 | ⬛ ● | merged | Remove deprecated Identity Service endpoints | Identity Service endpoints; not a homeserver feature |
| MSC2644 | ⬛ ● | open | `matrix.to` URI syntax v2 | matrix.to URI syntax; client-only |
| MSC2630 | ⬛ ◐ | merged | Checking public keys in SAS verification | Client SAS verification crypto; server transports key.verification events |
| MSC2618 | ⬛ ● | closed | Helping others with mandatory implementation guides | Spec process MSC; no homeserver behavior |
| MSC2611 | ⬛ ● | merged | Remove `m.login.token` User-Interactive Authentication type from the specific... | AuthType::Token UIAA not advertised; m.login.token login is unrelated |
| MSC2610 | ⬛ ● | merged | Remove `m.login.oauth2` User-Interactive Authentication type from the specifi... | AuthType::OAuth2 not advertised; only Password/Sso/Jwt flows |
| MSC2589 | ⬛ ◐ | closed | Improve replies | Client reply rendering; closed MSC; server ignores reply_body fields |
| MSC2582 | ⬛ ◐ | merged | Remove `mimetype` from `EncryptedFile` object | Removes mimetype example from spec; pure spec/client cleanup |
| MSC2557 | ⬛ ◐ | merged | Clarifications on spoilers | Client-only spoiler rendering clarification |
| MSC2530 | ⬛ ◐ | merged | Body field as media caption | Client rendering of body+filename for media msgtypes |
| MSC2529 | ⬛ ◐ | closed | Use existing m.room.message/m.text events as captions for images | [→ MSC2530] Client-only relation/caption rendering; superseded by MSC2530 |
| MSC2516 | ⬛ ◐ | closed | Add a new message type for voice messages | Client-only msgtype; server does no msgtype-specific handling |
| MSC2475 | ⬛ ○ | closed | API versioning | Spec process meta-MSC about API version naming; closed |
| MSC2461 | ⬛ ◐ | closed | Proposal for Authenticated Content Repository API | [→ MSC3916] |
| MSC2427 | ⬛ ◐ | open | Proposal for JSON-based message formatting | Client-only message formatting alternative to HTML |
| MSC2425 | ⬛ ● | closed | Remove Authentication on /submitToken Identity Service API | Identity Server endpoint; not a homeserver concern |
| MSC2422 | ⬛ ◐ | merged | Allow `color` as attribute for `<font>` in messages | Client HTML sanitizer change for &lt;font color&gt; |
| MSC2399 | ⬛ ◐ | merged | Reporting that decryption keys are withheld | Client-only m.room_key.withheld to-device event |
| MSC2398 | ⬛ ◐ | open | proposal to allow mxc:// in the "a" tag within messages | Client HTML rendering policy for &lt;a href=mxc:&gt; |
| MSC2390 | ⬛ ◐ | closed | On the EDU-to-PDU transition. | Process MSC; closed; recommends no further EDU use |
| MSC2385 | ⬛ ◐ | open | Disable URL Previews, alternative method | Client-only url_previews array on m.room.message |
| MSC2376 | ⬛ ◐ | closed | Disable URL Previews | Client-only HTML attribute hint; server has no role |
| MSC2366 | ⬛ ◐ | merged | Key verification flow additions: `m.key.verification.ready` and `m.key.verifi... | Client-side verification flow over to-device; server transports |
| MSC2359 | ⬛ ◐ | closed | E2E Encrypted SFU VoIP conferencing via Matrix | [→ MSC3401] Architectural sketch for client+SFU; no homeserver requirements |
| MSC2354 | ⬛ ◐ | open | Device to device streaming file transfers | Client-only WebRTC signaling over event types; server transports opaquely |
| MSC2346 | ⬛ ● | open | MSC 2346: Bridge information state event | Bridge state schema and client presentation excluded; no homeserver clause. |
| MSC2320 | ⬛ ● | merged | Versions information for identity servers | Identity server endpoint, not homeserver |
| MSC2312 | ⬛ ● | merged | URI scheme for Matrix | Client-side URI scheme; no homeserver endpoint required |
| MSC2299 | ⬛ ● | open | Proposal to add m.textfile msgtype | Client-only msgtype m.textfile |
| MSC2291 | ⬛ ● | open | Configuration to Control Crawling | Bot-only advisory state event; no homeserver behavior |
| MSC2284 | ⬛ ● | merged | Making the identity server optional during discovery | Client-side .well-known FAIL_PROMPT behavior |
| MSC2241 | ⬛ ◐ | merged | Key verification in DMs | Client-side verification flow over m.room.message; server passes events trans... |
| MSC2232 | ⬛ ● | closed | Expose Homeserver Email Configuration in Registration Parameters | proposal text is the empty MSC template |
| MSC2229 | ⬛ ● | merged | Allowing 3PID Owners to Rebind | [→ MSC2290] |
| MSC2192 | ⬛ ● | open | Inline widgets | client extensible event m.embed; no server logic |
| MSC2191 | ⬛ ● | merged | Markup for mathematical messages | client formatted_body rendering only |
| MSC2184 | ⬛ ● | merged | Allow the HTML `<details>` tag in messages | client HTML rendering; no server impact |
| MSC2063 | ⬛ ◐ | closed | Add "server information" public API proposal | closed; no real proposal text (template file only) |
| MSC2010 | ⬛ ● | merged | MSC 2010: Proposal to add client-side spoilers | client-side rendering of data-mx-spoiler in formatted_body |
| MSC1983 | ⬛ ● | merged | Proposal to add reasons for leaving a room | src/api/client/membership/leave.rs:21 passes body.reason to leave |
| MSC1961 | ⬛ ● | merged | Integration manager authentication | merged; integration-manager auth API is on the manager, not homeserver |
| MSC1960 | ⬛ ● | merged | OpenID Connect information exchange for widgets | OpenID Connect exchange for widgets; the new flow is widget-to-client, server... |
| MSC1959 | ⬛ ● | open | Sticker picker API | branch; sticker picker API on integration manager, not homeserver |
| MSC1956 | ⬛ ● | open | Integrations API | branch; integrations API is integration-manager scope, not homeserver |
| MSC1951 | ⬛ ◐ | closed | Custom emoji and sticker packs in Matrix | branch; client/integration manager concept; uses generic rooms |
| MSC1920 | ⬛ ◐ | closed | Alternative texts for stickers | branch; client-side rendering field on m.sticker; no server logic |
| MSC1902 | ⬛ ● | closed | Splitting the media repo into a client-side and server-side component | [→ MSC3916] |
| MSC1849 | ⬛ ◐ | closed | Proposal for aggregations via relations | [→ MSC2674/MSC2675/MSC2676] |
| MSC1818 | ⬛ ● | closed | Remove references to presence lists | presence list endpoints absent (compliant by removal) |
| MSC1781 | ⬛ ● | open | Proposal for associations for DIDs and DID names | identity-server endpoints for DID validation; not a homeserver concern |
| MSC1779 | ⬛ ● | merged | Proposal for Open Governance of Matrix.org | governance/foundation document; not a homeserver feature |
| MSC1769 | ⬛ ● | open | Proposal for extensible profiles as rooms | branch; profile-as-rooms not implemented |
| MSC1722 | ⬛ ● | closed | Support for displaying math(s) in messages | client-side rendering of MathML in formatted_body; servers do not interpret |
| MSC1719 | ⬛ ● | merged | Olm unwedging | client-only behavior (m.dummy, session re-creation rate-limit) |
| MSC1717 | ⬛ ◐ | merged | Key verification mechanisms | to_device transport carries m.key.verification.* events |
| MSC1716 | ⬛ ● | open | Open on device API | client-only m.openondevice event type; nothing server-side to implement |
| MSC1704 | ⬛ ● | merged | matrix.to permalink navigation | server-side requirement is via= on /join; src/api/client/membership/join.rs:79 |
| MSC1703 | ⬛ ● | closed | encrypting recovery keys for online megolm backups | amendment PR to MSC1687; closed without merge |
| MSC1700 | ⬛ ◐ | closed | Improving .well-known discovery of homeservers | well-known client+server discovery served from config |
| MSC1680 | ⬛ ● | closed | cross-signing of devices to simplify key verification | empty Google-doc stub; cross-signing specified in MSC1756 |
| MSC1544 | ⬛ ● | merged | Key verification using QR codes | amendment PR to MSC1543; no separate proposal text |
| MSC1543 | ⬛ ● | merged | Bi-directional Key verification using QR codes | client-only QR verification over send-to-device; server is opaque |
| MSC1318 | ⬛ ● | closed | Proposal for Open Governance of Matrix.org | [→ MSC1779] governance proposal; not a homeserver feature |
| MSC1310 | ⬛ ● | closed | Proposal for a media information API | empty Google-doc stub; media info API never specified |
| MSC1301 | ⬛ ◐ | closed | Proposal for improving authorization for the matrix profile API | legacy 2018 issue (closed) tracked via redirect; profile-share-room limit not... |
| MSC1286 | ⬛ ● | open | Formally spec an API for interacting with integration managers | legacy 2018 issue tracked via cross-repo redirect; integration manager API is... |
| MSC1267 | ⬛ ● | closed | Interactive key verification using short authentication strings | stub Google doc; SAS verification specified later (MSC2241+); client-only fea... |
| MSC1229 | ⬛ ◐ | open | Mitigating abuse of the event depth parameter over federation | legacy 2018 issue tracked via redirect; depth-abuse mitigations not implement... |
| MSC1225 | ⬛ ● | closed | Extensible event types &amp; fallback in Matrix | empty Google-doc stub; extensible events specified later in MSC1767 |
| MSC1215 | ⬛ ● | closed | Groups as Rooms | [→ MSC1772] empty Google-doc stub; groups feature dropped in favor of Spaces |
| MSC971 | ⬛ ● | closed | Add groups stuff to spec | [→ MSC1772] groups stuff superseded by Spaces (MSC1772); proposal is doc link... |
| MSC701 | ⬛ ◐ | open | Auth/linking for content repo (and enforcing GDPR erasure) | legacy 2016 issue tracked via redirect; auth/linking for content repo address... |
| MSC455 | ⬛ ● | closed | Do we want to specify a matrix:// URI scheme for rooms? (SPEC-5) | [→ MSC2312] stub Google doc; matrix:// URI scheme superseded by matrix: URI (... |

