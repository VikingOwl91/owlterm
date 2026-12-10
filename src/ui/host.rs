//! Where a remote program goes, read from what it was started with. The
//! host is as typed: a name from `~/.ssh/config` stays that name.

use crate::proto::Program;

/// ssh's options that take a value (`ssh(1)`, OpenSSH 10).
const SSH_VALUES: &str = "BbcDEeFIiJLlmOoPpQRSWw";
const TELNET_VALUES: &str = "beklnSX";
const RLOGIN_VALUES: &str = "ekl";
/// Of the `mosh` wrapper, whose arguments mosh-client is handed.
const MOSH_VALUES: &str = "p";

/// The host `program` connects to, if it is a remote program whose
/// arguments say so.
pub fn host(program: &Program) -> Option<String> {
    let args: Vec<&str> = program.args.iter().map(String::as_str).collect();
    let destination = match program.name.as_str() {
        "ssh" | "slogin" => operand(&args, SSH_VALUES)?,
        "telnet" => operand(&args, TELNET_VALUES)?,
        "rlogin" | "rsh" => operand(&args, RLOGIN_VALUES)?,
        // The wrapper starts it as `mosh-client "-# ARGS |" IP PORT`,
        // ARGS being its own; by hand it is `mosh-client IP PORT`.
        "mosh-client" => match args.first()?.strip_prefix("-# ") {
            Some(typed) => {
                let typed: Vec<&str> = typed.trim_end_matches('|').split_whitespace().collect();
                operand(&typed, MOSH_VALUES).or(args.get(1).copied())?
            }
            None => operand(&args, "")?,
        },
        // `et [options] [user@]host[:port]`: its options vary by
        // version, the host comes last.
        "et" => args.last().copied().filter(|a| !a.starts_with('-'))?,
        _ => return None,
    };
    let host = host_of(destination);
    (!host.is_empty()).then(|| host.to_owned())
}

/// The first of `args` that is no option and no option's value. Options
/// are one letter each, bundled or not; those in `with_value` take the
/// rest of their argument or the next one. `--` ends them, and a long
/// option counts as one without a value of its own (`--port=22`).
fn operand<'a>(args: &[&'a str], with_value: &str) -> Option<&'a str> {
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        let Some(letters) = arg.strip_prefix('-').filter(|l| !l.is_empty()) else {
            return Some(arg);
        };
        if arg == "--" {
            return args.next();
        }
        if letters.starts_with('-') {
            continue;
        }
        // The value is the rest of this argument, or the next one.
        if let Some(at) = letters.find(|c| with_value.contains(c))
            && at + 1 == letters.len()
        {
            args.next();
        }
    }
    None
}

/// The host of `[scheme://][user@]host[:port]`. Without a scheme only a
/// bracketed address or a name has a port: `::1` is an address.
fn host_of(destination: &str) -> &str {
    let (schemed, rest) = match destination.split_once("://") {
        Some((_, rest)) => (true, rest.split('/').next().unwrap_or(rest)),
        None => (false, destination),
    };
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    if let Some(inner) = host.strip_prefix('[') {
        return inner.split(']').next().unwrap_or(inner);
    }
    match host.split_once(':') {
        Some((name, port))
            if (schemed || !port.contains(':')) && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            name
        }
        _ => host,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(line: &str) -> Option<String> {
        let mut words = line.split(' ').map(String::from);
        host(&Program {
            name: words.next().unwrap(),
            args: words.collect(),
        })
    }

    #[test]
    fn ssh_names_its_destination() {
        assert_eq!(of("ssh laptop").as_deref(), Some("laptop"));
        assert_eq!(
            of("ssh root@build.example.org").as_deref(),
            Some("build.example.org")
        );
        // Options with values, apart and joined, and bundled flags.
        let line =
            "ssh -p 2222 -i key -o StrictHostKeyChecking=no -J jump -Ap22 -vvl me host uname -a";
        assert_eq!(of(line).as_deref(), Some("host"));
        assert_eq!(of("ssh -4 -- me@host -l").as_deref(), Some("host"));
        assert_eq!(of("slogin ssh://me@host:2222").as_deref(), Some("host"));
        assert_eq!(
            of("ssh ssh://[2001:db8::1]:22").as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(of("ssh me@::1").as_deref(), Some("::1"));
        // Nothing to name: a query, or the arguments cut short.
        assert_eq!(of("ssh -Q cipher"), None);
        assert_eq!(of("ssh -p"), None);
        assert_eq!(of("ssh"), None);
    }

    #[test]
    fn the_others_name_theirs() {
        let mosh = |args: &[&str]| {
            host(&Program {
                name: "mosh-client".into(),
                args: args.iter().map(|a| a.to_string()).collect(),
            })
        };
        assert_eq!(
            mosh(&["-# me@host |", "192.0.2.7", "60001"]).as_deref(),
            Some("host")
        );
        let typed = "-# --ssh=ssh -p 2222 -- host tmux a |";
        assert_eq!(
            mosh(&[typed, "192.0.2.7", "60001"]).as_deref(),
            Some("host")
        );
        assert_eq!(
            mosh(&["-# |", "192.0.2.7", "60001"]).as_deref(),
            Some("192.0.2.7")
        );
        assert_eq!(mosh(&["192.0.2.7", "60001"]).as_deref(), Some("192.0.2.7"));
        assert_eq!(of("telnet -l me host 23").as_deref(), Some("host"));
        assert_eq!(of("telnet host:23").as_deref(), Some("host"));
        assert_eq!(of("rlogin -l me host").as_deref(), Some("host"));
        assert_eq!(of("et -p 2022 me@host:2022").as_deref(), Some("host"));
        assert_eq!(of("et --help"), None);
        // Not a program whose arguments are known.
        assert_eq!(of("kubectl exec -it pod -- sh"), None);
    }
}
