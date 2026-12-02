# inboxd

A local-first messaging runtime with encrypted search and authenticated direct writes.

CLI and MCP share `message.search` with explicit local, remote, and refresh modes.
Messages returned by account reads are saved to the encrypted index; full-history
collection remains a separate action. See [shared search and work status](docs/20-search-foundation.md).

- **Local search:** SQLCipher-encrypted message index with Korean and mixed-language search.
- **Honest results:** retrieval includes coverage and limits, distinguishing “no matches” from “not collected.”
- **Authenticated writes:** CLI and delegated MCP clients send directly through one durable path. Uncertain sends are never automatically retried.
- **Shared runtime:** a Rust core and TypeScript edges expose one daemon through TUI, CLI and MCP clients over a Unix-domain socket.

## Status

Kakao personal account transport is separate from the measurement-gated local
reader and official template sender. It supports text sends without automatic
retry, no replies, and a bounded first page of history with explicit coverage
limits. Existing personal sessions were reused in the recorded live test; fresh
QR/phone-code authentication is a separate path.

## Build and test

The current local workflow targets macOS with Bun, Rust (see `rust-toolchain.toml`), and Homebrew SQLCipher installed.

```sh
brew install sqlcipher
bun install --frozen-lockfile
bun run build:native
bun run build:product
bun run test
bun run lint
bun run check:boundaries
cargo test --workspace --locked
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

The 100k-message benchmark is opt-in and is not run by the default test suite:

```sh
cargo test --locked --release -p inboxd-storage \
  --test performance_100k -- --ignored --nocapture
```

See the [evidence ledger](docs/07-evidence-ledger.md) for recorded validation and its limits.

## Run

Install with `bun run install:local`. Run `inboxd` to open the terminal workspace or `inboxd --help` to list CLI commands.
Use `inboxd connect` to set up an account or reconnect it.

```sh
inboxd connect
inboxd connect telegram
inboxd connect slack
inboxd connect kakao
```

- Telegram: scan the QR in the opened browser with Telegram → Settings → Devices.
  An already authenticated session resumes without another scan.
- Slack: choose a saved account to verify or reauthenticate, or add another
  account. Users in the same workspace are saved separately. The self chat is
  verified automatically, then the CLI can list the account's conversations. No
  room, token or channel ID entry. Login imports use `agent-messenger`, which
  may request macOS Keychain access. To import another user in the same workspace,
  check that the imported session belongs to the desired user; the importer
  prioritizes desktop sessions and returns one user per workspace per import.
  Already logged in? Choose the session import action; the login window opens
  only when explicitly requested.
- KakaoTalk: resume the personal session, or follow the installed
  `agent-messenger` secondary-device login and phone-code prompt. No chat selection
  is required: after connection, the CLI can list all chats returned by the account.
  The self chat is checked automatically to verify reading; it does not limit the
  visible chat list. Full-history collection remains a separate action. Device
  replacement is never forced by Inboxd.

The developer installer supplies Telegram application credentials from local
configuration. Users do not register Slack/Kakao developer apps. The fallback
Slack/Kakao login helper currently requires `agent-messenger` on PATH.

Connections are saved one at a time in owner-only configuration; a successful
change restarts the daemon. Cancelling an unchanged connection menu keeps the
current daemon. Start it explicitly with `inboxd daemon start`. Use
`inboxd account list` to list conversations and `inboxd mcp` to run the MCP
stdio server with local owner authority.

## Slack from Claude Code or a shell

Run these commands with Claude Code’s Bash tool. They use the selected connected
account and print JSON. Start with `inboxd daemon start` and `inboxd slack accounts`.
Use an account name from that output and a Slack channel or DM ID.

```sh
inboxd slack api "$ACCOUNT" auth.test
inboxd slack api "$ACCOUNT" conversations.list '{"limit":10,"types":"public_channel,private_channel,im,mpim"}'
inboxd slack upload "$ACCOUNT" "$CHANNEL" "./report.pdf" "$REQUEST_ID"
inboxd slack api "$ACCOUNT" chat.postMessage '{"channel":"C123","text":"See the report","thread_ts":"1234.5678"}' --json
inboxd slack api "$ACCOUNT" reactions.add '{"channel":"C123","name":"eyes","timestamp":"1234.5678"}'
```

`slack upload` accepts a regular file of 1 byte to 100 MiB. For automation,
generate a request ID once with `uuidgen` and reuse it for that upload. Omit the
ID for a one-off command. The result includes the request ID and delivery state.

`slack api ACCOUNT METHOD [JSON] [--get|--json]` accepts Slack Web API method names
and an object of arguments. It defaults to form-encoded POST. Pass `--get` for
query parameters or `--json` for a JSON POST body. Slack applies the selected
account’s permissions, token type, and workspace plan. The CLI prints Slack’s
JSON response and returns a nonzero exit code on failure. Pass Slack’s
`response_metadata.next_cursor` as `cursor` to request another page of a collection. Raw API mutations execute once per invocation.
If the connection drops after a mutation, check the workspace before repeating it.
See the [Slack method directory](https://docs.slack.dev/reference/methods/).

## Safety boundaries

A transport acknowledgement means **Sent**, not **Verified**. Verification requires independent matching read-back evidence. Interrupted or ambiguous sends remain **Uncertain**, without automatic retries.

Sending requires an authenticated local owner credential. There is no per-message
approval. Request IDs and encrypted send records survive daemon restarts;
`send.status` recovers outcomes without retransmission. These controls do not
protect against a process with the same user's unrestricted shell, file, or Keychain access.

## Documentation

- [Product and safety contract](docs/03-proposal.md)
- [Roadmap and remaining live gates](docs/04-roadmap.md)
- [Architecture](docs/06-architecture.md)
- [Evidence and limitations](docs/07-evidence-ledger.md)

## License

[MIT](LICENSE). Third-party dependencies retain their respective licenses.

## Slack transport

Configured Slack accounts use one Rust `inboxd-slack-native` process each for
persistent HTTP and real-time WebSocket connections. Credential maintenance reuses
an on-demand helper that exits after its operation. Telegram and Kakao connections
remain enabled through their existing workers. See the [connected memory comparison
and migration evidence](docs/2026-11-03-slack-native-migration.md).
