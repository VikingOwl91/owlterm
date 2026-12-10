# Security

Please report vulnerabilities privately, not in a public issue:
[report a vulnerability](https://github.com/VikingOwl91/owlterm/security/advisories/new).

Say what you did, what happened, and which commit or version you used. Only the
current `main` gets fixes.

A client with the QUIC token has a shell on the daemon's machine by design, see
[Remote windows](docs/remote.md). Getting there without the token is a
vulnerability. Known weak spots are listed in [TODO.md](TODO.md#security).
