# Outbound requests

Tuwunel makes requests to other machines for federation, push gateways, URL
previews and more. A hostile user or server can try to steer those requests at
your private network (server-side request forgery, or SSRF), or use them to
leak data. The domain allow and deny lists for URL previews are described
under [URL previews](../media.md#url-previews). This page covers the IP
address filter that applies to most outbound requests.

## `ip_range_denylist`

Set `ip_range_denylist` under `[global.network.http]` to a list of IPv4 and
IPv6 CIDR ranges that Tuwunel will not send outbound requests to. The default
list covers private (RFC1918), unroutable, loopback, multicast and link-local
addresses, plus the documentation and testnet ranges. That closes the obvious
SSRF routes without any setup.

The filter runs inside Tuwunel, so it is not a substitute for a host
firewall. Set the list to `[]` only if a firewall enforces the same limits
upstream.

How the filter treats proxies:

- Forward proxy endpoints are exempt, so a proxy on a private address stays
  reachable.
- Destination addresses are still filtered for direct requests and for
  `socks4` or `socks5` proxies that resolve names locally.
- HTTP(S) forward proxies and `socks4a` or `socks5h` resolve destinations
  remotely, so they must enforce their own egress policy.

## Where the filter does not apply

- Appservice requests are not checked against `ip_range_denylist`.
- Requests to [antispam receivers](antispam.md) are not checked against
  `ip_range_denylist`, so a moderation bot on the same machine or network is
  reachable. A configured outbound proxy still applies to them.
- Federation checks `ip_range_denylist` only for destinations written as IP
  addresses. A server name or `.well-known` delegation written as a hostname,
  and any SRV target, is contacted at whatever address it resolves to, private
  ones included, so homeservers on a private network can federate by
  hostname. Those requests still need a TLS certificate valid for the server
  name or its `.well-known` delegated name.
