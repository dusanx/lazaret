# Changes

## Unreleased

- More protected paths by default: besides `.git/config` and `.git/hooks`, guest changes to
  `.claude`, `.mcp.json`, `.vscode`, `.idea`, `.envrc`, `mise.toml`, `.pre-commit-config.yaml`
  and `lefthook.yml` are now held for review. Host tools run code from these by themselves, and
  your project folder is usually already trusted on the host. `protect = [...]` in a map
  replaces the list. This applies to existing maps too, unless they set `protect` themselves.
- `.git/commondir` is protected by default: git reads its config and hooks from the folder it
  names, so a guest could have run a command on the host through it. If a map sets `protect`
  itself, add `.git/commondir` to it, or use `protect-add` instead so new defaults reach it.
- `protect-add` and `protect-remove` in a map add to or take from the default list, so the
  rest of it still follows new versions. `machine.toml` no longer copies the list into its
  comments, where it would go stale.
- `lazaret start` lists each synced folder with the paths it protects.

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
