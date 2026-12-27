# Matrix Specification Compliance

How much of [Matrix v1.20](https://spec.matrix.org/v1.20/) Tuwunel implements, one row for each API endpoint, event type and section of the specification. Headings and background text with nothing to score are left out.

## Columns

- **Status**: ✅ `yes`, 🟨 `partial`, 🟥 `no`, ⬛ `n/a` (out of scope, written for someone else) or ❔ `?` (not established), then the confidence in that verdict: ● high, ◐ medium, ○ low.
- **Impl**: two percentages, `correct/impl`, of what the text asks of a homeserver. `impl` is the share Tuwunel has code for and `correct` the share it does as written. A row is `yes` when both are 80 or more. The numbers describe their own row. Rows differ in weight, so no share of the whole specification follows from them.
- **Note**: what is missing or differs. An empty note means nothing known is. A bridge is an application service.

These rules keep the scores comparable:

- Optional and deprecated features that Tuwunel lacks count as `no`, and their notes say so.
- The default of a setting never changes a score. ⚙️ marks a row where a default turns off, or changes, something the text asks for, and its note names the setting. The scores say what the server does once that is set to follow the specification.
- 🤝 marks a row where doing what the text says would break software in use. The row is scored on what that software needs, and its note says what would break.
- A feature that works only under an unstable name counts towards `impl` and not `correct`.
- Rules that cover every endpoint, such as rate limiting, are scored once in their own section and not again on each endpoint.

## Counts

| Part | ✅ `yes` | 🟨 `part` | 🟥 `no` | ⬛ `n/a` | ❔ `?` | total | with ⚙️ | with 🤝 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Client-Server API | 306 | 58 | 18 | 100 | 0 | 482 | 51 | 1 |
| Server-Server API | 67 | 11 | 10 | 0 | 0 | 88 | 12 | 2 |
| Application Service API | 20 | 3 | 1 | 3 | 0 | 27 | 2 | 1 |
| Push Gateway API | 3 | 0 | 0 | 2 | 0 | 5 | 0 | 0 |
| Identity Service API | 0 | 1 | 14 | 23 | 0 | 38 | 0 | 0 |
| Room versions | 77 | 28 | 19 | 9 | 0 | 133 | 19 | 11 |
| Introduction | 13 | 1 | 0 | 7 | 0 | 21 | 2 | 0 |
| Appendices | 22 | 1 | 1 | 8 | 0 | 32 | 0 | 0 |
| Olm and Megolm | 0 | 0 | 0 | 41 | 0 | 41 | 0 | 0 |
| **All** | 508 | 103 | 63 | 193 | 0 | 867 | 86 | 15 |

## Pages

- [Client-Server API](spec/client-server.md): 482 rows
- [Server-Server API](spec/federation.md): 88 rows
- [Application Service, Push and Identity APIs](spec/services.md): 70 rows
- [Room Versions](spec/rooms.md): 133 rows
- [Gaps](spec/gaps.md): the 166 rows that are not `yes`, from every part

## Common Sections

The parts of the specification that every API builds on.

### Introduction

| Status | Impl | Section | Note |
|---|---:|---|---|
| ✅&nbsp;● | 100/100 | [Architecture](https://spec.matrix.org/v1.20/#architecture) |  |
| ✅&nbsp;● | 100/100 | [Architecture: Users](https://spec.matrix.org/v1.20/#users) |  |
| ✅&nbsp;● | 100/100 | [Architecture: Devices](https://spec.matrix.org/v1.20/#devices) |  |
| ✅&nbsp;◐ | 100/100 | [Architecture: Event Graphs](https://spec.matrix.org/v1.20/#event-graphs) |  |
| ✅&nbsp;●&nbsp;⚙️ | 90/100 | [Architecture: Room structure](https://spec.matrix.org/v1.20/#room-structure) | Works, but a few event types with two names share one state entry. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 100/100 | [Architecture: Room Aliases](https://spec.matrix.org/v1.20/#room-aliases) |  |
| ✅&nbsp;● | 100/100 | [Architecture: Profiles](https://spec.matrix.org/v1.20/#profiles) |  |
| ✅&nbsp;◐ | 90/100 | [Architecture: Private User Data](https://spec.matrix.org/v1.20/#private-user-data) | Any type of data is stored, for its owner only. An empty object `{}` reads back as not found. |
| ✅&nbsp;◐ | 90/100 | [Common concepts: Namespacing](https://spec.matrix.org/v1.20/#namespacing) | Custom types are accepted. New rooms' power levels also name `m.poll.response`, which is not specified, and public ones `m.call.member`. |
| ✅&nbsp;◐ | 100/100 | [Common concepts: Timestamps](https://spec.matrix.org/v1.20/#timestamps) |  |
| ✅&nbsp;● | 100/100 | [Specification Versions](https://spec.matrix.org/v1.20/#specification-versions) | `/versions` lists `v1.1` to `v1.19`. It does not claim `v1.20` yet. |
| ✅&nbsp;◐ | 100/100 | [Specification Versions: Endpoint versioning](https://spec.matrix.org/v1.20/#endpoint-versioning) |  |
| 🟨&nbsp;●&nbsp;⚙️ | 50/50 | [Specification Versions: Deprecation policy](https://spec.matrix.org/v1.20/#deprecation-policy) | `/initialSync`, `/events/{eventId}`, `POST /account/3pid` and query string tokens are missing. Old media access is off by default. ⚙️ `media.allow_legacy`, `media.request_legacy` |
| ✅&nbsp;◐ | 100/100 | [Specification Versions: Legacy versioning](https://spec.matrix.org/v1.20/#legacy-versioning) |  |

### Appendices

| Status | Impl | Section | Note |
|---|---:|---|---|
| ✅&nbsp;● | 100/100 | [Unpadded Base64](https://spec.matrix.org/v1.20/appendices/#unpadded-base64) |  |
| ✅&nbsp;◐ | 100/100 | [Unpadded Base64: URL-safe unpadded Base64](https://spec.matrix.org/v1.20/appendices/#url-safe-unpadded-base64) |  |
| ✅&nbsp;● | 100/100 | [Binary data](https://spec.matrix.org/v1.20/appendices/#binary-data) |  |
| ✅&nbsp;● | 100/100 | [Signing JSON](https://spec.matrix.org/v1.20/appendices/#signing-json) |  |
| ✅&nbsp;● | 80/80 | [Signing JSON: Canonical JSON](https://spec.matrix.org/v1.20/appendices/#canonical-json) | Used for all hashing and signing. Room versions 3 to 5 allow decimal and very large numbers in events, but they are refused here too. |
| ✅&nbsp;◐ | 100/100 | [Signing JSON: Grammar](https://spec.matrix.org/v1.20/appendices/#grammar) |  |
| ✅&nbsp;◐ | 90/90 | [Signing JSON: Examples](https://spec.matrix.org/v1.20/appendices/#examples) | All test vectors but one hold. JSON with `-0` or `1e10` is refused instead of rewritten as integers. |
| ✅&nbsp;● | 100/100 | [Signing JSON: Signing Details](https://spec.matrix.org/v1.20/appendices/#signing-details) |  |
| ✅&nbsp;● | 100/100 | [Signing JSON: Checking for a Signature](https://spec.matrix.org/v1.20/appendices/#checking-for-a-signature) |  |
| ✅&nbsp;◐ | 90/100 | [Identifier Grammar: Common Namespaced Identifier Grammar](https://spec.matrix.org/v1.20/appendices/#common-namespaced-identifier-grammar) | Characters and length are checked. A profile field name without a namespace, such as `foo`, is accepted. |
| ✅&nbsp;◐ | 90/100 | [Identifier Grammar: Server Name](https://spec.matrix.org/v1.20/appendices/#server-name) | Names are checked and compared case sensitively. A port like `+8448` is accepted, and ports above 65535 are refused. |
| ✅&nbsp;◐ | 100/100 | [Identifier Grammar: Common Identifier Format](https://spec.matrix.org/v1.20/appendices/#common-identifier-format) |  |
| ✅&nbsp;◐ | 80/100 | [Identifier Grammar: User Identifiers](https://spec.matrix.org/v1.20/appendices/#user-identifiers) | Enforced at sign-up, but `jwt`, `ldap`, MAS and the admin API can create accounts outside the rules. User search shows malformed IDs. |
| ✅&nbsp;● | 100/100 | [Identifier Grammar: Room IDs](https://spec.matrix.org/v1.20/appendices/#room-ids) |  |
| ✅&nbsp;● | 80/100 | [Identifier Grammar: Room Aliases](https://spec.matrix.org/v1.20/appendices/#room-aliases) | Works. `createRoom` refuses an alias with a space, and the admin command that sets an alias does not check its length. |
| ✅&nbsp;◐ | 90/90 | [Identifier Grammar: Event IDs](https://spec.matrix.org/v1.20/appendices/#event-ids) | IDs follow the room version. An ID without a domain is not held to 255 bytes when another server or a client sends it. |
| ✅&nbsp;◐ | 100/100 | [Identifier Grammar: Opaque Identifiers](https://spec.matrix.org/v1.20/appendices/#opaque-identifiers) |  |
| ✅&nbsp;◐ | 80/90 | [3PID Types](https://spec.matrix.org/v1.20/appendices/#3pid-types) | Works for email addresses, ignoring case except in a few rare letters. Phone numbers are not supported. |
| 🟨&nbsp;◐ | 70/100 | [3PID Types: E-Mail](https://spec.matrix.org/v1.20/appendices/#e-mail) | Case is ignored and `ß` equals `ss`, but Unicode case folding is incomplete: `ẞ` does not equal `ss`, nor `ς` its capital `Σ`. |
| 🟥&nbsp;● | 0/0 | [3PID Types: PSTN Phone numbers](https://spec.matrix.org/v1.20/appendices/#pstn-phone-numbers) | Optional: phone numbers are not supported. A request to add one gets `M_THREEPID_MEDIUM_NOT_SUPPORTED`. |
| ✅&nbsp;◐ | 100/100 | [Glob-style matching](https://spec.matrix.org/v1.20/appendices/#glob-style-matching) |  |
| ✅&nbsp;◐ | 100/100 | [Dot-separated property paths](https://spec.matrix.org/v1.20/appendices/#dot-separated-property-paths) |  |
| ✅&nbsp;● | 100/100 | [Cryptographic Test Vectors: JSON Signing](https://spec.matrix.org/v1.20/appendices/#json-signing) |  |
| ✅&nbsp;◐ | 100/100 | [Cryptographic Test Vectors: Event Signing](https://spec.matrix.org/v1.20/appendices/#event-signing) |  |

### Out of scope

These parts of the specification are written for someone else, such as clients, identity servers or push gateways.

| Part | Note |
|---|---|
| [Matrix APIs](https://spec.matrix.org/v1.20/#matrix-apis) | For readers of the specification. |
| [Introduction to the Matrix APIs](https://spec.matrix.org/v1.20/#introduction-to-the-matrix-apis) | For readers of the specification. |
| [Introduction to the Matrix APIs: Requirement levels](https://spec.matrix.org/v1.20/#requirement-levels) | For readers of the specification. |
| [Introduction to the Matrix APIs: Spec Change Proposals](https://spec.matrix.org/v1.20/#spec-change-proposals) | For people who propose changes to Matrix. |
| [Architecture: Events](https://spec.matrix.org/v1.20/#events) | For clients and applications. |
| [Architecture: Identity](https://spec.matrix.org/v1.20/#identity) | For users and identity servers. |
| [License](https://spec.matrix.org/v1.20/#license) | For readers of the specification. |
| [Identifier Grammar: URIs](https://spec.matrix.org/v1.20/appendices/#uris) | For clients. |
| [Identifier Grammar: Matrix URI scheme](https://spec.matrix.org/v1.20/appendices/#matrix-uri-scheme) | For clients. |
| [Identifier Grammar: matrix.to navigation](https://spec.matrix.org/v1.20/appendices/#matrixto-navigation) | For clients. Room links in notification emails follow the format. |
| [Identifier Grammar: Routing](https://spec.matrix.org/v1.20/appendices/#routing) | For clients. Room links in notification emails carry no `via` server. |
| [Cryptographic key representation](https://spec.matrix.org/v1.20/appendices/#cryptographic-key-representation) | For clients. |
| [Conventions for Matrix APIs](https://spec.matrix.org/v1.20/appendices/#conventions-for-matrix-apis) | For authors of the specification. |
| [Conventions for Matrix APIs: HTTP endpoint and JSON property naming](https://spec.matrix.org/v1.20/appendices/#http-endpoint-and-json-property-naming) | For authors of the specification. |
| [Conventions for Matrix APIs: Pagination](https://spec.matrix.org/v1.20/appendices/#pagination) | For authors of the specification. |
| [Background](https://spec.matrix.org/v1.20/olm-megolm/megolm/#background) | For clients. |
| [Notation](https://spec.matrix.org/v1.20/olm-megolm/olm/#notation) | Explains the notation of the document. |
| [Overview](https://spec.matrix.org/v1.20/olm-megolm/megolm/#overview) | For clients. |
| [The Olm Algorithm](https://spec.matrix.org/v1.20/olm-megolm/olm/#the-olm-algorithm) | Introduces the parts below. |
| [The Olm Algorithm: Initial setup](https://spec.matrix.org/v1.20/olm-megolm/olm/#initial-setup) | For clients. |
| [The Megolm ratchet algorithm](https://spec.matrix.org/v1.20/olm-megolm/megolm/#the-megolm-ratchet-algorithm) | For clients. |
| [The Olm Algorithm: Advancing the root key](https://spec.matrix.org/v1.20/olm-megolm/olm/#advancing-the-root-key) | For clients. |
| [The Megolm protocol](https://spec.matrix.org/v1.20/olm-megolm/megolm/#the-megolm-protocol) | Introduces the parts below. |
| [The Olm Algorithm: Advancing the chain key](https://spec.matrix.org/v1.20/olm-megolm/olm/#advancing-the-chain-key) | For clients. |
| [The Megolm protocol: Session setup](https://spec.matrix.org/v1.20/olm-megolm/megolm/#session-setup) | For clients. |
| [The Olm Algorithm: Creating a message key](https://spec.matrix.org/v1.20/olm-megolm/olm/#creating-a-message-key) | For clients. |
| [The Megolm protocol: Sharing session data](https://spec.matrix.org/v1.20/olm-megolm/megolm/#sharing-session-data) | For clients. |
| [The Olm Protocol](https://spec.matrix.org/v1.20/olm-megolm/olm/#the-olm-protocol) | Introduces the parts below. |
| [The Megolm protocol: Message encryption](https://spec.matrix.org/v1.20/olm-megolm/megolm/#message-encryption) | For clients. |
| [The Olm Protocol: Creating an outbound session](https://spec.matrix.org/v1.20/olm-megolm/olm/#creating-an-outbound-session) | For clients. |
| [The Megolm protocol: Advancing the ratchet](https://spec.matrix.org/v1.20/olm-megolm/megolm/#advancing-the-ratchet) | For clients. |
| [The Olm Protocol: Sending the first pre-key messages](https://spec.matrix.org/v1.20/olm-megolm/olm/#sending-the-first-pre-key-messages) | For clients. |
| [Data exchange formats](https://spec.matrix.org/v1.20/olm-megolm/megolm/#data-exchange-formats) | Introduces the parts below. |
| [The Olm Protocol: Creating an inbound session from a pre-key message](https://spec.matrix.org/v1.20/olm-megolm/olm/#creating-an-inbound-session-from-a-pre-key-message) | For clients. |
| [Data exchange formats: Session sharing format](https://spec.matrix.org/v1.20/olm-megolm/megolm/#session-sharing-format) | For clients. |
| [The Olm Protocol: Sending normal messages](https://spec.matrix.org/v1.20/olm-megolm/olm/#sending-normal-messages) | For clients. |
| [Data exchange formats: Session export format](https://spec.matrix.org/v1.20/olm-megolm/megolm/#session-export-format) | For clients. |
| [The Olm Protocol: Receiving messages](https://spec.matrix.org/v1.20/olm-megolm/olm/#receiving-messages) | For clients. |
| [Data exchange formats: Message format](https://spec.matrix.org/v1.20/olm-megolm/megolm/#message-format) | For clients. |
| [The Olm Message Format](https://spec.matrix.org/v1.20/olm-megolm/olm/#the-olm-message-format) | For clients. |
| [Limitations](https://spec.matrix.org/v1.20/olm-megolm/megolm/#limitations) | Introduces the parts below. |
| [The Olm Message Format: Normal Messages](https://spec.matrix.org/v1.20/olm-megolm/olm/#normal-messages) | For clients. |
| [Limitations: Message Replays](https://spec.matrix.org/v1.20/olm-megolm/megolm/#message-replays) | For clients. |
| [The Olm Message Format: Pre-Key Messages](https://spec.matrix.org/v1.20/olm-megolm/olm/#pre-key-messages) | For clients. |
| [Limitations: Lack of Transcript Consistency](https://spec.matrix.org/v1.20/olm-megolm/megolm/#lack-of-transcript-consistency) | For clients. |
| [Olm Authenticated Encryption](https://spec.matrix.org/v1.20/olm-megolm/olm/#olm-authenticated-encryption) | Introduces the parts below. |
| [Limitations: Lack of Backward Secrecy](https://spec.matrix.org/v1.20/olm-megolm/megolm/#lack-of-backward-secrecy) | For clients. |
| [Olm Authenticated Encryption: Version 1](https://spec.matrix.org/v1.20/olm-megolm/olm/#version-1) | For clients. |
| [Limitations: Partial Forward Secrecy](https://spec.matrix.org/v1.20/olm-megolm/megolm/#partial-forward-secrecy) | For clients. |
| [Message authentication concerns](https://spec.matrix.org/v1.20/olm-megolm/olm/#message-authentication-concerns) | For clients. |
| [Limitations: Dependency on secure channel for key exchange](https://spec.matrix.org/v1.20/olm-megolm/megolm/#dependency-on-secure-channel-for-key-exchange) | For clients. |
| [Message authentication concerns: Example attacks](https://spec.matrix.org/v1.20/olm-megolm/olm/#example-attacks) | For clients. |
| [License](https://spec.matrix.org/v1.20/olm-megolm/megolm/#license) | The licence of the document. |
| [IPR](https://spec.matrix.org/v1.20/olm-megolm/olm/#ipr) | The licence of the document. |
| [Feedback](https://spec.matrix.org/v1.20/olm-megolm/olm/#feedback) | A contact address for the document. |
| [Acknowledgements](https://spec.matrix.org/v1.20/olm-megolm/olm/#acknowledgements) | Credits and links. |
