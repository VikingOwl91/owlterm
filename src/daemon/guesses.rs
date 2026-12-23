//! Checks the token of clients over QUIC, and keeps one address from
//! guessing at it for long.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

/// What `check` says of a token that is not right.
pub const WRONG: &str = "bad token";
/// Wrong tokens an address may send before it has to wait.
const ALLOWED: u32 = 5;
/// How long it waits, from its first wrong token on.
const WAIT: Duration = Duration::from_secs(60);
/// The most addresses kept; past that the oldest is forgotten.
const MAX_ADDRESSES: usize = 1024;

/// Wrong tokens by address: how many, and since when.
#[derive(Default)]
pub struct Guesses(HashMap<IpAddr, (u32, Instant)>);

impl Guesses {
    /// Whether `token`, sent from `from` at `now`, `is_right`; if not, what
    /// to tell the client. An address that has to wait is refused with the
    /// right token too, or it could go on guessing.
    pub fn check(
        &mut self,
        from: IpAddr,
        token: Option<&str>,
        is_right: impl FnOnce(&str) -> bool,
        now: Instant,
    ) -> Result<(), &'static str> {
        let from = network(from);
        self.0.retain(|_, (_, since)| now - *since < WAIT);
        if self
            .0
            .get(&from)
            .is_some_and(|(wrong, _)| *wrong >= ALLOWED)
        {
            return Err("too many wrong tokens, try again in a minute");
        }
        if token.is_some_and(is_right) {
            self.0.remove(&from);
            return Ok(());
        }
        if self.0.len() >= MAX_ADDRESSES
            && !self.0.contains_key(&from)
            && let Some(oldest) = self.0.iter().min_by_key(|(_, (_, since))| *since)
        {
            let oldest = *oldest.0;
            self.0.remove(&oldest);
        }
        self.0.entry(from).or_insert((0, now)).0 += 1;
        Err(WRONG)
    }
}

/// What one client can send from: an IPv6 host usually has a whole /64.
fn network(addr: IpAddr) -> IpAddr {
    match addr.to_canonical() {
        IpAddr::V6(v6) => Ipv6Addr::from_bits(v6.to_bits() & !u128::from(u64::MAX)).into(),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OURS: &str = "0123456789abcdef";

    fn ours(token: &str) -> bool {
        token == OURS
    }

    fn ip(addr: &str) -> IpAddr {
        addr.parse().unwrap()
    }

    #[test]
    fn only_the_token_passes() {
        let (mut guesses, now) = (Guesses::default(), Instant::now());
        let wrong = [None, Some(""), Some("0123"), Some("0123456789abcdeg")];
        for (i, token) in wrong.into_iter().enumerate() {
            let from = ip(&format!("192.0.2.{i}"));
            assert_eq!(guesses.check(from, token, ours, now), Err("bad token"));
        }
        assert_eq!(guesses.check(ip("::1"), Some(OURS), ours, now), Ok(()));
    }

    #[test]
    fn an_address_that_guesses_has_to_wait() {
        let (mut guesses, start) = (Guesses::default(), Instant::now());
        let (bad, good) = (ip("192.0.2.1"), ip("192.0.2.2"));
        for _ in 0..ALLOWED {
            assert_eq!(guesses.check(bad, None, ours, start), Err("bad token"));
        }
        let soon = start + WAIT / 2;
        // Not even the right one, and the same address written otherwise.
        assert!(guesses.check(bad, Some(OURS), ours, soon).is_err());
        let mapped = ip("::ffff:192.0.2.1");
        assert!(guesses.check(mapped, Some(OURS), ours, soon).is_err());
        // Others are not held up, and trying on does not make it longer.
        assert_eq!(guesses.check(good, Some(OURS), ours, soon), Ok(()));
        assert_eq!(guesses.check(bad, Some(OURS), ours, start + WAIT), Ok(()));
    }

    #[test]
    fn the_right_token_clears_earlier_mistakes() {
        let (mut guesses, now) = (Guesses::default(), Instant::now());
        for _ in 0..3 {
            for _ in 1..ALLOWED {
                assert!(guesses.check(ip("::1"), None, ours, now).is_err());
            }
            assert_eq!(guesses.check(ip("::1"), Some(OURS), ours, now), Ok(()));
        }
    }

    #[test]
    fn an_ipv6_host_cannot_change_its_address_to_go_on() {
        let (mut guesses, now) = (Guesses::default(), Instant::now());
        for i in 0..ALLOWED {
            let from = ip(&format!("2001:db8::{i}"));
            assert_eq!(guesses.check(from, None, ours, now), Err("bad token"));
        }
        let next = ip("2001:db8::ffff");
        assert!(guesses.check(next, Some(OURS), ours, now).is_err());
        let other = ip("2001:db8:0:1::1");
        assert_eq!(guesses.check(other, Some(OURS), ours, now), Ok(()));
    }

    #[test]
    fn many_addresses_do_not_pile_up() {
        let (mut guesses, start) = (Guesses::default(), Instant::now());
        for i in 0..2 * MAX_ADDRESSES as u32 {
            let now = start + Duration::from_micros(i.into());
            let from = IpAddr::from(std::net::Ipv4Addr::from_bits(i));
            assert!(guesses.check(from, None, ours, now).is_err());
        }
        assert_eq!(guesses.0.len(), MAX_ADDRESSES);
    }
}
