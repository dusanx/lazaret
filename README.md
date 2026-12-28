<p align="center">
  <img src="doc/logo.svg" alt="Lazaret logo: a lighthouse in a shield" width="100">
</p>

# Lazaret

Lazaret is a sandbox for coding agents like Claude Code, and for anything else you would rather
not run directly on your machine. Programs run inside a small Linux VM, and Lazaret controls
what crosses the boundary: network, credentials and files. It works on Linux (x86_64) and on
Macs with Apple silicon.

Website: [lazaret-vm.org](https://lazaret-vm.org)

https://github.com/user-attachments/assets/5f10fa5a-dff7-4139-9385-b262d16343d4

<p align="center"><em>Programs inside the VM reach only what you allow.</em></p>

The name comes from the lazaretto, the harbour quarantine station where ships and cargo were
held and inspected before anything entered port. The VM is the quarantine, and what leaves it
is inspected.

> **Status: early, but in daily use.** The author runs Claude Code in it every day: terminals,
> synced folders, ports, the network gateway and its firewall all work, and the agent's token,
> once bound, stays out of the VM ([Credentials](#credentials)). Expect the machine folder layout
> to change. Synced folders also sync deletes, so keep your own backups of the folders you sync.

## What works today

- The VM boots in well under a second and has **no network card**. It runs on Cloud
  Hypervisor and KVM on Linux, and on Apple's Virtualization framework on macOS.
- Several machines, each with its own CPUs, memory and disks.
- A read-only Debian base. Installed packages and other system changes go to their own disk,
  `/home` to another. `lazaret reset` throws the system changes away and keeps `/home`.
- Programs run as a normal user (`user`) with passwordless `sudo`. Root inside the VM is not a
  security boundary; the VM is.
- Terminals from the host: `lazaret attach` (tmux, survives disconnects) and `lazaret shell`.
  They go over vsock: the guest has no SSH server and no service manager, and when idle it runs
  only Lazaret's init and your sessions.
- Network through a gateway on the host. Tools that use `http_proxy`/`https_proxy` (apt, curl,
  pip, npm, cargo, git over https) work. The gateway looks up domains itself, refuses loopback,
  private and link-local addresses (your LAN, your host, cloud metadata), and logs every
  connection. Each machine's `firewall.toml` decides which domains the guest may reach, and asks
  you about the rest. Tools that ignore the proxy have no way out, except ssh and other plain
  TCP through a proxy command (see [Network](#network)).
- The agent's token kept out of the VM, once you bind it (Claude Code for now). The guest gets a
  placeholder, and the gateway adds the real token on the way to the one service it is for. It
  logs each request with its token count.
- Host folders synced into the guest, both ways. Guest changes to files that would run code on
  the host, like `.git/hooks` or `.claude/settings.json`, are held until you review them.
- Guest terminal output is filtered. Colours and cursor movement pass; notifications, links,
  window titles and other escapes that reach outside the terminal are dropped.
  `LAZARET_FILTER_LOG=<file>` records what was dropped.
- Guest servers reachable from the host: `ports = ["8765", "9000:80"]` in `machine.toml`
  makes guest port 8765 `localhost:8765` on the host, and guest port 80 `localhost:9000`.
  The host side listens on 127.0.0.1 only: other computers can't connect, but any program on
  your computer can. The guest can't use this to reach the host.
- VMs inside a machine: `nested = true` in `machine.toml` gives the guest `/dev/kvm` (for
  `user` too, through the `kvm` group). Off by default: it gives the guest more of the host's
  KVM code to attack. The host needs nested KVM on (`/sys/module/kvm_intel/parameters/nested`,
  or `kvm_amd` on AMD). Machines inside it reach the network through its gateway, so the host's
  firewall still decides. On macOS, nested VMs need an M3 or newer and macOS 15 or newer.
- Locales: `C.UTF-8` by default, `en_US.UTF-8` is ready too. `sudo update-locale LANG=...`
  sets the default for new sessions, `sudo dpkg-reconfigure locales` adds others.
- Copying in tmux reaches the host clipboard (OSC 52), as it does over ssh. The guest can set
  the clipboard but never read it, and only plain text passes (no escape or control
  characters). A guest could still replace what you copied with something else, which you
  would then paste. If you don't trust a guest with that, set `clipboard = false` in
  `machine.toml`.
- Reproducible builds: the same inputs give a byte-identical base image, init and release
  binary on the same kind of computer. Each platform's release is built on that platform.

## Design

- **No network card.** All traffic goes through a gateway on the host, which decides by domain
  what is allowed.
- **Bound credentials stay out of the VM.** The gateway adds them to requests on the way out,
  only for the host they belong to (Claude Code's token today).
- **Synced folders, not shared ones.** The guest works on its own copy. Its writes can't escape
  the folder, and files that run code on the host are held for review.
- **Decisions only on the host.** Nothing the guest prints can approve anything.
- **Claims get tests.** Every security claim should come with test cases that try to break it.

## Try it

You need Linux 6.8 or newer on x86_64 with KVM, or macOS 13 or newer on Apple silicon.
`lazaret` is a single command; get it one of these ways.

**Download it** from the [latest release](https://github.com/dusanx/lazaret/releases/latest):

```
# Linux:
curl -fLo lazaret https://github.com/dusanx/lazaret/releases/latest/download/lazaret-x86_64-linux
chmod +x lazaret              # then move it somewhere on your PATH, like ~/.local/bin
```

```
# macOS:
curl -fLo lazaret https://github.com/dusanx/lazaret/releases/latest/download/lazaret-aarch64-macos
chmod +x lazaret              # then move it somewhere on your PATH, like ~/.local/bin
```

**Or, on a Mac, install it with [Homebrew](https://brew.sh)**, which gets the same file:

```
brew install dusanx/lazaret/lazaret
```

**Or install it from crates.io** with cargo (needs [rustup](https://rustup.rs)):

```
rustup target add x86_64-unknown-linux-musl     # the guest's init is built for it
cargo install --locked lazaret                  # --locked: the dependency versions we tested
```

On a Mac the target is `aarch64-unknown-linux-musl`, and cargo needs Xcode's command line tools
(`xcode-select --install`), which also bring git and make for the next way.

**Or build it from a clone** (needs git, make and rustup, which gets the pinned Rust by itself):

```
git clone https://github.com/dusanx/lazaret
cd lazaret
make build                    # prints where lazaret is
```

**Then check** that this computer is ready; it says how to fix anything missing:

```
lazaret check
```

On first use `lazaret` downloads about 130 MB of pinned, checksum-verified files: the
hypervisor, a kernel and the Debian base image (on macOS the hypervisor is Apple's, so only the
kernel and the base). The base is built reproducibly, and `lazaret` accepts it only if its
sha256 matches the one it carries; on Linux, `lazaret setup --build` builds it on your computer
instead, to verify it. The release binary is reproducible too: `make
release-binary` at a release's tag gives the same sha256 as the release's `SHA256SUMS`.

Create a machine and start it:

```
lazaret init my-first-machine      # a new machine, with its own copy of the base
lazaret start my-first-machine     # runs in this terminal and shows the guest log; Ctrl-C stops it
```

The start takes well under a second. Then, in another terminal:

```
lazaret attach my-first-machine    # tmux session 'main'; detach with Ctrl-b d
lazaret shell my-first-machine     # plain shell
lazaret stop my-first-machine      # power off
```

`lazaret --help` lists the commands.

## On macOS

Lazaret runs on Macs with Apple silicon the same way as on Linux: the same commands, machine
folders and files in `~/.cache/lazaret`, `~/.local/share/lazaret` and `~/.config/lazaret` (not
`~/Library`). What differs:

- The hypervisor is Apple's Virtualization framework. Only signed programs may use it, so
  `lazaret setup` keeps a signed copy of `lazaret`, `lazaret-vmm`, in `~/.cache/lazaret/runtime`
  (signed on your Mac with `codesign`, which comes with macOS) and runs machines through it.
  The copy follows `lazaret` when it changes.
- If a browser downloaded `lazaret`, macOS blocks it at first: `xattr -d com.apple.quarantine
  lazaret` lets it run. `curl` downloads don't need this.
- `lazaret setup --build` works only on Linux. To build the base image yourself on a Mac and
  check the download, run `make base` in a checkout: it builds in a throwaway Lazaret machine.
- Nested VMs (`nested = true`) need an M3 or newer and macOS 15 or newer.
- Firewall questions open in Lazaret's own window, no Python needed. Over SSH there is no
  window, as it would show on a screen nobody is looking at; `LAZARET_DIALOG=1` shows it anyway.
- Mac folders usually ignore case, so protected names match in any case and Unicode form:
  `.GIT/hooks` is protected like `.git/hooks`.
- Sockets of running machines go to `/tmp/lazaret-<uid>`, since macOS has no `XDG_RUNTIME_DIR`.

## Machines

A machine is a folder with its settings (`machine.toml`) and disks. Give `init` a name and the
machine lives in `~/.local/share/lazaret/machines/<name>/`; give it a path (`./vm`, `/data/vm`)
to put it anywhere else.

```
lazaret init my-first-machine --cpus 4 --memory-gb 8   # defaults: half the CPUs (up to 4), 2 GB
lazaret edit my-first-machine                          # open machine.toml in $EDITOR, then check it
lazaret edit my-first-machine --firewall               # the same for firewall.toml (see Network)
lazaret status my-first-machine                        # running or not, settings, firewall, disks
lazaret list                                           # all machines
lazaret attach my-first-machine [session]              # another tmux session than 'main'
lazaret reset my-first-machine                         # throw away installed packages, keep /home
lazaret clone my-first-machine ./experiment            # copy a stopped machine, disks included
lazaret resize my-first-machine home 64                # grow or shrink a disk; no size: list them
```

The default memory is 2 GB, or a quarter of the host's memory if that is less.

`clone` copies settings, firewall rules and disks (sparse, so only what is used), but not
changes held for review. The clone has the same maps; a folder syncs with one running machine
at a time.

Sizes, in `machine.toml` and on the command line, are numbers of GB (1024³ bytes): `2`, `1.5`,
`0.25`.

`lazaret start` can change settings for one run without touching `machine.toml`: `--cpus`,
`--memory-gb`, `--port` (repeatable; replaces the file's ports), `--no-ports`, `--nested`,
`--no-nested`, and `--map` (see [Synced folders](#synced-folders)). `status` shows a running
machine's settings for that run, and the flags it was started with.

```
lazaret start my-first-machine --cpus 8 --memory-gb 12 --port 3000
```

### Running something at every start

If the guest has an `~/.config/lazaret/boot` file, `lazaret start` runs it once the machine is
ready: synced folders are copied in, credentials and ports are set up. It runs as `user`
through the login shell, so it sees the same environment as a terminal, in a tmux session
called `boot`. A web server started there serves on its `--port` without anyone attaching;
`lazaret attach my-first-machine boot` shows its output. When the script ends, the session
stays with its last output until you close it. The file can be a script (executable, with
`#!`) or a plain list of commands.

```
mkdir -p ~/.config/lazaret                                 # inside the guest
printf 'cd ~/my-project && npm run dev\n' > ~/.config/lazaret/boot
```

### Docker

Docker isn't in the base, but it runs if you install it. The guest's kernel has no netfilter, so
Docker's own networking stays off and containers share the guest's network (`--network host`):

```
sudo apt-get update && sudo apt-get install -y docker.io
sudo mount -t cgroup2 none /sys/fs/cgroup
sudo -E dockerd --data-root /home/user/docker --bridge=none --iptables=false &
sudo docker run --rm --network host hello-world
```

Images come through the gateway, so the firewall asks about Docker Hub's domains the first time.
Programs in containers need the proxy settings to get out. This gives them to every container and
build:

```
sudo mkdir -p /root/.docker
sudo tee /root/.docker/config.json <<'EOF'
{"proxies": {"default": {"httpProxy": "http://127.0.0.1:3128",
  "httpsProxy": "http://127.0.0.1:3128", "noProxy": "localhost,127.0.0.1"}}}
EOF
```

`docker build` needs `--network host` too. Docker networks can't be created, so containers can't
find each other by name. Images live in `/home` and survive `lazaret reset`; the package and
`config.json` don't. To start the daemon with the machine, put the `mount` and `dockerd` lines in
the boot file ([above](#running-something-at-every-start)), without the `&`.

## Network

Each machine has a `firewall.toml` next to its `machine.toml`. It lists which domains the
guest may reach. Changes apply to new connections at once, even while the machine runs. If an edit
breaks the file, the last good rules stay in force and the `lazaret start` terminal says so.

```toml
default = "ask"        # domains with no rule: "ask", "allow" or "deny"
hours = 12             # how long an "a" or "d" answer lasts

[hosts]
"github.com" = "allow"                              # that domain only
"*.github.com" = "allow"                            # every domain under it, not github.com
"gist.github.com" = "deny"                          # the most specific rule wins
"example.org" = "allow until 2026-12-31 18:00 UTC"  # ignored after that time
"pypi.org" = "allow this run"                       # removed when the machine stops
```

For a domain with no rule, the `lazaret start` terminal asks, rings the bell, and shows the
number of waiting questions in its window title. The connection waits up to 15 seconds for one
key:

```
gateway: my-first-machine wants to reach deb.debian.org (15s, then denied)
         a allow 12h  A allow always  r allow this run  d deny 12h  D deny always  R deny this run
```

Every answer adds a line to `firewall.toml`, so the file shows everything you decided. `r` and
`R` write `"allow this run"` and `"deny this run"`, which are removed when the machine stops
(after a crash, at its next start).

For a program you trust that reaches many sites, tick "Same answer for every new domain until the
machine stops" in the window, then pick allow or deny for this run (the other buttons are off
while it is ticked). It adds `this-run = "allow"` (or `"deny"`) to the file, and every domain not
listed gets that answer, each still added as a "this run" line. It covers everything in the
machine, not just one program. Delete the line to be asked again; it is removed with the other
"this run" lines.

With no answer, the connection is refused and a 5-minute deny is added, marked `# no answer`.
Edit that line to decide the domain for good.

On a desktop the question also opens in a small window, and answering in either place closes
it. The window needs GTK 4 for Python (`python3-gi` and GTK 4's introspection data); without
it, Lazaret uses `zenity`. Buttons and keys count only after a second, and Enter or Space never
answer, so typing elsewhere can't answer by accident. `LAZARET_DIALOG=gtk` or `zenity` picks
one, `0` turns the window off. `lazaret check` shows which one you get. For window rules, the
window's app id is `org.lazaret.Question`. On macOS the window is Lazaret's own and needs
nothing else ([On macOS](#on-macos)).

<p align="center">
  <img src="doc/dialog.png" alt="Lazaret asking whether a machine may reach deb.debian.org"
       width="620">
</p>

<p align="center"><em>The same question as a window: one click, or one key.</em></p>

Questions never appear in `attach` or `shell`, where the guest could print a fake one. With
neither a terminal nor a window to ask in, domains with no rule are refused.

- New machines start with `default = "ask"` and commented-out rules for common package sources
  and GitHub. A machine without the file gets the same at its next start.
- Local and private addresses stay refused whatever the file says. Written as an address
  (`10.0.0.1`, `[::1]`) or as `localhost`, they are refused without asking.
- A TLS connection must ask the server for the domain it was allowed for (the name in the TLS
  ClientHello). This doesn't stop domain fronting: inside the encrypted connection a program can ask
  the same servers for another site, and a shared CDN may serve it. Lazaret doesn't break TLS open
  to check. Allowing a domain behind a large CDN can reach more than that domain, so allow what you
  trust.
- A machine made inside another machine starts with `default = "allow"`: the outer machine's
  gateway already decides each domain.
- Plain `http://` requests (apt uses them) pass one request per connection: the gateway sets
  the `Host` it checked, sends that request and its body, and drops anything sent after it, so
  a second request can't reach another site on the same server. Chunked uploads are refused.
- Plain TCP (ssh, databases) goes through the same gateway with a proxy command, and the same
  rules apply. For ssh, after `sudo apt install openssh-client netcat-openbsd`:
  `ssh -o ProxyCommand='nc -X connect -x 127.0.0.1:3128 %h %p' host`. Tools that can't use a
  proxy have no network at all; that is on purpose.

## Credentials

Normally an agent's login token lives inside the VM, where anything in the guest can read it
and send it to any site the firewall allows. With a credential binding, the guest gets only a
placeholder. Requests go to an endpoint on the gateway, which checks them, adds the real token
and passes them on to the one service it belongs to. The token stays on your computer.

```toml
# ~/.config/lazaret/secrets.toml ('lazaret edit --secrets'): a command that prints the secret
anthropic = "printenv LAZARET_ANTHROPIC_TOKEN"

# machine.toml
[credentials]
claude-code = "anthropic"
```

Lazaret then sets up the guest for Claude Code by itself. It keeps the token from being copied
out, not from being used while the machine runs: anything in the guest can send requests
through the endpoint, so the gateway limits what they may ask for and logs each one with its
token count. When the machine stops, it prints the totals for the run.
[doc/credentials.md](doc/credentials.md) has the setup step by step, what changes inside
Claude Code, and what the gateway refuses.

## Synced folders

A machine can keep host folders in sync with folders in the guest, both ways, file for file.
List them as maps in its `machine.toml`. The file `lazaret init` writes has a commented
reference with examples.

```toml
[maps.project]
host = "~/code/project"
guest = "~/project"     # in the guest, ~ is /home/user
start = true            # sync at every start; or: lazaret start my-first-machine --map project
```

A folder can also be synced for one run without a map in `machine.toml`, written as
`HOST:GUEST`, both sides always given, even when they are the same:

```
lazaret start my-first-machine --map ~/code/scratch:~/scratch
```

It is named `adhoc1`, `adhoc2` and so on, follows the same rules as other maps, and its held
changes can still be accepted after the run. Any `--map` means only the maps given; `--no-maps`
syncs none.

- At start, the host folder is copied into the guest; `attach` and `shell` wait until the copy
  is there. After that, changes on either side reach the other within a second or two. When
  the machine stops, the guest sends its last changes first. Guest folders made for a map are
  removed at the next start if still empty; folders that were already there stay.
- Deletes sync too: a file deleted in the guest is deleted on the host. A synced folder is a
  working copy; keep your real repository and backups elsewhere.
- If a file changed on both sides, the host's version stays and the guest's is saved next to it
  as `name.lazaret-conflict`.
- Symlinks are synced as symlinks and never followed. Lazaret never writes outside the host
  folder, but a guest symlink can point anywhere on the host, and your editor will follow it:
  opening `notes.txt -> ~/.bashrc` on the host edits `~/.bashrc`.
- **Protected paths** are files that host tools run code from by themselves, often without you
  running anything: git runs hooks and settings just because an editor ran `git status`, and your
  project folder is usually already trusted by your editor and Claude Code on the host. By default:
  `.git/config`, `.git/hooks` and `.git/commondir` (git), `.claude` and `.mcp.json` (Claude Code),
  `.vscode` and `.idea` (editors), `.envrc` and `mise.toml` (shell), `.pre-commit-config.yaml` and
  `lefthook.yml` (commit hooks). A pattern like `a/b/c` matches at any depth and protects `c`, file
  or folder, and everything in it; `a` and `b` can't be swapped for a link or a file that would
  point it somewhere else. Names match regardless of case and Unicode form (`.GIT/hooks` too), as
  macOS and other case-insensitive folders treat them as the same. Guest changes to protected paths
  are held, and the guest keeps its own version; deletes pass, they run nothing.
  `lazaret held my-first-machine` lists held changes,
  `lazaret accept my-first-machine project:.claude/settings.json` applies one (or a map, or all of
  them), and `lazaret drop my-first-machine` throws them away. Review before accepting all. To
  change the list for a map, set `protect-add = [...]` or `protect-remove = [...]`: the rest of the
  default still follows new versions. `protect = [...]` replaces the list, and `[]` protects
  nothing. Not covered: a bare repository the guest creates in a subfolder (`HEAD`, `objects/`,
  `config`). Whether git on the host uses its `config` depends on git's `safe.bareRepository`
  setting; set it to `explicit` to be sure.
- Lazaret refuses to sync your whole home folder, its own folders, maps that overlap, a folder
  another running machine syncs, and a guest path that is not empty.

## Disks and where things live

Every disk is a plain ext4 image file. The files are sparse: they take only the space that is
used, and space freed in the guest goes back to the host. A new machine's 32 GB disks take a few
MB.

`lazaret resize` changes the size of a stopped machine's system or home disk. Growing is quick.
Shrinking copies everything into a new, smaller disk, asks first, and checks there is room on
the host; until the copy is done and checked, the old disk stays as it was. Without a size, it
lists both disks with the space they use and the smallest size each can take. Either way a
short boot of the machine does the work, so the host never reads the disks itself.

| Disk | In the guest | Kept |
| --- | --- | --- |
| `base.ext4` | `/`, the read-only Debian base | until `lazaret reset` replaces it |
| `system.ext4` | `/`, a writable layer over the base (overlayfs): installed packages, edits outside `/home` | until `lazaret reset` |
| `home.ext4` | `/home/user` | always |
| `swap.img` | swap, as big as the memory by default | new at every start |
| `maps.ext4` | the guest's copy of the synced folders | new at every start |

Each machine has its own copy of the base, about 185 MB on disk, so a new machine takes about
200 MB in all. Rebuilding the base doesn't change existing machines; `lazaret reset` moves a
machine to the current one.

Memory is also used only as needed: the host gives the guest memory as it touches it, up to the
machine's memory setting, and gets it back when the machine stops.

On the host:

- **A machine folder** holds `machine.toml`, `firewall.toml`, the disks, the guest log
  (`serial.log`), and `held/` once folders are synced. It is a complete backup of the machine.
  Copy it while the machine is stopped, with a tool that keeps sparse files
  (`cp -a --sparse=always`, `rsync -aS`, `tar -S`; on macOS `cp -c`), or the 32 GB disks
  become 32 GB files.
- **Lazaret's files** (downloads, the base images, the hypervisor, kernel and initramfs) live
  in `~/.cache/lazaret`; set `LAZARET_CACHE` to move them. Removing them is safe: machines
  keep their own copy of their base, and `lazaret` gets the rest again when needed. The build
  environment is removed after each base build; set `LAZARET_KEEP_BUILDENV=1` to keep it
  while you work on the base scripts.
- **Running machines** keep their sockets and folder locks in `$XDG_RUNTIME_DIR/lazaret`, or
  in `/tmp/lazaret-<uid>` without it.

## What lazaret needs and does

- **To run machines:** Linux 6.8 or newer (Cloud Hypervisor needs it), `/dev/kvm` access and
  `curl`. On macOS: version 13 or newer on Apple silicon, `curl` and `codesign` (both come with
  macOS).
- **To build the base image yourself** (not needed, `lazaret` downloads it; on a Mac `make
  base` does it in a Lazaret machine): `bash`, `tar`, `sha256sum`, `unshare` from util-linux
  2.38 or newer, and `newuidmap`/`newgidmap` with a subordinate uid/gid range for your user. No
  root needed. `lazaret check` tests all of this.
- **To build `lazaret`:** [rustup](https://rustup.rs) and the `x86_64-unknown-linux-musl`
  target (`aarch64-unknown-linux-musl` on a Mac, plus Xcode's command line tools).
  `lazaret-init`, which runs inside the guest, is built for it and embedded in `lazaret`, so
  the two always match.
- **Downloads** (listed with their sha256 in
  [`crates/lazaret/src/downloads.txt`](crates/lazaret/src/downloads.txt)):
  Cloud Hypervisor (Linux only), its prebuilt guest kernel for x86_64 or arm64, and the base
  image from this project's GitHub releases. To build the base, also the official Debian
  rootfs, used as a build environment.
- **The base** is built with Debian's own tools inside that build environment (a rootless user
  namespace), from a pinned Debian snapshot, and checked against the sha256 `lazaret` carries,
  whether downloaded or built. Nothing is installed on your system.

## Known issues

- **Ubuntu 24.04 and newer** block the rootless user namespaces that building the base uses
  (only needed to build it yourself). `lazaret check` detects this and shows the fix.

## Plans

Roughly in this order, and changed by what real use asks for:

- Linux on arm64 hosts (the guest side already runs on arm64).
- Windows, most likely through WSL 2, which can give its Linux KVM (nested virtualization).
- Copies of the downloads (hypervisor, kernel, Debian rootfs) in this project's releases, so
  `lazaret` doesn't depend on other projects keeping their files.
- Our own kernel: smaller, with EROFS for the base and Landlock.
- Credentials for more services than Claude Code, when someone needs them.

What changed in each release is in [CHANGELOG.md](CHANGELOG.md).

## Development

From a clone (see [Try it](#try-it)), `make build` builds `lazaret` into `target/release/`
(it uses the pinned toolchain), checks this computer and runs `lazaret setup`; `make check`
builds it and runs `lazaret check`. `make` lists the targets.

`make test` runs what CI would: formatting, clippy for the host and the guest target, unit
tests, and checks of the scripts (with shellcheck, if installed).

`make release-binary` makes the build that releases ship, for the platform it runs on, with
paths remapped so the same source gives the same bytes on every machine of that kind. On Linux
it is linked against glibc 2.28 with cargo-zigbuild and a pinned Zig
([`scripts/release-tools.txt`](scripts/release-tools.txt)), and needs `xz` and `objdump`
(binutils). On a Mac it is built for macOS 13 and newer. It prints the sha256, so you can check
a released binary by building its tag, and writes the third-party license notices that go with
the binary (cargo-about).

The base image is pinned: `lazaret` builds or downloads it, and accepts it only if its sha256
matches `crates/lazaret/src/build/base-amd64.sha256` (`base-arm64.sha256` on arm64). After
changing the base scripts in `crates/lazaret/src/build/`, `make base` builds the new base,
accepts it and prints its sha256 and where it is; put that hash in the pin file and run `make
build`. Until then, `lazaret` uses the new base only with `LAZARET_UNPINNED_BASE=1` set. `make
base TWICE=1` builds it twice and checks both give the same sha256. On a Mac, `make base` runs
the build in a throwaway Lazaret machine that may reach only Debian's servers.

To report a security problem, see [SECURITY.md](SECURITY.md).

## Layout

| Path | What |
| --- | --- |
| `crates/lazaret-init` | PID 1 inside the guest (static musl binary) |
| `crates/lazaret-proto` | Messages between host and guest |
| `crates/lazaret` | The `lazaret` command: machines, start, attach, output filter; builds init into itself (`build.rs`) and embeds the base build scripts (`src/build/`); on macOS also the hypervisor (`vz.rs`) and the question window |
| `crates/lazaret-sync` | Folder sync, the same engine on host and guest |
| `crates/lazaret-gateway` | Host side of the guest's network (HTTP proxy) |
| `scripts/` | Developer tooling used by the `Makefile` (tests, cleaning) |
| `doc/` | More documentation (credentials), the logo and a screenshot |

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
