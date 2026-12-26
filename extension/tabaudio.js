// The worker's side of tab capture: at most one offscreen page, opened and closed in order.
// `api` is `chrome`.
const PAGE = "offscreen.html";

export function createTabAudio(api) {
  let wanted = null; // the session that should have the page
  let chain = Promise.resolve();
  const queue = (job) => (chain = chain.then(job).catch(() => false));
  const shut = () => api.offscreen.closeDocument().catch(() => {}); // rejects when there is none
  const tell = (msg) => api.runtime.sendMessage({ target: "offscreen", ...msg });
  // A worker that has just started knows of no session: a page left over from before must go.
  queue(shut);

  return {
    // False when Chrome refuses the tab (the extension was not invoked on it) or the page fails.
    open(tabId, session) {
      wanted = session;
      return queue(async () => {
        if (wanted !== session) return false;
        await shut();
        const streamId = await api.tabCapture.getMediaStreamId({ targetTabId: tabId });
        if (wanted !== session) return false;
        await api.offscreen.createDocument({ url: PAGE, reasons: ["USER_MEDIA"], justification: "把标签页声音转成字幕" });
        const ok = wanted === session && (await tell({ cmd: "open", streamId, session })) === true;
        if (!ok || wanted !== session) return shut().then(() => false);
        return true;
      }).then(async (ok) => {
        if (!ok && wanted === session) await queue(shut);
        return ok === true;
      });
    },
    record(on, offsetMs, at) {
      const session = wanted;
      if (session) queue(() => wanted === session && tell({ cmd: "record", session, on, offsetMs, at }));
    },
    close() {
      if (!wanted) return;
      wanted = null;
      queue(shut);
    },
  };
}
