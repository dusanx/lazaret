# Changes

## 0.3.0 - 2026-12-22

Upgrading from 0.2.0: no reset and no new base image are needed on Linux. `start` says so if a
`machine.toml` still has `system-gb` and `home-gb`; `lazaret resize` replaces them.

- macOS: `lazaret` runs on Macs with Apple silicon, macOS 13 or newer, with the same commands
  and machine folders as on Linux. Machines run on Apple's Virtualization framework, and firewall
  questions open in a window of Lazaret's own. There is a release binary, a Homebrew formula and
  an arm64 base image. "On macOS" in the README has the differences.
- Protected paths match in any case and Unicode form. Before, in a host folder that ignores case,
  a guest could write `.GIT/hooks/pre-commit` and have it land in `.git/hooks`. Usual Linux
  filesystems tell the names apart and were not affected; folders that ignore case were (ext4
  with casefold, mounted Windows disks).
- The host sets the guest's clock when a machine starts, after the host slept, and when the
  host's own clock jumps.
- The question window's buttons have the same solid colors in light and dark themes, on Linux and
  macOS. A theme's button borders and label colors no longer make them hard to read.
- When a guest file's name differs from a host file's only in case or Unicode form, in a folder
  that takes them for the same, the conflict message says so.
- `lazaret stop` waits only for the run it stopped, not for a new start of the same machine.
- A runtime folder too long for socket paths is refused with the length that fits.
- `make base TWICE=1` builds the base image twice and checks that both are the same. On a Mac,
  `make base` builds it in a throwaway Lazaret machine.
- `lazaret check` shows how firewall questions will appear: in Lazaret's window, in a zenity
  window, or only in the start terminal, and why (no desktop in this session, no window
  program, `LAZARET_DIALOG`), with what to install. It never fails the check.
- `lazaret check` and every start now ask KVM whether it has what Cloud Hypervisor needs
  (`KVM_CAP_USER_MEMORY2`, Linux 6.8 or newer) and say so plainly, with what to install on
  Ubuntu 22.04 and Debian 12. Before, `check` passed and `start` failed with the hypervisor's
  own error. The README lists Linux 6.8 as a requirement.
- `lazaret resize MACHINE DISK GB` grows or shrinks a stopped machine's system or home disk;
  without a disk and size it lists both, with the space they use and the smallest size each
  can take. Growing is quick. Shrinking copies everything into a new disk and asks first; the
  old disk stays until the copy is checked. A short boot of the machine does the work, so the
  host still never reads the disks.
- `system-gb` and `home-gb` are no longer in `machine.toml`: the disks keep their own sizes,
  set by `init --system-gb/--home-gb` and changed with `resize`. Older files still work; `start`
  says once per start that the two lines are ignored. `reset` keeps the system disk's size.
- Machines no longer need `mke2fs` (e2fsprogs) on the host. New disks start from a small empty
  ext4 image inside `lazaret` (14 KB), and a short boot fills the disk with it. Disks are
  mounted with `noinit_itable`, so the kernel doesn't write zeros to a grown disk's inode tables
  in the background and the disk files stay small.
- A boot script: if the guest has `~/.config/lazaret/boot`, `start` runs it once the machine
  is ready (folders copied in, credentials and ports set up), as `user` through the login
  shell, in a tmux session called `boot`. A server started there runs without anyone
  attaching; `lazaret attach MACHINE boot` shows its output.
- The guest finds its disks by the serial number the host gives each one, no longer by
  filesystem label. A guest could change a label; it can't change a serial.

## 0.2.0 - 2026-12-19

Upgrading from 0.1.0: no reset and no new base image are needed, and machines keep working as
they are. Expect held changes you didn't see before, for `.claude`, `.vscode` and the other
newly protected paths (`lazaret held`). A map that sets `protect = [...]` itself should add
`.git/commondir` to it, or switch to `protect-add`.

- The credential endpoint refuses paths that aren't plain: `..` and `.` parts, empty parts,
  `%` escapes and unusual characters. Before, `GET /v1/models/../../...` passed the
  `/v1/models` rule and went out with the real token, leaving it to the server how to read
  the path. Reported by Marko Jokinen.
- The credential endpoint allows only known tool types (Claude Code's own and `web_search`)
  and image and document sources (`base64`, `text`, `content`), instead of refusing a list of
  known bad ones. A server-side tool Anthropic adds later is refused until it is checked.
  Reported by Marko Jokinen.
- Plain `http://` requests: the gateway now passes exactly one request and its body to the
  server, and drops anything the guest sends after it. Before, more requests could follow the
  first one to the same server, with a `Host` the firewall never checked. Chunked uploads over
  plain HTTP are refused. Reported by Marko Jokinen.
- `.git/commondir` is protected by default: git reads its config and hooks from the folder it
  names, so a guest could have run a command on the host through it. If a map sets `protect`
  itself, add `.git/commondir` to it, or use `protect-add` instead so new defaults reach it.
- More protected paths by default: besides `.git/config` and `.git/hooks`, guest changes to
  `.claude`, `.mcp.json`, `.vscode`, `.idea`, `.envrc`, `mise.toml`, `.pre-commit-config.yaml`
  and `lefthook.yml` are now held for review. Host tools run code from these by themselves, and
  your project folder is usually already trusted on the host. `protect = [...]` in a map
  replaces the list. This applies to existing maps too, unless they set `protect` themselves.
  Suggested by Marko Jokinen.
- `protect-add` and `protect-remove` in a map add to or take from the default list, so the
  rest of it still follows new versions. `machine.toml` no longer copies the list into its
  comments, where it would go stale.
- `lazaret clone SOURCE TARGET` copies a stopped machine: settings, firewall rules, the base and
  both disks (sparse). Names and paths both work.
- `lazaret start` output follows what happens: this run's settings in the same layout as
  `lazaret status` (now with credentials, and folders with the paths each protects), then the
  guest log, then "is running" with the commands to use, once every folder's first copy is in
  place. Color now means something: bold for steps, green only for "is running", yellow for what
  needs attention (including held changes). When the machine stops, it says how long it ran and
  how many changes are held.
- `lazaret status` on a running machine shows that run's settings and folders, flags and
  `--map` folders included; on a stopped one, `machine.toml`'s. Maps are called folders there
  too.
- `lazaret --help` groups the commands by what they are for.
- Quieter guest log: no complaints from KVM drivers the guest can't use, and routine init
  lines (including the credential setup) are gone.
- The README no longer claims the TLS name check stops domain fronting. It doesn't: inside the
  encrypted connection a program can ask a shared CDN for another site. The docs now say so.
  Reported by Marko Jokinen.
- More tests for the gateway's checks, the redaction of answers and the sync scan, found by
  breaking the code on purpose (mutation testing) and seeing which changes no test noticed.
  Suggested by Marko Jokinen.
- The credential endpoint's log line counted the answer's head in "up" instead of the
  request's own.

## 0.1.0 - 2026-12-15

The first release.

- `lazaret` is one command: a prebuilt binary on GitHub (glibc 2.28 and newer), `cargo install
  lazaret`, or `make build` from a clone. `lazaret check` says whether a computer is ready and
  how to fix what is missing.
- On first use it downloads the hypervisor, a kernel and the Debian base image, all checked
  against sha256 sums it carries. The base can also be built locally, with the same result.
- Machines with no network card: a gateway on the host decides by domain, asks about the rest,
  and refuses local addresses.
- Claude Code's token stays on the host; the guest gets a placeholder.
- Folders synced both ways, with guest changes to `.git/config` and `.git/hooks` held for
  review. Terminals, host ports, nested VMs, clipboard through tmux.
- Reproducible: the base image, the guest's init and the release binary are byte-identical
  when built again.
