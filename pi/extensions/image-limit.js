// image-limit.js — keeps a pi conversation usable on models that accept only
// a few images per request. Sail refuses a request with more ("400
// image_count_exceeded", images of earlier turns included), and since the
// conversation keeps its images, every later turn would fail too.
//
// Before each request the oldest images over the limit are replaced by a
// line of text. Only the request changes: the conversation keeps them, and a
// model without a limit gets them all again.
//
// Sail's model list does not name the limit. It comes from LIMITS, or else
// from the refusal itself, which is in the conversation: a model not in
// LIMITS fails once, and the next message goes through.

const LIMITS = { "zai-org/GLM-5.3-Flash": 8 };

/** The most images `model` takes per request; undefined when not known. */
export function imageLimit(model, entries) {
  for (let i = entries.length - 1; i >= 0; i--) {
    const m = entries[i].message;
    if (m?.role !== "assistant" || m.stopReason !== "error" || m.model !== model) continue;
    const found = /at most (\d+) images? per request/.exec(m.errorMessage ?? "");
    if (found) return Number(found[1]);
  }
  return LIMITS[model];
}

/**
 * `messages` with at most `limit` images, or undefined when nothing has to
 * go. The oldest go first, half the limit at a time: dropping one per new
 * image would change the start of every request and lose the prompt cache.
 */
export function dropOldImages(messages, limit) {
  const isImage = b => b?.type === "image";
  const total = messages.reduce(
    (n, m) => n + (Array.isArray(m.content) ? m.content.filter(isImage).length : 0), 0);
  if (total <= limit) return undefined;
  const step = Math.max(1, Math.floor(limit / 2));
  let drop = Math.min(total, Math.ceil((total - limit) / step) * step);
  const note = `[older image left out: this model accepts at most ${limit} images per request. Read the file again if you need it.]`;
  return messages.map(m => {
    if (!drop || !Array.isArray(m.content) || !m.content.some(isImage)) return m;
    return { ...m, content: m.content.map(b => (isImage(b) && drop > 0 ? (drop--, { type: "text", text: note }) : b)) };
  });
}

export default function (pi) {
  pi.on("context", (event, ctx) => {
    if (!ctx.model) return;
    const limit = imageLimit(ctx.model.id, ctx.sessionManager.getBranch());
    if (limit === undefined) return;
    const messages = dropOldImages(event.messages, limit);
    return messages && { messages };
  });
}
