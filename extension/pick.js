// Pure choices shared by content.js, background.js and tests. Classic script.
globalThis.EasyPick = {
  // Audible beats playing beats paused, then the larger visible area wins.
  video(list) {
    return list.reduce(
      (best, v) => (v.area > 0 && (!best || (v.loud - best.loud || v.playing - best.playing || v.area - best.area) > 0) ? v : best),
      null,
    );
  },
  // Which subtitle track of a video to read, or null. `list` holds {track, default}.
  track(list, source, target) {
    const code = (t) => String(t.track.language).split("-")[0].toLowerCase();
    let pool = list.filter((t) => ["subtitles", "captions"].includes(t.track.kind));
    // A chosen video language with no track in it: recognition reads what is really said.
    if (source !== "auto") pool = pool.filter((t) => code(t) === source);
    else if (pool.some((t) => code(t) !== target)) pool = pool.filter((t) => code(t) !== target);
    return (pool.find((t) => t.track.mode === "showing") ?? pool.find((t) => t.default) ?? pool[0])?.track ?? null;
  },
  // A track's cues as the host takes them.
  lines(cues) {
    const out = [];
    const seen = new Set();
    for (const cue of cues) {
      const startMs = Math.round(cue.startTime * 1000);
      const endMs = Math.round(cue.endTime * 1000);
      if (!(startMs >= 0 && endMs > startMs && endMs <= 100 * 60 * 60 * 1000)) continue;
      let text = String((cue.getCueAsHTML ? cue.getCueAsHTML().textContent : cue.text) ?? "").trim();
      if (text.length > 2000) text = text.slice(0, 2000);
      text = text.toWellFormed(); // half a surrogate pair would spoil the whole message
      const same = `${startMs},${endMs},${text}`;
      if (!text || seen.has(same)) continue;
      seen.add(same);
      out.push({ startMs, endMs, text });
      // ponytail: the host's limit per message; a longer track loses its tail.
      if (out.length === 20000) break;
    }
    return out.sort((a, b) => a.startMs - b.startMs);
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
