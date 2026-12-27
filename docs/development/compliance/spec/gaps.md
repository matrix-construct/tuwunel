# Specification Gaps

Every row that is not `yes`, collected from the other pages. The columns are explained on the [compliance page](../spec.md#columns).

## Client-Server API

### Endpoints

| Status | Impl | Endpoint | Note |
|---|---:|---|---|
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>.well-known/<wbr>matrix/<wbr>policy_server</code>](https://spec.matrix.org/v1.20/client-server-api/#getwell-knownmatrixpolicy_server) | Optional: not served, and no setting publishes a policy server's keys. A separate web server can host the file. |
| 🟨&nbsp;● | 70/90 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v1/<wbr>media/<wbr>thumbnail/<wbr>{serverName}/<wbr>{mediaId}</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv1mediathumbnailservernamemediaid) | Works for common formats. Thumbnails from other servers can be too small. AVIF and SVG are sent whole, even if they are animated. |
| 🟨&nbsp;● | 70/90 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v1/<wbr>rooms/<wbr>{roomId}/<wbr>hierarchy</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv1roomsroomidhierarchy) | Lists by level, not depth first. Shows `restricted` rooms with no `allow` conditions to all and omits invite-only `world_readable` rooms. |
| 🟨&nbsp;● | 70/90 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v1/<wbr>rooms/<wbr>{roomId}/<wbr>relations/<wbr>{eventId}</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv1roomsroomidrelationseventid) | Plain replies are wrongly listed, and older history fetched from other servers is left out. |
| 🟨&nbsp;● | 70/90 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v1/<wbr>rooms/<wbr>{roomId}/<wbr>relations/<wbr>{eventId}/<wbr>{relType}</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv1roomsroomidrelationseventidreltype) | Works with paging and recursion, but not for older history fetched from other servers. |
| 🟨&nbsp;● | 70/90 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v1/<wbr>rooms/<wbr>{roomId}/<wbr>relations/<wbr>{eventId}/<wbr>{relType}/<wbr>{eventType}</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv1roomsroomidrelationseventidreltypeeventtype) | Works with both filters, but not for older history fetched from other servers. |
| 🟨&nbsp;●&nbsp;⚙️ | 70/90 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v1/<wbr>rooms/<wbr>{roomId}/<wbr>threads</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv1roomsroomidthreads) | Works, with the `participated` filter. Threads known only from older history are missing. Edit and reference summaries are off by default. ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.bundle_references` |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>account/<wbr>3pid</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3account3pid) | Deprecated: not implemented. Email addresses are added with `/account/3pid/add`. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>account/<wbr>3pid/<wbr>bind</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3account3pidbind) | Not implemented. Identifiers cannot be bound to an identity server. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>account/<wbr>3pid/<wbr>msisdn/<wbr>requestToken</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3account3pidmsisdnrequesttoken) | Optional: phone numbers are not supported. The endpoint answers `M_THREEPID_MEDIUM_NOT_SUPPORTED`. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>account/<wbr>3pid/<wbr>unbind</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3account3pidunbind) | Not implemented. Identifiers cannot be unbound from an identity server. |
| 🟨&nbsp;● | 60/90 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>account/<wbr>deactivate</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3accountdeactivate) | Works, with `erase`. State events of erased users stay readable, and `id_server_unbind_result` is always `no-support`. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>account/<wbr>password/<wbr>msisdn/<wbr>requestToken</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3accountpasswordmsisdnrequesttoken) | Optional: phone numbers are not supported. The endpoint answers `404 M_UNRECOGNIZED`. |
| 🟨&nbsp;◐ | 70/90 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>account/<wbr>whoami</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv3accountwhoami) | Right for users. An application service may name an unregistered user, and one outside its namespace gets `400`, not `403`. |
| 🟨&nbsp;◐ | 60/90 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>admin/<wbr>whois/<wbr>{userId}</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv3adminwhoisuserid) | Returns IP addresses and last active times, but all under one empty device ID. User agents are missing. |
| 🟥&nbsp;● | 0/0 | [<code>PUT /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>directory/<wbr>list/<wbr>appservice/<wbr>{networkId}/<wbr>{roomId}</code>](https://spec.matrix.org/v1.20/application-service-api/#put_matrixclientv3directorylistappservicenetworkidroomid) | Not supported: bridges cannot publish rooms in a directory for their own network. |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>events</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv3events) | Deprecated: only the form with `room_id` works. Without it the request is refused with 400. Use `/sync` instead. |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>events/<wbr>{eventId}</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv3eventseventid) | Deprecated: not implemented. Use `/rooms/{roomId}/event/{eventId}` instead. |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>initialSync</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv3initialsync) | Deprecated: not implemented. Use `/sync` without `since` instead. |
| 🟨&nbsp;● | 60/80 | [<code>GET /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>keys/<wbr>changes</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixclientv3keyschanges) | `changed` lists users in shared rooms, but misses some who joined after their keys changed. `left` is always empty. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>register/<wbr>msisdn/<wbr>requestToken</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3registermsisdnrequesttoken) | Optional: phone numbers are not supported. The endpoint answers `404 M_UNRECOGNIZED`. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>rooms/<wbr>{roomId}/<wbr>invite</code> (by email or phone)](https://spec.matrix.org/v1.20/client-server-api/#thirdparty_post_matrixclientv3roomsroomidinvite) | Not implemented. Inviting by email or phone number is refused with `M_THREEPID_DENIED`. |
| 🟨&nbsp;◐ | 70/100 | [<code>PUT /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>rooms/<wbr>{roomId}/<wbr>redact/<wbr>{eventId}/<wbr>{txnId}</code>](https://spec.matrix.org/v1.20/client-server-api/#put_matrixclientv3roomsroomidredacteventidtxnid) | Works, but state from before this server joined keeps its content. Server admins also need the room's `redact` level. |
| 🟨&nbsp;● | 50/60 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>search</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3search) | Finds messages and topics in joined rooms. `order_by`, `keys`, `groupings` and `include_profile` have no effect, and `rank` is never sent. |
| 🟨&nbsp;● | 60/70 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>user/<wbr>{userId}/<wbr>filter</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3useruseridfilter) | Room, sender and exact type filters work. `*` in types, `event_format` and the account data and `ephemeral` filters have no effect. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/90 | [<code>POST /<wbr>_matrix/<wbr>client/<wbr>v3/<wbr>user_directory/<wbr>search</code>](https://spec.matrix.org/v1.20/client-server-api/#post_matrixclientv3user_directorysearch) | Works, but the names of remote users are often unknown. By default bridged users and those only in `world_readable` rooms are hidden. ⚙️ `directory.users.show_appservice`, `directory.users.show_all_local` |
| 🟨&nbsp;◐&nbsp;⚙️ | 60/80 | [<code>GET /<wbr>_matrix/<wbr>media/<wbr>v3/<wbr>download/<wbr>{serverName}/<wbr>{mediaId}/<wbr>{fileName}</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixmediav3downloadservernamemediaidfilename) | Closed by default. Once open, the first download of a remote file ignores the requested name, and characters such as `:` are dropped. ⚙️ `media.allow_legacy` |
| 🟨&nbsp;●&nbsp;⚙️ | 60/90 | [<code>GET /<wbr>_matrix/<wbr>media/<wbr>v3/<wbr>thumbnail/<wbr>{serverName}/<wbr>{mediaId}</code>](https://spec.matrix.org/v1.20/client-server-api/#get_matrixmediav3thumbnailservernamemediaid) | Remote errors all answer 404, and remote thumbnails can be too small. AVIF and SVG are sent whole. Animations are GIF, not WebP. ⚙️ `media.allow_legacy` |

### Sections

| Status | Impl | Section | Note |
|---|---:|---|---|
| 🟨&nbsp;◐&nbsp;⚙️ | 70/80 | [API Standards: Rate limiting](https://spec.matrix.org/v1.20/client-server-api/#rate-limiting) | Limits password checks, new media IDs, emails and delayed events, with `Retry-After`. No limit on sending, joining, `/register` or `/sync`. ⚙️ `authentication.oidc.rc_per_second` |
| 🟥&nbsp;● | 0/0 | [Client Authentication: Account management](https://spec.matrix.org/v1.20/client-server-api/#legacy-account-management) | Optional: weak passwords are never refused, so `M_WEAK_PASSWORD` is never sent. Checking strength is left to the client. |
| 🟨&nbsp;◐ | 50/50 | [Client Authentication: Adding Account Administrative Contact Information](https://spec.matrix.org/v1.20/client-server-api/#adding-account-administrative-contact-information) | Keeps email addresses once an SMTP server is set. Phone numbers are refused, and identity servers are never contacted. |
| 🟨&nbsp;◐ | 70/90 | [Filtering: Lazy-loading room members](https://spec.matrix.org/v1.20/client-server-api/#lazy-loading-room-members) | Works in `/sync`, `/messages` and `/context`. Encrypted rooms get every member; in others, `/sync` gaps can miss member changes. |
| 🟨&nbsp;◐ | 70/100 | [Events: Redactions](https://spec.matrix.org/v1.20/client-server-api/#redactions) | Works, but not on state from before this server joined, and a state event's removed text stays in the next one's `prev_content`. |
| 🟨&nbsp;◐ | 70/90 | [Events: Forming relationships between events](https://spec.matrix.org/v1.20/client-server-api/#forming-relationships-between-events) | Relations within a room are tracked, but not in history fetched from other servers. Those without a `rel_type` are not ignored. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/90 | [Events: Aggregations of child events](https://spec.matrix.org/v1.20/client-server-api/#aggregations-of-child-events) | Thread summaries miss older fetched history. By default edits and references are not added. When on, they ignore history visibility. ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.bundle_references` |
| 🟨&nbsp;◐ | 70/90 | [Events: Relationships API](https://spec.matrix.org/v1.20/client-server-api/#relationships-api) | Works, but returns nothing for history fetched from other servers, and wrongly includes plain replies. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/90 | [Modules](https://spec.matrix.org/v1.20/client-server-api/#modules) | Most work. Email and phone invites are missing; sticky events, MatrixRTC, search and guests fall short. No edit summaries by default. ⚙️ `rooms.relations.bundle_edits`, `rooms.relations.bundle_references` |
| 🟥&nbsp;● | 0/0 | [Instant Messaging: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-2) | Not implemented. Messages without `msgtype` or a text `body` are accepted and sent. |
| 🟨&nbsp;◐ | 70/100 | [Receipts: Client behaviour](https://spec.matrix.org/v1.20/client-server-api/#client-behaviour-5) | Delivery, privacy and threads work, but a receipt on an older event also clears the unread counts of everything after it. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/90 | [Presence](https://spec.matrix.org/v1.20/client-server-api/#presence) | Other servers learn of a change only when something else is sent to them. By default users show as offline after 30 minutes. ⚙️ `presence.offline_timeout_s` |
| 🟨&nbsp;◐ | 50/90 | [Presence: Client behaviour](https://spec.matrix.org/v1.20/client-server-api/#client-behaviour-8) | Setting and reading presence works. Every sync counts as activity, so a connected user never turns idle by timeout. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/80 | [Content repository: Client behaviour](https://spec.matrix.org/v1.20/client-server-api/#content-repo-client-behaviour) | Thumbnails work, but one from another server can be too small. The old endpoints serve every file or none, with no freeze by date. ⚙️ `media.video_thumbnail.command` |
| 🟨&nbsp;◐ | 70/90 | [Content repository: Security considerations](https://spec.matrix.org/v1.20/client-server-api/#content-repo-security-considerations) | URIs, file sizes and inline types are checked. Users have no upload quota, and the number of cached remote files is not limited. |
| 🟨&nbsp;● | 70/90 | [End-to-End Encryption: Protocol definitions](https://spec.matrix.org/v1.20/client-server-api/#protocol-definitions-1) | Works, but `left` omits people once you leave a shared room or they are banned, and an initial sync also fills `changed`. |
| 🟨&nbsp;◐ | 70/100 | [Room History Visibility](https://spec.matrix.org/v1.20/client-server-api/#room-history-visibility) | All four settings work for live events, but a former member can in some cases read `shared` messages sent after they left. |
| 🟨&nbsp;◐ | 70/100 | [Room History Visibility: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-8) | Works, but a former member can in some cases read `shared` messages sent after they left, and `sticky` events are not recognised. |
| 🟨&nbsp;◐ | 70/90 | [Push Notifications: Client behaviour](https://spec.matrix.org/v1.20/client-server-api/#client-behaviour-12) | Counts and threads work, but a receipt on an older event also clears the unread counts of everything after it. |
| 🟥&nbsp;● | 0/0 | [Third-party invites](https://spec.matrix.org/v1.20/client-server-api/#third-party-invites) | Not implemented. Inviting by email or phone number is refused with `M_THREEPID_DENIED`. |
| 🟨&nbsp;◐ | 20/20 | [Third-party invites: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-10) | Only signatures on third-party invites are checked. Identity servers are never contacted, so no such invite can be made. |
| 🟨&nbsp;● | 70/70 | [Server Side Search](https://spec.matrix.org/v1.20/client-server-api/#server-side-search) | Full text search works in rooms the user is in now. Rooms they have left are never searched. |
| 🟨&nbsp;◐ | 50/60 | [Server Side Search: Search Categories](https://spec.matrix.org/v1.20/client-server-api/#search-categories) | Message bodies and topics are searchable; room names and rooms the user left are not. No `rank`, and encrypted rooms are not excluded. |
| 🟨&nbsp;◐ | 30/30 | [Server Side Search: Ordering](https://spec.matrix.org/v1.20/client-server-api/#ordering) | Results always come newest first. Ordering by `rank`, the default, is not implemented, and `order_by` is ignored. |
| 🟥&nbsp;● | 0/0 | [Server Side Search: Groups](https://spec.matrix.org/v1.20/client-server-api/#groups) | Not implemented. A request for groups by `room_id` or `sender` is ignored and the response has no `groups`. |
| 🟨&nbsp;● | 50/70 | [Guest Access](https://spec.matrix.org/v1.20/client-server-api/#guest-access) | Guest accounts work once enabled, but have access to most of the API and cannot be upgraded with `guest_access_token`. |
| 🟨&nbsp;● | 40/50 | [Guest Access: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-11) | Not every way of joining is checked. Guests already in a room stay when access is withdrawn. |
| 🟥&nbsp;◐ | 0/0 | [Guest Access: Security considerations](https://spec.matrix.org/v1.20/client-server-api/#security-considerations-10) | Optional: no captcha for guest registration and no stricter rate limits for guests. Guest accounts are off by default. |
| 🟨&nbsp;◐ | 70/100 | [Room Previews: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-12) | Enforced for live events. History fetched from other servers is judged by the room's current visibility, so too much can show. |
| 🟨&nbsp;◐ | 50/50 | [Client Config: Events](https://spec.matrix.org/v1.20/client-server-api/#events-15) | Account data arrives in `/sync`, globally and per room. The deprecated `/events` never returns it, nor `m.tag`. |
| 🟨&nbsp;◐ | 70/100 | [Event Context: Security considerations](https://spec.matrix.org/v1.20/client-server-api/#security-considerations-12) | Every event is checked, but a former member can in some cases read `shared` messages sent after they left. |
| 🟨&nbsp;◐ | 70/100 | [Reporting Content: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-20) | Event reports work. Reports of remote users are only written to the log, and those of rooms with no local member get `404`. |
| 🟨&nbsp;◐ | 40/50 | [Server Notices: Events](https://spec.matrix.org/v1.20/client-server-api/#events-21) | Notices go out as `m.room.message` with whatever `msgtype` the administrator gave. The usage limit notice is never sent. |
| 🟥&nbsp;◐ | 0/0 | [Moderation policy lists: `m.ban` recommendation](https://spec.matrix.org/v1.20/client-server-api/#mban-recommendation) | Optional: the server reads no policy lists itself. A connected bot that follows them can make it refuse invites and joins. |
| 🟨&nbsp;● | 70/100 | [Spaces: Discovering rooms within spaces](https://spec.matrix.org/v1.20/client-server-api/#discovering-rooms-within-spaces) | Works across servers, but lists rooms level by level instead of depth first, and also follows children of rooms that are not spaces. |
| 🟨&nbsp;◐&nbsp;⚙️ | 60/60 | [Event replacements: Validity of replacement events](https://spec.matrix.org/v1.20/client-server-api/#validity-of-replacement-events) | Room, sender and type are checked. Edits of edits, of state events or without `m.new_content` are accepted. Summaries are off by default. ⚙️ `rooms.relations.bundle_edits` |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/90 | [Event replacements: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-27) | Original content is left intact. By default the latest edit is not added. When on, it is added without checking history visibility. ⚙️ `rooms.relations.bundle_edits` |
| 🟨&nbsp;●&nbsp;⚙️ | 70/90 | [Threading: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-29) | Thread summaries work, but leave out replies fetched as older history. Edits of the latest reply are not added to it by default. ⚙️ `rooms.relations.bundle_edits` |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/90 | [Reference relations: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-30) | Off by default. When on, only the oldest 100 references are listed, without checking that the user may see them. ⚙️ `rooms.relations.bundle_references` |
| 🟨&nbsp;● | 30/100 | [Sticky Events](https://spec.matrix.org/v1.20/client-server-api/#sticky-events) | Delivery to joined users and servers works, but only under the unstable name `msc4354_sticky`. Events with `sticky` are treated as ordinary. |
| 🟨&nbsp;● | 30/100 | [Sticky Events: Client behaviour](https://spec.matrix.org/v1.20/client-server-api/#client-behaviour-39) | `sticky_duration_ms`, `sticky` and `sticky_duration_remaining_ms` are not recognised. Only their unstable names work. |
| 🟨&nbsp;● | 40/90 | [Sticky Events: Server behaviour](https://spec.matrix.org/v1.20/client-server-api/#server-behaviour-33) | Lifetime, visibility and spam rules work, but only for events marked `msc4354_sticky`. Events with `sticky` are treated as ordinary. |
| 🟨&nbsp;● | 40/100 | [Sticky Events: Protocol definitions](https://spec.matrix.org/v1.20/client-server-api/#protocol-definitions-2) | The `/sync` section follows the rules but is named `msc4354_sticky`, so clients looking for `sticky` find nothing. |
| 🟨&nbsp;● | 70/100 | [Real-Time Communication (MatrixRTC): Core framework](https://spec.matrix.org/v1.20/client-server-api/#core-framework) | Transport discovery and slots work. Membership needs `sticky` events, which work only under the name `msc4354_sticky`. |

### Events

| Status | Impl | Event | Note |
|---|---:|---|---|
| 🟨&nbsp;◐ | 60/90 | [`m.room.guest_access`](https://spec.matrix.org/v1.20/client-server-api/#mroomguest_access) | Not every way of joining is checked. Guests stay when access is withdrawn and cannot join rooms this server is not in. |
| 🟨&nbsp;● | 40/50 | [`m.room.message` (`m.server_notice`)](https://spec.matrix.org/v1.20/client-server-api/#mroommessagemserver_notice) | Administrators can send one by writing the whole content themselves. The server never fills in the fields or sends one on its own. |
| 🟨&nbsp;● | 70/100 | [`m.room.server_acl`](https://spec.matrix.org/v1.20/client-server-api/#mroomserver_acl) | Works for normal lists. An ACL with no `allow` list, `*` in both lists or an invalid field is ignored, so every server gets in. |
| 🟨&nbsp;◐ | 60/60 | [`m.room.third_party_invite`](https://spec.matrix.org/v1.20/client-server-api/#mroomthird_party_invite) | Email invites made by other servers are checked and allowed into rooms. This server cannot create one, or redeem one for its own users. |

## Server-Server API

### Endpoints

| Status | Impl | Endpoint | Note |
|---|---:|---|---|
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>federation/<wbr>v1/<wbr>3pid/<wbr>onbind</code>](https://spec.matrix.org/v1.20/server-server-api/#post_matrixfederationv13pidonbind) | Not implemented. An identity server cannot pass on the invites waiting for an email address a user has just bound. |
| 🟥&nbsp;● | 0/0 | [<code>PUT /<wbr>_matrix/<wbr>federation/<wbr>v1/<wbr>exchange_third_party_invite/<wbr>{roomId}</code>](https://spec.matrix.org/v1.20/server-server-api/#put_matrixfederationv1exchange_third_party_inviteroomid) | Not implemented. A server whose user accepted an invite by email cannot have it turned into a real invite here. |
| 🟨&nbsp;◐ | 70/90 | [<code>GET /<wbr>_matrix/<wbr>federation/<wbr>v1/<wbr>hierarchy/<wbr>{roomId}</code>](https://spec.matrix.org/v1.20/server-server-api/#get_matrixfederationv1hierarchyroomid) | Works, but refuses invite-only rooms that are `world_readable`, and shows `restricted` rooms without `allow` conditions to any server. |
| 🟥&nbsp;● | 0/0 | [<code>PUT /<wbr>_matrix/<wbr>federation/<wbr>v1/<wbr>invite/<wbr>{roomId}/<wbr>{eventId}</code>](https://spec.matrix.org/v1.20/server-server-api/#put_matrixfederationv1inviteroomideventid) | Not served. It is the older invite API for room versions `1` and `2`, which are not supported either. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>key/<wbr>v2/<wbr>query</code>](https://spec.matrix.org/v1.20/server-server-api/#post_matrixkeyv2query) | Not implemented. Other servers cannot ask this one for the signing keys of several servers. |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>key/<wbr>v2/<wbr>query/<wbr>{serverName}</code>](https://spec.matrix.org/v1.20/server-server-api/#get_matrixkeyv2queryservername) | Not implemented. Other servers cannot ask this one for a third server's signing keys. |

### Sections

| Status | Impl | Section | Note |
|---|---:|---|---|
| 🟨&nbsp;◐ | 70/90 | [Server discovery: Resolving server names](https://spec.matrix.org/v1.20/server-server-api/#resolving-server-names) | All steps work, but `Host` often has a port it should not. `.well-known` cache headers are ignored, and failures are kept up to 36 hours. |
| 🟨&nbsp;◐ | 70/70 | [Server discovery: Retrieving server keys](https://spec.matrix.org/v1.20/server-server-api/#retrieving-server-keys) | Fetches keys from their own server or through a third one. Other servers cannot ask this one for a third server's signing keys. |
| 🟨&nbsp;● | 70/100 | [Server discovery: Publishing Keys](https://spec.matrix.org/v1.20/server-server-api/#publishing-keys) | Published, but the `expired_ts` of old keys is always the current time. Requests signed with another server's retired key are accepted. |
| 🟨&nbsp;● | 40/40 | [Server discovery: Querying Keys Through Another Server](https://spec.matrix.org/v1.20/server-server-api/#querying-keys-through-another-server) | Can ask a third server for keys, `matrix.org` by default. Other servers cannot ask this one for a third server's signing keys. |
| 🟥&nbsp;● | 0/0 | [Authentication: Client TLS Certificates](https://spec.matrix.org/v1.20/server-server-api/#client-tls-certificates) | Optional: TLS client certificates are neither sent nor checked. |
| 🟨&nbsp;◐ | 70/90 | [PDUs: Rejection](https://spec.matrix.org/v1.20/server-server-api/#rejection) | Rejected events are not shown or cited. Later events that refer to one can be wrongly refused, or wrongly allowed. |
| 🟨&nbsp;● | 70/90 | [Backfilling and retrieving missing events](https://spec.matrix.org/v1.20/server-server-api/#backfilling-and-retrieving-missing-events) | History from before a join is fetched. History missed while this server was out of a room, and version 12 create events, are not. |
| 🟥&nbsp;● | 0/0 | [Third-party invites](https://spec.matrix.org/v1.20/server-server-api/#third-party-invites) | Not implemented. Invites by email or phone are refused with `M_THREEPID_DENIED`; `/createRoom` ignores them without an error. |
| 🟥&nbsp;● | 0/0 | [Third-party invites: Cases where an association exists for a third-party identifier](https://spec.matrix.org/v1.20/server-server-api/#cases-where-an-association-exists-for-a-third-party-identifier) | Not implemented. No identity server is asked, and the invite is refused with `M_THREEPID_DENIED`. |
| 🟥&nbsp;● | 0/0 | [Third-party invites: Cases where an association doesn't exist for a third-party identifier](https://spec.matrix.org/v1.20/server-server-api/#cases-where-an-association-doesnt-exist-for-a-third-party-identifier) | Not implemented. No pending invites are stored, and `/3pid/onbind` and `/exchange_third_party_invite` are missing. |
| 🟨&nbsp;● | 70/90 | [Presence](https://spec.matrix.org/v1.20/server-server-api/#presence) | Only servers sharing a room are told, but an update waits until something else is sent to that server. |
| 🟨&nbsp;● | 40/90 | [Sticky Events](https://spec.matrix.org/v1.20/server-server-api/#sticky-events) | Delivery to other servers works, but only under the unstable name `msc4354_sticky`. Events with `sticky` are treated as ordinary. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/80 | [Device Management](https://spec.matrix.org/v1.20/server-server-api/#device-management) | Device changes reach other servers, but a user joining a room does not trigger one. Remote device lists are fetched each time, not cached. ⚙️ `profile.allow_device_name_federation` |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/100 | [Content Repository](https://spec.matrix.org/v1.20/server-server-api/#content-repository) | Uses the federation media endpoints. By default there is no fallback for older servers; when on, it wrongly sends `allow_remote=true`. ⚙️ `media.request_legacy` |
| 🟥&nbsp;● | 0/0 | [Policy Servers](https://spec.matrix.org/v1.20/server-server-api/#policy-servers) | Optional: cannot act as a policy server for other servers. It does use the policy server a room names. |

## Application Service, Push and Identity APIs

### Application Service API

| Status | Impl | Section | Note |
|---|---:|---|---|
| 🟥&nbsp;● | 0/0 | [Application Services: Legacy routes](https://spec.matrix.org/v1.20/application-service-api/#legacy-routes) | Only the current `/_matrix/app/v1/` paths are used. A failed request never falls back to the old paths. |
| 🟨&nbsp;◐ | 70/70 | [Application Services: Third-party networks](https://spec.matrix.org/v1.20/application-service-api/#third-party-networks) | Bridges declare protocols and answer searches. They cannot list rooms in a directory of their own. |
| 🟨&nbsp;● | 70/70 | [Application Services: Client-Server API Extensions](https://spec.matrix.org/v1.20/application-service-api/#client-server-api-extensions) | Ping works, for bridges only. The endpoint for a bridge's own room directory is missing. |
| 🟨&nbsp;● | 20/20 | [Application Services: Published room directories](https://spec.matrix.org/v1.20/application-service-api/#published-room-directories) | Bridges cannot list rooms under their own network. Choosing one in `/publicRooms` is accepted, but finds nothing on this server. |

### Identity Service API: endpoints

| Status | Impl | Endpoint | Note |
|---|---:|---|---|
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>3pid/<wbr>bind</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv23pidbind) | Never called: an email address or phone number cannot be published at an identity server through this server. |
| 🟥&nbsp;◐ | 0/0 | [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>3pid/<wbr>getValidated3pid</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv23pidgetvalidated3pid) | Optional: never called. The server checks email addresses itself and accepts no proof from an identity server. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>3pid/<wbr>unbind</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv23pidunbind) | Never called: removing an address or closing an account leaves any identity server record in place. |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>hash_details</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv2hash_details) | Never called: inviting someone by email or phone number is refused. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>lookup</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2lookup) | Never called: inviting someone by email or phone number is refused with `M_THREEPID_DENIED`. |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>pubkey/<wbr>ephemeral/<wbr>isvalid</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv2pubkeyephemeralisvalid) | Never called: signatures on third-party invites are checked, but not whether the key is still valid. |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>pubkey/<wbr>isvalid</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv2pubkeyisvalid) | Never called: signatures on third-party invites are checked, but not whether the key is still valid. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>store-invite</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2store-invite) | Never called: inviting someone by email is refused, so no pending invite is stored. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>validate/<wbr>email/<wbr>requestToken</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2validateemailrequesttoken) | Optional: verification mail is sent by this server itself, never through an identity server. |
| 🟥&nbsp;● | 0/0 | [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>validate/<wbr>msisdn/<wbr>requestToken</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2validatemsisdnrequesttoken) | Optional: never sent to an identity server, so phone numbers cannot be verified. |

### Identity Service API: sections

| Status | Impl | Section | Note |
|---|---:|---|---|
| 🟥&nbsp;● | 0/0 | [API standards](https://spec.matrix.org/v1.20/identity-service-api/#api-standards) | No calls to identity servers are ever made, so their rules on HTTPS and JSON requests are not implemented. |
| 🟨&nbsp;◐ | 70/70 | [Authentication](https://spec.matrix.org/v1.20/identity-service-api/#authentication) | Issues the OpenID token that clients trade for an identity server token, but never calls an identity server itself. |
| 🟥&nbsp;● | 0/0 | [Association lookup: Client behaviour](https://spec.matrix.org/v1.20/identity-service-api/#client-behaviour) | Inviting by email or phone number is refused, so the server never looks one up or asks which hashes are supported. |
| 🟥&nbsp;● | 0/0 | [Association lookup: `sha256`](https://spec.matrix.org/v1.20/identity-service-api/#sha256) | The server never looks up an email address or phone number, so it never hashes one with `sha256`. |
| 🟥&nbsp;● | 0/0 | [Association lookup: `none`](https://spec.matrix.org/v1.20/identity-service-api/#none) | Optional: the server never looks up an email address or phone number, hashed or in clear text. |

## Room Versions

### Sections

| Status | Impl | Section | Note |
|---|---:|---|---|
| 🟨&nbsp;● | 60/80 | [Complete list of room versions](https://spec.matrix.org/v1.20/rooms/#complete-list-of-room-versions) | Versions 6 to 12 work and 12 is the default. Versions 3 to 5 work but are listed as unstable. Versions 1 and 2 are missing. |
| 🟨&nbsp;◐ | 70/70 | [Version 2: Rejected events](https://spec.matrix.org/v1.20/rooms/v2/#rejected-events) | Rejected events take part in settling state conflicts as specified, but one can still authorise others. |
| 🟥&nbsp;● | 0/0 | [Version 1: Redactions](https://spec.matrix.org/v1.20/rooms/v1/#redactions) | Optional: room version 1 is not supported. Version 3 rooms use the same redaction rules. |
| 🟥&nbsp;● | 0/0 | [Version 1: Server implementation components](https://spec.matrix.org/v1.20/rooms/v1/#server-implementation-components) | Optional: room version 1 is not supported. Its rooms cannot be created or joined. |
| 🟥&nbsp;● | 0/0 | [Version 1: Event IDs](https://spec.matrix.org/v1.20/rooms/v1/#event-ids) | Optional: room version 1 is not supported, so no room uses event IDs that contain a server name. |
| 🟥&nbsp;● | 0/0 | [Version 1: Event format](https://spec.matrix.org/v1.20/rooms/v1/#event-format) | Optional: room version 1 is not supported, so its event format is never sent or received in a room. |
| 🟥&nbsp;● | 0/0 | [Version 1: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v1/#deprecated-event-content-schemas) | Optional: room version 1 is not supported, so its old power level formats never apply. |
| 🟥&nbsp;● | 0/0 | [Version 1: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v1/#authorisation-rules) | Optional: room version 1 is not supported, so its authorisation rules are never applied. |
| 🟥&nbsp;● | 0/0 | [Version 1: State resolution](https://spec.matrix.org/v1.20/rooms/v1/#state-resolution) | Optional: room version 1 is not supported, and its state resolution algorithm does not exist here. |
| 🟥&nbsp;● | 0/0 | [Version 1: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v1/#canonical-json) | Optional: room version 1 is not supported, so its looser rules on JSON format never apply. |
| 🟥&nbsp;● | 0/0 | [Version 2: Server implementation components](https://spec.matrix.org/v1.20/rooms/v2/#server-implementation-components) | Optional: room version 2 is not supported. Its rooms cannot be created or joined. |
| 🟥&nbsp;● | 0/0 | [Version 2: State resolution](https://spec.matrix.org/v1.20/rooms/v2/#state-resolution) | Optional: room version 2 is not supported. Versions 3 to 11 use this algorithm, by default with two changes from version 12. |
| 🟥&nbsp;● | 0/0 | [Version 2: Redactions](https://spec.matrix.org/v1.20/rooms/v2/#redactions) | Optional: room version 2 is not supported. Version 3 rooms use the same redaction rules. |
| 🟥&nbsp;● | 0/0 | [Version 2: Event IDs](https://spec.matrix.org/v1.20/rooms/v2/#event-ids) | Optional: room version 2 is not supported, so no room uses event IDs that contain a server name. |
| 🟥&nbsp;● | 0/0 | [Version 2: Event format](https://spec.matrix.org/v1.20/rooms/v2/#event-format) | Optional: room version 2 is not supported, so its event format is never sent or received in a room. |
| 🟥&nbsp;● | 0/0 | [Version 2: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v2/#deprecated-event-content-schemas) | Optional: room version 2 is not supported, so its old power level formats never apply. |
| 🟥&nbsp;● | 0/0 | [Version 2: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v2/#authorisation-rules) | Optional: room version 2 is not supported, so its authorisation rules are never applied. |
| 🟥&nbsp;● | 0/0 | [Version 2: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v2/#canonical-json) | Optional: room version 2 is not supported, so this rule never applies. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/90 | [Version 3: Server implementation components](https://spec.matrix.org/v1.20/rooms/v3/#server-implementation-components) | Version 3 rooms work, but events with decimal numbers are refused. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| 🟨&nbsp;◐ | 60/90 | [Version 3: Handling redactions](https://spec.matrix.org/v1.20/rooms/v3/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;◐ | 60/60 | [Version 3: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v3/#deprecated-event-content-schemas) | Power levels written as strings are accepted, but decimal ones are refused. Users here can still send strings, which servers should prevent. |
| 🟥&nbsp;● | 0/0 | [Version 3: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v3/#canonical-json) | Events with a decimal number, or an integer beyond 2^53, are refused. Rooms of this version may contain them. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/90 | [Version 4: Server implementation components](https://spec.matrix.org/v1.20/rooms/v4/#server-implementation-components) | Version 4 rooms work, but events with decimal numbers are refused. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| 🟨&nbsp;◐ | 60/90 | [Version 4: Handling redactions](https://spec.matrix.org/v1.20/rooms/v4/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;◐ | 60/60 | [Version 4: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v4/#deprecated-event-content-schemas) | Power levels written as strings are accepted, but decimal ones are refused. Users here can still send strings, which servers should prevent. |
| 🟥&nbsp;● | 0/0 | [Version 4: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v4/#canonical-json) | Events with a decimal number, or an integer beyond 2^53, are refused. Rooms of this version may contain them. |
| 🟨&nbsp;◐&nbsp;⚙️ | 60/80 | [Version 5: Server implementation components](https://spec.matrix.org/v1.20/rooms/v5/#server-implementation-components) | Version 5 works but refuses decimal numbers and ignores key expiry. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| 🟨&nbsp;● | 50/50 | [Version 5: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v5/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| 🟨&nbsp;◐ | 60/90 | [Version 5: Handling redactions](https://spec.matrix.org/v1.20/rooms/v5/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;◐ | 60/60 | [Version 5: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v5/#deprecated-event-content-schemas) | Power levels written as strings are accepted, but decimal ones are refused. Users here can still send strings, which servers should prevent. |
| 🟥&nbsp;● | 0/0 | [Version 5: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v5/#canonical-json) | Events with a decimal number, or an integer beyond 2^53, are refused. Rooms of this version may contain them. |
| 🟨&nbsp;◐ | 60/90 | [Version 6: Handling redactions](https://spec.matrix.org/v1.20/rooms/v6/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;● | 50/50 | [Version 6: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v6/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| 🟨&nbsp;◐ | 60/90 | [Version 7: Handling redactions](https://spec.matrix.org/v1.20/rooms/v7/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;● | 50/50 | [Version 7: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v7/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| 🟨&nbsp;◐ | 60/90 | [Version 8: Handling redactions](https://spec.matrix.org/v1.20/rooms/v8/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;● | 50/50 | [Version 8: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v8/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| 🟨&nbsp;◐ | 60/90 | [Version 9: Handling redactions](https://spec.matrix.org/v1.20/rooms/v9/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;● | 50/50 | [Version 9: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v9/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| 🟨&nbsp;◐ | 60/90 | [Version 10: Handling redactions](https://spec.matrix.org/v1.20/rooms/v10/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;● | 50/50 | [Version 10: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v10/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| 🟨&nbsp;◐ | 60/90 | [Version 11: Handling redactions](https://spec.matrix.org/v1.20/rooms/v11/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;● | 50/50 | [Version 11: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v11/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| 🟨&nbsp;◐ | 70/100 | [Version 12: State resolution](https://spec.matrix.org/v1.20/rooms/v12/#state-resolution) | Works for events from other servers. After simultaneous changes, this server's own events can use another room state than others compute. |
| 🟨&nbsp;◐ | 70/70 | [Version 12: Rejected events](https://spec.matrix.org/v1.20/rooms/v12/#rejected-events) | Rejected events take part in settling state conflicts as specified, but one can still authorise others. |
| 🟨&nbsp;● | 60/90 | [Version 12: Handling redactions](https://spec.matrix.org/v1.20/rooms/v12/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| 🟨&nbsp;● | 50/50 | [Version 12: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v12/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |

## Common Sections

### Introduction

| Status | Impl | Section | Note |
|---|---:|---|---|
| 🟨&nbsp;●&nbsp;⚙️ | 50/50 | [Specification Versions: Deprecation policy](https://spec.matrix.org/v1.20/#deprecation-policy) | `/initialSync`, `/events/{eventId}`, `POST /account/3pid` and query string tokens are missing. Old media access is off by default. ⚙️ `media.allow_legacy`, `media.request_legacy` |

### Appendices

| Status | Impl | Section | Note |
|---|---:|---|---|
| 🟨&nbsp;◐ | 70/100 | [3PID Types: E-Mail](https://spec.matrix.org/v1.20/appendices/#e-mail) | Case is ignored and `ß` equals `ss`, but Unicode case folding is incomplete: `ẞ` does not equal `ss`, nor `ς` its capital `Σ`. |
| 🟥&nbsp;● | 0/0 | [3PID Types: PSTN Phone numbers](https://spec.matrix.org/v1.20/appendices/#pstn-phone-numbers) | Optional: phone numbers are not supported. A request to add one gets `M_THREEPID_MEDIUM_NOT_SUPPORTED`. |
