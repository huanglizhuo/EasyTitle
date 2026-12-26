// Pure choices shared by content.js, background.js and tests. Classic script.
globalThis.EasyPick = {
  // Audible beats playing beats paused, then the larger visible area wins.
  video(list) {
    return list.reduce(
      (best, v) => (v.area > 0 && (!best || (v.loud - best.loud || v.playing - best.playing || v.area - best.area) > 0) ? v : best),
      null,
    );
  },
  // The page can forge these; only well-formed, bounded values get through.
  hookMessage(msg) {
    if (msg?.easytitle !== "hook") return null;
    if (msg.type === "state") {
      return ["ok", "drm", "unsupported", "unknown"].includes(msg.state) ? { type: "state", state: msg.state } : null;
    }
    const { type, stream, seq, offsetMs, init, data } = msg;
    const ok =
      type === "media" &&
      Number.isSafeInteger(stream) && stream > 0 &&
      Number.isSafeInteger(seq) && seq >= 0 &&
      Number.isFinite(offsetMs) && Math.abs(offsetMs) < 1e12 &&
      typeof init === "boolean" &&
      data instanceof ArrayBuffer && data.byteLength > 0 && data.byteLength <= 1 << 20;
    return ok ? { type, stream, seq, offsetMs, init, data } : null;
  },
};
