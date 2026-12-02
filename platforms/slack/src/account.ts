import { SlackAuthStore, slackAuthErrors, slackAuthRequired, type SlackCredentials } from "./auth-store.ts";
import { SlackClient, SlackListener } from "agent-messenger/slack";
import { readSelectedAttachment } from "../../../packages/host/src/attachments.ts";
import { readBounded } from "../../../packages/accounts/src/io.ts";
import type { AccountAdapter } from "../../../packages/accounts/src/contracts.ts";

// One provider operation per request. All traversal and cache policy lives in Rust.
const methods = new Set([
  "users.list", "users.info", "client.counts", "conversations.list",
  "conversations.members", "conversations.history", "conversations.replies", "chat.postMessage", "search.messages",
]);
export function createSlackAccount(config: {
  bot_token: string;
  session_cookie?: string;
  team_id?: string;
  user_id?: string;
}, fetcher: typeof fetch = fetch, makeListener: (client: SlackClient) => Pick<SlackListener, "on" | "start" | "stop"> = client => new SlackListener(client), auth: Pick<SlackAuthStore, "recover" | "remember"> & Partial<Pick<SlackAuthStore, "current" | "reject">> = new SlackAuthStore(fetcher)): AccountAdapter {
  let credentials: SlackCredentials = auth.current?.(config) ?? { ...config };
  let recovery: Promise<void> | undefined;
  let remembered = false;
  let relisten: (() => Promise<void>) | undefined;
  let stopped = false;
  let stopListening: (() => void) | undefined;
  async function once(
    method: string,
    body: Record<string, unknown> = {},
    encoding: "form" | "get" | "json" = "form",
    raw = false,
  ): Promise<any> {
    const fields = new URLSearchParams(Object.entries(body).map(([key, value]) => [
      key, typeof value === "object" ? JSON.stringify(value) : String(value),
    ]));
    const url = new URL(`https://slack.com/api/${method}`);
    if (encoding === "get") url.search = fields.toString();
    const response = await fetcher(url.toString(), {
      method: encoding === "get" ? "GET" : "POST",
      redirect: "error",
      signal: AbortSignal.timeout(15000),
      headers: {
        authorization: `Bearer ${credentials.bot_token}`,
        "content-type": encoding === "json" ? "application/json" : "application/x-www-form-urlencoded",
        ...(credentials.session_cookie
          ? { cookie: `d=${credentials.session_cookie}` }
          : {}),
      },
      body: encoding === "get" ? undefined : encoding === "json" ? JSON.stringify(body) : fields,
    });
    if (response.status === 429)
      throw Object.assign(new Error("Slack 요청 제한 — 잠시 후 다시 시도하세요"), { code: "rate_limit" });
    if (!response.body) throw new Error("Slack 응답 없음");
    const text = await readBounded(response.body, 4_000_000);
    const result = JSON.parse(text);
    if (raw && typeof result?.ok === "boolean" && (response.ok || result.ok === false)) return result;
    if (result.ok === false && slackAuthErrors.has(result.error)) throw slackAuthRequired();
    if (!response.ok || !result.ok) throw new Error("Slack 조회 실패");
    // History/replies (notably huddle_thread) use a string channel ID, while
    // search uses { id, ... }. Canonicalize the vendor variants before IPC
    // validation; retain the actual ID so foreign-channel checks still apply.
    const messages = Array.isArray(result.messages) ? result.messages : result.messages?.matches;
    for (const message of [...(Array.isArray(messages) ? messages : []), result.message]) {
      if (message && typeof message.channel === "string") message.channel = { id: message.channel };
    }
    return result;
  }
  async function call(method: string, body: Record<string, unknown> = {}): Promise<any> {
    const read = methods.has(method) && method !== "chat.postMessage";
    if (read && recovery) await recovery;
    const failed = credentials;
    try {
      const result = await once(method, body);
      if (read && !remembered) { remembered = true; await auth.remember(credentials).catch(() => {}); }
      return result;
    } catch (error) {
      if (!read || (error as { code?: string }).code !== "slack_auth_required") throw error;
      if (credentials === failed && !recovery) recovery = (async () => {
        credentials = await auth.recover(failed);
        if (!stopped) await relisten?.();
      })().finally(() => { recovery = undefined; });
      await recovery;
      try { return await once(method, body); }
      catch (retryError) {
        if ((retryError as { code?: string }).code === "slack_auth_required") await auth.reject?.(credentials);
        throw retryError;
      }
    }
  }
  const adapter: AccountAdapter = {
    close() { stopped = true; relisten = undefined; stopListening?.(); },
    async listen(emit) {
      if (stopped) return () => {};
      relisten = async () => { stopListening?.(); await adapter.listen?.(emit); };
      if (!credentials.session_cookie) { emit({ event: "state", state: "unsupported" }); return () => {}; }
      const client = await new SlackClient().login({ token: credentials.bot_token, cookie: credentials.session_cookie });
      if (stopped) return () => {};
      const listener = makeListener(client);
      listener.on("connected", () => emit({ event: "state", state: "connected" }));
      listener.on("disconnected", () => emit({ event: "state", state: "disconnected" }));
      listener.on("error", () => emit({ event: "state", state: "disconnected" }));
      listener.on("slack_event", event => {
        const value = event as unknown as Record<string, unknown>;
        if (value.type === "message" && value.subtype === "message_deleted"
          && typeof value.channel === "string" && typeof value.deleted_ts === "string") {
          emit({ event: "deleted", chat_id: value.channel, message_id: value.deleted_ts });
        } else if (!["user_typing", "presence_change", "pong"].includes(event.type)) {
          const message = value.message as Record<string, unknown> | undefined;
          const id = message?.ts ?? value.ts;
          emit({ event: "changed", ...(typeof value.channel === "string" ? { chat_id: value.channel, ...(typeof id === "string" ? { message_id: id } : {}) } : {}) });
        }
      });
      stopListening = () => listener.stop();
      // RTM setup cannot block reads/sends; the SDK owns socket heartbeats/reconnect.
      void listener.start().catch(() => emit({ event: "state", state: "disconnected" }));
      return stopListening;
    },
    async run(req) {
      if (req.op === "slack_api") {
        if (req.method.length > 160 || !/^[A-Za-z][A-Za-z0-9_]*(?:\.[A-Za-z][A-Za-z0-9_]*)+$/.test(req.method))
          throw new Error("invalid Slack method");
        return { data: await once(req.method, req.params, req.encoding, true) };
      }
      if (req.op === "slack_leave") {
        const info = await call("conversations.info", { channel: req.chat_id });
        if (!info.channel || info.channel.id !== req.chat_id) throw new Error("Slack 대화방 확인 실패");
        await call(info.channel.is_im || info.channel.is_mpim ? "conversations.close" : "conversations.leave", { channel: req.chat_id });
        return { state: "Left" };
      }
      if (req.op === "slack_send_file") {
        let bytes: Buffer;
        try { bytes = await readSelectedAttachment(req.file); }
        catch { return { state: "Failed", reason: "파일을 읽을 수 없거나 선택 이후 변경되었습니다" }; }
        const upload = await call("files.getUploadURLExternal", { filename: req.file.name, length: bytes.length });
        const url = new URL(upload.upload_url);
        if (url.protocol !== "https:" || url.hostname !== "files.slack.com" || url.username || url.password || url.port) throw new Error("Slack upload URL rejected");
        if (typeof upload.file_id !== "string" || !upload.file_id) throw new Error("Slack file ID missing");
        const response = await fetcher(url, { method: "POST", redirect: "error", signal: AbortSignal.timeout(50_000), headers: { "content-type": "application/octet-stream" }, body: new Uint8Array(bytes) });
        await response.body?.cancel();
        if (!response.ok) throw new Error("Slack 파일 업로드 실패");
        const complete = await call("files.completeUploadExternal", { files: [{ id: upload.file_id, title: req.file.name }], channel_id: req.chat_id });
        if (!Array.isArray(complete.files) || !complete.files.some((file: { id?: string }) => file.id === upload.file_id)) throw new Error("Slack 파일 전송 확인 실패");
        return { state: "Sent", receipt: upload.file_id };
      }
      const method = req.op.startsWith("slack.") ? req.op.slice(6) : "";
      if (!methods.has(method)) throw new Error("지원하지 않는 Slack 작업");
      return { data: await call(method, "params" in req ? req.params : {}) };
    },
  };
  return adapter;
}
