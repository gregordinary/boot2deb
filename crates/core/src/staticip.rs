//! The shape of the `static_ip=` seed key, and of the `static_ip_interface=` key that
//! says which wired port it is for.
//!
//! Its own module for the same reason [`wifi`](crate::wifi) is: the value crosses a
//! trust boundary. It is typed at press time and travels as a line of `seed.txt`. The
//! device's first-boot hook renders it into whichever format the image's network stack
//! reads: a NetworkManager keyfile, a netplan file, or a `dhcpcd.conf` stanza. The
//! check here defines the grammar those renderings share. A bad value is then a
//! press-time error naming the flag, rather than a board that silently never gets an
//! address.
//!
//! A `seed.txt` edited by hand never passes through press, so the hook checks its value
//! against these same rules in sh. The engine's `first_boot_hooks` test keeps that copy
//! in agreement with this one.
//!
//! The grammar is `address/prefix[,gateway[,dns...]]`, IPv4 throughout. The fields
//! are comma-separated:
//!
//! - The first is a dotted quad with a `/1`-`/32` prefix length.
//! - An optional gateway follows it.
//! - Any number of DNS servers follow that.
//!
//! The check is syntax rather than policy. Whether the gateway is inside the subnet,
//! or whether the DNS servers answer, is the network's business. Refusing a value the
//! operator deliberately chose would be wrong more often than it would help.
//!
//! Pure and host-independent. Nothing here touches the filesystem or the network.

use std::net::Ipv4Addr;

/// Check a `static_ip=` value: `address/prefix[,gateway[,dns...]]`.
///
/// Every field must be IPv4. The seed grammar does not support IPv6, whose addresses
/// would need an escaping story for `:` against the renderings' own separators. On
/// every image both stacks keep IPv6 autoconfiguration on regardless of this key.
///
/// # Errors
///
/// A terse clause naming the offending property, for the caller to wrap with
/// the flag or key the value was authored under.
pub fn check(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("empty");
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            "contains whitespace or a control character, which the grammar has no place for",
        );
    }
    let mut fields = value.split(',');
    let address = fields.next().expect("split yields at least one field");
    let Some((addr, prefix)) = address.split_once('/') else {
        return Err("the address has no /prefix (use address/prefix, e.g. 192.168.1.50/24)");
    };
    if addr.parse::<Ipv4Addr>().is_err() {
        return Err("the address is not an IPv4 dotted quad");
    }
    if !prefix.chars().all(|c| c.is_ascii_digit())
        || !prefix.parse::<u8>().is_ok_and(|p| (1..=32).contains(&p))
    {
        return Err("the prefix length is not 1-32");
    }
    for (i, field) in fields.enumerate() {
        if field.is_empty() {
            return Err("has an empty field (a doubled or trailing comma)");
        }
        if field.parse::<Ipv4Addr>().is_err() {
            return Err(if i == 0 {
                "the gateway is not an IPv4 dotted quad"
            } else {
                "a DNS server is not an IPv4 dotted quad"
            });
        }
    }
    Ok(())
}

/// Check a `static_ip_interface=` value: the name of the wired port the address is for.
///
/// The kernel limits an interface name to 15 bytes and refuses `/`, `:`, whitespace, `.`
/// and `..`. This check also keeps the name to `[A-Za-z0-9._-]`, the characters
/// udev uses in a port's name, which every rendering takes unquoted. It refuses a leading `-`
/// and the loopback. Whether the board has the port is only known on the board, where
/// the first-boot hook looks for it.
///
/// # Errors
///
/// A terse clause naming the offending property, for the caller to wrap with
/// the flag or key the value was authored under.
pub fn check_interface(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("empty");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("has a character outside [A-Za-z0-9._-]");
    }
    if name.starts_with('-') || matches!(name, "." | ".." | "lo") {
        return Err("is not the name of a network port (use one like eth0 or enP4p65s0)");
    }
    if name.len() > 15 {
        return Err("is longer than 15 characters");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_names_are_ones_the_kernel_gives_a_port() {
        for good in ["eth0", "end0", "enP4p65s0", "enx001122334455", "lan.5", "a"] {
            assert_eq!(check_interface(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "lo",
            ".",
            "..",
            "-eth0",
            "eth0 ",
            "eth0:1",
            "eth/0",
            "eth*",
            "eth0\n",
            "\u{e9}th0",
            "sixteen-letters0",
        ] {
            assert!(check_interface(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn static_ips_hold_the_grammar() {
        check("192.168.1.50/24").unwrap();
        check("10.0.0.5/32").unwrap();
        check("192.168.1.50/24,192.168.1.1").unwrap();
        check("192.168.1.50/24,192.168.1.1,1.1.1.1").unwrap();
        check("192.168.1.50/24,192.168.1.1,1.1.1.1,9.9.9.9").unwrap();

        assert!(check("").is_err());
        assert!(check("192.168.1.50").is_err(), "the prefix is not optional");
        assert!(check("192.168.1.50/").is_err());
        assert!(check("192.168.1.50/0").is_err(), "0 routes nothing");
        assert!(check("192.168.1.50/33").is_err());
        assert!(check("192.168.1.50/+24").is_err(), "u8's sign is not ours");
        assert!(check("192.168.256.1/24").is_err());
        assert!(check("fe80::1/64").is_err(), "IPv6 is not supported");
        assert!(check("192.168.1.50/24,").is_err(), "trailing comma");
        assert!(check("192.168.1.50/24,,1.1.1.1").is_err(), "empty gateway");
        assert!(check("192.168.1.50/24,gateway").is_err());
        assert!(check("192.168.1.50/24,192.168.1.1,dns").is_err());
        assert!(check("192.168.1.50 /24").is_err(), "whitespace");
        assert!(
            check("192.168.1.50/24\n").is_err(),
            "a seed line cannot contain a newline"
        );
    }
}
