// Isolated world: finds the video, moves media from hook.js to the worker, draws the cues.
(() => {
  const encrypted = new WeakMap(); // video -> src that raised `encrypted`
  const refused = new WeakMap(); // video -> [src, problem, the settings it was said under]
  const REMEMBERED = ["off", "same", "engine", "drm", "unsupported", "tab", "invoke"]; // "model" and "host" may be tried again
  let run = null;
  let parked = null; // {video, src, href, problem, overlay, timer}: the button and why there are no subtitles
  let sameSeen = false;
  let style = EasySettings.valid();
  const wanted = () => [style.target, style.source, style.mode].join();
  const restyle = (stored) => {
    const before = wanted();
    style = EasySettings.valid(stored);
    run?.overlay.restyle(style);
    parked?.overlay.restyle(style);
    if (!style.enabled || !style.inVideoToggle) unpark();
    // "Same language" no longer holds: ask the worker to look again.
    if (sameSeen && before !== wanted()) {
      sameSeen = false;
      if (parked?.problem === "same") unpark();
      tell("playing");
    }
  };
  chrome.storage.local.get("settings").then((stored) => restyle(stored.settings));
  chrome.storage.onChanged.addListener((changes, area) => {
    if (area === "local" && changes.settings) restyle(changes.settings.newValue);
  });

  const onEncrypted = (event) => {
    if (!(event.target instanceof HTMLMediaElement)) return;
    encrypted.set(event.target, event.target.currentSrc);
    tell("encrypted"); // the worker ends a tab capture of this tab
  };
  document.addEventListener("encrypted", onEncrypted, true);
  document.addEventListener("playing", (event) => {
    if (!(event.target instanceof HTMLVideoElement) || run?.video === event.target) return;
    tell("playing");
  }, true);

  // Scripts orphaned by an extension reload throw or reject here.
  function tell(type) {
    try {
      chrome.runtime.sendMessage({ type }).catch(() => {});
    } catch {}
  }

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

  const isProtected = (video) => Boolean(video.mediaKeys) || encrypted.get(video) === video.currentSrc;
  // Worker players (MediaSourceHandle) and direct files have no buffers to read: their sound is recorded.
  const unbuffered = (video) => Boolean(video.srcObject) || !video.currentSrc.startsWith("blob:");

  // A live MediaStream is usually a call: captureStream() hands out the call's own tracks, so stopping them
  // would silence it, and nobody asked for the people in it to be transcribed.
  const isCall = (video) => Boolean(video.srcObject) && !(video.srcObject instanceof MediaSourceHandle);

  function problemOf(video) {
    if (isProtected(video)) return "drm";
    if (isCall(video)) return "unsupported";
    const [src, problem, under] = refused.get(video) ?? [];
    if (src === video.currentSrc && (problem !== "same" || under === wanted())) return problem;
  }

  const toHook = (msg) => window.postMessage({ easytitle: "content", ...msg }, "*");
  const page = () => location.href.split("#")[0];

  function refuse(video, src, problem) {
    if (!REMEMBERED.includes(problem)) return;
    refused.set(video, [src, problem, wanted()]);
    sameSeen ||= problem === "same";
  }

  // The button on the player was clicked (a real click: overlay.js checks).
  function press(state) {
    if (["preparing", "on", "behind"].includes(state)) return fail("off");
    if (["tab", "invoke"].includes(state)) return tell("tab");
    // What was refused stays until a session starts: the worker needs to see why it is asked again.
    tell(["off", "same", "engine", "host"].includes(state) ? "start" : "panel");
  }

  function unpark() {
    if (!parked) return;
    clearInterval(parked.timer);
    parked.overlay.destroy();
    parked = null;
  }

  // No session, but a reason: keep the button on the video. `overlay` is the one a session leaves behind.
  function park(video, src, problem, overlay) {
    if (!style.enabled || !style.inVideoToggle) return overlay?.destroy();
    if (parked?.video === video && parked.src === src) {
      overlay?.destroy();
    } else {
      unpark();
      const href = page();
      parked = { video, src, href, overlay: overlay ?? EasyOverlay(video, style, press) };
      parked.timer = setInterval(() => {
        if (!chrome.runtime?.id || !video.isConnected || video.currentSrc !== src || page() !== href) unpark();
      }, 1000);
    }
    parked.problem = problem;
    parked.overlay.clear();
    parked.overlay.state(problem);
  }

  const tracksOf = (video) => {
    const defaults = new Set([...video.querySelectorAll("track[default]")].map((element) => element.track));
    return [...video.textTracks].map((track) => ({ track, default: defaults.has(track) }));
  };
  const trackFor = (video) => EasyPick.track(tracksOf(video), style.source, style.target);

  // Track modes belong to the page: each one changed is remembered and put back.
  function setMode(mine, track, mode) {
    if (track.mode === mode) return;
    if (!mine.modes.has(track)) mine.modes.set(track, track.mode);
    track.mode = mode;
  }
  function restore(modes) {
    // Left alone if the page or the viewer has changed it since.
    for (const [track, mode] of modes) if (track.mode === "hidden") track.mode = mode;
    modes.clear();
  }

  function sendTrack() {
    const { port, video, track } = run;
    const count = track.cues?.length ?? 0;
    if (count <= run.count) return;
    run.count = count;
    let cues = EasyPick.lines(track.cues);
    const length = video.duration * 1000;
    const to = Number.isFinite(length) && length > 0 ? Math.round(length) : Math.max(0, ...cues.map((c) => c.endMs));
    cues = cues.filter((c) => c.startMs < to);
    if (!cues.length) return;
    port.postMessage({ type: "tracks", to, language: track.language.split("-")[0].toLowerCase(), cues });
    return true;
  }

  // True once the page's own subtitles are in use; the player's sound is then never asked for.
  async function readTrack(mine) {
    const track = trackFor(mine.video);
    if (!track) return false;
    if (track.mode === "disabled") setMode(mine, track, "hidden"); // only then does it load
    for (let waited = 0; waited < 2000 && !track.cues?.length; waited += 100) {
      await new Promise((resolve) => setTimeout(resolve, 100));
      if (run !== mine) return false;
    }
    Object.assign(mine, { track, count: 0 });
    if (!sendTrack()) {
      mine.track = null;
      restore(mine.modes);
      return false;
    }
    // Two layers of subtitles would cover each other.
    for (const other of mine.video.textTracks) {
      if (other.mode === "showing" && ["subtitles", "captions"].includes(other.kind)) setMode(mine, other, "hidden");
    }
    return true;
  }

  function capture() {
    if (unbuffered(run.video)) return record();
    run.capturing = true;
    toHook({ cmd: "capture", url: run.src });
  }

  // Follow-live: `recorder` takes the sound as the video plays, from the element or from the tab.
  function follow(recorder) {
    run.recorder = recorder;
    run.overlay.follow();
    run.port.postMessage({ type: "recording" });
    steer();
  }

  // The element's own sound. A cross-origin file without CORS throws here; only the tab's sound is left.
  function record() {
    if (run.recorder) return;
    const { video, port } = run;
    if (isProtected(video)) return fail("drm");
    if (isCall(video)) return fail("unsupported");
    try {
      run.media = video.captureStream();
    } catch {
      return fail("tab");
    }
    const emit = (msg) => run?.port === port && port.postMessage(msg);
    follow(EasyRecorder(run.media, emit, run.number));
  }

  // The tab's sound is recorded by the offscreen page; from here it is only told when.
  function remote(port) {
    let on = false;
    const post = (rest) => {
      try {
        port.postMessage({ type: "record", ...rest });
      } catch {} // disconnected: the worker has closed the page itself, and finish() must go on
    };
    return {
      get active() {
        return on;
      },
      start(offsetMs) {
        on = true;
        post({ on, offsetMs, at: Date.now() });
      },
      stop() {
        if (on) post({ on: (on = false) });
      },
    };
  }

  // Each stretch of normal playback is one recording: its times count from where it began.
  function steer() {
    if (!run?.recorder) return;
    const { video, recorder, overlay } = run;
    // ponytail: 1x only; other speeds need the App to scale the times.
    if (video.playbackRate !== 1) overlay.notice("跟播模式只支持 1 倍速");
    else overlay.notice("", "跟播模式只支持 1 倍速");
    const running = !video.paused && !video.ended && !video.seeking && video.playbackRate === 1 && video.readyState >= 3;
    if (!running) recorder.stop();
    else if (!recorder.active) {
      overlay.follow();
      recorder.start(video.currentTime * 1000);
    }
  }

  // With a problem the overlay is parked, otherwise everything leaves the page.
  function finish(problem) {
    if (!run) return;
    const { video, src, abort, timer, overlay, port, modes, recorder, media } = run;
    run = null;
    recorder?.stop();
    for (const track of media?.getTracks() ?? []) track.stop();
    restore(modes);
    clearInterval(timer);
    abort.abort();
    toHook({ cmd: "stop" });
    port.disconnect();
    if (problem) park(video, src, problem, overlay);
    else overlay.destroy();
  }

  function leave(msg) {
    run?.port.postMessage(msg);
    finish(msg.problem);
  }

  function fail(problem) {
    if (!run) return;
    refuse(run.video, run.src, problem);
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
    if (run.track) sendTrack(); // a live track grows
    steer(); // an audio track may appear late
    playback();
  }

  function begin(port, video, src, tracks, tab) {
    finish();
    unpark();
    const abort = new AbortController();
    const options = { signal: abort.signal };
    run = { port, video, src, href: page(), abort, overlay: EasyOverlay(video, style, press), budget: 0, since: -Infinity };
    Object.assign(run, { modes: new Map(), track: null, capturing: false, recorder: null, media: null, number: 0 });
    run.overlay.state("preparing");
    for (const type of ["play", "pause", "seeking", "seeked", "ratechange"]) video.addEventListener(type, playback, options);
    video.addEventListener("pause", check, options);
    for (const type of ["playing", "pause", "waiting", "seeking", "seeked", "ratechange", "ended"]) {
      video.addEventListener(type, steer, options);
    }
    video.addEventListener("emptied", () => leave({ type: "gone" }), options);
    video.addEventListener("encrypted", () => fail("drm"), options);
    addEventListener("message", fromHook, options);
    addEventListener("pagehide", () => finish(), options);
    run.timer = setInterval(check, 1000);
    playback();
    if (tab) return follow(remote(port));
    if (!tracks) return capture();
    const mine = run;
    readTrack(mine).then(
      (used) => !used && run === mine && capture(),
      () => run === mine && (restore(mine.modes), capture()),
    );
  }

  function fromHook(event) {
    if (event.source !== window || !run?.capturing) return;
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
    run.number = Math.max(run.number, msg.stream);
    run.port.postMessage({ ...msg, data: EasyRecorder.base64(msg.data) });
  }

  chrome.runtime.onMessage.addListener((msg, sender, respond) => {
    if (msg?.type === "unpark") return unpark();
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
        begin(port, video, src, message.tracks, message.tab);
      }
      else if (run?.port !== port) {
        // Declined before it began.
        if (message.type === "end" && message.problem && !run && video.currentSrc === src) {
          refuse(video, src, message.problem);
          park(video, src, message.problem);
        }
      }
      else if (message.type === "cues") run.overlay.update(message.from, message.to, message.cues);
      else if (message.type === "display") run.overlay.plain(message.plain);
      else if (message.type === "state") run.overlay.state(message.state);
      else if (message.type === "off") fail("off");
      else if (message.type === "replay") {
        if (run.capturing) toHook({ cmd: "capture", url: run.src });
        run.recorder?.stop(); // a fresh recording: the host has lost part of this one
        steer();
      }
      else if (message.type === "end") {
        if (message.problem) refuse(run.video, run.src, message.problem);
        finish(message.problem);
      }
    });
    port.onDisconnect.addListener(() => {
      if (run?.port === port) finish();
    });
    const durationMs = Number.isFinite(video.duration) ? Math.round(video.duration * 1000) : undefined;
    // Not after this video was refused: its track has had its turn.
    const track = refused.get(video)?.[0] !== src && Boolean(trackFor(video));
    port.postMessage({ type: "candidate", area, playing, loud, problem: problemOf(video), durationMs, page: page(), track,
      record: unbuffered(video), protected: videos(document).some(isProtected) });
  });

  // Read by the end-to-end test through the debugger; the page cannot see this world.
  globalThis.EasyContent = { current: () => run, parked: () => parked };
})();
