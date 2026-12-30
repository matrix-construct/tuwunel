# Room Versions

Tuwunel's implementation of this part of Matrix v1.20. The columns are explained on the [compliance page](../spec.md#columns).

| Part | total | ✅ `yes` | 🟨 `part` | 🟥 `no` | 🟦 `decl` | ❔ `?` | ⚙️ | 🤝 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Room versions | 124 | 87 | 18 | 18 | 1 | 0 | 30 | 32 |
| **All** | 124 | 87 | 18 | 18 | 1 | 0 | 30 | 32 |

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
| 🟦&nbsp;● | 0/0 | [Version 1: State resolution](https://spec.matrix.org/v1.20/rooms/v1/#state-resolution) | Refused: this algorithm can undo bans and strip admins of their power, as the specification warns. |
| 🟥&nbsp;● | 0/0 | [Version 1: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v1/#canonical-json) | Optional: room version 1 is not supported, so its looser rules on JSON format never apply. |
| 🟥&nbsp;● | 0/0 | [Version 2: Server implementation components](https://spec.matrix.org/v1.20/rooms/v2/#server-implementation-components) | Optional: room version 2 is not supported. Its rooms cannot be created or joined. |
| 🟥&nbsp;● | 0/0 | [Version 2: State resolution](https://spec.matrix.org/v1.20/rooms/v2/#state-resolution) | Optional: room version 2 is not supported. Versions 3 to 11 use this algorithm, by default with two changes from version 12. |
| 🟥&nbsp;● | 0/0 | [Version 2: Redactions](https://spec.matrix.org/v1.20/rooms/v2/#redactions) | Optional: room version 2 is not supported. Version 3 rooms use the same redaction rules. |
| 🟥&nbsp;● | 0/0 | [Version 2: Event IDs](https://spec.matrix.org/v1.20/rooms/v2/#event-ids) | Optional: room version 2 is not supported, so no room uses event IDs that contain a server name. |
| 🟥&nbsp;● | 0/0 | [Version 2: Event format](https://spec.matrix.org/v1.20/rooms/v2/#event-format) | Optional: room version 2 is not supported, so its event format is never sent or received in a room. |
| 🟥&nbsp;● | 0/0 | [Version 2: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v2/#deprecated-event-content-schemas) | Optional: room version 2 is not supported, so its old power level formats never apply. |
| 🟥&nbsp;● | 0/0 | [Version 2: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v2/#authorisation-rules) | Optional: room version 2 is not supported, so its authorisation rules are never applied. |
| 🟥&nbsp;● | 0/0 | [Version 2: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v2/#canonical-json) | Optional: room version 2 is not supported, so this rule never applies. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/70 | [Version 3: Server implementation components](https://spec.matrix.org/v1.20/rooms/v3/#server-implementation-components) | Rooms work, but events with decimal numbers, which this version allows, are refused. A rejected event can still authorise others. ⚙️ `compatibility.hydra_backports`, `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 3: Handling redactions](https://spec.matrix.org/v1.20/rooms/v3/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is kept whole, or Synapse servers could not join through this one. |
| ✅&nbsp;◐ | 100/100 | [Version 3: Event IDs](https://spec.matrix.org/v1.20/rooms/v3/#event-ids) |  |
| ✅&nbsp;● | 90/100 | [Version 3: Event format](https://spec.matrix.org/v1.20/rooms/v3/#event-format) | Works. Events with a `depth` above 9007199254740991 are refused, though this version allows more. |
| 🟨&nbsp;● | 70/70 | [Version 3: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v3/#deprecated-event-content-schemas) | Levels written as strings work. An event with decimal levels is dropped, so none of its power levels apply. |
| ✅&nbsp;◐ | 90/90 | [Version 3: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v3/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 90/100 | [Version 3: Redactions](https://spec.matrix.org/v1.20/rooms/v3/#redactions) | `m.room.create` is never stripped, or Synapse servers could not join through this one. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 3: State resolution](https://spec.matrix.org/v1.20/rooms/v3/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| 🟥&nbsp;● | 0/0 | [Version 3: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v3/#canonical-json) | Events with a decimal number, or an integer beyond 2^53, are refused. Rooms of this version may contain them. |
| 🟨&nbsp;◐&nbsp;⚙️ | 70/70 | [Version 4: Server implementation components](https://spec.matrix.org/v1.20/rooms/v4/#server-implementation-components) | Rooms work, but events with decimal numbers, which this version allows, are refused. A rejected event can still authorise others. ⚙️ `compatibility.hydra_backports`, `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐ | 100/100 | [Version 4: Event IDs](https://spec.matrix.org/v1.20/rooms/v4/#event-ids) |  |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 90/100 | [Version 4: Redactions](https://spec.matrix.org/v1.20/rooms/v4/#redactions) | `m.room.create` is never stripped, or Synapse servers could not join through this one. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 4: Handling redactions](https://spec.matrix.org/v1.20/rooms/v4/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is kept whole, or Synapse servers could not join through this one. |
| ✅&nbsp;● | 90/100 | [Version 4: Event format](https://spec.matrix.org/v1.20/rooms/v4/#event-format) | Works. Events with a `depth` above 9007199254740991 are refused, though this version allows more. |
| 🟨&nbsp;● | 70/70 | [Version 4: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v4/#deprecated-event-content-schemas) | Levels written as strings work. An event with decimal levels is dropped, so none of its power levels apply. |
| ✅&nbsp;◐ | 90/90 | [Version 4: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v4/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 4: State resolution](https://spec.matrix.org/v1.20/rooms/v4/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| 🟥&nbsp;● | 0/0 | [Version 4: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v4/#canonical-json) | Events with a decimal number, or an integer beyond 2^53, are refused. Rooms of this version may contain them. |
| 🟨&nbsp;◐&nbsp;⚙️ | 60/70 | [Version 5: Server implementation components](https://spec.matrix.org/v1.20/rooms/v5/#server-implementation-components) | Rooms work, but a signing key is trusted after it expires, and events with decimal numbers, which this version allows, are refused. ⚙️ `compatibility.hydra_backports`, `rooms.redaction.save_unredacted_events` |
| 🟨&nbsp;● | 50/50 | [Version 5: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v5/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;●&nbsp;⚙️&nbsp;🤝 | 90/100 | [Version 5: Redactions](https://spec.matrix.org/v1.20/rooms/v5/#redactions) | `m.room.create` is never stripped, or Synapse servers could not join through this one. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 5: Handling redactions](https://spec.matrix.org/v1.20/rooms/v5/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is kept whole, or Synapse servers could not join through this one. |
| ✅&nbsp;◐ | 100/100 | [Version 5: Event IDs](https://spec.matrix.org/v1.20/rooms/v5/#event-ids) |  |
| ✅&nbsp;◐ | 90/100 | [Version 5: Event format](https://spec.matrix.org/v1.20/rooms/v5/#event-format) | Works. Events with a `depth` above 9007199254740991 are refused, though this version allows more. |
| 🟨&nbsp;● | 70/70 | [Version 5: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v5/#deprecated-event-content-schemas) | Levels written as strings work. An event with decimal levels is dropped, so none of its power levels apply. |
| ✅&nbsp;◐ | 90/90 | [Version 5: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v5/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 5: State resolution](https://spec.matrix.org/v1.20/rooms/v5/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| 🟥&nbsp;● | 0/0 | [Version 5: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v5/#canonical-json) | Events with a decimal number, or an integer beyond 2^53, are refused. Rooms of this version may contain them. |
| ✅&nbsp;●&nbsp;⚙️&nbsp;🤝 | 90/100 | [Version 6: Redactions](https://spec.matrix.org/v1.20/rooms/v6/#redactions) | `m.room.create` is never stripped, or Synapse servers could not join through this one. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 6: Server implementation components](https://spec.matrix.org/v1.20/rooms/v6/#server-implementation-components) | Rooms work, but a signing key is trusted after it expires, so an old key that leaked can still sign events. ⚙️ `compatibility.hydra_backports`, `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;● | 100/100 | [Version 6: Event format](https://spec.matrix.org/v1.20/rooms/v6/#event-format) |  |
| ✅&nbsp;◐ | 90/90 | [Version 6: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v6/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;● | 100/100 | [Version 6: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v6/#canonical-json) |  |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 6: Handling redactions](https://spec.matrix.org/v1.20/rooms/v6/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is kept whole, or Synapse servers could not join through this one. |
| ✅&nbsp;◐ | 100/100 | [Version 6: Event IDs](https://spec.matrix.org/v1.20/rooms/v6/#event-ids) |  |
| ✅&nbsp;● | 90/100 | [Version 6: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v6/#deprecated-event-content-schemas) | Works. A level with two plus signs, such as `++100`, is read as 100 instead of being refused. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 6: State resolution](https://spec.matrix.org/v1.20/rooms/v6/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| 🟨&nbsp;● | 50/50 | [Version 6: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v6/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;● | 100/100 | [Version 7: Server implementation components](https://spec.matrix.org/v1.20/rooms/v7/#server-implementation-components) | Version 7 rooms and knocking work. This section covers only the new authorisation rules, not what is kept from version 6. |
| ✅&nbsp;◐ | 90/90 | [Version 7: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v7/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;●&nbsp;⚙️&nbsp;🤝 | 90/100 | [Version 7: Redactions](https://spec.matrix.org/v1.20/rooms/v7/#redactions) | `m.room.create` is never stripped, or Synapse servers could not join through this one. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 7: Handling redactions](https://spec.matrix.org/v1.20/rooms/v7/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is kept whole, or Synapse servers could not join through this one. |
| ✅&nbsp;◐ | 100/100 | [Version 7: Event IDs](https://spec.matrix.org/v1.20/rooms/v7/#event-ids) |  |
| ✅&nbsp;◐ | 100/100 | [Version 7: Event format](https://spec.matrix.org/v1.20/rooms/v7/#event-format) |  |
| ✅&nbsp;● | 90/100 | [Version 7: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v7/#deprecated-event-content-schemas) | Works. A level with two plus signs, such as `++100`, is read as 100 instead of being refused. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 7: State resolution](https://spec.matrix.org/v1.20/rooms/v7/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 100/100 | [Version 7: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v7/#canonical-json) |  |
| 🟨&nbsp;● | 50/50 | [Version 7: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v7/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;●&nbsp;⚙️&nbsp;🤝 | 90/100 | [Version 8: Redactions](https://spec.matrix.org/v1.20/rooms/v8/#redactions) | `m.room.create` is never stripped, or Synapse servers could not join through this one. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 8: Server implementation components](https://spec.matrix.org/v1.20/rooms/v8/#server-implementation-components) | Rooms work, but a signing key is trusted after it expires, so an old key that leaked can still sign events. ⚙️ `compatibility.hydra_backports`, `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;● | 90/90 | [Version 8: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v8/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 8: Handling redactions](https://spec.matrix.org/v1.20/rooms/v8/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is kept whole, or Synapse servers could not join through this one. |
| ✅&nbsp;◐ | 100/100 | [Version 8: Event IDs](https://spec.matrix.org/v1.20/rooms/v8/#event-ids) |  |
| ✅&nbsp;◐ | 100/100 | [Version 8: Event format](https://spec.matrix.org/v1.20/rooms/v8/#event-format) |  |
| ✅&nbsp;● | 90/100 | [Version 8: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v8/#deprecated-event-content-schemas) | Works. A level with two plus signs, such as `++100`, is read as 100 instead of being refused. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 8: State resolution](https://spec.matrix.org/v1.20/rooms/v8/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 100/100 | [Version 8: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v8/#canonical-json) |  |
| 🟨&nbsp;● | 50/50 | [Version 8: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v8/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;●&nbsp;⚙️&nbsp;🤝 | 90/100 | [Version 9: Redactions](https://spec.matrix.org/v1.20/rooms/v9/#redactions) | `m.room.create` is never stripped, or Synapse servers could not join through this one. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 9: Server implementation components](https://spec.matrix.org/v1.20/rooms/v9/#server-implementation-components) | Rooms work, but a signing key is trusted after it expires, so an old key that leaked can still sign events. ⚙️ `compatibility.hydra_backports`, `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 9: Handling redactions](https://spec.matrix.org/v1.20/rooms/v9/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is kept whole, or Synapse servers could not join through this one. |
| ✅&nbsp;◐ | 100/100 | [Version 9: Event IDs](https://spec.matrix.org/v1.20/rooms/v9/#event-ids) |  |
| ✅&nbsp;◐ | 100/100 | [Version 9: Event format](https://spec.matrix.org/v1.20/rooms/v9/#event-format) |  |
| ✅&nbsp;● | 90/100 | [Version 9: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v9/#deprecated-event-content-schemas) | Works. A level with two plus signs, such as `++100`, is read as 100 instead of being refused. |
| ✅&nbsp;◐ | 90/90 | [Version 9: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v9/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 9: State resolution](https://spec.matrix.org/v1.20/rooms/v9/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 100/100 | [Version 9: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v9/#canonical-json) |  |
| 🟨&nbsp;● | 50/50 | [Version 9: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v9/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 10: Server implementation components](https://spec.matrix.org/v1.20/rooms/v10/#server-implementation-components) | Rooms work, but a signing key is trusted after it expires, so an old key that leaked can still sign events. ⚙️ `compatibility.hydra_backports`, `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐ | 100/100 | [Version 10: Event format](https://spec.matrix.org/v1.20/rooms/v10/#event-format) |  |
| ✅&nbsp;◐ | 100/100 | [Version 10: Deprecated event content schemas](https://spec.matrix.org/v1.20/rooms/v10/#deprecated-event-content-schemas) |  |
| ✅&nbsp;◐ | 90/90 | [Version 10: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v10/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;●&nbsp;⚙️&nbsp;🤝 | 90/100 | [Version 10: Redactions](https://spec.matrix.org/v1.20/rooms/v10/#redactions) | `m.room.create` is never stripped, or Synapse servers could not join through this one. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 10: Handling redactions](https://spec.matrix.org/v1.20/rooms/v10/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is kept whole, or Synapse servers could not join through this one. |
| ✅&nbsp;● | 100/100 | [Version 10: Event IDs](https://spec.matrix.org/v1.20/rooms/v10/#event-ids) |  |
| ✅&nbsp;● | 100/100 | [Version 10: Event format](https://spec.matrix.org/v1.20/rooms/v10/#event-format-1) |  |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 10: State resolution](https://spec.matrix.org/v1.20/rooms/v10/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 100/100 | [Version 10: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v10/#canonical-json) |  |
| 🟨&nbsp;● | 50/50 | [Version 10: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v10/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;●&nbsp;⚙️ | 90/100 | [Version 11: Redactions](https://spec.matrix.org/v1.20/rooms/v11/#redactions) | Works, but a redacted state event's old content still shows in the event that replaced it. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 11: Server implementation components](https://spec.matrix.org/v1.20/rooms/v11/#server-implementation-components) | Rooms work, but a signing key is trusted after it expires, so an old key that leaked can still sign events. ⚙️ `compatibility.hydra_backports`, `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;●&nbsp;🤝 | 100/100 | [Version 11: Event format](https://spec.matrix.org/v1.20/rooms/v11/#event-format-1) | Redactions made here also carry `redacts` at the top level, or servers running Dendrite would not apply them. |
| ✅&nbsp;◐ | 100/100 | [Version 11: Remove the `creator` property of `m.room.create` events](https://spec.matrix.org/v1.20/rooms/v11/#remove-the-creator-property-of-mroomcreate-events) |  |
| ✅&nbsp;●&nbsp;🤝 | 90/100 | [Version 11: Moving the `redacts` property of `m.room.redaction` events to a `content` property](https://spec.matrix.org/v1.20/rooms/v11/#moving-the-redacts-property-of-mroomredaction-events-to-a-content-property) | Redactions made here also carry `redacts` at the top level, or servers running Dendrite would not apply them. |
| ✅&nbsp;◐ | 90/90 | [Version 11: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v11/#authorisation-rules) | The rules are applied, but an event that cites an earlier rejected event can still be accepted. |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 11: Handling redactions](https://spec.matrix.org/v1.20/rooms/v11/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is never redacted, or Element Web could take a space for a room. |
| ✅&nbsp;◐ | 100/100 | [Version 11: Event IDs](https://spec.matrix.org/v1.20/rooms/v11/#event-ids) |  |
| ✅&nbsp;◐&nbsp;⚙️&nbsp;🤝 | 80/90 | [Version 11: State resolution](https://spec.matrix.org/v1.20/rooms/v11/#state-resolution) | Works, but after a fork our state can differ from Synapse's. Power events are the ones Synapse counts, or a room's state could split. ⚙️ `compatibility.hydra_backports` |
| ✅&nbsp;● | 100/100 | [Version 11: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v11/#canonical-json) |  |
| 🟨&nbsp;● | 50/50 | [Version 11: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v11/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |
| ✅&nbsp;◐&nbsp;⚙️ | 80/90 | [Version 12: Server implementation components](https://spec.matrix.org/v1.20/rooms/v12/#server-implementation-components) | Rooms work, but a signing key is trusted after it expires, so an old key that leaked can still sign events. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;●&nbsp;🤝 | 100/100 | [Version 12: Event format](https://spec.matrix.org/v1.20/rooms/v12/#event-format-1) | Redactions made here also carry `redacts` at the top level, or servers running Dendrite would not apply them. |
| ✅&nbsp;● | 90/90 | [Version 12: Authorisation rules](https://spec.matrix.org/v1.20/rooms/v12/#authorisation-rules) | The rules are applied, unlimited power of creators included, but an event that cites an earlier rejected event can still be accepted. |
| 🟨&nbsp;◐ | 70/100 | [Version 12: State resolution](https://spec.matrix.org/v1.20/rooms/v12/#state-resolution) | Works for events from other servers. After simultaneous changes, this server's own events can use another room state than others compute. |
| ✅&nbsp;◐&nbsp;🤝 | 80/90 | [Version 12: Definitions](https://spec.matrix.org/v1.20/rooms/v12/#definitions) | Followed, but a rejected event can still authorise others. Power events are the ones Synapse counts, or a room's state could split. |
| ✅&nbsp;● | 100/100 | [Version 12: Algorithm](https://spec.matrix.org/v1.20/rooms/v12/#algorithm) |  |
| 🟨&nbsp;◐ | 70/70 | [Version 12: Rejected events](https://spec.matrix.org/v1.20/rooms/v12/#rejected-events) | Rejected events take part in settling state conflicts as specified, but one can still authorise others. |
| ✅&nbsp;◐&nbsp;⚙️ | 90/100 | [Version 12: Redactions](https://spec.matrix.org/v1.20/rooms/v12/#redactions) | Works, but a redacted state event's old content still shows in the event that replaced it. Originals are kept for 60 days by default. ⚙️ `rooms.redaction.save_unredacted_events` |
| ✅&nbsp;◐&nbsp;🤝 | 90/100 | [Version 12: Handling redactions](https://spec.matrix.org/v1.20/rooms/v12/#handling-redactions) | A moderator's redaction can show before its target. `m.room.create` is never redacted, or Element Web could take a space for a room. |
| ✅&nbsp;● | 100/100 | [Version 12: Event IDs](https://spec.matrix.org/v1.20/rooms/v12/#event-ids) |  |
| ✅&nbsp;● | 100/100 | [Version 12: Canonical JSON](https://spec.matrix.org/v1.20/rooms/v12/#canonical-json) |  |
| 🟨&nbsp;● | 50/50 | [Version 12: Signing key validity period](https://spec.matrix.org/v1.20/rooms/v12/#signing-key-validity-period) | Missing signing keys are fetched as required. Key expiry (`valid_until_ts`, at most 7 days ahead) is not checked when verifying events. |

## Out of scope

These parts of the specification are written for something else, such as clients, identity servers or push gateways.

| Part | ✅ `implementable` | ⬛ `not implementable` | total |
|---|---:|---:|---:|
| Room versions | 124 | 9 | 133 |
| **All** | 124 | 9 | 133 |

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
