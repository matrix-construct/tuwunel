# Room Versions

Tuwunel's implementation of this part of Matrix v1.20. The columns are explained on the [compliance page](../spec.md#columns).

| Part | ✅ `yes` | 🟨 `part` | 🟥 `no` | ⬛ `n/a` | ❔ `?` | total | with ⚙️ | with 🤝 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Room versions | 77 | 28 | 19 | 9 | 0 | 133 | 19 | 11 |
| **All** | 77 | 28 | 19 | 9 | 0 | 133 | 19 | 11 |

## Sections

| Status | Impl | Section | Note |
|---|---:|---|---|
| ✅&nbsp;● | 100/100 | [Feature matrix](https://spec.matrix.org/v1.20/rooms/#feature-matrix) |  |
| 🟨&nbsp;● | 60/80 | [Complete list of room versions](https://spec.matrix.org/v1.20/rooms/#complete-list-of-room-versions) | Versions 6 to 12 work and 12 is the default. Versions 3 to 5 work but are listed as unstable. Versions 1 and 2 are missing. |
| ✅&nbsp;● | 100/100 | [Room version grammar](https://spec.matrix.org/v1.20/rooms/#room-version-grammar) |  |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 2: Definitions](https://spec.matrix.org/v1.20/rooms/v2/#definitions) | Works, but a rejected event can still authorise others. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;◐&nbsp;⚙️ | 100/100 | [Version 2: Algorithm](https://spec.matrix.org/v1.20/rooms/v2/#algorithm) | All five steps run. By default state conflicts are settled with two changes from version 12, so the outcome can differ. ⚙️ `compatibility.hydra_backports` |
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
| ✅&nbsp;◐ | 100/100 | [Version 3: Event IDs](https://spec.matrix.org/v1.20/rooms/v3/#event-ids) |  |
| ✅&nbsp;◐ | 80/100 | [Version 3: Event format](https://spec.matrix.org/v1.20/rooms/v3/#event-format) | Works, but the `sticky` field is known only by its unstable name, and `depth` is limited to 2^53 - 1 where 2^63 - 1 is allowed. |
| 🟨&nbsp;◐ | 60/60 | [Version 3: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v3/#deprecated-event-content-schemas) | Power levels written as strings are accepted, but decimal ones are refused. Users here can still send strings, which servers should prevent. |
| ✅&nbsp;◐ | 90/90 | [Version 3: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v3/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐ | 90/100 | [Version 3: Redactions](https://spec.matrix.org/v1.20/rooms/v3/#redactions) | Works, but not on `m.room.create`, `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 3: State resolution](https://spec.matrix.org/v1.20/rooms/v3/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| 🟥&nbsp;● | 0/0 | [Version 3: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v3/#canonical-json) | Events with a decimal number, or an integer beyond 2^53, are refused. Rooms of this version may contain them. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/90 | [Version 4: Server implementation components](https://spec.matrix.org/v1.20/rooms/v4/#server-implementation-components) | Version 4 rooms work, but events with decimal numbers are refused. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;◐ | 100/100 | [Version 4: Event IDs](https://spec.matrix.org/v1.20/rooms/v4/#event-ids) |  |
| ✅&nbsp;◐ | 90/100 | [Version 4: Redactions](https://spec.matrix.org/v1.20/rooms/v4/#redactions) | Works, but not on `m.room.create`, `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| 🟨&nbsp;◐ | 60/90 | [Version 4: Handling redactions](https://spec.matrix.org/v1.20/rooms/v4/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| ✅&nbsp;◐ | 80/100 | [Version 4: Event format](https://spec.matrix.org/v1.20/rooms/v4/#event-format) | Works, but the `sticky` field is known only by its unstable name, and `depth` is limited to 2^53 - 1 where 2^63 - 1 is allowed. |
| 🟨&nbsp;◐ | 60/60 | [Version 4: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v4/#deprecated-event-content-schemas) | Power levels written as strings are accepted, but decimal ones are refused. Users here can still send strings, which servers should prevent. |
| ✅&nbsp;◐ | 90/90 | [Version 4: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v4/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 4: State resolution](https://spec.matrix.org/v1.20/rooms/v4/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| 🟥&nbsp;● | 0/0 | [Version 4: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v4/#canonical-json) | Events with a decimal number, or an integer beyond 2^53, are refused. Rooms of this version may contain them. |
| 🟨&nbsp;◐&nbsp;⚙️ | 60/80 | [Version 5: Server implementation components](https://spec.matrix.org/v1.20/rooms/v5/#server-implementation-components) | Version 5 works but refuses decimal numbers and ignores key expiry. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| 🟨&nbsp;● | 50/50 | [Version 5: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v5/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;◐ | 90/100 | [Version 5: Redactions](https://spec.matrix.org/v1.20/rooms/v5/#redactions) | Works, but not on `m.room.create`, `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| 🟨&nbsp;◐ | 60/90 | [Version 5: Handling redactions](https://spec.matrix.org/v1.20/rooms/v5/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| ✅&nbsp;◐ | 100/100 | [Version 5: Event IDs](https://spec.matrix.org/v1.20/rooms/v5/#event-ids) |  |
| ✅&nbsp;◐ | 80/100 | [Version 5: Event format](https://spec.matrix.org/v1.20/rooms/v5/#event-format) | Works, but the `sticky` field is known only by its unstable name, and `depth` is limited to 2^53 - 1 where 2^63 - 1 is allowed. |
| 🟨&nbsp;◐ | 60/60 | [Version 5: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v5/#deprecated-event-content-schemas) | Power levels written as strings are accepted, but decimal ones are refused. Users here can still send strings, which servers should prevent. |
| ✅&nbsp;◐ | 90/90 | [Version 5: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v5/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 5: State resolution](https://spec.matrix.org/v1.20/rooms/v5/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| 🟥&nbsp;● | 0/0 | [Version 5: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v5/#canonical-json) | Events with a decimal number, or an integer beyond 2^53, are refused. Rooms of this version may contain them. |
| ✅&nbsp;◐ | 90/100 | [Version 6: Redactions](https://spec.matrix.org/v1.20/rooms/v6/#redactions) | Works, but not on `m.room.create`, `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 6: Server implementation components](https://spec.matrix.org/v1.20/rooms/v6/#server-implementation-components) | Version 6 rooms work, but signing key expiry is not checked. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;◐ | 90/100 | [Version 6: Event format](https://spec.matrix.org/v1.20/rooms/v6/#event-format) | Works, but the `sticky` field is known only by its unstable name. |
| ✅&nbsp;◐ | 90/90 | [Version 6: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v6/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;● | 90/100 | [Version 6: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v6/#canonical-json) | Enforced. Some state events with a decimal number are refused with `M_NOT_JSON` or `M_INVALID_PARAM`, not the expected `M_BAD_JSON`. |
| 🟨&nbsp;◐ | 60/90 | [Version 6: Handling redactions](https://spec.matrix.org/v1.20/rooms/v6/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| ✅&nbsp;◐ | 100/100 | [Version 6: Event IDs](https://spec.matrix.org/v1.20/rooms/v6/#event-ids) |  |
| ✅&nbsp;◐ | 80/80 | [Version 6: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v6/#deprecated-event-content-schemas) | Power levels written as strings are accepted, as required. Users here can still send them, which servers should prevent. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 6: State resolution](https://spec.matrix.org/v1.20/rooms/v6/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| 🟨&nbsp;● | 50/50 | [Version 6: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v6/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;● | 100/100 | [Version 7: Server implementation components](https://spec.matrix.org/v1.20/rooms/v7/#server-implementation-components) | Version 7 rooms and knocking work. This section covers only the new authorisation rules, not what is kept from version 6. |
| ✅&nbsp;◐ | 90/90 | [Version 7: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v7/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐ | 90/100 | [Version 7: Redactions](https://spec.matrix.org/v1.20/rooms/v7/#redactions) | Works, but not on `m.room.create`, `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| 🟨&nbsp;◐ | 60/90 | [Version 7: Handling redactions](https://spec.matrix.org/v1.20/rooms/v7/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| ✅&nbsp;◐ | 100/100 | [Version 7: Event IDs](https://spec.matrix.org/v1.20/rooms/v7/#event-ids) |  |
| ✅&nbsp;◐ | 90/100 | [Version 7: Event format](https://spec.matrix.org/v1.20/rooms/v7/#event-format) | Works, but the `sticky` field is known only by its unstable name. |
| ✅&nbsp;◐ | 80/80 | [Version 7: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v7/#deprecated-event-content-schemas) | Power levels written as strings are accepted, as required. Users here can still send them, which servers should prevent. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 7: State resolution](https://spec.matrix.org/v1.20/rooms/v7/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 90/100 | [Version 7: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v7/#canonical-json) | Enforced. Some state events with a decimal number are refused with `M_NOT_JSON` or `M_INVALID_PARAM`, not the expected `M_BAD_JSON`. |
| 🟨&nbsp;● | 50/50 | [Version 7: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v7/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;◐ | 90/100 | [Version 8: Redactions](https://spec.matrix.org/v1.20/rooms/v8/#redactions) | Works, but not on `m.room.create`, `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 8: Server implementation components](https://spec.matrix.org/v1.20/rooms/v8/#server-implementation-components) | Version 8 rooms work, but signing key expiry is not checked. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 90/90 | [Version 8: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v8/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| 🟨&nbsp;◐ | 60/90 | [Version 8: Handling redactions](https://spec.matrix.org/v1.20/rooms/v8/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| ✅&nbsp;◐ | 100/100 | [Version 8: Event IDs](https://spec.matrix.org/v1.20/rooms/v8/#event-ids) |  |
| ✅&nbsp;◐ | 90/100 | [Version 8: Event format](https://spec.matrix.org/v1.20/rooms/v8/#event-format) | Works, but the `sticky` field is known only by its unstable name. |
| ✅&nbsp;◐ | 80/80 | [Version 8: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v8/#deprecated-event-content-schemas) | Power levels written as strings are accepted, as required. Users here can still send them, which servers should prevent. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 8: State resolution](https://spec.matrix.org/v1.20/rooms/v8/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 90/100 | [Version 8: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v8/#canonical-json) | Enforced. Some state events with a decimal number are refused with `M_NOT_JSON` or `M_INVALID_PARAM`, not the expected `M_BAD_JSON`. |
| 🟨&nbsp;● | 50/50 | [Version 8: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v8/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;◐ | 90/100 | [Version 9: Redactions](https://spec.matrix.org/v1.20/rooms/v9/#redactions) | Works, but not on `m.room.create`, `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 9: Server implementation components](https://spec.matrix.org/v1.20/rooms/v9/#server-implementation-components) | Version 9 rooms work, but signing key expiry is not checked. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| 🟨&nbsp;◐ | 60/90 | [Version 9: Handling redactions](https://spec.matrix.org/v1.20/rooms/v9/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| ✅&nbsp;◐ | 100/100 | [Version 9: Event IDs](https://spec.matrix.org/v1.20/rooms/v9/#event-ids) |  |
| ✅&nbsp;◐ | 90/100 | [Version 9: Event format](https://spec.matrix.org/v1.20/rooms/v9/#event-format) | Works, but the `sticky` field is known only by its unstable name. |
| ✅&nbsp;◐ | 80/80 | [Version 9: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v9/#deprecated-event-content-schemas) | Power levels written as strings are accepted, as required. Users here can still send them, which servers should prevent. |
| ✅&nbsp;◐ | 90/90 | [Version 9: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v9/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 9: State resolution](https://spec.matrix.org/v1.20/rooms/v9/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 90/100 | [Version 9: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v9/#canonical-json) | Enforced. Some state events with a decimal number are refused with `M_NOT_JSON` or `M_INVALID_PARAM`, not the expected `M_BAD_JSON`. |
| 🟨&nbsp;● | 50/50 | [Version 9: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v9/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 10: Server implementation components](https://spec.matrix.org/v1.20/rooms/v10/#server-implementation-components) | Version 10 rooms work, but signing key expiry is not checked. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;◐ | 100/100 | [Version 10: Event format](https://spec.matrix.org/v1.20/rooms/v10/#event-format) |  |
| ✅&nbsp;◐ | 100/100 | [Version 10: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v10/#deprecated-event-content-schemas) |  |
| ✅&nbsp;◐ | 90/90 | [Version 10: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v10/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐ | 90/100 | [Version 10: Redactions](https://spec.matrix.org/v1.20/rooms/v10/#redactions) | Works, but not on `m.room.create`, `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| 🟨&nbsp;◐ | 60/90 | [Version 10: Handling redactions](https://spec.matrix.org/v1.20/rooms/v10/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| ✅&nbsp;● | 100/100 | [Version 10: Event IDs](https://spec.matrix.org/v1.20/rooms/v10/#event-ids) |  |
| ✅&nbsp;◐ | 90/100 | [Version 10: Event format](https://spec.matrix.org/v1.20/rooms/v10/#event-format-1) | Works, but the `sticky` field is known only by its unstable name. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 10: State resolution](https://spec.matrix.org/v1.20/rooms/v10/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 90/100 | [Version 10: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v10/#canonical-json) | Enforced. Some state events with a decimal number are refused with `M_NOT_JSON` or `M_INVALID_PARAM`, not the expected `M_BAD_JSON`. |
| 🟨&nbsp;● | 50/50 | [Version 10: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v10/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;◐ | 90/100 | [Version 11: Redactions](https://spec.matrix.org/v1.20/rooms/v11/#redactions) | Works, but not on `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 11: Server implementation components](https://spec.matrix.org/v1.20/rooms/v11/#server-implementation-components) | Version 11 rooms work, but signing key expiry is not checked. By default state conflicts are settled with two changes from version 12. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;◐ | 80/100 | [Version 11: Event format](https://spec.matrix.org/v1.20/rooms/v11/#event-format-1) | Works, but the `sticky` field is known only by its unstable name, and redactions sent out still have a top-level `redacts`. |
| ✅&nbsp;◐ | 100/100 | [Version 11: Remove the `creator` property of `m.room.create` events](https://spec.matrix.org/v1.20/rooms/v11/#remove-the-creator-property-of-mroomcreate-events) |  |
| ✅&nbsp;◐ | 90/90 | [Version 11: Moving the `redacts` property of `m.room.redaction` events to a `content` property](https://spec.matrix.org/v1.20/rooms/v11/#moving-the-redacts-property-of-mroomredaction-events-to-a-content-property) | Clients get `redacts` in both places in every room version. Redactions made here also still send it at the top level to other servers. |
| ✅&nbsp;◐ | 90/90 | [Version 11: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v11/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| 🟨&nbsp;◐ | 60/90 | [Version 11: Handling redactions](https://spec.matrix.org/v1.20/rooms/v11/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| ✅&nbsp;◐ | 100/100 | [Version 11: Event IDs](https://spec.matrix.org/v1.20/rooms/v11/#event-ids) |  |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 11: State resolution](https://spec.matrix.org/v1.20/rooms/v11/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 90/100 | [Version 11: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v11/#canonical-json) | Enforced. Some state events with a decimal number are refused with `M_NOT_JSON` or `M_INVALID_PARAM`, not the expected `M_BAD_JSON`. |
| 🟨&nbsp;● | 50/50 | [Version 11: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v11/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;◐ | 80/90 | [Version 12: Server implementation components](https://spec.matrix.org/v1.20/rooms/v12/#server-implementation-components) | Version 12 rooms work, but signing key expiry is not checked, and a redaction that arrives before its target can be lost. |
| ✅&nbsp;● | 80/100 | [Version 12: Event format](https://spec.matrix.org/v1.20/rooms/v12/#event-format-1) | Works, but the `sticky` field is known only by its unstable name, and redactions sent out still have a top-level `redacts`. |
| ✅&nbsp;● | 90/90 | [Version 12: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v12/#authorisation-rules) | The rules are applied, unlimited power of creators included, but an event that cites an earlier rejected event can still be accepted. |
| 🟨&nbsp;◐ | 70/100 | [Version 12: State resolution](https://spec.matrix.org/v1.20/rooms/v12/#state-resolution) | Works for events from other servers. After simultaneous changes, this server's own events can use another room state than others compute. |
| ✅&nbsp;◐&nbsp;🤝 | 80/90 | [Version 12: Definitions](https://spec.matrix.org/v1.20/rooms/v12/#definitions) | Followed, but a rejected event can still authorise others. Power events are the ones Synapse counts, or a room's state could split. |
| ✅&nbsp;● | 100/100 | [Version 12: Algorithm](https://spec.matrix.org/v1.20/rooms/v12/#algorithm) |  |
| 🟨&nbsp;◐ | 70/70 | [Version 12: Rejected events](https://spec.matrix.org/v1.20/rooms/v12/#rejected-events) | Rejected events take part in settling state conflicts as specified, but one can still authorise others. |
| ✅&nbsp;● | 90/100 | [Version 12: Redactions](https://spec.matrix.org/v1.20/rooms/v12/#redactions) | Works, but not on `m.room.server_acl` or state from before this server joined. Originals are kept for 60 days by default. |
| 🟨&nbsp;● | 60/90 | [Version 12: Handling redactions](https://spec.matrix.org/v1.20/rooms/v12/#handling-redactions) | Redactions are applied, except to state from before this server joined. One that arrives before its target can be lost. |
| ✅&nbsp;● | 100/100 | [Version 12: Event IDs](https://spec.matrix.org/v1.20/rooms/v12/#event-ids) |  |
| ✅&nbsp;● | 90/100 | [Version 12: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v12/#canonical-json) | Enforced. Some state events with a decimal number are refused with `M_NOT_JSON` or `M_INVALID_PARAM`, not the expected `M_BAD_JSON`. |
| 🟨&nbsp;● | 50/50 | [Version 12: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v12/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |

## Out of scope

These parts of the specification are written for someone else, such as clients, identity servers or push gateways.

| Part | Note |
|---|---|
| [Version 2: Client considerations](https://spec.matrix.org/v1.20/rooms/v2/#client-considerations) | For clients. |
| [Version 3: Client considerations](https://spec.matrix.org/v1.20/rooms/v3/#client-considerations) | For clients. |
| [Version 4: Client considerations](https://spec.matrix.org/v1.20/rooms/v4/#client-considerations) | For clients. |
| [Version 5: Client considerations](https://spec.matrix.org/v1.20/rooms/v5/#client-considerations) | For clients. |
| [Version 7: Client considerations](https://spec.matrix.org/v1.20/rooms/v7/#client-considerations) | For clients. |
| [Version 10: Client considerations](https://spec.matrix.org/v1.20/rooms/v10/#client-considerations) | For clients. |
| [Version 11: Event format](https://spec.matrix.org/v1.20/rooms/v11/#event-format) | For clients. |
| [Version 12: Client considerations](https://spec.matrix.org/v1.20/rooms/v12/#client-considerations) | Introduces the parts below. |
| [Version 12: Event format](https://spec.matrix.org/v1.20/rooms/v12/#event-format) | For clients. |
