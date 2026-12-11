# Lazaret

Lazaret will run coding agents (Claude Code first, others later) inside a small Linux VM, and
control everything that crosses the boundary: network, credentials and files.

The name comes from the lazaretto, the harbour quarantine station where ships and cargo were
held and inspected before anything entered port. The VM is the quarantine; what leaves it is
inspected.

> **Status: experimental, early development.** Today Lazaret boots a VM and gives you terminals
> in it. There is no network access, no agent and no file exchange yet. Don't rely on it for
> security yet.

## What works today

- A VM that boots in well under a second (Cloud Hypervisor on KVM), with **no network card at all**.
- A read-only Debian base, a fresh writable layer on every boot, and a persistent home disk.
- Sessions run as a normal user (`user`, home `/home/user` on the persistent disk) with
  passwordless `sudo`: root inside the VM is not a security boundary, the VM is.
- A small Rust init (PID 1) that serves terminal sessions and shutdown over vsock.
- `make attach` (tmux, survives disconnects) and `make shell` (like ssh) from the host.
- Guest terminal output is filtered: colours and cursor control pass; clipboard writes,
  notifications, links, titles and other escapes that reach outside the terminal are dropped.
  `LAZARET_FILTER_LOG=<file>` records what was dropped.
- Reproducible images: the same inputs give byte-identical base and init images.

## Design in a few lines

- **No network card.** Later, all traffic goes through a gateway on the host that decides by name.
- **Credentials never enter the VM.** The gateway adds them on the way out, only for their own host.
- **No shared folders.** Files go in by copy and come out only through a review step.
- **Decisions only on the host.** Nothing the guest prints can approve anything.
- **An attack suite as the proof.** Every security claim gets test cases.

## Try it

Requirements: Linux on x86_64 with KVM, and a few common tools. `make check` tells you exactly
what is missing and how to fix it.

```
git clone https://github.com/dusanx/lazaret
cd lazaret
make check      # is this machine ready?
make start      # builds everything on first run, then runs the VM in this terminal
```

The first `make start` downloads about 100 MB of pinned, checksum-verified files and Debian
packages, and builds the Rust code; expect a few minutes. Later starts take about a second.

Then, in another terminal in the same directory:

```
make attach     # terminal in tmux session 'main'; detach with Ctrl-b d
make shell      # plain shell
make stop       # power off (or Ctrl-C in the 'make start' terminal)
```

Run `make` to see all targets. Downloads, images and the VM's disks live in `~/.cache/lazaret`
(set `LAZARET_CACHE` to change it); `make distclean` removes all of it. The build environment
is removed after each build and recreated when an image needs rebuilding; set
`LAZARET_KEEP_BUILDENV=1` to keep it while you work on the code.

### What the build needs and does

- **On your machine:** `/dev/kvm` access, `bash`, `curl`, `make`, `unshare` from util-linux 2.38 or
  newer, `newuidmap`/`newgidmap` with a subordinate uid/gid range for your user, and
  [rustup](https://rustup.rs) (the pinned Rust toolchain installs itself). No root needed.
- **Downloads** (listed with their sha256 in [`scripts/downloads.txt`](scripts/downloads.txt)):
  Cloud Hypervisor, its prebuilt guest kernel, and the official Debian rootfs used as a build
  environment.
- **Builds** the Debian base with Debian's own tools inside that build environment (a rootless
  user namespace), from a pinned Debian snapshot. Nothing is installed on your system.

### Known issues

- **Ubuntu 24.04 and newer** block the rootless user namespaces the build uses. `make check`
  detects this and shows the fix.
- The `make` targets and `scripts/` are interim tooling; building images and running VMs will
  move into the `lazaret` binary.

## Development

`make test` runs what CI would: formatting, clippy for the host and the guest target, unit tests,
and checks of the scripts (with shellcheck, if installed).

To report a security problem, see [SECURITY.md](SECURITY.md).

## Layout

| Path | What |
| --- | --- |
| `crates/lazaret-init` | PID 1 inside the guest (static musl binary) |
| `crates/lazaret-proto` | Messages between host and guest |
| `crates/lazaret-cli` | The `lazaret` command (`attach`, `stop`) |
| `scripts/` | Interim build and run tooling used by the `Makefile` |

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
