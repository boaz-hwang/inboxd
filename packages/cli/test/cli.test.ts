import { afterEach, describe, expect, test } from "bun:test";
import type { JsonObject, ProtocolMessage, ProtocolTransport } from "../../protocol/src/index.ts";
import {
  ApproverTTYRequiredError,
  CliProtocolError,
  UdsTransportError,
  createCliHandlers,
  runCli,
} from "../src/index.ts";
import type { CliHandlers } from "../src/index.ts";

class FakeTransport implements ProtocolTransport {
  readonly sent: ProtocolMessage[] = [];
  private messageListener: ((message: ProtocolMessage) => void) | undefined;
  private closeListener: (() => void) | undefined;
  closed = false;

  send(message: ProtocolMessage): void { this.sent.push(message); }
  onMessage(listener: (message: ProtocolMessage) => void): () => void {
    this.messageListener = listener;
    return () => { this.messageListener = undefined; };
  }
  onClose(listener: () => void): () => void {
    this.closeListener = listener;
    return () => { this.closeListener = undefined; };
  }
  close(): void { this.closed = true; this.closeListener?.(); }
  respond(request: ProtocolMessage, result: JsonObject = {}): void {
    if (request.type !== "request") throw new TypeError("only requests can receive responses");
    this.messageListener?.({ type: "response", id: request.id, method: request.method, ok: true, result });
  }
  fail(request: ProtocolMessage, code = "DAEMON_ERROR", message = "daemon refused request"): void {
    if (request.type !== "request") throw new TypeError("only requests can receive responses");
    this.messageListener?.({ type: "response", id: request.id, method: request.method, ok: false, error: { code, message } });
  }
}

const clients: ReturnType<typeof createCliHandlers>[] = [];
afterEach(() => { for (const client of clients.splice(0)) client.stop(); });

async function ready(transport: FakeTransport): Promise<void> {
  for (let index = 0; index < 8 && transport.sent.length < 1; index += 1) await Promise.resolve();
  transport.respond(transport.sent[0]!);
  for (let index = 0; index < 8 && transport.sent.length < 2; index += 1) await Promise.resolve();
  transport.respond(transport.sent[1]!);
  for (let index = 0; index < 8; index += 1) await Promise.resolve();
}

async function started(transport: FakeTransport, options: { role?: "reader" | "agent" | "approver" | "sender"; isTTY?: boolean; approverToken?: string; launchDaemon?: () => Promise<void> } = {}) {
  const handlers = createCliHandlers({
    connect: async () => transport,
    role: options.role ?? "reader",
    isTTY: () => options.isTTY ?? true,
    approverToken: options.approverToken,
    senderToken: options.role === "sender" ? "test-owner-token" : undefined,
    launchDaemon: options.launchDaemon,
  });
  clients.push(handlers);
  const connecting = handlers.connect();
  await ready(transport);
  await connecting;
  return handlers;
}

function lastRequest(transport: FakeTransport): Extract<ProtocolMessage, { type: "request" }> {
  const request = transport.sent.at(-1);
  if (request?.type !== "request") throw new Error("expected a request");
  return request;
}

async function respondToCall<T>(transport: FakeTransport, call: Promise<T>, result: JsonObject): Promise<T> {
  // Handler calls cross an async connect boundary even when already ready.
  for (let index = 0; index < 8; index += 1) await Promise.resolve();
  transport.respond(lastRequest(transport), result);
  return call;
}

describe("protocol-only CLI handlers", () => {
  const approval = {
    intent_id: "i",
    code: "123456",
    actor: "agent:alpha",
    scope: { platform: "slack", account: "a", chat_id: "c" },
  };

  test("dispatcher rejects code-bearing approval argv before protocol I/O", async () => {
    let approvalCalls = 0;
    const handlers = { role: "approver", approve: async () => { approvalCalls += 1; return {}; } } as unknown as CliHandlers;
    await expect(runCli(["safety", "approve", JSON.stringify(approval)], { handlers })).rejects.toThrow(/retired/i);
    expect(approvalCalls).toBe(0);
  });

  test("has no store, sqlite, or database-path dependency", async () => {
    const sources = ["handlers.ts", "index.ts", "transport.ts"];
    const text = await Promise.all(sources.map((name) => Bun.file(`${import.meta.dir}/../src/${name}`).text()));
    expect(text.join("\n")).not.toMatch(/\b(?:import|export)\b[^\n]*(?:store|sqlite)|\bdatabasePath\b/i);
  });

  test("routes every reader command through its protocol method", async () => {
    const transport = new FakeTransport();
    const cli = await started(transport);

    await respondToCall(transport, cli.daemonStatus(), { ready: true });
    expect(lastRequest(transport)).toMatchObject({ method: "system.status", params: {} });
    await respondToCall(transport, cli.chatList(), { chats: [] });
    expect(lastRequest(transport)).toMatchObject({ method: "chat.list", params: {} });
    await respondToCall(transport, cli.accountList({ platform: "telegram" }), { accounts: [] });
    expect(lastRequest(transport)).toMatchObject({ method: "account.list", params: { platform: "telegram" } });
    const accountPage = { platform: "telegram", account: "a", chat_id: "123", limit: 30, cursor: "account:next" };
    await respondToCall(transport, cli.accountMessages(accountPage), { messages: [], complete: true });
    expect(lastRequest(transport)).toMatchObject({ method: "account.messages", params: accountPage });
    await respondToCall(transport, cli.inbox({ platform: "slack", account: "a", chat_id: "c" }), { messages: [] });
    expect(lastRequest(transport)).toMatchObject({ method: "message.inbox" });
    await respondToCall(transport, cli.get({ platform: "slack", account: "a", chat_id: "c", msg_id: "m" }), { message: null });
    expect(lastRequest(transport)).toMatchObject({ method: "message.get", params: { chat: { platform: "slack", account: "a", chat_id: "c" }, msg_id: "m" } });
    await respondToCall(transport, cli.search({ chat: { platform: "slack", account: "a", chat_id: "c" }, interval: { from_ts: 0, to_ts: 1 }, query: "hello" }), { messages: [], coverage: { covered: [], gaps: [], limits: [] } });
    expect(lastRequest(transport)).toMatchObject({ method: "message.search" });
    await respondToCall(transport, cli.syncStatus(), { state: "idle" });
    expect(lastRequest(transport)).toMatchObject({ method: "sync.status" });
    await respondToCall(transport, cli.backfill({ platform: "slack", account: "a", chat_id: "c", from_ts: 0, to_ts: 1 }), { queued: true });
    expect(lastRequest(transport)).toMatchObject({ method: "sync.backfill" });
    await respondToCall(transport, cli.authStatus(), { authenticated: false });
    expect(lastRequest(transport)).toMatchObject({ method: "auth.status" });
    await respondToCall(transport, cli.sendStatus("send-1"), { state: "queued" });
    expect(lastRequest(transport)).toMatchObject({ method: "send.status", params: { id: "send-1" } });
  });

  test("aggregate handlers preserve scope, sender, opaque cursors and complete evidence", async () => {
    const transport = new FakeTransport();
    const cli = await started(transport);
    const input = { chats: [{ platform: "slack", account: "a", chat_id: "c" }], interval: { from_ts: 0, to_ts: 10 }, sender: "self" as const, limit: 1, cursor: "opaque_123" };
    const metadata = { coverage: [], identities: [], unread: [], next_cursor: "opaque_next" };
    const recent = { messages: [], ...metadata };
    expect(await respondToCall(transport, cli.recent(input), recent)).toEqual(recent);
    expect(lastRequest(transport)).toMatchObject({ method: "message.recent", params: input });
    const evidence = { kind: "recent_messages_evidence", query: { ...input, order: "latest" }, evidence: [], ...metadata };
    expect(await respondToCall(transport, cli.evidence(input), evidence)).toEqual(evidence);
    expect(lastRequest(transport)).toMatchObject({ method: "message.evidence", params: input });
  });

  test("rejects all approver commands before connecting without a stdin TTY", async () => {
    const transport = new FakeTransport();
    const cli = createCliHandlers({ connect: async () => transport, role: "approver", isTTY: () => false });
    clients.push(cli);
    await expect(cli.listPending()).rejects.toBeInstanceOf(ApproverTTYRequiredError);
    await expect(cli.reject({ intent_id: "i", reason: "no" })).rejects.toBeInstanceOf(ApproverTTYRequiredError);
    expect(transport.sent).toEqual([]);
  });

  test("uses approver protocol methods only after the TTY gate", async () => {
    const transport = new FakeTransport();
    const cli = await started(transport, { role: "approver", isTTY: true, approverToken: "owner-only-token" });
    expect(transport.sent[0]).toMatchObject({ method: "system.hello", params: { role: "approver", approver_token: "owner-only-token" } });
    await respondToCall(transport, cli.listPending(), { intents: [] });
    expect(lastRequest(transport).method).toBe("safety.intent.listPending");
    await respondToCall(transport, cli.reject({ intent_id: "i", reason: "no" }), { state: "rejected" });
    expect(lastRequest(transport).method).toBe("safety.intent.reject");
  });

  test("uncredentialed agent declares only reader authority", async () => {
    const transport = new FakeTransport();
    const agent = createCliHandlers({ role: "agent", connect: async () => transport, isTTY: () => false });
    expect("claimApprovalCode" in agent).toBe(false);
    const connecting = agent.connect();
    await ready(transport);
    await connecting;
    expect(transport.sent[0]).toMatchObject({ type: "request", method: "system.hello", params: { role: "agent" } });
    agent.stop();
  });

  test("reconnects after a close and surfaces typed daemon failures", async () => {
    const first = new FakeTransport();
    const second = new FakeTransport();
    const transports = [first, second];
    const cli = createCliHandlers({ connect: async () => transports.shift()!, role: "reader", isTTY: () => true });
    clients.push(cli);
    const connecting = cli.connect();
    await ready(first);
    await connecting;
    const pending = cli.daemonStatus();
    await Promise.resolve();
    first.close();
    await expect(pending).rejects.toBeInstanceOf(CliProtocolError);
    await ready(second);
    const next = cli.daemonStatus();
    await respondToCall(second, next, { ready: true });
    await expect(next).resolves.toEqual({ ready: true });
    expect(cli.requeryRequired).toBe(true);

    const failure = cli.daemonStatus();
    await Promise.resolve();
    second.fail(lastRequest(second), "LOCKED", "daemon locked");
    await expect(failure).rejects.toMatchObject({ code: "LOCKED", method: "system.status" });
    const failedConnect = createCliHandlers({
      connect: async () => { throw new UdsTransportError("CONNECT_FAILED", "unreachable"); },
      role: "reader",
      isTTY: () => true,
    });
    clients.push(failedConnect);
    await expect(failedConnect.daemonStatus()).rejects.toMatchObject({ code: "CONNECT_FAILED", method: "system.status" });
  });

  test("doctor reads daemon and encryption health through system.status only", async () => {
    const transport = new FakeTransport();
    const cli = await started(transport);
    const doctor = cli.doctor();
    await respondToCall(transport, doctor, { ready: true, daemon: { reachable: true }, encryption: { ready: true, cipher_version: "4" } });
    await expect(doctor).resolves.toEqual({ ready: true, daemon: { reachable: true }, encryption: { ready: true, cipher_version: "4" } });
    expect(lastRequest(transport)).toMatchObject({ method: "system.status", params: {} });
  });

  test("daemon start invokes only its injected launcher then checks protocol status", async () => {
    const transport = new FakeTransport();
    let launches = 0;
    const cli = await started(transport, { launchDaemon: async () => { launches += 1; } });
    const starting = cli.daemonStart();
    await respondToCall(transport, starting, { ready: true });
    await expect(starting).resolves.toEqual({ ready: true });
    expect(launches).toBe(1);
    expect(lastRequest(transport).method).toBe("system.status");
  });
});

test("CLI direct send delegates non-TTY authority and preserves request IDs", async () => {
  const transport = new FakeTransport();
  const cli = createCliHandlers({ connect: async () => transport, role: "sender", senderToken: "owner-secret", isTTY: () => false });
  clients.push(cli);
  const connecting = cli.connect();
  await ready(transport);
  await connecting;
  expect(transport.sent[0]).toMatchObject({ method: "system.hello", params: { role: "sender", sender_token: "owner-secret" } });
  const input = { request_id: "stable-cli-request-0001", chat: { platform: "slack", account: "a", chat_id: "c" }, body: "hello" };
  const command = runCli(["message", "send", JSON.stringify(input)], { handlers: cli, write: () => {} });
  await respondToCall(transport, command, { request_id: input.request_id, state: "uncertain" });
  expect(lastRequest(transport)).toMatchObject({ method: "message.send", params: input });
  await expect(runCli(["safety", "propose", "{}"], { handlers: cli, write: () => {} })).rejects.toThrow(/retired/);
});

test("CLI search preserves remote scope, mode and pagination instead of falling back to legacy local search", async () => {
  const transport = new FakeTransport();
  const cli = await started(transport);
  const input = { platform: "slack", account: "a", chat_id: "C123", query: "after:2026-10-25", mode: "remote" as const, limit: 80, cursor: "opaque" };
  await respondToCall(transport, runCli(["message", "search", JSON.stringify(input)], { handlers: cli, write() {} }), { messages: [] });
  expect(lastRequest(transport)).toMatchObject({ method: "message.search", params: input });
  const refresh = { chat: { platform: "slack", account: "a", chat_id: "C123" }, query: "todo", mode: "refresh" as const, refresh_id: "refresh-1" };
  await respondToCall(transport, cli.search(refresh), { messages: [] });
  expect(lastRequest(transport)).toMatchObject({ method: "message.search", params: refresh });
});

 test("local AI CLI maps on/off/status to runtime controls", async () => {
  const transport = new FakeTransport();
  const handlers = await started(transport, { role: "sender" });
  for (const action of ["on", "off", "status"] as const) {
    const call = runCli(["reply", action], { handlers, write: () => {} });
    const result = await respondToCall(transport, call, { enabled: action === "on", worker_running: false });
    const request = lastRequest(transport);
    expect(request.method).toBe(action === "status" ? "reply.status" : "reply.setEnabled");
    expect(request.params).toEqual(action === "status" ? {} : { enabled: action === "on" });
    expect(result.worker_running).toBe(false);
  }
});

test("Slack upload describes the selected file and sends with the caller's stable ID", async () => {
  const source = `${import.meta.dir}/cli.test.ts`;
  let input: unknown;
  const handlers = { send: async (request: unknown) => { input = request; return { state: "Sent", receipt: "F1" }; } } as unknown as CliHandlers;
  const request_id = "fixture-upload-request-1";
  const result = await runCli(["slack", "upload", "work", "C1", source, request_id], { handlers, write() {} });
  expect(result).toEqual({ state: "Sent", receipt: "F1", request_id });
  expect(input).toMatchObject({ request_id, chat: { platform: "slack", account: "work", chat_id: "C1" },
    file: { name: "cli.test.ts", size: Bun.file(source).size, sha256: expect.stringMatching(/^[a-f0-9]{64}$/) } });
});
