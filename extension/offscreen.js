// Holds one tab's audio for as long as this page lives: the worker closes the page to stop, which ends
// the tracks and the recorder with it.
(() => {
  let recorder = null;
  let session = null;

  const tell = (msg) => chrome.runtime.sendMessage({ from: "offscreen", session, ...msg }).catch(() => {});

  async function open(streamId) {
    const stream = await navigator.mediaDevices.getUserMedia({
      audio: { mandatory: { chromeMediaSource: "tab", chromeMediaSourceId: streamId } },
    });
    // A captured tab falls silent; this is the one way its sound still reaches the speakers.
    const context = new AudioContext();
    context.createMediaStreamSource(stream).connect(context.destination);
    await context.resume();
    stream.getAudioTracks()[0].addEventListener("ended", () => tell({ type: "ended" }));
    recorder = EasyRecorder(stream, tell);
  }

  chrome.runtime.onMessage.addListener((msg, sender, respond) => {
    // Content scripts and the popup reach this listener too; only the worker is obeyed.
    if (sender.id !== chrome.runtime.id || sender.tab || msg?.target !== "offscreen") return;
    if (sender.url && sender.url !== chrome.runtime.getURL("background.js")) return;
    if (msg.cmd === "open" && !session && typeof msg.streamId === "string" && typeof msg.session === "string") {
      session = msg.session;
      open(msg.streamId).then(() => respond(true), () => respond(false));
      return true;
    }
    if (msg.cmd === "record" && recorder && msg.session === session) {
      if (!msg.on) recorder.stop();
      // The video played on while the message was under way.
      else if (Number.isFinite(msg.offsetMs)) recorder.start(msg.offsetMs + Math.max(0, Math.min(1000, Date.now() - msg.at || 0)));
      respond(true);
    }
  });
})();
