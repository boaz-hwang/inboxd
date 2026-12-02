import { expect, test } from "bun:test";
import { createTuiController } from "../src/index.ts";

test("switching rooms preserves manual drafts without sending or opening a recommendation session", async () => {
  const calls: string[] = [];
  const controller = createTuiController({ client: { async start() {}, stop() {}, async request(method) {
    calls.push(method);
    if (method === "account.list") return { available: true, chats: ["A", "B"].map((chat_id, i) => ({
      platform: "slack", account: "work", chat_id, display_name: chat_id, latest_ts: 20 - i, can_send: true,
    })) };
    if (method === "account.messages") return { messages: [{ id: "1", ts: 1, body: "hello" }] };
    return {};
  } } });
  try {
    await controller.start();
    await controller.selectConversation(0);
    await controller.dispatchKey("Enter");
    await controller.dispatchPaste("A 초안");
    await controller.dispatchKey("ArrowLeft");
    const cursor = controller.state.draftCursor;
    await controller.selectConversation(1);
    await controller.dispatchKey("Enter");
    await controller.dispatchPaste("B 초안");
    await controller.selectConversation(0);
    expect(controller.state.draft).toBe("A 초안");
    expect(controller.state.draftCursor).toBe(cursor);
    expect(calls).not.toContain("message.send");
    expect(calls.some(method => method.startsWith("response."))).toBe(false);
  } finally { controller.stop(); }
});
