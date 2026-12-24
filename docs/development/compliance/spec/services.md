# Application Service, Push and Identity APIs

Tuwunel's implementation of this part of Matrix v1.20. The columns are explained on the [compliance page](../spec.md#columns).

| Part | ✅ `yes` | 🟨 `part` | 🟥 `no` | ⬛ `n/a` | ❔ `?` | total | with ⚙️ |
|---|---:|---:|---:|---:|---:|---:|---:|
| Application Service API | 15 | 4 | 5 | 3 | 0 | 27 | 3 |
| Push Gateway API | 3 | 0 | 0 | 2 | 0 | 5 | 0 |
| Identity Service API | 0 | 1 | 14 | 23 | 0 | 38 | 0 |
| **All** | 18 | 5 | 19 | 28 | 0 | 70 | 3 |

## Application Service API: endpoints

| Status | Impl | Endpoint | Note |
|---|---:|---|---|
| ✅&nbsp;● | 100/100 | [<code>POST /<wbr>_matrix/<wbr>app/<wbr>v1/<wbr>ping</code>](https://spec.matrix.org/v1.20/application-service-api/#post_matrixappv1ping) |  |
| ✅&nbsp;● | 90/90 | [<code>GET /<wbr>_matrix/<wbr>app/<wbr>v1/<wbr>rooms/<wbr>{roomAlias}</code>](https://spec.matrix.org/v1.20/application-service-api/#get_matrixappv1roomsroomalias) | An unknown alias in a bridge's namespace is looked up there on join. Lookups by other servers do not ask the bridge. |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>app/<wbr>v1/<wbr>thirdparty/<wbr>location</code>](https://spec.matrix.org/v1.20/application-service-api/#get_matrixappv1thirdpartylocation) | Never called. The matching client lookup always returns an empty list. |
| ✅&nbsp;● | 90/100 | [<code>GET /<wbr>_matrix/<wbr>app/<wbr>v1/<wbr>thirdparty/<wbr>location/<wbr>{protocol}</code>](https://spec.matrix.org/v1.20/application-service-api/#get_matrixappv1thirdpartylocationprotocol) | Searches go to each bridge that declares the protocol. An answer with a field that is not text is dropped. |
| ✅&nbsp;● | 100/100 | [<code>GET /<wbr>_matrix/<wbr>app/<wbr>v1/<wbr>thirdparty/<wbr>protocol/<wbr>{protocol}</code>](https://spec.matrix.org/v1.20/application-service-api/#get_matrixappv1thirdpartyprotocolprotocol) |  |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>app/<wbr>v1/<wbr>thirdparty/<wbr>user</code>](https://spec.matrix.org/v1.20/application-service-api/#get_matrixappv1thirdpartyuser) | Never called. The matching client lookup always returns an empty list. |
| ✅&nbsp;● | 90/100 | [<code>GET /<wbr>_matrix/<wbr>app/<wbr>v1/<wbr>thirdparty/<wbr>user/<wbr>{protocol}</code>](https://spec.matrix.org/v1.20/application-service-api/#get_matrixappv1thirdpartyuserprotocol) | Searches go to each bridge that declares the protocol. An answer with a field that is not text is dropped. |
| 🟨&nbsp;● | 70/80 | [<code>PUT /<wbr>_matrix/<wbr>app/<wbr>v1/<wbr>transactions/<wbr>{txnId}</code>](https://spec.matrix.org/v1.20/application-service-api/#put_matrixappv1transactionstxnid) | Events, typing and receipts are sent; presence is not. A repeated typing update reuses an old transaction ID, so a bridge may drop it. |
| 🟥&nbsp;● | 0/0 | [<code>GET /<wbr>_matrix/<wbr>app/<wbr>v1/<wbr>users/<wbr>{userId}</code>](https://spec.matrix.org/v1.20/application-service-api/#get_matrixappv1usersuserid) | Never called. Inviting a bridge user that does not exist yet does not ask the bridge to create it. |

## Application Service API: sections

| Status | Impl | Section | Note |
|---|---:|---|---|
| ✅&nbsp;● | 100/100 | [Application Services](https://spec.matrix.org/v1.20/application-service-api/#application-services) |  |
| ✅&nbsp;● | 80/90 | [Application Services: Registration](https://spec.matrix.org/v1.20/application-service-api/#registration) | Loaded from files, inline settings or an admin command. `rate_limited` is read but has no effect. |
| ✅&nbsp;◐ | 90/100 | [Application Services: Authorisation](https://spec.matrix.org/v1.20/application-service-api/#authorisation) | Sends the header, and the token again as `access_token` in the query. Characters such as `+` are not escaped there. |
| 🟥&nbsp;● | 0/0 | [Application Services: Legacy routes](https://spec.matrix.org/v1.20/application-service-api/#legacy-routes) | Only the current `/_matrix/app/v1/` paths are used. A failed request never falls back to the old paths. |
| 🟨&nbsp;● | 70/80 | [Application Services: Pushing events](https://spec.matrix.org/v1.20/application-service-api/#pushing-events) | Events, typing and receipts are sent; presence is not. An invite from another server is tried once, so a bridge that is down misses it. |
| ✅&nbsp;● | 100/100 | [Application Services: Pinging](https://spec.matrix.org/v1.20/application-service-api/#pinging) |  |
| 🟨&nbsp;● | 40/40 | [Application Services: Querying](https://spec.matrix.org/v1.20/application-service-api/#querying) | Room aliases are looked up at the bridge, user IDs never. One attempt is made, and a timeout gives `404`, not `408`. |
| ✅&nbsp;● | 80/80 | [Application Services: Third-party networks](https://spec.matrix.org/v1.20/application-service-api/#third-party-networks) | Searches reach the bridge with all their fields. Bridges cannot publish a room directory of their own. |
| 🟨&nbsp;● | 70/70 | [Application Services: Client-Server API Extensions](https://spec.matrix.org/v1.20/application-service-api/#client-server-api-extensions) | Ping works, for bridges only. The endpoint for a bridge's own room directory is missing. |
| ✅&nbsp;● | 80/100 | [Application Services: Identity assertion](https://spec.matrix.org/v1.20/application-service-api/#identity-assertion) | `user_id` and `device_id` work. An unknown device gets `M_INVALID_PARAM`, not `M_UNKNOWN_DEVICE`. |
| ✅&nbsp;◐ | 100/100 | [Application Services: Timestamp massaging](https://spec.matrix.org/v1.20/application-service-api/#timestamp-massaging) |  |
| ✅&nbsp;●&nbsp;⚙️ | 90/100 | [Application Services: Server admin style permissions](https://spec.matrix.org/v1.20/application-service-api/#server-admin-style-permissions) | Registration, login and namespace checks work. A bridge cannot delete an alias in its namespace that another user made. ⚙️ `registration.enable` |
| 🟥&nbsp;● | 0/0 | [Application Services: Published room directories](https://spec.matrix.org/v1.20/application-service-api/#published-room-directories) | A bridge cannot publish its own room directory, and `/publicRooms` ignores `third_party_instance_id`. |
| ✅&nbsp;●&nbsp;⚙️ | 100/100 | [Application Services: Device management](https://spec.matrix.org/v1.20/application-service-api/#device-management) | Works once the registration opts in; by default it does not. Devices can then be created, and deleted without extra authentication. ⚙️ `io.element.msc4190` in the bridge's registration |
| ✅&nbsp;●&nbsp;⚙️ | 100/100 | [Application Services: Cross-signing](https://spec.matrix.org/v1.20/application-service-api/#cross-signing) | A first upload needs no extra authentication. By default replacing keys does, until the registration opts in. ⚙️ `io.element.msc4190` in the bridge's registration |

## Push Gateway API: endpoints

| Status | Impl | Endpoint | Note |
|---|---:|---|---|
| ✅&nbsp;◐ | 80/90 | [<code>POST /<wbr>_matrix/<wbr>push/<wbr>v1/<wbr>notify</code>](https://spec.matrix.org/v1.20/push-gateway-api/#post_matrixpushv1notify) | Works. Remote senders' names are often missing, per-room names ignored. Invites to rooms new to this server are pushed without retries. |

## Push Gateway API: sections

| Status | Impl | Section | Note |
|---|---:|---|---|
| ✅&nbsp;◐ | 100/100 | [Overview](https://spec.matrix.org/v1.20/push-gateway-api/#overview) |  |
| ✅&nbsp;◐ | 80/90 | [Homeserver behaviour](https://spec.matrix.org/v1.20/push-gateway-api/#homeserver-behaviour) | Works, with growing waits between retries. Remote senders' names are often missing. Invites to rooms new to this server are not retried. |

## Identity Service API: endpoints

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

## Identity Service API: sections

| Status | Impl | Section | Note |
|---|---:|---|---|
| 🟥&nbsp;● | 0/0 | [API standards](https://spec.matrix.org/v1.20/identity-service-api/#api-standards) | No calls to identity servers are ever made, so their rules on HTTPS and JSON requests are not implemented. |
| 🟨&nbsp;◐ | 70/70 | [Authentication](https://spec.matrix.org/v1.20/identity-service-api/#authentication) | Issues the OpenID token that clients trade for an identity server token, but never calls an identity server itself. |
| 🟥&nbsp;● | 0/0 | [Association lookup: Client behaviour](https://spec.matrix.org/v1.20/identity-service-api/#client-behaviour) | Inviting by email or phone number is refused, so the server never looks one up or asks which hashes are supported. |
| 🟥&nbsp;● | 0/0 | [Association lookup: `sha256`](https://spec.matrix.org/v1.20/identity-service-api/#sha256) | The server never looks up an email address or phone number, so it never hashes one with `sha256`. |
| 🟥&nbsp;● | 0/0 | [Association lookup: `none`](https://spec.matrix.org/v1.20/identity-service-api/#none) | Optional: the server never looks up an email address or phone number, hashed or in clear text. |

## Out of scope

These parts of the specification are written for someone else, such as clients, identity servers or push gateways.

| Part | Note |
|---|---|
| [Application Services: Unknown routes](https://spec.matrix.org/v1.20/application-service-api/#unknown-routes) | For application services. |
| [Application Services: Using `/sync` and `/events`](https://spec.matrix.org/v1.20/application-service-api/#using-sync-and-events) | For application services. |
| [Application Services: Referencing messages from a third-party network](https://spec.matrix.org/v1.20/application-service-api/#referencing-messages-from-a-third-party-network) | For application services and clients. |
| [API standards](https://spec.matrix.org/v1.20/push-gateway-api/#api-standards) | Introduces the parts below. |
| [API standards: Unsupported endpoints](https://spec.matrix.org/v1.20/push-gateway-api/#unsupported-endpoints) | For push gateways. |
| [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv2) | For identity servers. |
| [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>account</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv2account) | For clients. |
| [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>account/<wbr>logout</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2accountlogout) | For clients. |
| [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>account/<wbr>register</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2accountregister) | For clients. |
| [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>pubkey/<wbr>{keyId}</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv2pubkeykeyid) | For identity servers. |
| [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>sign-ed25519</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2sign-ed25519) | For clients. |
| [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>terms</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv2terms) | For clients. |
| [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>terms</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2terms) | For clients. |
| [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>validate/<wbr>email/<wbr>submitToken</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv2validateemailsubmittoken) | For identity servers. |
| [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>validate/<wbr>email/<wbr>submitToken</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2validateemailsubmittoken) | For clients. |
| [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>validate/<wbr>msisdn/<wbr>submitToken</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityv2validatemsisdnsubmittoken) | For identity servers. |
| [<code>POST /<wbr>_matrix/<wbr>identity/<wbr>v2/<wbr>validate/<wbr>msisdn/<wbr>submitToken</code>](https://spec.matrix.org/v1.20/identity-service-api/#post_matrixidentityv2validatemsisdnsubmittoken) | For clients. |
| [<code>GET /<wbr>_matrix/<wbr>identity/<wbr>versions</code>](https://spec.matrix.org/v1.20/identity-service-api/#get_matrixidentityversions) | For identity servers. |
| [General principles](https://spec.matrix.org/v1.20/identity-service-api/#general-principles) | For identity servers and clients. |
| [API standards: Standard error response](https://spec.matrix.org/v1.20/identity-service-api/#standard-error-response) | For identity servers. |
| [Privacy](https://spec.matrix.org/v1.20/identity-service-api/#privacy) | For identity servers. |
| [Web browser clients](https://spec.matrix.org/v1.20/identity-service-api/#web-browser-clients) | For identity servers. |
| [API Version check](https://spec.matrix.org/v1.20/identity-service-api/#api-version-check) | Introduces the parts below. |
| [Status check](https://spec.matrix.org/v1.20/identity-service-api/#status-check) | Introduces the parts below. |
| [Association lookup: Server behaviour](https://spec.matrix.org/v1.20/identity-service-api/#server-behaviour) | For identity servers. |
| [Association lookup: Security considerations](https://spec.matrix.org/v1.20/identity-service-api/#security-considerations) | For clients. |
| [Establishing associations: Format of a validation token](https://spec.matrix.org/v1.20/identity-service-api/#format-of-a-validation-token) | For identity servers and clients. |
| [Ephemeral invitation signing](https://spec.matrix.org/v1.20/identity-service-api/#ephemeral-invitation-signing) | For clients. |
