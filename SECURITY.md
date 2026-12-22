# Security

Lazaret is a security tool, so reports about it are especially welcome.

## Status

Lazaret is early software. Known gaps are listed in the README; please don't report those as
vulnerabilities, but do tell us if you find a way they are worse than described.

## Reporting a vulnerability

Please report privately, not in a public issue:

- Use GitHub's private vulnerability reporting: the **Security** tab of
  [github.com/dusanx/lazaret](https://github.com/dusanx/lazaret), then **Report a vulnerability**.

Include what you did, what happened, and what you expected, ideally with a small reproduction.
You will get an acknowledgement, and a fix or an explanation, as soon as possible. Once a fix
is released, we are happy to credit you if you want.

## Scope

In scope: anything that lets code inside the guest affect the host or cross the boundary in a
way Lazaret claims to prevent. Out of scope, by design: bugs in the hypervisor or KVM themselves,
a malicious host, and CPU side channels.
