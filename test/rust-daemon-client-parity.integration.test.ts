import { afterEach, describe, expect, test } from "bun:test";

import { createUdsCliHandlers, runCli } from "../packages/cli/src/index.ts";
import { connectUdsTransport } from "../packages/cli/src/transport.ts";
import { createAgentProtocolRequester, createToolHandlers } from "../packages/mcp/src/index.ts";
import { ReconnectingProtocolClient } from "../packages/protocol/src/index.ts";
import {
  FIXTURE_CHAT,
  FIXTURE_INTERVAL,
  RawUdsConnection,
  RustDaemonHarness,
} from "./helpers/rust-daemon-harness.ts";

const harnesses: RustDaemonHarness[] = [];
const clients: Array<{ stop(): void }> = [];
const describeWithRustDaemon = process.env.INBOXD_DAEMON_BIN ? describe : describe.skip;
const testWithConfiguredWorkers = process.env.INBOXD_DAEMON_BIN && process.env.INBOXD_FAKE_WORKER_BIN ? test : test.skip;

const SLACK_RESOURCE = { v: 1 as const, kind: "chat" as const, platform: "slack", account: "work", chat_id: "C0123" };
const TELEGRAM_RESOURCE = { v: 1 as const, kind: "chat" as const, platform: "telegram", account: "personal", chat_id: "telegram:chat:42" };
const KAKAO_LOCAL_RESOURCE = { v: 1 as const, kind: "chat" as const, platform: "kakao", account: "stable:personal", chat_id: "stable:friends" };
const KAKAO_OFFICIAL_RESOURCE = { v: 1 as const, kind: "destination" as const, platform: "kakao", account: "official", destination_id: "recipient-uuid" };
const CONFIGURED_PROVIDERS = [
  { kind: "slack", binding_id: "slack-work-C0123", account: "work", chat_id: "C0123", team_id: "T0123", bot_token: "xoxb-synthetic" },
  { kind: "telegram", binding_id: "telegram-personal-42", account: "personal", chat_id: "telegram:chat:42", self_user_id: "7", api_id: 12345, api_hash: "0123456789abcdef0123456789abcdef" },
  { kind: "kakao_local", binding_id: "kakao-local-friends", account: "stable:personal", chat_id: "stable:friends", measurement: null, max_measurement_age: 300, transport_account_id: "transport-account", transport_chat_id: "transport-chat" },
  {
    kind: "kakao_official",
    binding_id: "kakao-official-recipient",
    account: "official",
    destination_id: "recipient-uuid",
    template_ids: ["template-1"],
    talk_message_consent: "granted",
    friends_message_permission: "granted",
    observed_at: 1_726_650_000,
    auth_observation: { source: "kakao_access_token_info", state: "authenticated", observed_at: 1_726_650_000 },
    auth_max_age_seconds: 300,
    access_token: "kakao-synthetic-token",
  },
] as const;

afterEach(async () => {
  while (clients.length > 0) clients.pop()?.stop();
  while (harnesses.length > 0) await harnesses.pop()!.dispose();
});

async function fixture(seed = false): Promise<RustDaemonHarness> {
  const harness = new RustDaemonHarness();
  harnesses.push(harness);
  if (seed) harness.seed();
  await harness.start();
  return harness;
}

function request(id: string, method: string, params: Record<string, unknown>) {
  return { type: "request", id, method, params };
}

function chat(resource: typeof SLACK_RESOURCE | typeof TELEGRAM_RESOURCE | typeof KAKAO_LOCAL_RESOURCE) {
  return { platform: resource.platform, account: resource.account, chat_id: resource.chat_id };
}

describeWithRustDaemon("release Rust daemon UDS parity", () => {
  test("handles fragmented UTF-8, all roles, correlated batches, malformed frames, and the 64 KiB ceiling", async () => {
    const harness = await fixture();

    for (const role of ["reader", "agent", "mcp", "approver", "sender"] as const) {
      const connection = await RawUdsConnection.connect(harness.socketPath);
      const response = await connection.request(`hello-${role}`, "system.hello", {
        role,
        ...(role === "approver" ? { approver_token: harness.token() } : {}),
        ...(role === "sender" ? { sender_token: harness.token() } : {}),
      });
      expect(response).toMatchObject({ id: `hello-${role}`, method: "system.hello", ok: true, result: { protocol: "inboxd", ready: true } });
      connection.close();
    }

    const fragmented = await RawUdsConnection.connect(harness.socketPath);
    const hello = Buffer.from(`${JSON.stringify(request("fragmented", "system.hello", { role: "reader", label: "한🙂" }))}\n`);
    const split = hello.indexOf(Buffer.from("한")) + 1;
    fragmented.sendBytes(hello.subarray(0, split));
    fragmented.sendBytes(hello.subarray(split));
    expect(await fragmented.nextJson()).toMatchObject({ id: "fragmented", method: "system.hello", ok: true });

    fragmented.sendBytes(Buffer.from(
      `${JSON.stringify(request("status", "system.status", {}))}\n${JSON.stringify(request("ping", "system.ping", {}))}\n`,
    ));
    const correlated = new Map([await fragmented.nextJson(), await fragmented.nextJson()].map((frame) => [frame!.id, frame]));
    expect(correlated.get("status")).toMatchObject({ method: "system.status", ok: true });
    expect(correlated.get("ping")).toMatchObject({ method: "system.ping", ok: true });
    fragmented.close();

    for (const bytes of [Buffer.from("not-json\n"), Buffer.alloc(65_537, 0x78)]) {
      const invalid = await RawUdsConnection.connect(harness.socketPath);
      invalid.sendBytes(bytes);
      expect(await invalid.nextJson()).toMatchObject({ type: "response", ok: false, error: { code: "BAD_REQUEST" } });
      expect(await invalid.nextLine()).toBeNull();
    }

    const survivor = await RawUdsConnection.connect(harness.socketPath);
    await survivor.request("hello", "system.hello", { role: "reader" });
    expect(await survivor.request("still-alive", "system.ping", {})).toMatchObject({ ok: true, result: { pong: true } });
    survivor.close();
  });

  test("serves frozen reads and rejects retired approval execution without creating an intent", async () => {
    const harness = await fixture(true);
    const reader = new ReconnectingProtocolClient({ role: "reader", connect: () => connectUdsTransport(harness.socketPath) });
    clients.push(reader);
    await reader.start([]);

    expect(await reader.request("system.ping", {})).toEqual({ pong: true });
    expect(await reader.request("system.status", {})).toMatchObject({ ready: true, owner: "daemon" });
    expect(await reader.request("chat.list", {})).toMatchObject({ chats: [{ ...FIXTURE_CHAT }] });
    expect(await reader.request("message.inbox", { chat: FIXTURE_CHAT, interval: FIXTURE_INTERVAL })).toMatchObject({
      messages: [{ msg_id: "m1" }, { msg_id: "m2" }],
      coverage: { gaps: [], limits: [] },
    });
    expect(await reader.request("message.recent", { chats: [FIXTURE_CHAT], interval: FIXTURE_INTERVAL })).toMatchObject({
      messages: [{ msg_id: "m2" }, { msg_id: "m1" }],
      identities: [{ status: "known", self_id: "self" }],
      unread: [{ status: "known", count: 1 }],
    });
    expect(await reader.request("message.evidence", { chats: [FIXTURE_CHAT], interval: FIXTURE_INTERVAL })).toMatchObject({
      evidence: [{ message: { msg_id: "m2" } }, { message: { msg_id: "m1" } }],
    });
    expect(await reader.request("message.get", { chat: FIXTURE_CHAT, msg_id: "m1" })).toMatchObject({ message: { body: "fixture first" } });
    expect(await reader.request("message.search", { chat: FIXTURE_CHAT, interval: FIXTURE_INTERVAL, query: "needle" })).toMatchObject({ messages: [{ msg_id: "m2" }] });
    expect(await reader.request("sync.status", {})).toMatchObject({ state: "idle", receiving_state: "idle", accounts: [], work: { active: 0 } });
    expect(await reader.request("auth.status", {})).toEqual({ authenticated: false });
    expect(await reader.request("send.status", { id: "missing" })).toEqual({ state: "missing" });
    expect(await reader.request("capability.list", {})).toEqual({ v: 1, resources: [] });

    const subscriber = await RawUdsConnection.connect(harness.socketPath);
    await subscriber.request("sub-hello", "system.hello", { role: "reader" });
    expect(await subscriber.request("sub-safety", "subscribe", { topics: ["safety.intent.changed"] })).toMatchObject({
      result: { subscribed: ["safety.intent.changed"] },
    });

    const agent = new ReconnectingProtocolClient({ role: "agent", connect: () => connectUdsTransport(harness.socketPath) });
    clients.push(agent);
    await agent.start([]);
    await expect(agent.request("message.send", { request_id: "untrusted-request-1234", chat: FIXTURE_CHAT, body: "must not send" })).rejects.toThrow();
    await expect(subscriber.nextJson(150)).rejects.toThrow(/timed out/i);
    expect(await subscriber.request("sub-replace", "subscribe", { topics: ["coverage.changed"] })).toMatchObject({
      result: { subscribed: ["coverage.changed"] },
    });
    const approver = new ReconnectingProtocolClient({
      role: "approver", isTTY: () => true, approverToken: harness.token(),
      connect: () => connectUdsTransport(harness.socketPath),
    });
    clients.push(approver);
    await approver.start([]);
    expect(await approver.request("safety.intent.listPending", {})).toMatchObject({ intents: [] });
    await expect(approver.request("sync.backfill", { ...FIXTURE_CHAT, ...FIXTURE_INTERVAL })).rejects.toThrow(/unavailable/i);

    const raw = await RawUdsConnection.connect(harness.socketPath);
    await raw.request("raw-hello", "system.hello", { role: "reader" });
    for (const method of ["safety.intent.create", "safety.intent.claimApprovalCode", "safety.intent.approve", "account.send"]) {
      expect(await raw.request(method, method, {})).toMatchObject({ ok: false });
    }
    for (const method of ["settings.get", "settings.update"]) {
      expect(await raw.request(method, method, {})).toMatchObject({ method, ok: false, error: { code: "UNSUPPORTED" } });
    }
    raw.close();
    subscriber.close();
  });

  test("real CLI and MCP consumers use the injected Rust lifecycle without a launcher cutover", async () => {
    const harness = await fixture(true);

    const cli = createUdsCliHandlers({ socketPath: harness.socketPath, role: "reader" });
    clients.push(cli);
    const output: string[] = [];
    expect(await runCli(["daemon", "status"], { handlers: cli, write: (line) => output.push(line) })).toMatchObject({ ready: true, owner: "daemon" });
    expect(await runCli(["message", "recent", JSON.stringify({ chats: [FIXTURE_CHAT], interval: FIXTURE_INTERVAL })], {
      handlers: cli,
      write: (line) => output.push(line),
    })).toMatchObject({ messages: [{ msg_id: "m2" }, { msg_id: "m1" }] });
    expect(output.every((line) => !line.includes(harness.databasePath))).toBeTrue();

    const requester = createAgentProtocolRequester(() => connectUdsTransport(harness.socketPath));
    clients.push(requester);
    const tools = createToolHandlers(requester);
    expect(await tools.inbox_list({ chat: FIXTURE_CHAT, interval: FIXTURE_INTERVAL })).toMatchObject({ messages: [{ msg_id: "m1" }, { msg_id: "m2" }] });
    expect(await tools.inbox_search({ chat: FIXTURE_CHAT, interval: FIXTURE_INTERVAL, query: "needle" })).toMatchObject({ messages: [{ msg_id: "m2" }] });
    expect(await tools.inbox_recent({ chats: [FIXTURE_CHAT], interval: FIXTURE_INTERVAL })).toMatchObject({ messages: [{ msg_id: "m2" }, { msg_id: "m1" }] });
    expect(await tools.inbox_evidence({ chats: [FIXTURE_CHAT], interval: FIXTURE_INTERVAL })).toMatchObject({ evidence: [{ message: { msg_id: "m2" } }, { message: { msg_id: "m1" } }] });

  });

  testWithConfiguredWorkers("CLI and delegated MCP share the same durable direct-send identity", async () => {
    const harness = new RustDaemonHarness({ providers: [CONFIGURED_PROVIDERS[0]], fixedWorkerBinary: process.env.INBOXD_FAKE_WORKER_BIN! });
    harnesses.push(harness);
    await harness.start();
    const cli = createUdsCliHandlers({ socketPath: harness.socketPath, role: "sender" });
    clients.push(cli);
    const requester = createAgentProtocolRequester(() => connectUdsTransport(harness.socketPath), harness.token());
    clients.push(requester);
    const tools = createToolHandlers(requester);
    const payload = { request_id: crypto.randomUUID(), chat: chat(SLACK_RESOURCE), body: "one shared send" };
    const sent = await runCli(["message", "send", JSON.stringify(payload)], { handlers: cli, write: () => {} });
    expect(["Sent", "Verified"]).toContain(sent.state as string);
    expect(await tools.message_send(payload)).toEqual(sent);
    expect(await tools.send_status({ id: payload.request_id })).toEqual(sent);
    await expect(tools.message_send({ ...payload, body: "different content" })).rejects.toThrow();
  });

  testWithConfiguredWorkers("configured release daemon authenticates four fixed workers", async () => {
    const harness = new RustDaemonHarness({
      providers: CONFIGURED_PROVIDERS,
      fixedWorkerBinary: process.env.INBOXD_FAKE_WORKER_BIN!,
    });
    harnesses.push(harness);
    await harness.start();
    harness.assertFixedWorkersAreRegularOwnerExecutables();

    const observer = new ReconnectingProtocolClient({
      role: "approver",
      isTTY: () => true,
      approverToken: harness.token(),
      connect: () => connectUdsTransport(harness.socketPath),
    });
    clients.push(observer);
    await observer.start([]);
    const listed = await observer.request("capability.list", { refresh: true });
    expect((listed.resources as Array<Record<string, any>>).map(({ resource, auth }) => ({ resource, auth: auth.state }))).toEqual([
      { resource: KAKAO_LOCAL_RESOURCE, auth: "authenticated" },
      { resource: KAKAO_OFFICIAL_RESOURCE, auth: "authenticated" },
      { resource: SLACK_RESOURCE, auth: "authenticated" },
      { resource: TELEGRAM_RESOURCE, auth: "authenticated" },
    ]);

    const transmitted: Record<string, any>[] = [];
  });

});
