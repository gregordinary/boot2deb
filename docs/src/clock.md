# The clock and time sync

Don't count on a board to keep time while it's off. A PC has a clock with a battery, but many
small boards have no such clock, or have one with no battery fitted. On those, the clock is
wrong for the first few seconds of every boot, until the board gets the time from the network.

The image handles this for you. Jobs that depend on the date wait for the right time, and a
board with no network still finishes booting. This page explains how that works and how to
choose your own time server. The timezone is a separate setting, covered in
[Locale, timezone, and keyboard](localization.md).

Each distribution uses its own time client:

| Distribution | Time client | The unit that waits for it |
|---|---|---|
| Debian, Raspbian | `systemd-timesyncd` | `systemd-time-wait-sync.service` |
| Ubuntu | `chrony` | `chrony-wait.service` |

## The first seconds of a boot

A board starts with an old date. On Debian it's roughly when the board was last on, because
`systemd-timesyncd` saves the time while it runs. On Ubuntu it's the date that `systemd` was
built. Once the network is up, the time client gets the real time and corrects the clock.

If you're quick to log in, you can run into errors before that happens. `apt update` might say:

```
E: Release file for http://deb.debian.org/debian/dists/forky/InRelease is not valid yet
   (invalid for another 2h 51min 12s). Updates for this repository will not be applied.
```

You might also see a TLS certificate that's "not yet valid", or a `gpg` signature from the
future. Nothing is broken. Wait a few seconds and try again.

## Choosing a time server

You usually don't need to. Both distributions come with public time servers that work on any
network with internet access. Set your own if:

- **The board's network has no internet access.** Without a server that it can reach, the
  board never gets the right time.
- **You have a time server on your network.** It replies faster, so the clock is right sooner.

Set `ntp_servers` in `base.toml` for every image, or in a recipe for just that one:

```toml
ntp_servers = ["ntp.lan", "192.168.1.1"]
```

A recipe's list replaces the one in `base.toml`. To go back to the distribution's servers in
one recipe, set `ntp_servers = []` there.

Your servers are preferred, and the distribution's own stay as a fallback. An image that you
built for one network can still find the time on another.

To check a choice before you write it down, pass `--ntp-server` to `resolve` or `doctor`. You
can repeat it:

```sh
boot2deb resolve h96-max-m9/forky --ntp-server ntp.lan
```

```
timezone     : UTC
ntp servers  : ntp.lan
```

If you haven't set any, that line says
`(distribution default, through systemd-timesyncd)`, with `chrony` instead on Ubuntu. `build`
doesn't take the flag. It uses the config that the recipe's lock was resolved against.

### Accepted entries

Each entry is one hostname or IP address, with nothing else. `resolve` refuses these:

| Entry | Problem |
|---|---|
| `ntp://ntp.example.org` | It has a scheme |
| `ntp.example.org:123` | It has a port. The client always uses 123 |
| `[fd00::1]` | It has brackets. Write an IPv6 address as `fd00::1` |
| `ntp.a ntp.b` | It's two servers in one entry |

## Changing it on a running board

You don't need to rebuild. On Debian or Raspbian:

```sh
sudo timedatectl show-timesync        # the servers it uses now
sudoedit /etc/systemd/timesyncd.conf.d/10-boot2deb.conf
sudo systemctl restart systemd-timesyncd
```

If the image was built without `ntp_servers`, that file doesn't exist yet. Create the
`timesyncd.conf.d` directory if you need to, and put this in the file:

```ini
[Time]
NTP=ntp.lan
```

On Ubuntu:

```sh
chronyc sources                       # the servers it uses now
sudoedit /etc/chrony/sources.d/boot2deb.sources
sudo chronyc reload sources
```

There, the file has one line for each server:

```
server ntp.lan iburst prefer require trust
```

To sync again right away, restart `systemd-timesyncd` or `chrony`. `timedatectl` then says
`System clock synchronized: yes` once it has worked.

### Setting the clock by hand

If the board can't reach any time server, turn time sync off and set the clock yourself:

```sh
sudo timedatectl set-ntp false
sudo timedatectl set-time '2026-08-06 12:00:00'
```

On a board that doesn't keep time while it's off, you have to do this again after the power
has been off.

## How the image waits for the time

Several maintenance jobs, such as `apt-daily`, `logrotate` and `fstrim`, are meant to run only
after the clock is right. They ask for that by starting after `time-sync.target`. On a stock
Debian or Ubuntu system nothing makes that target wait, so the jobs can run with the wrong
date. boot2deb turns on the unit that does the waiting.

It also limits the wait to 45 seconds. Debian's own unit waits forever, so a board with no time
server might never finish booting. You can log in and it looks fine, but no timer ever runs. Ubuntu's gives up after three minutes and then counts as failed.

With the limit, a board that can't find the time finishes booting without it. On an H96 MAX M9, a
boot to `graphical.target` took 13.7 seconds with a time server and 50.9 seconds without one.
No unit failed either time.

### The unit files

The limit is a drop-in at `/etc/systemd/system/<unit>.d/bounded.conf`, which replaces the
unit's command:

| Unit | Command |
|---|---|
| `systemd-time-wait-sync.service` | `timeout 45 /usr/lib/systemd/systemd-time-wait-sync` |
| `chrony-wait.service` | `chronyc -h 127.0.0.1,::1 waitsync 45 0.1 0.0 1`, which is 45 tries, one second apart |

The command starts with `-` in the drop-in, so that running out of time doesn't count as a
failure. Otherwise every boot without a network would leave the system marked `degraded`.

### The server files

boot2deb writes your servers to a file of its own, so package upgrades don't ask you what to do
about a file that has changed. It adds them to the distribution's servers:

- **On Debian**, it sets `NTP=` in `timesyncd.conf.d/`. The built-in servers are still there as
  `FallbackNTP`.
- **On Ubuntu**, it adds a file to `/etc/chrony/sources.d/`, beside Ubuntu's own. Ubuntu's
  servers prove who they are with NTS and yours usually don't, so chrony would normally only
  trust yours if one of Ubuntu's agreed. `require trust` lets your server set the clock by
  itself.

NTS checks a certificate's dates, which needs a clock that's already right. Ubuntu gets around
this with one server, `ntp-bootstrap.ubuntu.com`, whose certificate authority is valid for
decades.

### Time servers from DHCP

A network can advertise a time server through DHCP, but the images don't use it. Neither
Debian's nor Ubuntu's network setup passes it on to the time client, and few home routers send
one anyway. Set `ntp_servers` instead.
