# Matrix RTC (Element Call)

Element Call and other MatrixRTC clients need a separate server to forward
audio and video between callers. This server is called a selective
forwarding unit (SFU). Tuwunel works with
[LiveKit](https://github.com/livekit/livekit) as the SFU.

## How a call works

1. The client asks Tuwunel which calling services it offers. These
   services are called transports.
2. The client gets an access token for the call's LiveKit room from a
   token service.
3. The client connects to LiveKit with that token. LiveKit forwards audio
   and video between everyone in the call.

## Choose a token service

You can run the token service in one of three ways:

| Token service | Checks room membership |
| --- | --- |
| [lk-jwt-service](https://github.com/element-hq/lk-jwt-service), standalone | No |
| Tuwunel, in [native mode](#native-mode) | Yes |
| lk-jwt-service in [application service mode](#application-service-mode) | Yes |

"Checks room membership" means the service gives a token only to someone
who is joined to the call's room.

If you are not sure which to pick, start with the
[installation guide](matrix_rtc/installation.md). It sets up the standalone
mode. The sections below say when to read another page first.

## Standalone lk-jwt-service

The [installation guide](matrix_rtc/installation.md) sets up LiveKit and
lk-jwt-service in its standalone mode. This is the simplest setup, but
standalone mode never checks room membership, and lk-jwt-service removed
it in `0.11.0`. The guide pins `0.10.1`.

## Native mode

Tuwunel issues the tokens itself, so clients that support it need no
lk-jwt-service. Tuwunel gives a token only to a user joined to the call's
room. It also asks LiveKit to remove callers who leave the room or are
kicked or banned from it. Older clients still need lk-jwt-service, and you
can run both on the same LiveKit server.

Read [Native Mode](matrix_rtc/native.md) before you follow the
installation guide. It lists the clients that support native mode and the
steps that change.

## Application service mode

lk-jwt-service registers with Tuwunel as an application service. Before it
issues a token, it asks Tuwunel whether the caller is joined to the call's
room. Callers from other servers are checked too, as long as Tuwunel is in
the room. Clients and other servers can also reach lk-jwt-service through
Tuwunel, so it needs no public address of its own.

Follow the [installation guide](matrix_rtc/installation.md) first, then
[Application Service Mode](matrix_rtc/appservice.md).

## In this chapter

- [Installation](matrix_rtc/installation.md) sets up LiveKit and
  lk-jwt-service with Docker and tells clients where to find them.
- [Reverse Proxy](matrix_rtc/reverse-proxy.md) has examples for Caddy,
  Nginx and Traefik.
- [Native Mode](matrix_rtc/native.md) has Tuwunel issue the tokens.
- [Application Service Mode](matrix_rtc/appservice.md) has lk-jwt-service
  check room membership.
- [Delayed and Sticky Events](matrix_rtc/events.md) covers the call
  membership features Tuwunel provides and their limits.
- [TURN Relays](matrix_rtc/turn.md) helps callers behind restrictive
  networks connect.
- [Troubleshooting](matrix_rtc/troubleshooting.md) tests your setup and
  covers common failures.
