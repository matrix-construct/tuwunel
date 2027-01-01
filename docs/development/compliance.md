# Protocol Implementation

## [Specification Compliance](compliance/spec.md)

The [specification page](compliance/spec.md) scores Tuwunel against Matrix
v1.20. Each API endpoint, event type and section of the specification gets a
row that says how much of it Tuwunel implements and what is missing. The
[gaps page](compliance/spec/gaps.md) collects the rows that are partial or
not implemented.

## [MSC Implementation Status](compliance/msc.md)

The [status table](compliance/msc.md) lists every memo Tuwunel knows about,

## [Complement Testing](compliance/complement.md)

The [Complement results page](compliance/complement.md) summarizes runs of
the [Complement](https://github.com/matrix-org/complement) homeserver
acceptance suite.

## [Complement Crypto Testing](compliance/complement-crypto.md)

The [Complement Crypto results page](compliance/complement-crypto.md)
summarizes end-to-end encryption tests run with Matrix Rust SDK clients.

## [Complement Interoperability](compliance/complement-interop.md)

The [Complement interoperability page](compliance/complement-interop.md)
compares runs with Tuwunel and Synapse in both homeserver positions.

## [Complemau Testing](compliance/complemau.md)

The [Complemau results page](compliance/complemau.md) summarizes Tuwunel's
Complement-based application service acceptance tests.

## [Synapse Admin API](compliance/synapse-admin.md)

The [Synapse Admin API status page](compliance/synapse-admin.md) lists every
`/_synapse/admin` endpoint and whether Tuwunel serves it, so administration
dashboards and moderation bots know what to expect.

## [Synapse Comparison](compliance/spec/vs-synapse.md)

The [Synapse comparison page](compliance/spec/vs-synapse.md) compares Tuwunel
and Synapse against Matrix v1.20. Each API endpoint, event type and section of
the specification that asks something of a homeserver gets a row with both
servers' scores. We scored both from their source code, by the same rules.
