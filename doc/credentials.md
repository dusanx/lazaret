# Credentials

An agent needs a token to reach its model. Normally that token lives inside the VM, and
anything in the guest can read it, send it to any site the firewall allows, and keep using it
from anywhere for as long as it is valid.

With a credential binding, the guest never gets the token. It gets a placeholder,
`lazaret-NAME-placeholder`, and sends its requests to an endpoint on Lazaret's gateway. The
gateway checks each request, puts the real token in, and passes it on to the one service the
token belongs to. The token stays on your computer.

## What it protects, and what it doesn't

- It protects the token. Nothing in the guest can copy it out and use it elsewhere, or after
  the machine is gone.
- It doesn't stop use of the token while the machine runs. Any program in the guest can send
  requests through the endpoint and spend your subscription or credit. The gateway limits
  what requests may ask for (below), not who sends them, and logs every one.
- It doesn't remove tokens that are already in the guest. If you ever logged in inside a
  machine (`/login` in Claude Code), that token is still on its disk. Log those sessions out
  in your account settings, or use a new machine.
- It doesn't stop a synced folder from bringing tokens in. A project with its own Claude
  config folder (`CLAUDE_CONFIG_DIR`, or a `.claude` folder holding a `.credentials.json`)
  copies that file into the guest at every start.

## Setting it up

**1. Tell Lazaret how to get the secret.** `lazaret edit --secrets` opens
`~/.config/lazaret/secrets.toml`, creating it the first time with examples. Each line names a
secret and a command that prints it:

```toml
anthropic = "printenv LAZARET_ANTHROPIC_TOKEN"     # from an environment variable
anthropic = "cat ~/.config/lazaret/anthropic-token"
anthropic = "pass show anthropic/setup-token"      # any password manager with a command
anthropic = "echo sk-ant-oat01-..."                # the token itself
```

(One line per secret; these are alternatives.) The command runs on your computer when a
machine that uses the secret starts. If it fails or prints nothing, the machine doesn't
start. A password prompt (pass, gpg) works, since the command gets the terminal.

The file runs commands on your computer, so Lazaret refuses it if others can read or change
it, and no synced folder may include `~/.config/lazaret`. Secrets never go in the machine
folder, which is meant to be copied around as a backup.

If you also run Claude Code on your computer itself, don't export `CLAUDE_CODE_OAUTH_TOKEN`
there: your own sessions would then use that token instead of your login, without your
claude.ai connectors. Use a variable with another name, or a file.

**2. Turn it on for a machine.** In its `machine.toml`:

```toml
[credentials]
claude-code = "anthropic"    # the service's recipe = a secret from secrets.toml
```

A table must come after the plain settings, so put it at the end, or uncomment the example
that new machines have. To cap how often the guest may use the token (off by default, since
a cap can get in the way of normal work), add this near the top, before any `[table]`:

```toml
credential-requests-per-minute = 60
```

**3. Start the machine.** `lazaret start` says which credentials it bound, and the gateway logs
every request, refusals included, with the tokens used. When the machine stops it prints the
totals for the run. To turn binding off, remove the lines and start again: nothing is left
behind in the guest.

## Claude Code

1. Get a token for Lazaret: run `claude setup-token` wherever Claude Code is installed (inside
   a Lazaret machine works). It prints a token for your subscription that lasts a year. Unlike
   a `/login`, it can't load your claude.ai connectors (Gmail, Drive and so on) or start
   Remote Control sessions, which is what a sandbox wants.
2. Put it in `secrets.toml` (step 1 above) and `claude-code = "anthropic"` in the machine's
   `[credentials]`.
3. Use a machine where `/login` never ran, or log the old sessions out first (see above). Also
   remove `ANTHROPIC_API_KEY` and `ANTHROPIC_AUTH_TOKEN` from the guest (`~/.zshenv`,
   `~/.bashrc` and the like): Claude Code prefers them to the placeholder, and the gateway
   refuses a request that brings its own key, so every request would fail with 403.
4. Start the machine and run `claude`. Its `/status` shows `Auth token: CLAUDE_CODE_OAUTH_TOKEN`
   and the base URL `http://127.0.0.1:3128/claude-code`.

You don't set anything in the guest. At every start, Lazaret gives it:

- `ANTHROPIC_BASE_URL=http://127.0.0.1:3128/claude-code` and
  `CLAUDE_CODE_OAUTH_TOKEN=lazaret-anthropic-placeholder` in every session;
- `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`: without it Claude Code also talks to
  api.anthropic.com directly, past the endpoint, for account and settings calls;
- `/etc/claude-code/managed-settings.json` with `"skipWebFetchPreflight": true`, for that boot
  only: otherwise WebFetch first asks api.anthropic.com directly whether a domain is safe;
- `~/.claude.json` with `"hasCompletedOnboarding": true`, only if the file doesn't exist yet:
  otherwise the first interactive start checks api.anthropic.com directly and stops.

What changes for you:

- The first start uses Sonnet, since your account's default model comes from those direct
  calls. Pick another once with `/model` (Opus, Fable) and it stays your choice from then on;
  `--model` and your own settings work as usual.
- Features that need the direct calls are off: `/remote-control`, `/ultrareview`, artifacts
  and a few others (`/status` lists them). Organization-managed settings aren't fetched.
- claude.ai connectors aren't there.
- WebFetch downloads pages through the gateway, so the firewall asks about each new domain.
  WebSearch works as before.
- An interactive start tries downloads.claude.ai and github.com once. They carry no token;
  allow or deny them like any other domain.
- If `~/.claude.json` already existed without the onboarding line (say, from an earlier
  `claude -p`), the first interactive start says "Unable to connect to Anthropic services".
  Add `"hasCompletedOnboarding": true` to that file.

API keys (`x-api-key`) aren't supported yet; the recipe is for `claude setup-token` tokens.

What the gateway lets through to api.anthropic.com:

- Only `POST /v1/messages`, `POST /v1/messages/count_tokens` and `GET /v1/models` (with or
  without a model name). Files, batches and everything else are refused.
- Only plain paths: names of letters, digits, `-`, `_`, `.` and `~`. A path with `..` or `.`,
  an empty part (`//`), a `%` escape or any other character is refused, so it can't be read
  one way by the gateway and another way by the server.
- No request that makes Anthropic's servers fetch a URL themselves, which would carry data
  out without the gateway ever seeing the domain. Where a request can ask for that, only
  known types pass:
  - Tools: Claude Code's own tools, and `web_search` (its WebSearch; the queries go to
    Anthropic's search provider, not to a site the guest picks). Any other tool type is
    refused: `web_fetch`, MCP toolsets, code execution, and server tools added later.
  - Image and document sources: `base64`, `text` and `content`, as Claude Code sends local
    files. A `url` source, a `file` source and anything new are refused, in messages, tool
    results and documents alike.
  - The `mcp_servers` field is refused. Other top-level fields aren't checked, so a future
    option that makes the servers fetch something would pass until the recipe refuses it.

  Claude Code works within this: its WebFetch runs in the guest, and local images go as
  base64. A newer Claude Code that sends a type not on these lists has its requests refused,
  with the type in the start terminal's log line, until the recipe adds it.

## How the gateway decides

For every service:

- The token goes into one header only (for Claude Code, `Authorization: Bearer`), and only
  when the guest sent exactly the placeholder there. Another value there, or another
  credential header (`x-api-key`), means the guest brought its own key: refused.
- Nothing else is replaced. The placeholder in the body (a pasted `lazaret start` log, say)
  or sent to any other site is just text. In another header or the URL it is refused, since
  no client puts it there unless it is probing.
- The service's domain can't be reached directly while it is bound, whatever
  `firewall.toml` says. Otherwise the guest could talk to it with a key of its own.
- Answers are asked for uncompressed, and the real token is removed from them as a backstop.
  The log says if that ever happened.
- Bodies must have a length, at most 32 MB, and be JSON the gateway can check where the
  recipe reads them (no repeated keys, no compression).

## Machines inside machines

A machine inside a machine can bind the same credential. Its secret command prints the outer
machine's placeholder (`printenv CLAUDE_CODE_OAUTH_TOKEN`), its gateway checks requests and
passes them, placeholder and all, to the outer machine's endpoint, and only the outermost
gateway puts the real token in.

## Other services

Recipes are built into Lazaret for now, and Claude Code is the only one. The mechanism is
general (a domain, a header, what to let through, what the guest needs), so more can follow.
