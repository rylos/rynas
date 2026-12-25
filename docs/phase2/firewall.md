# Firewall (D-FIREWALL)

Network › Firewall: which services and containers of the NAS can be reached, and from where,
on any Debian, without ever losing the way in. Code: `crates/rynas-services/src/firewall/`
(engine, nftables text), `crates/rynasd/src/firewall.rs` (API, Docker ports, address watch),
`rynasctl firewall rollback`, `packaging/systemd/rynas-firewall.service`, UI
`crates/rynas-ui/src/pages/network/firewall.rs`. Types: `rynas_api_types::firewall`.

## 1. Research (2026-12-03)

| System | What it offers |
|---|---|
| A commercial NAS OS | named profiles, rules per interface or for all, built-in application list, source IP / subnet / country (GeoIP), allow or deny for whatever matches no rule; incoming traffic only |
| Another commercial NAS OS (firewall app) | three ready profiles (basic, restricted, …), region rules (GeoLite2), Tor and bot block list refreshed daily, list of blocked addresses, alert after 30 blocked attempts |
| Cockpit (firewalld) | zones and predefined services in the default zone; custom ports become custom services; its on/off switch stops firewalld altogether |
| ufw | simple allow/deny by port and source; Docker's published ports bypass it (Docker docs: traffic to published ports is diverted before ufw's rules) |

Facts that shaped the design:

- Docker publishes ports with DNAT in `prerouting`: that traffic never reaches `input`, only
  `forward`, and the ports a container publishes are only visible there as
  `ct original proto-dst`. A host firewall that ignores `forward` leaves every container
  open.
- With nftables, every base chain on a hook runs; a `drop` anywhere is final, an `accept` only
  ends that chain. A table of rynas at priority `filter - 5` therefore filters before Docker,
  Tailscale or ufw and never needs to touch their tables (`DOCKER-USER` included).
- One home NAS has one card behind the router: a port forwarded by the router arrives on the
  same card as the family's laptops. "Local network" can only be told by the source address,
  not by the card alone; and with IPv6 the laptops use the provider's global prefix, so
  private ranges alone are not enough either.

## 2. Decisions (Marco, 2026-12-03)

- nftables directly, one table of rynas (`inet rynas`) replaced as a whole in one transaction;
  no ufw or firewalld.
- The page lists services and sources: one row per service rynas recognizes, per container
  with published ports, per custom port range; each row says from where it may be reached.
  "Everything else" closes the list, ping is a row too.
- Docker's published ports in the same page, with the same rules.
- Network cards have a place too ("separation of LAN and WAN"), several cards can share one.
- Later phases: blocked-connection log and counters, automatic block after failed logins,
  countries (GeoIP), public block lists (Tor exit nodes, known bad addresses).

## 3. Model

Places (`FwZone`): **local network**, **VPN**, **internet**. The place of a connection, in
order:

1. a card chosen as local, VPN or internet (`FwIface`);
2. a card named like a VPN (`tailscale*`, `wg*`, `tun*`, `zt*`, `tap*`) → VPN;
3. a source in the sets `local4` / `local6` → local network: the private ranges (10/8,
   172.16/12, 192.168/16, 169.254/16, fc00::/7, fe80::/10) plus the non-private networks of
   the home cards (the provider's IPv6 prefix, read from the cards whatever the provider and
   followed when it changes; an address alone `/128` stands for its `/64`), plus the
   networks the administrator adds (`FwSettings::local_networks`: the home's other subnets
   behind its router, VLANs, a second router, which no card of the NAS shows);
4. internet.

Rows (`FwRule`): `svc:<id>`, `ctr:<name>`, `custom:<n>`, `ping`, `other`. Each holds its ports
as they were when saved (`FwProblemCode::PortsChanged` when what listens moved; saving takes
the new ports) and `FwAllow { zones, addresses }`: addresses and networks are allowed from
wherever they are. For a connection the first row naming its port decides, "everything else"
otherwise (`rynas_api_types::firewall::allows`, shared by the server and the page).

What listens comes from `ss -H -lntup`: loopback sockets are left out, known programs give the
service (`smbd`/`nmbd` → SMB, `rpcbind`/`rpc.*` and port 2049 → NFS with its fixed side ports,
`rynas-caddy` → web access, …), known services have fixed ports (SMB 139/445/137/138, mDNS
5353 without Avahi's random reply ports), unknown programs become `proc:<name>`, sockets
without a program `port:<proto>/<n>`; UDP in the ephemeral range of an unknown program is a
client, not a service. Docker's `docker-proxy` sockets are left to the container rows.

The first save starts from a suggestion: everything listening now, reachable from the local
network and VPNs; the web access proxy and Tailscale's port from everywhere (their own rules
decide); ping and everything else from the local network and VPNs.

## 4. The table

```
table inet rynas {
  set local4 / local6                # interval sets, auto-merge
  set bridges                        # the container networks' bridges (below)
  chain input   (hook input,   priority filter - 5, policy accept)
    lo, established/related, ICMP and ICMPv6 other than echo, IGMP, DHCP replies (68, 546),
    the container networks (@bridges)   → accept
    invalid → drop
    rows' addresses → accept            ("everything else" by address: jump other_by_address)
    place → goto in_lan | in_vpn | in_internet   (source 0.0.0.0, a DHCP request → in_lan)
  chain in_<place>
    each row in order: its ports accept (allowed here) or drop (only when "everything else"
    would allow them); ping likewise; then accept or counter drop as "everything else" says
  chain forward (hook forward, priority filter - 5, policy accept)
    ct status dnat oifname docker0/br-*/@bridges → jump containers
  chain containers / ctr_<place>        the same on ct original proto-dst
}
```

The container networks are the bridges of Docker's own list (`container_bridges`; the names
given to a network too), kept in `<state>/firewall/bridges.json` for the rules written while
Docker does not answer; before its first answer, `docker0` and the names Docker makes (`br-`
and 12 hex digits). A bridge made by hand (`br-lan` with the LAN card in it) is a card like
any other: it is on the cards' list and the rows decide; so is one with a port that is not a
container's (`veth*`), even when Docker uses it. Up to 0.9.108 every `br-*` passed whole.
Being judged by the containers' rows costs nothing, so `forward` still goes by the name: a
new network is covered at once, before it is in the set.

The containers' rows are in `in_<place>` too: IPv6 to a container without an IPv6 address is
answered by Docker's proxy on the NAS itself, i.e. it comes in as input, not forward.

Outgoing traffic is never filtered. The text is checked with `nft -c` before `nft -f`; it was
checked on Debian 13 (nft 1.1) with every kind of row.

## 5. Safety

- **Trial**: a change that leaves the firewall on is loaded at once, with the previous
  settings in `<state>/firewall/trial.json` and `rynas-firewall-rollback.timer`
  (`rynasctl firewall rollback`, default 90 s, 30–600). Keep (`POST …/confirm` with the
  token, only the administrator who made it) from the same page proves the browser still gets
  through. rynasd also undoes an expired trial at start and at the deadline.
- **Boot**: only confirmed settings reach `<state>/firewall/rules.nft`, loaded by
  `rynas-firewall.service` before `network-pre.target`; a restart during a trial comes back
  with the confirmed rules. rynasd loads them at start if the unit did not.
- **Lockout guard**: a change that would block the browser sending it (its place from the
  NAS address it reached; through the web access proxy: port 443) is refused, 409
  `firewall_lockout`; the page shows the same check live.
- **Off** needs no confirmation: the table is removed at once and for good.
- **Addresses**: rynasd sleeps on a netlink socket of address changes (no polling); after a
  burst it updates `local4`/`local6`/`bridges` of the loaded table when the home networks (a
  new IPv6 prefix from the provider) or Docker's networks changed.
- Another firewall running (ufw, firewalld) is reported: both filter, whichever blocks wins.
  Without nftables the page says so and cannot turn it on (the package recommends
  `nftables`).

## 6. API

- `GET /api/v1/network/firewall` → `FwState`: settings (or the suggestion), `configured`,
  `active`, services, containers, cards, the browser (`FwClient`: address, place, port), trial
  (token only for its owner), problems.
- `PUT /api/v1/network/firewall` (`FwApply { settings, timeout_s }`) → `FwApplied { trial }`;
  400 `invalid_value`, 409 `firewall_lockout`, 409 `conflict` (a trial waits), 424
  `tool_missing` (no nft).
- `POST /api/v1/network/firewall/confirm` (`FwConfirm { token }`) → 204.
- `POST /api/v1/network/firewall/rollback` → 204, 409 when nothing waits.

Administrators only; rynas-web forwards the client's and the local address
(`forward_client`).
