# DNS

## Potential DNS issues when using Docker

This applies if you run Tuwunel in Docker and federation is slow or broken.
Docker's default DNS setup cannot keep up with the heavy DNS traffic that Matrix
federation produces, so DNS may not work properly for Tuwunel. This is a Docker
problem, not a Tuwunel one.

Symptoms:

- Room joins take 30 minutes or more because of very long DNS timeouts.
- The log contains "mismatching responding nameservers".
- Inbound or outbound federation partly or fully fails.

To fix it, use either workaround:

- Set `query_over_tcp_only = true` in your config file to use DNS over TCP.
- Stop using Docker's default DNS setup. Let the container talk to your host's
  DNS servers, which are listed in the host's `/etc/resolv.conf`.

## DNS No connections available error message

Many repeated "DNS No connections available" errors in the log mean your DNS
server cannot handle the volume of lookups that Matrix federation makes. Your
DNS servers are the ones listed in `/etc/resolv.conf`. Some users also report
that their upstream servers, such as Google DNS, rate-limit them when this
error appears.

Federation sends a very large number of DNS requests. That is how the protocol
works, and it has grown as federation added more steps to find a destination
server. Synapse also expects a very perfect DNS setup.

### Run your own caching DNS server

The best fix is to run a high-quality caching DNS server on your own machine,
such as [Unbound][unbound-arch]. Configure it without upstream resolvers and
without DNSSEC validation. DNSSEC validation is highly recommended to be
**disabled**. It is very expensive to compute and easy to abuse for denial of
service, especially on Matrix. Many servers also have broken DNSSEC setups,
which breaks federation with them.

We cannot provide an Unbound setup guide that works for everyone. The
[official Unbound tuning guide][unbound-tuning] and the
[Unbound Arch Linux wiki page][unbound-arch] are good starting points. To
disable DNSSEC in Unbound, comment out the trust-anchor config options and
remove the `validator` module.

### Resolvers to avoid

**Avoid** `systemd-resolved`. It performs poorly under high load, and we found
its DNS caching ineffective.

dnsmasq can work, but it does **not** support TCP fallback. That causes trouble
with large DNS responses, such as large SRV records. If you use dnsmasq,
**disable** `dns_tcp_fallback` in your Tuwunel config.

### Reduce the number of queries

These settings in your Tuwunel config file help, but an external caching
resolver is better and more reliable.

- Raise `dns_cache_entries` above its default to cache more answers.
- If you have no IPv6 connectivity, set `ip_lookup_strategy` to
  `1` (`Ipv4Only`: query A records only, no AAAA/IPv6 records). This removes
  AAAA queries that cannot succeed.
- If your DNS server supports TCP, set `query_over_tcp_only = true`. Some users
  report better DNS reliability from it, at a slight performance cost from TCP
  overhead.

[unbound-tuning]: https://unbound.docs.nlnetlabs.nl/en/latest/topics/core/performance.html
[unbound-arch]: https://wiki.archlinux.org/title/Unbound
