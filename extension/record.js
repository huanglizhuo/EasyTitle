// Turns live audio into the `media` messages the host already decodes. Classic script: content.js
// records the video element with it, offscreen.js the tab.
(() => {
  const PIECE = 1 << 20; // bytes per message, as hook.js cuts them

  function base64(buffer) {
    const bytes = new Uint8Array(buffer);
    let binary = "";
    for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
    return btoa(binary);
  }

  // Every start() is a new `stream`: its timestamps begin at zero and count from offsetMs.
  // `first` is the highest stream number the session has already been given.
  globalThis.EasyRecorder = (source, emit, first = 0) => {
    let number = first;
    let current = null;
    let chain = Promise.resolve(); // reading a blob is asynchronous; the pieces must stay in order
    const stop = () => {
      if (current && current.state !== "inactive") current.stop(); // its last piece still follows
      current = null;
    };
    return {
      get active() {
        return current !== null && current.state !== "inactive";
      },
      start(offsetMs) {
        stop();
        const track = source.getAudioTracks().findLast((t) => t.readyState === "live");
        if (!track) return;
        const recorder = new MediaRecorder(new MediaStream([track]), {
          mimeType: "audio/webm;codecs=opus",
        });
        const stream = ++number;
        let seq = 0;
        recorder.ondataavailable = ({ data }) => {
          chain = chain.then(async () => {
            const bytes = new Uint8Array(await data.arrayBuffer());
            for (let at = 0; at < bytes.length; at += PIECE) {
              const piece = base64(bytes.subarray(at, at + PIECE));
              emit({ type: "media", stream, seq, offsetMs, init: seq++ === 0, data: piece });
            }
          }).catch(() => {});
        };
        recorder.start(1000);
        current = recorder;
      },
      stop,
    };
  };
  globalThis.EasyRecorder.base64 = base64;
})();
