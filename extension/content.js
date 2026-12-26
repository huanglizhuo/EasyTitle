// Isolated world: finds the video, moves media from hook.js to the worker, draws the cues.
(() => {
  const encrypted = new WeakMap(); // video -> src that raised `encrypted`
  const refused = new WeakMap(); // video -> [src, problem]
  let run = null;
  let style = EasySettings.valid();
  const restyle = (stored) => {
    style = EasySettings.valid(stored);
    run?.overlay.restyle(style);
  };
  chrome.storage.local.get("settings").then((stored) => restyle(stored.settings));
  chrome.storage.onChanged.addListener((changes, area) => {
    if (area === "local" && changes.settings) restyle(changes.settings.newValue);
  });

  const onEncrypted = (event) => {
    if (event.target instanceof HTMLMediaElement) encrypted.set(event.target, event.target.currentSrc);
  };
  document.addEventListener("encrypted", onEncrypted, true);
  document.addEventListener("playing", (event) => {
    if (!(event.target instanceof HTMLVideoElement) || run?.video === event.target) return;
    // Scripts orphaned by an extension reload throw or reject here.
    try {
      chrome.runtime.sendMessage({ type: "playing" }).catch(() => {});
    } catch {}
  }, true);

  function videos(root, out = []) {
    for (const element of root.querySelectorAll("*")) {
      if (element instanceof HTMLVideoElement) out.push(element);
      if (!(element instanceof HTMLElement)) continue;
      const shadow = chrome.dom.openOrClosedShadowRoot(element);
      if (shadow) videos(shadow, out);
    }
    return out;
  }

  function describe(video) {
    const r = video.getBoundingClientRect();
    const width = Math.min(r.right, innerWidth) - Math.max(r.left, 0);
    const height = Math.min(r.bottom, innerHeight) - Math.max(r.top, 0);
    const visible =
      (video.currentSrc || video.srcObject) && video.checkVisibility({ opacityProperty: true, visibilityProperty: true });
    const playing = !video.paused && !video.ended;
    return {
      video,
      area: visible ? Math.max(0, width) * Math.max(0, height) : 0,
      playing,
      loud: playing && !video.muted && video.volume > 0,
    };
  }

  const best = () => EasyPick.video(videos(document).map(describe));

  function problemOf(video) {
    if (video.mediaKeys || encrypted.get(video) === video.currentSrc) return "drm";
    const [src, problem] = refused.get(video) ?? [];
    if (src === video.currentSrc) return problem;
    // Worker players (MediaSourceHandle) and direct files have no buffers to read here.
    return video.srcObject || !video.currentSrc.startsWith("blob:") ? "unsupported" : undefined;
  }

  const toHook = (msg) => window.postMessage({ easytitle: "content", ...msg }, "*");
  const page = () => location.href.split("#")[0];

  function base64(buffer) {
    const bytes = new Uint8Array(buffer);
    let binary = "";
    for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
    return btoa(binary);
  }

  function finish() {
    if (!run) return;
    const { abort, timer, overlay, port } = run;
    run = null;
    clearInterval(timer);
    abort.abort();
    overlay.destroy();
    toHook({ cmd: "stop" });
    port.disconnect();
  }

  function leave(msg) {
    run?.port.postMessage(msg);
    finish();
  }

  function fail(problem) {
    if (!run) return;
    refused.set(run.video, [run.src, problem]);
    leave({ type: "problem", problem });
  }

  function playback() {
    const { port, video } = run;
    port.postMessage({ type: "playback", mediaMs: video.currentTime * 1000, rate: video.playbackRate, paused: video.paused });
  }

  function check() {
    const { video, src, href } = run;
    if (!video.isConnected || video.currentSrc !== src || page() !== href) return leave({ type: "gone" });
    if (video.mediaKeys) return fail("drm");
    // Another video took over.
    if (video.paused) {
      const other = best();
      if (other?.loud && other.video !== video) return leave({ type: "gone" });
    }
    playback();
  }

  function begin(port, video, src) {
    finish();
    const abort = new AbortController();
    const options = { signal: abort.signal };
    run = { port, video, src, href: page(), abort, overlay: EasyOverlay(video, style), budget: 0, since: -Infinity };
    for (const type of ["play", "pause", "seeking", "seeked", "ratechange"]) video.addEventListener(type, playback, options);
    video.addEventListener("pause", check, options);
    video.addEventListener("emptied", () => leave({ type: "gone" }), options);
    video.addEventListener("encrypted", () => fail("drm"), options);
    addEventListener("message", fromHook, options);
    run.timer = setInterval(check, 1000);
    playback();
    toHook({ cmd: "capture", url: src });
  }

  function fromHook(event) {
    if (event.source !== window || !run) return;
    const msg = EasyPick.hookMessage(event.data);
    if (!msg) return;
    if (msg.type === "state") {
      if (msg.state !== "ok") fail(msg.state === "drm" ? "drm" : "unsupported");
      return;
    }
    // A page flooding forged media must not pile up in the native port; a replay is about 16 MiB.
    const now = performance.now();
    if (now - run.since > 10000) {
      run.since = now;
      run.budget = 96 << 20;
    }
    if ((run.budget -= msg.data.byteLength) < 0) return;
    run.port.postMessage({ ...msg, data: base64(msg.data) });
  }

  chrome.runtime.onMessage.addListener((msg, sender, respond) => {
    if (msg?.type !== "probe") return;
    respond();
    if (run) return;
    const found = best();
    if (!found) return;
    const { video, area, playing, loud } = found;
    const src = video.currentSrc;
    const port = chrome.runtime.connect({ name: "video" });
    port.onMessage.addListener((message) => {
      if (message.type === "start") {
        refused.delete(video); // a retry after an engine failure
        begin(port, video, src);
      }
      else if (run?.port !== port) return;
      else if (message.type === "cues") run.overlay.update(message.from, message.to, message.cues);
      else if (message.type === "display") run.overlay.plain(message.plain);
      else if (message.type === "replay") toHook({ cmd: "capture", url: run.src });
      else if (message.type === "end") {
        if (message.problem) refused.set(run.video, [run.src, message.problem]);
        finish();
      }
    });
    port.onDisconnect.addListener(() => {
      if (run?.port === port) finish();
    });
    const durationMs = Number.isFinite(video.duration) ? Math.round(video.duration * 1000) : undefined;
    port.postMessage({ type: "candidate", area, playing, loud, problem: problemOf(video), durationMs });
  });

  // Read by the end-to-end test through the debugger; the page cannot see this world.
  globalThis.EasyContent = { current: () => run };
})();
